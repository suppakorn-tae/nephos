//! Tests for route publication and retry behavior.
use super::*;
use std::sync::Mutex;

#[derive(Default)]
struct State {
    rules: Vec<Ingress>,
    records: Vec<DnsRecord>,
    creates: usize,
    writes: usize,
    fail_create: bool,
}
#[derive(Default)]
struct Mock(Mutex<State>);
#[async_trait]
impl Cloudflare for Mock {
    async fn ingress_matches(&self, _: &str, _: &str, rules: &[Ingress]) -> Result<bool, ()> {
        Ok(self.0.lock().unwrap().rules == rules)
    }
    async fn ingress(&self, _: &str, _: &str, rules: &[Ingress]) -> Result<(), ()> {
        let mut state = self.0.lock().unwrap();
        state.rules = rules.to_vec();
        state.writes += 1;
        Ok(())
    }
    async fn find(&self, _: &str, hostname: &str) -> Result<Option<DnsRecord>, ()> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .records
            .iter()
            .find(|r| r.name == hostname)
            .cloned())
    }
    async fn create(&self, _: &str, hostname: &str, tunnel: &str, comment: &str) -> Result<(), ()> {
        let mut state = self.0.lock().unwrap();
        if state.fail_create {
            state.fail_create = false;
            return Err(());
        }
        state.creates += 1;
        state.records.push(DnsRecord {
            id: hostname.into(),
            name: hostname.into(),
            content: format!("{tunnel}.cfargotunnel.com"),
            proxied: true,
            comment: Some(comment.into()),
        });
        Ok(())
    }
    async fn delete(&self, _: &str, id: &str) -> Result<(), ()> {
        self.0.lock().unwrap().records.retain(|r| r.id != id);
        Ok(())
    }
}
fn rule(hostname: &str) -> Ingress {
    Ingress {
        hostname: hostname.into(),
        service: "http://172.16.4.10:80".into(),
    }
}
#[tokio::test]
async fn publish_unpublish_and_retry_converge() {
    let mock = Mock::default();
    let a = rule("a.example.com");
    let b = rule("b.example.com");
    let (a_id, b_id) = (Uuid::now_v7(), Uuid::now_v7());
    mock.0.lock().unwrap().fail_create = true;
    assert!(
        sync(
            &mock,
            "account",
            "tunnel",
            "zone",
            RouteDns {
                id: a_id,
                hostname: &a.hostname
            },
            std::slice::from_ref(&a),
            false
        )
        .await
        .is_err()
    );
    for _ in 0..2 {
        sync(
            &mock,
            "account",
            "tunnel",
            "zone",
            RouteDns {
                id: a_id,
                hostname: &a.hostname,
            },
            std::slice::from_ref(&a),
            false,
        )
        .await
        .unwrap();
    }
    sync(
        &mock,
        "account",
        "tunnel",
        "zone",
        RouteDns {
            id: b_id,
            hostname: &b.hostname,
        },
        &[a.clone(), b.clone()],
        false,
    )
    .await
    .unwrap();
    {
        let state = mock.0.lock().unwrap();
        assert_eq!(state.rules, vec![a.clone(), b.clone()]);
        assert_eq!(state.creates, 2);
        assert_eq!(
            state.records[0].comment,
            Some(format!("nephos-route:{a_id}"))
        );
        assert_eq!(
            state.records[1].comment,
            Some(format!("nephos-route:{b_id}"))
        );
    }
    for _ in 0..2 {
        sync(
            &mock,
            "account",
            "tunnel",
            "zone",
            RouteDns {
                id: a_id,
                hostname: &a.hostname,
            },
            std::slice::from_ref(&b),
            true,
        )
        .await
        .unwrap();
    }
    let state = mock.0.lock().unwrap();
    assert_eq!(state.rules, vec![b]);
    assert_eq!(state.records.len(), 1);
    assert_eq!(state.records[0].name, "b.example.com");
}
#[tokio::test]
async fn foreign_cname_to_same_tunnel_blocks_publish_and_survives_unpublish() {
    let id = Uuid::now_v7();
    let a = rule("a.example.com");
    let b = rule("b.example.com");
    for comment in [
        None,
        Some("nephos".into()),
        Some(format!("nephos-route:{}", Uuid::now_v7())),
    ] {
        let record = DnsRecord {
            id: "other".into(),
            name: a.hostname.clone(),
            content: "tunnel.cfargotunnel.com".into(),
            proxied: true,
            comment,
        };
        let mock = Mock(Mutex::new(State {
            rules: vec![b.clone()],
            records: vec![record.clone()],
            ..State::default()
        }));
        let route = || RouteDns {
            id,
            hostname: &a.hostname,
        };
        assert_eq!(
            sync(
                &mock,
                "account",
                "tunnel",
                "zone",
                route(),
                &[a.clone(), b.clone()],
                false
            )
            .await,
            Err(RouteError::DnsConflict),
        );
        assert_eq!(mock.0.lock().unwrap().rules, vec![b.clone()]);

        mock.0.lock().unwrap().rules.push(a.clone());
        sync(
            &mock,
            "account",
            "tunnel",
            "zone",
            route(),
            std::slice::from_ref(&b),
            true,
        )
        .await
        .unwrap();
        let state = mock.0.lock().unwrap();
        assert_eq!(state.rules, vec![b.clone()]);
        assert_eq!(state.records, vec![record]);
        assert_eq!(state.creates, 0);
    }
}

#[test]
fn missing_tunnel_waits_and_incomplete_state_fails_closed() {
    assert_eq!(tunnel_identity((None, None, None)), Ok(None));
    assert!(tunnel_identity((Some(Uuid::now_v7()), None, None)).is_err());
}

#[tokio::test]
async fn rebuild_repairs_drift_once_and_then_skips_equal_ingress() {
    let mock = Mock::default();
    let expected = vec![rule("a.example.com"), rule("b.example.com")];
    mock.0.lock().unwrap().rules = vec![rule("foreign.example.com")];
    for _ in 0..2 {
        rebuild::sync_ingress(&mock, "account", "tunnel", &expected)
            .await
            .unwrap();
    }
    let state = mock.0.lock().unwrap();
    assert_eq!(state.rules, expected);
    assert_eq!(state.writes, 1);
}

#[test]
fn tunnel_must_match_both_stored_id_and_vpc_ownership_name() {
    let tunnel = cf_client::Tunnel {
        id: "owned".into(),
        name: "nephos-vpc".into(),
    };
    assert!(owns_tunnel(Some(&tunnel), "owned", "nephos-vpc"));
    assert!(!owns_tunnel(Some(&tunnel), "foreign", "nephos-vpc"));
    assert!(!owns_tunnel(Some(&tunnel), "owned", "nephos-other"));
    assert!(!owns_tunnel(None, "owned", "nephos-vpc"));
}

#[path = "rebuild_tests.rs"]
mod rebuild_tests;
