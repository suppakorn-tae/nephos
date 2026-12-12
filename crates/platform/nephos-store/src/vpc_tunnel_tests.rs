//! Tests for VPC tunnel selection, encrypted storage, and cleanup.

use super::*;
use crate::{cloudflare, tests::fresh_database};

fn secrets() -> SecretStore {
    SecretStore::from_json(br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#).unwrap()
}

async fn project(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("insert into projects (name) values ('test') returning id")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn vpc(pool: &PgPool, project: Uuid, name: &str, vni: i32) -> Uuid {
    sqlx::query_scalar("with r as (insert into resources (project_id, kind, name) values ($1, 'vpc', $2) returning id)
        insert into vpcs (id, vrf_vni, sdn_zone) select id, $3, $2 from r returning id")
        .bind(project).bind(name).bind(vni).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn selection_respects_project_limits_and_global_default() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    let project = project(pool).await;
    assert_eq!(
        tunnel_connection_for_project(pool, project).await.unwrap(),
        None
    );
    let a = cloudflare::create_connection(pool, &secrets(), "a", "a", "a")
        .await
        .unwrap();
    let b = cloudflare::create_connection(pool, &secrets(), "b", "b", "b")
        .await
        .unwrap();
    cloudflare::sync_zones(pool, a.id, &[("a".into(), "a.example.com".into())])
        .await
        .unwrap();
    cloudflare::sync_zones(pool, b.id, &[("b".into(), "b.example.com".into())])
        .await
        .unwrap();
    let zones = cloudflare::list_zones(pool).await.unwrap();
    cloudflare::set_default_zone(pool, zones[0].id)
        .await
        .unwrap();
    assert_eq!(
        tunnel_connection_for_project(pool, project).await.unwrap(),
        Some(a.id)
    );
    cloudflare::set_project_zones(pool, project, &[zones[1].id])
        .await
        .unwrap();
    assert_eq!(
        tunnel_connection_for_project(pool, project).await.unwrap(),
        None
    );
    cloudflare::set_project_zones(pool, project, &[zones[1].id, zones[0].id])
        .await
        .unwrap();
    assert_eq!(
        tunnel_connection_for_project(pool, project).await.unwrap(),
        Some(a.id)
    );
    assert_eq!(
        tunnel_connection_for_project(pool, Uuid::now_v7())
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn tunnel_round_trip_replace_clear_and_redaction() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    let secrets = secrets();
    let id = vpc(pool, project(pool).await, "testvpc", 6000).await;
    let connection = cloudflare::create_connection(pool, &secrets, "a", "a", "api-token")
        .await
        .unwrap();
    assert_eq!(tunnel_name(id), format!("nephos-{id}"));
    assert!(vpc_tunnel(pool, &secrets, id).await.unwrap().is_none());
    for token in [b"first-token".as_slice(), b"second-token".as_slice()] {
        set_vpc_tunnel(pool, &secrets, id, connection.id, "tunnel", token)
            .await
            .unwrap();
        let tunnel = vpc_tunnel(pool, &secrets, id).await.unwrap().unwrap();
        assert_eq!(tunnel.connection_id, connection.id);
        assert_eq!(tunnel.tunnel_id, "tunnel");
        assert_eq!(tunnel.token.expose(), token);
        assert!(!format!("{tunnel:?}").contains(std::str::from_utf8(token).unwrap()));
        let rows: Vec<Vec<u8>> =
            sqlx::query_scalar("select ciphertext from secrets where purpose = $1")
                .bind(TOKEN_PURPOSE)
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(rows.len(), 1);
        assert_ne!(rows[0], token);
    }
    assert!(matches!(
        set_vpc_tunnel(pool, &secrets, id, connection.id, "other", b"other").await,
        Err(Error::Conflict(_))
    ));
    clear_vpc_tunnel(pool, id).await.unwrap();
    clear_vpc_tunnel(pool, id).await.unwrap();
    assert!(vpc_tunnel(pool, &secrets, id).await.unwrap().is_none());
    let count: i64 = sqlx::query_scalar("select count(*) from secrets where purpose = $1")
        .bind(TOKEN_PURPOSE)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn missing_vpc_and_incomplete_state_fail_closed() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    let missing = Uuid::now_v7();
    assert!(vpc_tunnel(pool, &secrets(), missing).await.is_err());
    assert!(clear_vpc_tunnel(pool, missing).await.is_err());
    assert!(
        set_vpc_tunnel(pool, &secrets(), missing, Uuid::now_v7(), "id", b"token")
            .await
            .is_err()
    );
    let id = vpc(pool, project(pool).await, "testvpc", 6000).await;
    sqlx::query("update vpcs set cf_tunnel_id = 'orphan' where id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    assert!(vpc_tunnel(pool, &secrets(), id).await.is_err());
    assert!(
        set_vpc_tunnel(pool, &secrets(), id, Uuid::now_v7(), "orphan", b"token")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn setting_and_clearing_a_tunnel_leaves_the_other_vpc_unchanged() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    let secrets = secrets();
    let project = project(pool).await;
    let first = vpc(pool, project, "first", 6000).await;
    let second = vpc(pool, project, "second", 6001).await;
    let connection = cloudflare::create_connection(pool, &secrets, "a", "a", "api-token")
        .await
        .unwrap();

    set_vpc_tunnel(
        pool,
        &secrets,
        second,
        connection.id,
        "second-tunnel",
        b"second-token",
    )
    .await
    .unwrap();
    let second_secret = || {
        sqlx::query_scalar::<_, Uuid>("select cf_tunnel_token_id from vpcs where id = $1")
            .bind(second)
            .fetch_one(pool)
    };
    let original_secret = second_secret().await.unwrap();

    set_vpc_tunnel(
        pool,
        &secrets,
        first,
        connection.id,
        "first-tunnel",
        b"first-token",
    )
    .await
    .unwrap();
    let check_second = || async {
        let tunnel = vpc_tunnel(pool, &secrets, second).await.unwrap().unwrap();
        assert_eq!(tunnel.connection_id, connection.id);
        assert_eq!(tunnel.tunnel_id, "second-tunnel");
        assert_eq!(tunnel.token.expose(), b"second-token");
        assert_eq!(second_secret().await.unwrap(), original_secret);
    };
    check_second().await;

    clear_vpc_tunnel(pool, first).await.unwrap();
    assert!(vpc_tunnel(pool, &secrets, first).await.unwrap().is_none());
    check_second().await;
}
