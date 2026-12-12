//! Exercises VM firewall attachment against the guarded Proxmox API.

use super::*;
use crate::provider::firewall::reconcile;

#[derive(Clone)]
pub(super) struct MockFirewall {
    options: Value,
    groups: Value,
    rules: Vec<Value>,
}

impl MockFirewall {
    pub(super) fn request(
        &mut self,
        method: &Method,
        path: &str,
        body: &str,
        query: Option<&str>,
    ) -> Option<Value> {
        let form: HashMap<_, _> = body
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .collect();
        match (method, path) {
            (&Method::GET, "/cluster/firewall/groups") => return Some(self.groups.clone()),
            (&Method::GET, "/nodes/node-1/qemu/10001/firewall/options") => {
                return Some(self.options.clone());
            }
            (&Method::PUT, "/nodes/node-1/qemu/10001/firewall/options") => {
                assert_eq!(form["enable"], "1");
                self.options["enable"] = json!(1);
                return Some(Value::Null);
            }
            (&Method::GET, "/nodes/node-1/qemu/10001/firewall/rules") => {
                let rules: Vec<_> = self
                    .rules
                    .iter()
                    .enumerate()
                    .map(|(pos, rule)| {
                        let mut rule = rule.clone();
                        rule["pos"] = json!(pos);
                        rule["digest"] = json!("rules-digest");
                        rule
                    })
                    .collect();
                return Some(json!(rules));
            }
            (&Method::POST, "/nodes/node-1/qemu/10001/firewall/rules") => {
                self.rules.insert(
                    0,
                    json!({
                        "type": form["type"], "action": form["action"],
                        "comment": form["comment"].replace("%3A", ":"), "enable": 1,
                    }),
                );
                return Some(Value::Null);
            }
            _ => {}
        }
        let pos = path
            .strip_prefix("/nodes/node-1/qemu/10001/firewall/rules/")?
            .parse::<usize>()
            .unwrap();
        match *method {
            Method::PUT if form.contains_key("moveto") => {
                assert_eq!(form["digest"], "rules-digest");
                let rule = self.rules.remove(pos);
                self.rules.insert(form["moveto"].parse().unwrap(), rule);
            }
            Method::DELETE => {
                assert_eq!(query, Some("digest=rules-digest"));
                self.rules.remove(pos);
            }
            _ => panic!("unexpected {method} {path}"),
        }
        Some(Value::Null)
    }
}

async fn seed_group(pool: &sqlx::PgPool, project: Uuid, group: &str) -> Uuid {
    let id = sqlx::query_scalar(
        "insert into resources (project_id, kind, name) values ($1, 'secgroup', $2) returning id",
    )
    .bind(project)
    .bind(group)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query("insert into security_groups (id, pve_group) values ($1, $2)")
        .bind(id)
        .bind(group)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn test_row(pool: &sqlx::PgPool) -> crate::row::VmRow {
    let (id, _) = seed_vm(pool).await;
    crate::row::load(pool, id).await.unwrap().unwrap()
}

async fn actions(ctx: &VmCtx) -> Vec<String> {
    ctx.pve
        .vm_firewall_rules(10001)
        .await
        .unwrap()
        .iter()
        .map(|rule| rule.fields["action"].clone())
        .collect()
}

#[test]
fn nic_flag_is_set_for_a_group_and_retained_after_detach() {
    use crate::configure::{ConfigureInput, requested};
    let mut resource = stopped_resource(Uuid::now_v7());
    resource.spec.security_group_ids.push(Uuid::now_v7());
    let input = ConfigureInput {
        spec: &resource.spec,
        status: &resource.status,
        name: "example",
        uid: resource.id.as_uuid(),
        tag: TAG,
        vnet_id: "nxsub1",
        disk: None,
        config: &Default::default(),
    };
    let nic = requested(&input)["net0"].clone();
    assert!(nic.ends_with(",bridge=nxsub1,firewall=1"), "{nic}");
    let config = [("net0".into(), json!(nic))].into();
    let detached = VmSpec {
        security_group_ids: Vec::new(),
        ..resource.spec.clone()
    };
    let input = ConfigureInput {
        spec: &detached,
        config: &config,
        ..input
    };
    assert_eq!(requested(&input)["net0"], nic);
}

#[tokio::test]
async fn attaches_reorders_and_detaches_without_touching_foreign_rules() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let mut row = test_row(db.pool()).await;
    let project = row.spec.project_id.as_uuid();
    let a = seed_group(db.pool(), project, "ngfirst").await;
    let b = seed_group(db.pool(), project, "ngsecond").await;
    let (f, addr) = FakePve::start().await;
    pool_member(&f, row.status.vmid);
    vm_config(&f, row.status.vmid);
    f.firewall(MockFirewall {
        options: json!({"enable": 0, "digest": "options-digest"}),
        groups: json!([{"group": "ngfirst"}, {"group": "ngsecond"}]),
        rules: vec![json!({"type": "in", "action": "ACCEPT", "comment": "operator"})],
    });
    let ctx = VmCtx::new(db.pool().clone(), client_for(addr));

    for (ids, expected) in [
        (vec![a, b], vec!["ngfirst", "ngsecond", "ACCEPT"]),
        (vec![b, a], vec!["ngsecond", "ngfirst", "ACCEPT"]),
        (vec![a], vec!["ngfirst", "ACCEPT"]),
        (vec![], vec!["ACCEPT"]),
    ] {
        row.spec.security_group_ids = ids;
        reconcile(&ctx, &row).await.unwrap();
        assert_eq!(actions(&ctx).await, expected);
        assert!(ctx.pve.vm_firewall_options(10001).await.unwrap().enable);

        let mutations = f.mutation_count();
        reconcile(&ctx, &row).await.unwrap();
        assert_eq!(f.mutation_count(), mutations);
    }
}

#[tokio::test]
async fn refuses_cross_project_and_waits_for_unpublished_groups_before_writing() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let mut row = test_row(db.pool()).await;
    let other: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('other') returning id")
            .fetch_one(db.pool())
            .await
            .unwrap();
    let foreign = seed_group(db.pool(), other, "ngforeign").await;
    let local = seed_group(db.pool(), row.spec.project_id.as_uuid(), "nglocal").await;
    let (f, addr) = FakePve::start().await;
    f.on(
        "GET",
        "/cluster/firewall/groups",
        json!([{"group": "ngforeign"}]),
    );
    let ctx = VmCtx::new(db.pool().clone(), client_for(addr));

    row.spec.security_group_ids = vec![foreign];
    assert!(matches!(
        reconcile(&ctx, &row).await,
        Err(Error::SecurityGroupUnavailable)
    ));
    row.spec.security_group_ids = vec![local];
    assert!(matches!(
        reconcile(&ctx, &row).await,
        Err(Error::SecurityGroupNotProvisioned)
    ));
    assert_eq!(f.mutation_count(), 0);
}
