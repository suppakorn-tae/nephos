//! Exercises VM security groups through the production reconcile entry point.

use nephos_core::condition::{Condition, ConditionStatus, ConditionType};
use nephos_core::provider::Provider;

use super::*;
use crate::row::VmRow;

const CONFIG: &str = "/nodes/node-1/qemu/10001/config";
const OPTIONS: &str = "/nodes/node-1/qemu/10001/firewall/options";
const RULES: &str = "/nodes/node-1/qemu/10001/firewall/rules";

#[derive(Clone)]
pub(super) struct MockFirewall {
    config: Value,
    options: Value,
    groups: Value,
    rules: Vec<Value>,
    interrupt_create: bool,
    delayed_rule: Option<Value>,
}

impl MockFirewall {
    fn new(row: &VmRow, groups: Value) -> Self {
        Self {
            config: json!({
                "name": row.name, "cores": 2, "memory": 4096, "cpu": "x86-64-v3",
                "hotplug": 1, "tags": format!("{TAG};nephos-uid-{}", row.id),
                "description": format!("nephos-uid-{}", row.id),
                "net0": format!("vnet=nxsub1,macaddr={}", row.status.mac_address),
            }),
            options: json!({"enable": 0, "digest": "options-digest"}),
            groups,
            rules: vec![json!({"type": "in", "action": "ACCEPT", "comment": "operator"})],
            interrupt_create: false,
            delayed_rule: None,
        }
    }

    pub(super) fn commit_delayed_rule(&mut self) {
        self.rules.insert(0, self.delayed_rule.take().unwrap());
    }

    pub(super) fn request(
        &mut self,
        method: &Method,
        path: &str,
        body: &str,
        query: Option<&str>,
    ) -> Option<Response> {
        let form = || {
            axum::extract::Query::<HashMap<String, String>>::try_from_uri(
                &format!("/?{body}").parse().unwrap(),
            )
            .unwrap()
            .0
        };
        let result = match (method, path) {
            (&Method::GET, CONFIG) => self.config.clone(),
            (&Method::PUT, CONFIG) => {
                for (key, value) in form() {
                    self.config[key] = json!(value);
                }
                Value::Null
            }
            (&Method::GET, "/cluster/firewall/groups") => self.groups.clone(),
            (&Method::GET, OPTIONS) => self.options.clone(),
            (&Method::PUT, OPTIONS) => {
                assert_eq!(form()["enable"], "1");
                self.options["enable"] = json!(1);
                Value::Null
            }
            (&Method::GET, RULES) => {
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
                json!(rules)
            }
            (&Method::POST, RULES) => {
                let form = form();
                let rule = json!({
                    "type": form["type"], "action": form["action"],
                    "comment": form["comment"], "enable": 1,
                });
                if std::mem::take(&mut self.interrupt_create) {
                    self.delayed_rule = Some(rule);
                    return Some(StatusCode::GATEWAY_TIMEOUT.into_response());
                }
                self.rules.insert(0, rule);
                Value::Null
            }
            _ => {
                let pos = path
                    .strip_prefix(RULES)?
                    .strip_prefix('/')?
                    .parse::<usize>()
                    .unwrap();
                match *method {
                    Method::PUT => {
                        let form = form();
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
                Value::Null
            }
        };
        Some(axum::Json(json!({"data": result})).into_response())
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

async fn ready_vm(pool: &sqlx::PgPool) -> (VmRow, Resource<VmSpec, VmStatus>) {
    let (id, _) = seed_vm(pool).await;
    sqlx::query("update virtual_machines set desired_power = 'stopped' where id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    let row = crate::row::load(pool, id).await.unwrap().unwrap();
    let resource = ready_resource(row.id);
    (row, resource)
}

fn ready_resource(id: Uuid) -> Resource<VmSpec, VmStatus> {
    let mut resource = stopped_resource(id);
    for ty in [
        ConditionType::Cloned,
        ConditionType::Configured,
        ConditionType::Ready,
    ] {
        resource.set_condition(Condition::new(
            ty,
            ConditionStatus::True,
            resource.generation,
            now(),
        ));
    }
    resource
}

fn serve_ready_vm(f: &FakePve, row: &VmRow, firewall: MockFirewall) {
    pool_member(f, row.status.vmid);
    vm_config(f, row.status.vmid);
    f.on("GET", "/nodes/node-1/storage/local-lvm/content", json!([]));
    f.firewall(firewall);
}

async fn attach_ids(pool: &sqlx::PgPool, vm: Uuid, ids: &[Uuid]) {
    sqlx::query("delete from vm_security_groups where vm_id = $1")
        .bind(vm)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into vm_security_groups (vm_id, security_group_id, position)
         select $1, id, (ordinality - 1)::smallint from unnest($2::uuid[]) with ordinality g(id)",
    )
    .bind(vm)
    .bind(ids)
    .execute(pool)
    .await
    .unwrap();
}

async fn actions(ctx: &VmCtx, vmid: u32) -> Vec<String> {
    ctx.pve
        .vm_firewall_rules(vmid)
        .await
        .unwrap()
        .iter()
        .map(|rule| rule.fields["action"].clone())
        .collect()
}

#[tokio::test]
async fn reconcile_attaches_retries_reorders_and_detaches_without_touching_foreign_rules() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let pool = db.pool();
    let (row, mut resource) = ready_vm(pool).await;
    let project = row.spec.project_id.as_uuid();
    let a = seed_group(pool, project, "ngfirst").await;
    let b = seed_group(pool, project, "ngsecond").await;
    let (f, addr) = FakePve::start().await;
    let mut firewall = MockFirewall::new(
        &row,
        json!([
            {"group": "ngfirst", "comment": format!("nephos-uid-{a}")},
            {"group": "ngsecond", "comment": format!("nephos-uid-{b}")}
        ]),
    );
    // Two stale references left by an earlier attempt must collapse to one.
    let duplicate = json!({
        "type": "group", "action": "ngfirst", "comment": format!("nephos:vm-sg-{a}"), "enable": 1,
    });
    firewall.rules.splice(..0, [duplicate.clone(), duplicate]);
    serve_ready_vm(&f, &row, firewall);
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let vmid = row.status.vmid;

    attach_ids(pool, row.id, &[a, b]).await;
    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Progress(step) if step.name == "configure"));
    for (ids, expected) in [
        (vec![a, b], vec!["ngfirst", "ngsecond", "ACCEPT"]),
        (vec![b, a], vec!["ngsecond", "ngfirst", "ACCEPT"]),
        (vec![a], vec!["ngfirst", "ACCEPT"]),
        (vec![], vec!["ACCEPT"]),
    ] {
        attach_ids(pool, row.id, &ids).await;
        let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
        assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
        assert_eq!(actions(&ctx, vmid).await, expected);
        assert!(ctx.pve.vm_firewall_options(vmid).await.unwrap().enable);
        let vm = ctx.pve.find_vm(vmid).await.unwrap().unwrap();
        assert!(vm.config_str("net0").unwrap().ends_with(",firewall=1"));

        let mutations = f.mutation_count();
        let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
        assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
        assert_eq!(actions(&ctx, vmid).await, expected);
        assert_eq!(f.mutation_count(), mutations);
    }
}

#[tokio::test]
async fn reconcile_waits_for_a_create_that_commits_after_the_retry_snapshot() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let pool = db.pool();
    let (row, mut resource) = ready_vm(pool).await;
    let group = seed_group(pool, row.spec.project_id.as_uuid(), "nglate").await;
    attach_ids(pool, row.id, &[group]).await;
    let (f, addr) = FakePve::start().await;
    let mut firewall = MockFirewall::new(
        &row,
        json!([{"group": "nglate", "comment": format!("nephos-uid-{group}")}]),
    );
    firewall.interrupt_create = true;
    serve_ready_vm(&f, &row, firewall);
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut resource).await,
        Outcome::Progress(step) if step.name == "configure"
    ));

    let count_requests = |method: Method| {
        f.inner
            .lock()
            .unwrap()
            .log
            .iter()
            .filter(|req| req.method == method && req.path == RULES)
            .count()
    };
    let reads_before = count_requests(Method::GET);
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut resource).await,
        Outcome::Wait(..)
    ));
    let reads_after_timeout = count_requests(Method::GET);

    // Resume with a fresh provider context and resource envelope.
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let mut resource = ready_resource(row.id);
    let retry = VmProvider.reconcile(&ctx, &mut resource).await;
    // Keep the first POST uncommitted until the retry has sent all its reads.
    // A retry that submitted another POST would now leave two references.
    f.commit_delayed_firewall_rule();
    assert_eq!(actions(&ctx, row.status.vmid).await, ["nglate", "ACCEPT"]);
    assert!(matches!(retry, Outcome::Wait(..)), "{retry:?}");
    // The failed POST is followed by a read in the same reconcile call.
    assert_eq!(reads_after_timeout - reads_before, 2);

    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    assert_eq!(actions(&ctx, row.status.vmid).await, ["nglate", "ACCEPT"]);
    assert_eq!(count_requests(Method::POST), 1);
}

#[tokio::test]
async fn reconcile_refuses_foreign_and_unmarked_groups_and_waits_for_missing_groups() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let pool = db.pool();
    let (row, mut resource) = ready_vm(pool).await;
    let project = row.spec.project_id.as_uuid();
    let other: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('other') returning id")
            .fetch_one(pool)
            .await
            .unwrap();
    let foreign = seed_group(pool, other, "ngforeign").await;
    let collision = seed_group(pool, project, "ngcollision").await;
    let wrong_marker = seed_group(pool, project, "ngwrongmarker").await;
    let unpublished = seed_group(pool, project, "ngunpublished").await;
    let (f, addr) = FakePve::start().await;
    let mut firewall = MockFirewall::new(
        &row,
        json!([
            {"group": "ngforeign", "comment": format!("nephos-uid-{foreign}")},
            {"group": "ngcollision", "comment": "hand-made group"},
            {"group": "ngwrongmarker", "comment": format!("nephos-uid-{foreign}")}
        ]),
    );
    firewall.config["net0"] = json!(format!(
        "virtio={},bridge=nxsub1,firewall=1",
        row.status.mac_address.to_ascii_uppercase()
    ));
    serve_ready_vm(&f, &row, firewall);
    let ctx = VmCtx::new(pool.clone(), client_for(addr));

    attach_ids(pool, row.id, &[foreign]).await;
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut resource).await,
        Outcome::Failed(error) if error.reason.contains("unavailable in this project")
    ));
    for unowned in [collision, wrong_marker] {
        attach_ids(pool, row.id, &[unowned]).await;
        assert!(matches!(
            VmProvider.reconcile(&ctx, &mut resource).await,
            Outcome::Failed(error) if error.reason.contains("missing the matching Nephos resource marker")
        ));
    }
    attach_ids(pool, row.id, &[unpublished]).await;
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut resource).await,
        Outcome::Wait(reason, _) if reason.as_str().contains("waiting for a VM security group")
    ));

    assert_eq!(f.mutation_count(), 0);
}
