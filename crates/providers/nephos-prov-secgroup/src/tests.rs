//! Exercises the provider with migrated Postgres and a stateful Proxmox mock.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Form, FromRequest, Request, State};
use axum::response::Json;
use nephos_store::{Database, TestDatabase};
use pve_client::Config;
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;

type FormFields = BTreeMap<String, String>;

#[derive(Default)]
struct Firewall {
    groups: BTreeMap<String, Vec<FormFields>>,
    comments: BTreeMap<String, String>,
    /// Every comment write, as (group, comment, rule count at write time).
    commented: Vec<(String, String, usize)>,
    vm_reference: Option<String>,
    sets: BTreeMap<String, BTreeMap<String, FormFields>>,
    writes: Vec<(String, String)>,
}

async fn mock_pve(State(state): State<Arc<Mutex<Firewall>>>, request: Request) -> Json<Value> {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let form = if matches!(method.as_str(), "POST" | "PUT") {
        Form::<FormFields>::from_request(request, &())
            .await
            .unwrap()
            .0
    } else {
        FormFields::new()
    };
    let mut state = state.lock().unwrap();
    let guest = match path.as_str() {
        "/api2/json/pools/nephos" => Some(json!({
            "members": [{"type": "qemu", "vmid": 10001, "node": "node-1"}]
        })),
        "/api2/json/nodes/node-1/qemu/10001/config" => Some(json!({"tags": "nephos-managed"})),
        "/api2/json/nodes/node-1/qemu/10001/firewall/rules" => Some(match &state.vm_reference {
            Some(group) => json!([{"type": "group", "action": group, "pos": 0}]),
            None => json!([]),
        }),
        _ => None,
    };
    if let Some(data) = guest {
        assert_eq!(method, "GET");
        return Json(json!({"data": data}));
    }
    let suffix = path.strip_prefix("/api2/json/cluster/firewall/").unwrap();
    let parts: Vec<_> = suffix.split('/').collect();
    if method != "GET" {
        state.writes.push((method.to_string(), suffix.to_owned()));
    }
    let data = match (method.as_str(), parts.as_slice()) {
        ("GET", ["groups"]) => json!(
            state
                .groups
                .keys()
                .map(|name| {
                    let mut group = json!({"group": name, "digest": "group-digest"});
                    if let Some(comment) = state.comments.get(name) {
                        group["comment"] = json!(comment);
                    }
                    group
                })
                .collect::<Vec<_>>()
        ),
        ("POST", ["groups"]) => {
            let group = &form["group"];
            if let Some(rename) = form.get("rename") {
                assert_eq!(rename, group);
                assert_eq!(form["digest"], "group-digest");
                assert!(state.groups.contains_key(group));
            } else {
                assert!(state.groups.insert(group.clone(), Vec::new()).is_none());
            }
            let comment = form.get("comment").cloned().unwrap_or_default();
            state.comments.insert(group.clone(), comment.clone());
            let count = state.groups[group].len();
            state.commented.push((group.clone(), comment, count));
            Value::Null
        }
        ("DELETE", ["groups", group]) => {
            assert!(state.groups.remove(*group).unwrap().is_empty());
            Value::Null
        }
        ("GET", ["groups", group]) => json!(
            state.groups[*group]
                .iter()
                .enumerate()
                .map(|(pos, rule)| {
                    let mut rule = json!(rule);
                    rule["pos"] = json!(pos);
                    rule
                })
                .collect::<Vec<_>>()
        ),
        ("POST", ["groups", group]) => {
            assert!(!form.contains_key("pos"));
            state.groups.get_mut(*group).unwrap().insert(0, form);
            Value::Null
        }
        ("PUT", ["groups", group, pos]) => {
            let rule = &mut state.groups.get_mut(*group).unwrap()[pos.parse::<usize>().unwrap()];
            for (field, value) in form {
                if field == "delete" {
                    for removed in value.split(',') {
                        rule.remove(removed);
                    }
                } else {
                    rule.insert(field, value);
                }
            }
            Value::Null
        }
        ("DELETE", ["groups", group, pos]) => {
            state
                .groups
                .get_mut(*group)
                .unwrap()
                .remove(pos.parse::<usize>().unwrap());
            Value::Null
        }
        ("GET", ["ipset"]) => json!(
            state
                .sets
                .keys()
                .map(|name| json!({"name": name}))
                .collect::<Vec<_>>()
        ),
        ("POST", ["ipset"]) => {
            assert!(
                state
                    .sets
                    .insert(form["name"].clone(), BTreeMap::new())
                    .is_none()
            );
            Value::Null
        }
        ("GET", ["ipset", name]) => json!(state.sets[*name].values().collect::<Vec<_>>()),
        ("POST", ["ipset", name]) => {
            assert!(
                state
                    .sets
                    .get_mut(*name)
                    .unwrap()
                    .insert(form["cidr"].clone(), form)
                    .is_none()
            );
            Value::Null
        }
        ("DELETE", ["ipset", name, addr]) => {
            assert!(state.sets.get_mut(*name).unwrap().remove(*addr).is_some());
            Value::Null
        }
        ("DELETE", ["ipset", name]) => {
            let peer = format!("+dc/{name}");
            assert!(!state.groups.values().flatten().any(|rule| {
                ["source", "dest"]
                    .iter()
                    .any(|field| rule.get(*field) == Some(&peer))
            }));
            assert!(state.sets.remove(*name).unwrap().is_empty());
            Value::Null
        }
        _ => panic!("unexpected request {method} {path}"),
    };
    Json(json!({"data": data}))
}

async fn fixture(db: &TestDatabase) -> (SecgroupCtx, Arc<Mutex<Firewall>>, Uuid) {
    let pool = Database::connect(db.url()).await.unwrap().pool().clone();
    let project = sqlx::query_scalar("insert into projects (name) values ('test') returning id")
        .fetch_one(&pool)
        .await
        .unwrap();
    let state = Arc::new(Mutex::new(Firewall::default()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .fallback(mock_pve)
        .with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = Config::new(&format!("http://{addr}"), "test@pve!test", "fixture").unwrap();
    let pve = PveClient::new(config).unwrap();
    (SecgroupCtx { pool, pve }, state, project)
}

async fn group(ctx: &SecgroupCtx, project: Uuid, name: &str) -> (Uuid, String) {
    let id = Uuid::now_v7();
    let pve = format!("ng{:016x}", id.as_u128() as u64);
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1,$2,'secgroup',$3)")
        .bind(id)
        .bind(project)
        .bind(name)
        .execute(&ctx.pool)
        .await
        .unwrap();
    sqlx::query("insert into security_groups (id,pve_group) values ($1,$2)")
        .bind(id)
        .bind(&pve)
        .execute(&ctx.pool)
        .await
        .unwrap();
    (id, pve)
}

#[tokio::test]
async fn creates_once_then_converges_on_rule_edits_and_delete() {
    let db = TestDatabase::new().await.unwrap();
    let (ctx, pve, project) = fixture(&db).await;
    let (id, name) = group(&ctx, project, "owner").await;
    sqlx::query(
        "insert into security_group_rules
           (security_group_id, position, direction, action, protocol, peer_cidr, port_range)
         values ($1, 0, 'in', 'accept', 'tcp', '10.10.40.0/24', '[22,24)'),
                ($1, 1, 'in', 'drop', 'any', null, null)",
    )
    .bind(id)
    .execute(&ctx.pool)
    .await
    .unwrap();
    ctx.apply(id).await.unwrap();
    ctx.apply(id).await.unwrap();
    {
        let state = pve.lock().unwrap();
        assert_eq!(state.writes.len(), 4);
        assert_eq!(state.comments[&name], format!("nephos-uid-{id}"));
        // The group is created without the marker and the marker is published
        // only after both rules are installed.
        assert_eq!(
            state.commented,
            vec![
                (name.clone(), String::new(), 0),
                (name.clone(), format!("nephos-uid-{id}"), 2),
            ]
        );
        let rules = &state.groups[&name];
        assert_eq!(rules[0]["source"], "10.10.40.0/24");
        assert_eq!(rules[0]["dport"], "22:23");
        assert_eq!(rules[1]["action"], "DROP");
    }
    // Simulate a group published before ownership comments were introduced.
    pve.lock().unwrap().comments.remove(&name);
    ctx.apply(id).await.unwrap();
    {
        let state = pve.lock().unwrap();
        assert_eq!(state.writes.len(), 5);
        assert_eq!(state.comments[&name], format!("nephos-uid-{id}"));
        assert_eq!(state.groups[&name].len(), 2);
        assert_eq!(
            state.commented.last().cloned(),
            Some((name.clone(), format!("nephos-uid-{id}"), 2))
        );
    }
    sqlx::query(
        "update security_group_rules set protocol = 'icmp', peer_cidr = null, port_range = null
         where security_group_id = $1 and position = 0",
    )
    .bind(id)
    .execute(&ctx.pool)
    .await
    .unwrap();
    sqlx::query(
        "update security_group_rules set direction = 'out', action = 'reject'
         where security_group_id = $1 and position = 1",
    )
    .bind(id)
    .execute(&ctx.pool)
    .await
    .unwrap();
    ctx.apply(id).await.unwrap();
    let writes = pve.lock().unwrap().writes.len();
    ctx.apply(id).await.unwrap();
    {
        let state = pve.lock().unwrap();
        assert_eq!(state.writes.len(), writes);
        let rules = &state.groups[&name];
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0]["proto"], "icmp");
        assert!(!rules[0].contains_key("source"));
        assert!(!rules[0].contains_key("dport"));
        assert_eq!(rules[1]["type"], "out");
        assert_eq!(rules[1]["action"], "REJECT");
    }
    ctx.remove(id).await.unwrap();
    ctx.remove(id).await.unwrap();
    assert!(pve.lock().unwrap().groups.is_empty());
}

async fn member(pool: &PgPool, project: Uuid, peer: Uuid) -> Uuid {
    sqlx::query_scalar(
        "with vpc as (
           insert into resources (project_id, kind, name) values ($1, 'vpc', 'test-vpc') returning id
         ), vpc_spec as (
           insert into vpcs (id, vrf_vni, sdn_zone) select id, 101, 'nxtest' from vpc returning id
         ), subnet as (
           insert into resources (project_id, kind, name, parent_id)
           select $1, 'subnet', 'test-subnet', id from vpc_spec returning id, parent_id
         ), subnet_spec as (
           insert into subnets (id, vpc_id, cidr, vni, vnet_id)
           select id, parent_id, '10.10.40.0/24', 102, 'nxsub' from subnet returning id
         ), release as (
           insert into image_releases (distro, release, display_name)
           values ('ubuntu', 'test', 'test') returning id
         ), build as (
           insert into image_builds (release_id, serial, reason)
           select id, '1', 'manual' from release returning id
         ), storage as (
           insert into storage_classes (name) values ('test') returning id
         ), vmid as (
           insert into vmids (vmid, purpose) values (10001, 'vm') returning vmid
         ), vm as (
           insert into resources (project_id, kind, name)
           values ($1, 'vm', 'test-vm') returning id
         ), vm_spec as (
           insert into virtual_machines (id, vmid, subnet_id, image_build_id, boot_storage_class_id,
                                         vcpu, memory_mib, boot_disk_gib, mac_address, private_ip, login_user)
           select vm.id, vmid.vmid, subnet_spec.id, build.id, storage.id, 1, 512, 10,
                  '02:00:00:00:00:01', '10.10.40.10', 'ubuntu'
           from vm, vmid, subnet_spec, build, storage returning id
         )
         insert into vm_security_groups (vm_id, security_group_id)
         select id, $2 from vm_spec returning vm_id",
    ).bind(project).bind(peer).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn peer_sets_follow_membership_and_outlive_rules_until_removed() {
    let db = TestDatabase::new().await.unwrap();
    let (ctx, pve, project) = fixture(&db).await;
    let (id, owner) = group(&ctx, project, "owner").await;
    let (peer, peer_name) = group(&ctx, project, "peer").await;
    sqlx::query(
        "insert into security_group_rules (security_group_id, position, direction, protocol, peer_group_id)
         values ($1, 0, 'in', 'tcp', $2), ($1, 1, 'out', 'udp', $2),
                ($1, 2, 'in', 'icmp', null)",
    ).bind(id).bind(peer).execute(&ctx.pool).await.unwrap();
    ctx.apply(peer).await.unwrap();
    ctx.apply(id).await.unwrap();
    let set = {
        let state = pve.lock().unwrap();
        let (set, entries) = state.sets.iter().next().unwrap();
        assert!(entries.is_empty());
        assert_eq!(state.groups[&owner][0]["source"], format!("+dc/{set}"));
        assert_eq!(state.groups[&owner][1]["dest"], format!("+dc/{set}"));
        set.clone()
    };
    let member = member(&ctx.pool, project, peer).await;
    ctx.refresh_membership().await.unwrap();
    assert!(pve.lock().unwrap().sets[&set].contains_key("10.10.40.10"));
    sqlx::query("update virtual_machines set private_ip = '10.10.40.11' where id = $1")
        .bind(member)
        .execute(&ctx.pool)
        .await
        .unwrap();
    ctx.refresh_membership().await.unwrap();
    {
        let state = pve.lock().unwrap();
        assert_eq!(
            state.sets[&set]
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["10.10.40.11"]
        );
    }
    let writes = pve.lock().unwrap().writes.len();
    assert!(matches!(ctx.remove(peer).await, Err(Error::Attached)));
    assert_eq!(pve.lock().unwrap().writes.len(), writes);
    sqlx::query("delete from vm_security_groups where vm_id = $1")
        .bind(member)
        .execute(&ctx.pool)
        .await
        .unwrap();
    ctx.refresh_membership().await.unwrap();
    assert!(pve.lock().unwrap().sets[&set].is_empty());

    sqlx::query("alter table vm_security_groups rename to unavailable_memberships")
        .execute(&ctx.pool)
        .await
        .unwrap();
    let writes = pve.lock().unwrap().writes.len();
    assert!(matches!(outcome(ctx.apply(id).await), Outcome::Wait(_, _)));
    assert_eq!(pve.lock().unwrap().writes.len(), writes);
    sqlx::query("alter table unavailable_memberships rename to vm_security_groups")
        .execute(&ctx.pool)
        .await
        .unwrap();

    sqlx::query("update resources set deleting_at = now(), phase = 'deleting' where id = $1")
        .bind(peer)
        .execute(&ctx.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into resource_conditions (resource_id, type, status, reason, observed_generation)
         values ($1, 'FirewallRuleCreatePending', 'unknown', $2, 1)",
    )
    .bind(member)
    .bind(format!("vm-sg-{peer}"))
    .execute(&ctx.pool)
    .await
    .unwrap();
    let writes = pve.lock().unwrap().writes.len();
    assert!(matches!(ctx.remove(peer).await, Err(Error::Attached)));
    assert_eq!(pve.lock().unwrap().writes.len(), writes);
    sqlx::query("delete from resource_conditions where resource_id = $1")
        .bind(member)
        .execute(&ctx.pool)
        .await
        .unwrap();
    pve.lock().unwrap().vm_reference = Some(peer_name.clone());
    assert!(matches!(ctx.remove(peer).await, Err(Error::Attached)));
    assert_eq!(pve.lock().unwrap().writes.len(), writes);
    pve.lock().unwrap().vm_reference = None;
    ctx.remove(peer).await.unwrap();
    sqlx::query("delete from resources where id = $1")
        .bind(peer)
        .execute(&ctx.pool)
        .await
        .unwrap();
    let writes = pve.lock().unwrap().writes.len();
    ctx.apply(id).await.unwrap();
    ctx.refresh_membership().await.unwrap();
    {
        let state = pve.lock().unwrap();
        assert_eq!(state.writes.len(), writes);
        assert!(!state.groups.contains_key(&peer_name));
        assert!(state.sets.is_empty());
        assert_eq!(state.groups[&owner].len(), 1);
        assert!(!state.groups[&owner][0].contains_key("source"));
    }
}

#[tokio::test]
async fn delete_waits_for_live_references_on_managed_vms_in_other_projects() {
    let db = TestDatabase::new().await.unwrap();
    let (ctx, pve, project) = fixture(&db).await;
    let (id, name) = group(&ctx, project, "owner").await;
    let other = sqlx::query_scalar("insert into projects (name) values ('other') returning id")
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
    // A managed Virtual Machine in another project carries a live group
    // reference; the association itself is already committed detached.
    let member = member(&ctx.pool, other, id).await;
    sqlx::query("delete from vm_security_groups where vm_id = $1")
        .bind(member)
        .execute(&ctx.pool)
        .await
        .unwrap();
    pve.lock().unwrap().vm_reference = Some(name.clone());
    let writes = pve.lock().unwrap().writes.len();
    assert!(matches!(ctx.remove(id).await, Err(Error::Attached)));
    assert_eq!(pve.lock().unwrap().writes.len(), writes);
    pve.lock().unwrap().vm_reference = None;
    ctx.remove(id).await.unwrap();
    assert!(pve.lock().unwrap().groups.is_empty());
}

#[tokio::test]
async fn delete_refuses_a_same_name_group_with_a_foreign_marker() {
    let db = TestDatabase::new().await.unwrap();
    let (ctx, pve, project) = fixture(&db).await;
    let (id, name) = group(&ctx, project, "owner").await;
    ctx.apply(id).await.unwrap();
    // Another resource stamped the same Proxmox group name with its marker.
    pve.lock()
        .unwrap()
        .comments
        .insert(name.clone(), format!("nephos-uid-{}", Uuid::now_v7()));
    let writes = pve.lock().unwrap().writes.len();
    // The delete surfaces the conflict instead of destroying the foreign group.
    assert!(matches!(outcome(ctx.remove(id).await), Outcome::Failed(_)));
    let state = pve.lock().unwrap();
    assert_eq!(state.writes.len(), writes);
    assert!(state.groups.contains_key(&name));
    assert_ne!(state.comments[&name], format!("nephos-uid-{id}"));
}

#[tokio::test]
async fn a_legacy_empty_group_with_a_live_row_is_adopted_and_deleted() {
    let db = TestDatabase::new().await.unwrap();
    let (ctx, pve, project) = fixture(&db).await;
    let (id, name) = group(&ctx, project, "owner").await;
    // An interrupted create (or a provider predating the ownership marker)
    // left an empty, unmarked group at the allocated name. The live row is the
    // durable allocation evidence: the group is ours to claim.
    pve.lock().unwrap().groups.insert(name.clone(), Vec::new());
    ctx.apply(id).await.unwrap();
    {
        let state = pve.lock().unwrap();
        // The empty group is adopted: the marker is backfilled and there are
        // no stored rules to install.
        assert_eq!(state.comments[&name], format!("nephos-uid-{id}"));
        assert!(state.groups[&name].is_empty());
    }
    // The adopted group is deletable as well.
    ctx.remove(id).await.unwrap();
    assert!(pve.lock().unwrap().groups.is_empty());
}

#[tokio::test]
async fn a_legacy_empty_group_with_a_live_row_is_deleted_without_a_marker() {
    let db = TestDatabase::new().await.unwrap();
    let (ctx, pve, project) = fixture(&db).await;
    let (id, name) = group(&ctx, project, "owner").await;
    pve.lock().unwrap().groups.insert(name.clone(), Vec::new());

    ctx.remove(id).await.unwrap();

    let state = pve.lock().unwrap();
    assert!(!state.groups.contains_key(&name));
    assert_eq!(state.writes, [("DELETE".into(), format!("groups/{name}"))]);
}

#[tokio::test]
async fn an_empty_group_at_the_allocated_name_without_a_live_row_is_refused() {
    let db = TestDatabase::new().await.unwrap();
    let (ctx, pve, _project) = fixture(&db).await;
    // No live row allocates this name: an operator's empty group at a name no
    // security-group row derives. Without the row there is no allocation
    // evidence, so the ownership gate behind both attach and delete refuses
    // and nothing is written.
    let id = Uuid::now_v7();
    let name = format!("ng{:016x}", id.as_u128() as u64);
    pve.lock().unwrap().groups.insert(name.clone(), Vec::new());
    let writes = pve.lock().unwrap().writes.len();
    let err = ctx
        .pve
        .owns_security_group(&name, id, None)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        pve_client::Error::Guard(pve_client::GuardViolation::NotOwned { .. })
    ));
    let err = ctx
        .pve
        .verify_security_group_owner(&name, id, None)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        pve_client::Error::Guard(pve_client::GuardViolation::NotOwned { .. })
    ));
    // The provider never reaches Proxmox for an id with no live row either:
    // both jobs find nothing to do and leave the group untouched.
    assert!(matches!(outcome(ctx.apply(id).await), Outcome::Done));
    assert!(matches!(outcome(ctx.remove(id).await), Outcome::Done));
    let state = pve.lock().unwrap();
    assert_eq!(state.writes.len(), writes);
    assert!(state.groups.contains_key(&name));
    assert!(!state.comments.contains_key(&name));
}
