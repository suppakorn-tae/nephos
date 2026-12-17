//! Gateway power actions are pinned to the selected node (#994): a guest that
//! moved between the provider's check and the client lookup sends no POST.

use super::create::create_and_start;
use super::follow::built;
use super::lifecycle::{FIRST, delete, fixture};
use super::*;

impl FakePve {
    pub(super) fn power_requests(&self) -> Vec<(&'static str, u32, String)> {
        self.power.lock().unwrap().clone()
    }

    pub(super) fn note_power(&self, action: &'static str, vmid: u32, node: &str) {
        self.power.lock().unwrap().push((action, vmid, node.into()));
    }
}

/// The refusal of a pinned client that finds the guest on `found`.
pub(super) fn wrong_node(vmid: u32, expected: &str, found: &str) -> pve_client::Error {
    pve_client::Error::WrongNode {
        vmid,
        expected: expected.into(),
        found: found.into(),
    }
}

/// Whether an outcome is the wait for a guest that is not on the selected node.
fn off_node(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::Wait(reason, delay)
        if reason.as_str().ends_with("waiting for the gateway container on the selected host")
            && *delay == Duration::from_secs(5))
}

#[tokio::test]
async fn a_start_after_the_guest_moved_waits_without_a_post() {
    let mut calls = create_and_start("node-1");
    calls.truncate(5);
    calls.push(Call::PowerMoved("node-2"));
    calls.extend([
        // The next pass sees it back on the selected node and starts it there.
        Call::Find(Some("node-1")),
        Call::State("stopped", None),
        Call::Find(Some("node-1")),
        Call::Start(true),
        Call::Task("vzstart", Some("OK")),
        Call::SetNets(false),
        Call::Find(Some("node-1")),
    ]);
    let Some(f) = Fixture::new(calls).await else {
        return;
    };
    f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;

    assert!(off_node(&f.reconcile(&mut r).await));
    assert!(f.pve.power_requests().is_empty());
    assert_eq!(r.status.task, None);
    assert_eq!(f.reconcile(&mut r).await, watching());
    let vmid = r.status.ct_vmid.unwrap();
    assert_eq!(
        f.pve.power_requests(),
        [("start", vmid, "node-1".to_string())]
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_stop_for_deletion_after_the_guest_moved_waits_without_a_post() {
    let Some(f) = fixture([
        Call::FindVmid(FIRST, Some("node-1")),
        Call::State("running", None),
        Call::PowerMoved("node-2"),
        Call::FindVmid(FIRST, Some("node-1")),
        Call::State("running", None),
        Call::Stop(true),
        Call::Task("vzstop", Some("OK")),
        Call::DestroyVmid(FIRST),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
    ])
    .await
    else {
        return;
    };
    f.seed_active_vmid().await;
    let now = OffsetDateTime::now_utc();

    assert!(off_node(&delete(&f, now).await));
    assert!(f.pve.power_requests().is_empty());
    assert!(f.status().await.removals.is_empty());
    assert_eq!(delete(&f, now).await, Outcome::Done);
    assert_eq!(
        f.pve.power_requests(),
        [("stop", FIRST, "node-1".to_string())]
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn stopping_without_subnets_after_the_guest_moved_waits_without_a_post() {
    let Some((f, _host, mut r)) = built([
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::PowerMoved("node-2"),
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::Stop(true),
        Call::Task("vzstop", Some("OK")),
    ])
    .await
    else {
        return;
    };
    sqlx::query("update resources set deleting_at = now() where name = 'vneta'")
        .execute(&f.pool)
        .await
        .unwrap();

    assert!(off_node(&f.reconcile(&mut r).await));
    let vmid = r.status.ct_vmid.unwrap();
    // Only the start that built the container so far.
    assert_eq!(
        f.pve.power_requests(),
        [("start", vmid, "node-1".to_string())]
    );
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    assert_eq!(
        f.pve.power_requests(),
        [
            ("start", vmid, "node-1".to_string()),
            ("stop", vmid, "node-1".to_string())
        ]
    );
    f.pve.assert_finished();
}
