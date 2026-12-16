//! Rebuilding a built gateway on the newest template (UPD-07, ARC-03).

use nephos_core::resource::Phase;

use super::create::create_and_start;
use super::follow::built;
use super::*;

const VMID: u32 = DEFAULT_VMID_MIN as u32;

/// What the engine does after a reconcile: saves the whole typed status.
async fn persist(f: &Fixture, r: &Resource<GatewaySpec, GatewayStatus>) {
    sqlx::query("update resources set status = $2 where id = $1")
        .bind(f.id)
        .bind(Json(&r.status))
        .execute(&f.pool)
        .await
        .unwrap();
}

/// The calls that stop and destroy the container on node-1 and prove it gone.
fn destroy() -> Vec<Call> {
    vec![
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::Stop(true),
        Call::Task("vzstop", Some("OK")),
        Call::Destroy(true),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(VMID, VmidOccupancy::Free),
        Call::Find(None),
    ]
}

/// The calls that create the container again, start it and find it running.
fn create() -> Vec<Call> {
    vec![
        Call::EnsureNewer("node-1"),
        Call::Create("node-1"),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-1")),
        Call::State("stopped", None),
        Call::Find(Some("node-1")),
        Call::Start(true),
        Call::Task("vzstart", Some("OK")),
        Call::Find(Some("node-1")),
    ]
}

#[tokio::test]
async fn a_newer_template_destroys_then_creates_on_the_same_vmid() {
    let mut calls = vec![Call::EnsureNewer("node-1")];
    calls.extend(destroy());
    calls.extend(create());
    let Some((f, host, mut r)) = built(calls).await else {
        return;
    };
    assert_eq!(r.status.template.as_deref(), Some(VOLID));
    r.spec.rebuild = 1;
    assert_eq!(f.reconcile(&mut r).await, watching());
    f.pve.assert_finished();
    let created = f.pve.created();
    assert_eq!(created.len(), 2);
    assert_eq!(
        (created[1].vmid, created[1].node.as_str()),
        (VMID, "node-1")
    );
    assert_eq!(created[1].ostemplate, NEWER_VOLID);
    assert_eq!(r.status.template.as_deref(), Some(NEWER_VOLID));
    assert_eq!((r.status.rebuilt, r.status.created), (1, true));
    assert_eq!(r.status.ct_vmid, Some(VMID));
    assert_eq!(r.phase, Phase::Ready);
    assert!(r.status.removals.is_empty());
    // The agent is told about the new container.
    assert_eq!(f.config_version(host).await, 2);
    assert_eq!(f.placement().await.map(|p| p.0), Some(Some(VMID as i32)));
}

#[tokio::test]
async fn the_same_template_needs_no_destroy() {
    let Some((f, host, mut r)) = built([
        Call::Ensure("node-1", false),
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::Find(Some("node-1")),
    ])
    .await
    else {
        return;
    };
    r.spec.rebuild = 1;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(r.status.rebuilt, 1);
    assert_eq!(f.pve.created().len(), 1);
    assert_eq!(f.config_version(host).await, 1);
    f.pve.assert_finished();

    // Asked again with nothing new: no appliance lookup, no Proxmox change.
    assert_eq!(r.status.rebuilt, r.spec.rebuild);
    f.pve.push([
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::Find(Some("node-1")),
    ]);
    assert_eq!(f.reconcile(&mut r).await, watching());
    f.pve.assert_finished();
}

#[tokio::test]
async fn an_unfinished_download_waits_before_anything_is_destroyed() {
    let Some((f, _, mut r)) = built([Call::Ensure("node-1", true)]).await else {
        return;
    };
    r.spec.rebuild = 1;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    assert_eq!(r.status.template_task, Some(upid("node-1").to_string()));
    assert_eq!(r.status.template.as_deref(), Some(VOLID));
    assert!(r.status.created && r.status.removals.is_empty());
    assert_eq!(r.status.rebuilt, 0);
    f.pve.assert_finished();

    // The download ends: now the old container goes and the new one is built.
    f.pve.push([
        Call::Poll("node-1", Some("OK")),
        Call::EnsureNewer("node-1"),
    ]);
    f.pve.push(destroy());
    f.pve.push(create());
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(r.status.rebuilt, 1);
    assert_eq!(f.pve.created()[1].ostemplate, NEWER_VOLID);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_crash_after_the_destroy_resumes_without_a_second_destroy() {
    let mut first = vec![Call::EnsureNewer("node-1")];
    first.extend(destroy().into_iter().take(5));
    // The destroy task is still running when the worker stops.
    first.push(Call::Task("vzdestroy", None));
    let Some((f, _, mut r)) = built(first).await else {
        return;
    };
    persist(&f, &r).await;
    r.spec.rebuild = 1;
    assert!(matches!(
        f.reconcile(&mut r).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("S4 destroy task")
    ));
    assert!(matches!(
        f.status().await.removals.get(&VMID),
        Some(crate::teardown::DestroyAttempt::Running(_))
    ));

    // A new worker knows only what Postgres kept: the old template, built.
    // The destroy finishes, but the template lookup after it fails.
    f.pve.push([
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(VMID, VmidOccupancy::Free),
        Call::Find(None),
        Call::EnsureError("node-1", 503, "appliance catalog unavailable"),
    ]);
    let mut r = f.resource().await;
    r.spec.rebuild = 1;
    assert_eq!(r.status.template.as_deref(), Some(VOLID));
    assert!(r.status.created);
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    assert_eq!((r.status.template.clone(), r.status.created), (None, false));
    assert_eq!(f.pve.created().len(), 1);

    // Another new worker resumes from the proof of the destroy: no second destroy.
    f.pve
        .push([Call::Occupancy(VMID, VmidOccupancy::Free), Call::Find(None)]);
    f.pve.push(create());
    let mut r = f.resource().await;
    r.spec.rebuild = 1;
    assert_eq!(f.reconcile(&mut r).await, watching());
    f.pve.assert_finished();
    assert_eq!(f.pve.created().len(), 2);
    assert_eq!(f.pve.created()[1].ostemplate, NEWER_VOLID);
    assert_eq!((r.status.rebuilt, r.status.ct_vmid), (1, Some(VMID)));
}

#[tokio::test]
async fn old_stored_json_without_the_new_fields_still_loads() {
    let Some(f) = Fixture::new([]).await else {
        return;
    };
    sqlx::query(
        "update resources set spec = '{}', status = '{\"ct_vmid\": 20000, \"created\": true}'
         where id = $1",
    )
    .bind(f.id)
    .execute(&f.pool)
    .await
    .unwrap();
    let status = f.status().await;
    assert_eq!(
        (status.ct_vmid, status.created, status.rebuilt),
        (Some(20_000), true, 0)
    );
    let spec: Json<GatewaySpec> = sqlx::query_scalar("select spec from resources where id = $1")
        .bind(f.id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(spec.0.rebuild, 0);
}

#[tokio::test]
async fn a_requeued_job_without_a_spec_change_still_reconciles_a_ready_gateway() {
    // A subnet change or the periodic check only queues the job again: the
    // generation does not move, so the provider must still run (NET-11).
    let mut calls = create_and_start("node-1");
    calls.extend([
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::SetNets(true),
        Call::Find(Some("node-1")),
    ]);
    let Some(f) = Fixture::new(calls).await else {
        return;
    };
    f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    assert!(f.status().await.created);
    let generation: i64 = sqlx::query_scalar("select generation from resources where id = $1")
        .bind(f.id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    f.subnet("10.10.41.0/24", "vnetb", false).await;
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    f.pve.assert_finished();
    assert_eq!(f.pve.set_nets().len(), 1);
    let after: i64 = sqlx::query_scalar("select generation from resources where id = $1")
        .bind(f.id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(after, generation);
}
