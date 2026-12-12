//! Tests for route publication and retry behavior.
use super::*;
use std::sync::Mutex;

#[derive(Default)]
struct State {
    rules: Vec<Ingress>,
    records: Vec<DnsRecord>,
    creates: usize,
    fail_create: bool,
}
#[derive(Default)]
struct Mock(Mutex<State>);
#[async_trait]
impl Cloudflare for Mock {
    async fn ingress(&self, _: &str, _: &str, rules: &[Ingress]) -> Result<(), ()> {
        self.0.lock().unwrap().rules = rules.to_vec();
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
    async fn create(&self, _: &str, hostname: &str, tunnel: &str) -> Result<(), ()> {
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
    mock.0.lock().unwrap().fail_create = true;
    assert!(
        sync(
            &mock,
            "account",
            "tunnel",
            "zone",
            &a.hostname,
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
            &a.hostname,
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
        &b.hostname,
        &[a.clone(), b.clone()],
        false,
    )
    .await
    .unwrap();
    {
        let state = mock.0.lock().unwrap();
        assert_eq!(state.rules, vec![a.clone(), b.clone()]);
        assert_eq!(state.creates, 2);
    }
    for _ in 0..2 {
        sync(
            &mock,
            "account",
            "tunnel",
            "zone",
            &a.hostname,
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
async fn foreign_record_is_not_modified() {
    let mock = Mock::default();
    mock.0.lock().unwrap().records.push(DnsRecord {
        id: "other".into(),
        name: "a.example.com".into(),
        content: "other.example.com".into(),
        proxied: true,
    });
    assert!(
        sync(
            &mock,
            "account",
            "tunnel",
            "zone",
            "a.example.com",
            &[],
            true
        )
        .await
        .is_err()
    );
    assert_eq!(mock.0.lock().unwrap().records.len(), 1);
}

#[test]
fn missing_tunnel_waits_and_incomplete_state_fails_closed() {
    assert_eq!(tunnel_identity((None, None, None)), Ok(None));
    assert!(tunnel_identity((Some(Uuid::now_v7()), None, None)).is_err());
}
