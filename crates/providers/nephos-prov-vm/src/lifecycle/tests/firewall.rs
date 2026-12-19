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
    /// Rules published inside the first security group; empty until the group
    /// provider finishes installing them.
    group_rules: Vec<Value>,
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
                "net0": format!("virtio,bridge=nxsub1,macaddr={}", row.status.mac_address),
            }),
            options: json!({"enable": 0, "digest": "options-digest"}),
            groups,
            rules: vec![
                json!({"type": "in", "action": "DROP", "comment": "operator", "source": "10.10.40.1"}),
            ],
            group_rules: Vec::new(),
            interrupt_create: false,
            delayed_rule: None,
        }
    }

    pub(super) fn commit_delayed_rule(&mut self) {
        self.rules.insert(0, self.delayed_rule.take().unwrap());
    }

    pub(super) fn set_group_rules(&mut self, rules: Vec<Value>) {
        self.group_rules = rules;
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
            (&Method::POST, "/cluster/firewall/groups") => {
                // Ownership marker publication on an existing group: a
                // digest-guarded rename writing the comment.
                let form = form();
                assert_eq!(form["rename"], form["group"]);
                assert_eq!(form["digest"], "group-digest");
                let group = form["group"].clone();
                let comment = form["comment"].clone();
                self.groups
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|g| g["group"] == json!(group))
                    .unwrap()["comment"] = json!(comment);
                Value::Null
            }
            (&Method::GET, path) if path.starts_with("/cluster/firewall/groups/") => {
                json!(self.group_rules)
            }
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
                assert_eq!(form["enable"], "0");
                let rule = json!(form);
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
                        if let Some(moveto) = form.get("moveto") {
                            let dest: usize = moveto.parse().unwrap();
                            let rule = self.rules.remove(pos);
                            self.rules.insert(dest - usize::from(dest > pos), rule);
                        } else {
                            assert_ne!(pos, 0, "operator rule must precede active managed rules");
                            for (key, value) in form.into_iter().filter(|(key, _)| key != "digest")
                            {
                                self.rules[pos][&key] = json!(value);
                            }
                        }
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
        (vec![a, b], vec!["DROP", "ngfirst", "ngsecond", "ACCEPT"]),
        (vec![b, a], vec!["DROP", "ngsecond", "ngfirst", "ACCEPT"]),
        (vec![a], vec!["DROP", "ngfirst", "ACCEPT"]),
        (vec![], vec!["DROP", "ACCEPT"]),
    ] {
        attach_ids(pool, row.id, &ids).await;
        let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
        assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
        assert_eq!(actions(&ctx, vmid).await, expected);
        assert!(ctx.pve.vm_firewall_options(vmid).await.unwrap().enable);
        let rules = ctx.pve.vm_firewall_rules(vmid).await.unwrap();
        let baseline = rules.last().unwrap();
        assert_eq!(baseline.fields["source"], "172.16.5.0/24");
        assert_eq!(baseline.fields["enable"], "1");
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
    assert_eq!(actions(&ctx, row.status.vmid).await, ["nglate", "DROP"]);
    assert!(matches!(retry, Outcome::Wait(..)), "{retry:?}");
    // The failed POST is followed by a read in the same reconcile call.
    assert_eq!(reads_after_timeout - reads_before, 3);

    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    assert_eq!(
        actions(&ctx, row.status.vmid).await,
        ["DROP", "nglate", "ACCEPT"]
    );
    assert_eq!(count_requests(Method::POST), 2); // Group and baseline.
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

#[tokio::test]
async fn reconcile_adopts_a_legacy_empty_group_backfilling_the_marker() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let pool = db.pool();
    let (row, mut resource) = ready_vm(pool).await;
    let project = row.spec.project_id.as_uuid();
    // An interrupted create (or a provider predating the ownership marker)
    // left an empty, unmarked group at the allocated name. The live row is
    // the durable allocation evidence: the attachment claims the group and
    // backfills the marker before relying on it.
    let group = seed_group(pool, project, "ngemptyplaceholder").await;
    let allocated = format!("ng{:016x}", group.as_u128() as u64);
    sqlx::query("update security_groups set pve_group = $2 where id = $1")
        .bind(group)
        .bind(&allocated)
        .execute(pool)
        .await
        .unwrap();
    attach_ids(pool, row.id, &[group]).await;
    let (f, addr) = FakePve::start().await;
    let mut firewall = MockFirewall::new(
        &row,
        json!([{"group": allocated, "digest": "group-digest"}]),
    );
    firewall.config["net0"] = json!(format!(
        "virtio={},bridge=nxsub1,firewall=1",
        row.status.mac_address.to_ascii_uppercase()
    ));
    serve_ready_vm(&f, &row, firewall);
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let mut outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    if matches!(&outcome, Outcome::Progress(step) if step.name == "configure") {
        outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    }
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    // The empty group was adopted: the marker is backfilled on it.
    let groups = ctx.pve.list_security_groups().await.unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(
        groups[0].comment.as_deref(),
        Some(format!("nephos-uid-{group}").as_str())
    );
    assert_eq!(
        actions(&ctx, row.status.vmid).await,
        vec!["DROP", allocated.as_str(), "ACCEPT"]
    );
}

#[tokio::test]
async fn stale_checkpoint_recovers_when_no_post_was_sent() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let pool = db.pool();
    let (row, mut resource) = ready_vm(pool).await;
    let group = seed_group(pool, row.spec.project_id.as_uuid(), "nginterrupted").await;
    let (f, addr) = FakePve::start().await;
    serve_ready_vm(
        &f,
        &row,
        MockFirewall::new(
            &row,
            json!([{"group": "nginterrupted", "comment": format!("nephos-uid-{group}")}]),
        ),
    );
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    for ids in [vec![], vec![group]] {
        attach_ids(pool, row.id, &ids).await;
        sqlx::query(
            "insert into resource_conditions (resource_id, type, status, reason, observed_generation, last_transition_at)
             values ($1, 'FirewallRuleCreatePending', 'unknown', $2, 1, now() - interval '3 minutes')",
        )
        .bind(row.id)
        .bind(format!("vm-sg-{group}"))
        .execute(pool)
        .await
        .unwrap();
        let mut outcome = VmProvider.reconcile(&ctx, &mut resource).await;
        if matches!(&outcome, Outcome::Progress(step) if step.name == "configure") {
            outcome = VmProvider.reconcile(&ctx, &mut resource).await;
        }
        assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
        let expected = if ids.is_empty() {
            vec!["DROP"]
        } else {
            vec!["DROP", "nginterrupted", "ACCEPT"]
        };
        assert_eq!(actions(&ctx, row.status.vmid).await, expected);
    }
}

#[tokio::test]
async fn managed_rules_follow_operator_rules_and_end_with_the_baseline() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let pool = db.pool();
    let (row, mut resource) = ready_vm(pool).await;
    let project = row.spec.project_id.as_uuid();
    let a = seed_group(pool, project, "ngordera").await;
    let b = seed_group(pool, project, "ngorderb").await;
    let (f, addr) = FakePve::start().await;
    let mut firewall = MockFirewall::new(
        &row,
        json!([
            {"group": "ngordera", "comment": format!("nephos-uid-{a}")},
            {"group": "ngorderb", "comment": format!("nephos-uid-{b}")}
        ]),
    );
    // An operator DROP that must outrank any group allow, plus an operator
    // ACCEPT that must still precede the managed block (round 1 guarantee).
    firewall.rules = vec![
        json!({"type": "in", "action": "DROP", "comment": "operator deny", "source": "10.10.40.99"}),
        json!({"type": "in", "action": "ACCEPT", "comment": "operator allow", "source": "10.10.40.1"}),
    ];
    serve_ready_vm(&f, &row, firewall);
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    attach_ids(pool, row.id, &[a, b]).await;
    let mut outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    if matches!(&outcome, Outcome::Progress(step) if step.name == "configure") {
        outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    }
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    // Operator rules first, group rules in the requested order, baseline last.
    let rules = ctx.pve.vm_firewall_rules(row.status.vmid).await.unwrap();
    let layout: Vec<(String, Option<String>)> = rules
        .iter()
        .map(|rule| (rule.fields["action"].clone(), rule.id.clone()))
        .collect();
    assert_eq!(
        layout,
        vec![
            ("DROP".to_string(), None),
            ("ACCEPT".to_string(), None),
            ("ngordera".to_string(), Some(format!("vm-sg-{a}"))),
            ("ngorderb".to_string(), Some(format!("vm-sg-{b}"))),
            ("ACCEPT".to_string(), Some("vm-sg-same-vpc".to_string())),
        ]
    );
    assert_eq!(rules.last().unwrap().fields["source"], "172.16.5.0/24");
}

#[tokio::test]
async fn a_replay_after_the_grace_period_converges_with_a_late_create() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let pool = db.pool();
    let (row, mut resource) = ready_vm(pool).await;
    let group = seed_group(pool, row.spec.project_id.as_uuid(), "ngexpired").await;
    attach_ids(pool, row.id, &[group]).await;
    let (f, addr) = FakePve::start().await;
    let mut firewall = MockFirewall::new(
        &row,
        json!([{"group": "ngexpired", "comment": format!("nephos-uid-{group}")}]),
    );
    firewall.interrupt_create = true;
    serve_ready_vm(&f, &row, firewall);
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    // The first create is ambiguous: the checkpoint stays and the POST may
    // still commit.
    let mut outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    if matches!(&outcome, Outcome::Progress(step) if step.name == "configure") {
        outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    }
    assert!(matches!(outcome, Outcome::Wait(..)), "{outcome:?}");
    // The request outlives the two-minute grace period.
    sqlx::query(
        "update resource_conditions set last_transition_at = now() - interval '3 minutes'
         where resource_id = $1 and type = 'FirewallRuleCreatePending'",
    )
    .bind(row.id)
    .execute(pool)
    .await
    .unwrap();
    // The replay re-reads immediately before sending, so a create that landed
    // late is observed instead of duplicated.
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let mut resource = ready_resource(row.id);
    outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    if matches!(&outcome, Outcome::Progress(step) if step.name == "configure") {
        outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    }
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    let marker = format!("nephos:vm-sg-{group}");
    let count = |rules: Vec<pve_client::Rule>| {
        rules
            .iter()
            .filter(|rule| rule.fields.get("comment").is_some_and(|c| c == &marker))
            .count()
    };
    assert_eq!(
        count(ctx.pve.vm_firewall_rules(row.status.vmid).await.unwrap()),
        1
    );
    assert_eq!(
        actions(&ctx, row.status.vmid).await,
        ["DROP", "ngexpired", "ACCEPT"]
    );
    // The original POST now commits late: a duplicate lands after the
    // completed reconcile. The next reconcile must still converge to one rule.
    f.commit_delayed_firewall_rule();
    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    assert_eq!(
        count(ctx.pve.vm_firewall_rules(row.status.vmid).await.unwrap()),
        1
    );
    assert_eq!(
        actions(&ctx, row.status.vmid).await,
        ["DROP", "ngexpired", "ACCEPT"]
    );
}

#[tokio::test]
async fn first_attachment_waits_for_the_groups_rules_to_be_published() {
    attach_after_rule_publication(true).await;
}

#[tokio::test]
async fn first_attachment_backfills_the_marker_only_after_rules_are_published() {
    attach_after_rule_publication(false).await;
}

async fn attach_after_rule_publication(marked: bool) {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let pool = db.pool();
    let (row, mut resource) = ready_vm(pool).await;
    let group = seed_group(pool, row.spec.project_id.as_uuid(), "nghalfbuilt").await;
    let allocated = format!("ng{:016x}", group.as_u128() as u64);
    sqlx::query("update security_groups set pve_group = $2 where id = $1")
        .bind(group)
        .bind(&allocated)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into security_group_rules (security_group_id, position, direction, action, protocol)
         values ($1, 0, 'in', 'accept', 'tcp'), ($1, 1, 'in', 'drop', 'any')",
    )
    .bind(group)
    .execute(pool)
    .await
    .unwrap();
    attach_ids(pool, row.id, &[group]).await;
    let (f, addr) = FakePve::start().await;
    let marker = format!("nephos-uid-{group}");
    let mut entry = json!({"group": allocated, "digest": "group-digest"});
    if marked {
        entry["comment"] = json!(marker);
    }
    let mut firewall = MockFirewall::new(&row, json!([entry]));
    firewall.config["net0"] = json!(format!(
        "virtio={},bridge=nxsub1,firewall=1",
        row.status.mac_address.to_ascii_uppercase()
    ));
    serve_ready_vm(&f, &row, firewall);
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    // Incomplete rules must neither enable the guest firewall nor stamp the group.
    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    match &outcome {
        Outcome::Wait(reason, _) => assert!(
            reason.as_str().contains("waiting for a VM security group"),
            "{reason:?}"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        f.mutation_count(),
        0,
        "attachment mutated Proxmox while waiting"
    );
    // Publication completes; the attachment proceeds.
    f.publish_group_rules(vec![
        json!({"type": "in", "action": "ACCEPT", "enable": 1, "pos": 0, "comment": "nephos:sg-in-0"}),
        json!({"type": "in", "action": "DROP", "enable": 1, "pos": 1, "comment": "nephos:sg-in-1"}),
    ]);
    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    assert_eq!(
        actions(&ctx, row.status.vmid).await,
        ["DROP", allocated.as_str(), "ACCEPT"]
    );
    let groups = ctx.pve.list_security_groups().await.unwrap();
    assert_eq!(groups[0].comment.as_deref(), Some(marker.as_str()));
    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    assert_eq!(
        f.mutations()
            .iter()
            .filter(|r| r.method == Method::POST && r.path == "/cluster/firewall/groups")
            .count(),
        usize::from(!marked)
    );
}

#[tokio::test]
async fn detach_tracks_the_reference_removal_and_clears_stale_checkpoints() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let pool = db.pool();
    let (row, mut resource) = ready_vm(pool).await;
    let group = seed_group(pool, row.spec.project_id.as_uuid(), "ngdetach").await;
    let (f, addr) = FakePve::start().await;
    serve_ready_vm(
        &f,
        &row,
        MockFirewall::new(
            &row,
            json!([{"group": "ngdetach", "comment": format!("nephos-uid-{group}")}]),
        ),
    );
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    attach_ids(pool, row.id, &[group]).await;
    let mut outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    if matches!(&outcome, Outcome::Progress(step) if step.name == "configure") {
        outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    }
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    // A crash between the checkpoint insert and the rule delete leaves the
    // checkpoint behind; the detach must clear it once the rule is gone.
    sqlx::query(
        "insert into resource_conditions (resource_id, type, status, reason, observed_generation)
         values ($1, 'FirewallRuleDeletePending', 'unknown', $2, 1)
         on conflict (resource_id, type) do nothing",
    )
    .bind(row.id)
    .bind(format!("vm-sg-{group}"))
    .execute(pool)
    .await
    .unwrap();
    attach_ids(pool, row.id, &[]).await;
    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    assert_eq!(actions(&ctx, row.status.vmid).await, ["DROP", "ACCEPT"]);
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from resource_conditions
         where resource_id = $1 and type = 'FirewallRuleDeletePending'",
    )
    .bind(row.id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);
    // A stale checkpoint for a re-attached reference is dropped on reconcile.
    sqlx::query(
        "insert into resource_conditions (resource_id, type, status, reason, observed_generation)
         values ($1, 'FirewallRuleDeletePending', 'unknown', $2, 1)",
    )
    .bind(row.id)
    .bind(format!("vm-sg-{group}"))
    .execute(pool)
    .await
    .unwrap();
    attach_ids(pool, row.id, &[group]).await;
    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from resource_conditions
         where resource_id = $1 and type = 'FirewallRuleDeletePending'",
    )
    .bind(row.id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);
    assert_eq!(
        actions(&ctx, row.status.vmid).await,
        ["DROP", "ngdetach", "ACCEPT"]
    );
}
