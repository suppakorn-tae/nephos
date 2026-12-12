//! Rule storage, validation, and concurrency tests.

use super::*;
use crate::tests::fresh_database;

pub(super) async fn vpc(pool: &PgPool) -> Uuid {
    sqlx::query_scalar(
        "with project as (insert into projects (name) values ('test') returning id),
         resource as (
             insert into resources (project_id, kind, name)
             select id, 'vpc', 'test-vpc' from project returning id
         )
         insert into vpcs (id, vrf_vni, sdn_zone)
         select id, 6000, 'testvpc' from resource returning id",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

pub(super) fn rule(action: Action) -> Rule {
    Rule {
        action,
        protocol: Protocol::Udp,
        peer_cidr: Some("10.10.40.0/24".parse().unwrap()),
        port_range: Some((1, 65535)),
        comment: Some("example rule".into()),
    }
}

#[tokio::test]
async fn replace_then_get_keeps_order() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    let id = vpc(pool).await;
    let rules = vec![
        rule(Action::Reject),
        rule(Action::Accept),
        rule(Action::Drop),
    ];
    replace(pool, id, Direction::In, &rules).await.unwrap();
    assert_eq!(get(pool, id).await.unwrap().inbound, rules);

    replace(pool, id, Direction::In, &rules[1..]).await.unwrap();
    assert_eq!(get(pool, id).await.unwrap().inbound, rules[1..]);
}

#[tokio::test]
async fn replace_other_direction_untouched() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    let id = vpc(pool).await;
    let outbound = [rule(Action::Accept)];
    replace(pool, id, Direction::Out, &outbound).await.unwrap();
    replace(pool, id, Direction::In, &[rule(Action::Drop)])
        .await
        .unwrap();
    replace(pool, id, Direction::In, &[]).await.unwrap();
    let stored = get(pool, id).await.unwrap();
    assert!(stored.inbound.is_empty());
    assert_eq!(stored.outbound, outbound);
}

#[test]
fn port_range_needs_tcp_or_udp() {
    let mut example = rule(Action::Accept);
    for protocol in [Protocol::Any, Protocol::Icmp] {
        example.protocol = protocol;
        assert!(matches!(
            validate(&[example.clone()]),
            Err(Error::Invalid(_))
        ));
    }
    example.protocol = Protocol::Tcp;
    for ports in [(0, 65), (25, 24)] {
        example.port_range = Some(ports);
        assert!(matches!(
            validate(&[example.clone()]),
            Err(Error::Invalid(_))
        ));
    }
}

#[test]
fn limit_100() {
    let mut rules = vec![rule(Action::Accept); 100];
    validate(&rules).unwrap();
    rules.push(rule(Action::Drop));
    assert!(matches!(
        validate(&rules),
        Err(Error::Invalid(message)) if message == "at most 100 rules per direction"
    ));
}

#[test]
fn comments_count_characters_and_refuse_newlines() {
    let mut example = rule(Action::Accept);
    example.comment = Some("å".repeat(200));
    validate(std::slice::from_ref(&example)).unwrap();
    for invalid in [
        "å".repeat(201),
        "first\nsecond".into(),
        "first\rsecond".into(),
    ] {
        example.comment = Some(invalid);
        let result = validate(std::slice::from_ref(&example));
        assert!(matches!(result, Err(Error::Invalid(_))));
    }
}

#[tokio::test]
async fn empty_vpc_has_empty_lists() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    assert_eq!(
        get(pool, vpc(pool).await).await.unwrap(),
        VpcFirewall::default()
    );
}

#[tokio::test]
async fn concurrent_replacements_keep_each_direction_whole() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    let id = vpc(pool).await;
    let first = vec![rule(Action::Drop); 24];
    let second = vec![rule(Action::Reject); 12];
    let outbound = [rule(Action::Accept)];
    let (a, b, opposite) = tokio::join!(
        replace(pool, id, Direction::In, &first),
        replace(pool, id, Direction::In, &second),
        replace(pool, id, Direction::Out, &outbound),
    );
    a.unwrap();
    b.unwrap();
    opposite.unwrap();
    let result = get(pool, id).await.unwrap();
    assert!(result.inbound == first || result.inbound == second);
    assert_eq!(result.outbound, outbound);
}
