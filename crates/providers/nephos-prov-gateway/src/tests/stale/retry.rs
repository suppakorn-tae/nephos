//! Gateway retries across a move with an incomplete container create.

use super::*;

#[tokio::test]
async fn delete_during_a_replacement_download_only_destroys_the_old_gateway() {
    let Some((f, old_host, mut r)) = built([
        Call::Ensure("node-2", true),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("stopped", None),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(ACTIVE),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(ACTIVE, VmidOccupancy::Free),
        Call::FindVmid(ACTIVE, None),
    ])
    .await
    else {
        return;
    };
    let new_host = f.host_with_storage("node-2").await;
    f.put_in_maintenance(old_host).await;
    assert_eq!(
        f.reconcile(&mut r).await,
        crate::task::task_wait(crate::task::TaskKind::Download)
    );
    // If an ID was reserved early, Proxmox has no replacement for it.
    if f.placement().await.unwrap().0.is_some() {
        f.pve.push([Call::FindVmid(STALE, None)]);
    }
    sqlx::query("update hosts set maintenance = false where id = $1")
        .bind(old_host)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut deleting = f.resource().await;
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut deleting).await,
        Outcome::Done
    );
    assert_eq!(f.placement().await, Some((None, Some(new_host))));
    assert!(reserved(&f).await.is_empty());
    f.pve.assert_finished();
}

#[tokio::test]
async fn fallback_retries_the_selected_nodes_download_without_losing_the_stop_task() {
    let Some((f, old_host, mut r)) = built([
        Call::Task("vzstop", None),
        Call::Ensure("node-3", true),
        Call::FindVmid(STALE, None),
        Call::Task("vzstop", None),
        Call::Poll("node-3", None),
        Call::FindVmid(STALE, None),
        Call::Task("vzstop", None),
        Call::Poll("node-3", Some("OK")),
        Call::Ensure("node-3", false),
        Call::FindVmid(STALE, None),
    ])
    .await
    else {
        return;
    };
    seed_stale(&f).await;
    let new_host = f.host_with_storage("node-3").await;
    f.put_in_maintenance(old_host).await;
    let stop = Some(ct_upid("vzstop").to_string());
    r.status.task = stop.clone();
    sqlx::query("update resources set status = $2 where id = $1")
        .bind(f.id)
        .bind(Json(&r.status))
        .execute(&f.pool)
        .await
        .unwrap();

    for _ in 0..2 {
        assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
        let status = f.status().await;
        assert_eq!(status.fallback_vmid, Some(ACTIVE));
        assert_eq!(status.template_task, Some(upid("node-3").to_string()));
        assert_eq!(status.task, stop);
    }
    sqlx::query("update hosts set maintenance = false where id = $1")
        .bind(old_host)
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    let status = f.status().await;
    assert_eq!(status.template_task, None);
    assert_eq!(status.template.as_deref(), Some(VOLID));
    assert_eq!(status.task, stop);
    assert_eq!(
        f.placement().await,
        Some((Some(ACTIVE as i32), Some(new_host)))
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn delete_ignores_a_previous_create_checkpoint_on_the_same_vmid() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::Create("node-1"),
        Call::Task("vzcreate", None),
        Call::Task("vzcreate", Some("OK")),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::FindVmid(ACTIVE, Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyVmidOn(ACTIVE, "node-2"),
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::Occupancy(ACTIVE, VmidOccupancy::Free),
        Call::FindVmid(ACTIVE, None),
        Call::CreateResponseLost,
        Call::FindVmid(ACTIVE, None),
    ])
    .await
    else {
        return;
    };
    let host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    sqlx::query("update resources set status = $2 where id = $1")
        .bind(f.id)
        .bind(Json(&r.status))
        .execute(&f.pool)
        .await
        .unwrap();
    // Delete can load the previous checkpoint before the rebuild finishes.
    let mut deleting = f.resource().await;
    let mut retry = f.resource().await;
    assert_eq!(f.reconcile(&mut retry).await, watching());
    assert!(matches!(f.reconcile(&mut retry).await, Outcome::Wait(..)));
    assert!(
        matches!(GatewayProvider.delete(&f.ctx(), &mut deleting).await, Outcome::Wait(reason, _) if reason.as_str().starts_with("R4\' settling until"))
    );
    assert_eq!(f.status().await.task, None);
    assert_eq!(f.placement().await, Some((Some(ACTIVE as i32), Some(host))));
    assert_eq!(reserved(&f).await, [ACTIVE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn delete_preserves_replacement_intent_after_reloading_an_outgoing_create_task() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::Create("node-1"),
        Call::Task("vzcreate", None),
        Call::Task("vzcreate", None),
        Call::EnsureError("node-2", 503, "retry the template"),
        Call::Task("vzcreate", Some("OK")),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(ACTIVE),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(ACTIVE, VmidOccupancy::Free),
        Call::FindVmid(ACTIVE, None),
        Call::Ensure("node-2", false),
        Call::CreateResponseLost,
        Call::Occupancy(ACTIVE, VmidOccupancy::Free),
        Call::FindVmid(ACTIVE, None),
        Call::FindVmid(STALE, None),
        Call::FindVmid(STALE, None),
    ])
    .await
    else {
        return;
    };
    let old_host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut before_move = f.resource().await;
    assert!(matches!(
        f.reconcile(&mut before_move).await,
        Outcome::Wait(..)
    ));
    sqlx::query("update resources set status = $2 where id = $1")
        .bind(f.id)
        .bind(Json(&before_move.status))
        .execute(&f.pool)
        .await
        .unwrap();
    let new_host = f.host_with_storage("node-2").await;
    f.put_in_maintenance(old_host).await;

    let mut moved = f.resource().await;
    assert!(matches!(f.reconcile(&mut moved).await, Outcome::Wait(..)));
    assert_eq!(stored_pair(&f).await.0, Some(ACTIVE as i32));
    assert_eq!(f.placement().await, Some((None, Some(new_host))));
    sqlx::query("update hosts set maintenance = false where id = $1")
        .bind(old_host)
        .execute(&f.pool)
        .await
        .unwrap();

    // Lose typed status after placement commits and again after the replacement POST.
    let mut retry = f.resource().await;
    assert!(matches!(f.reconcile(&mut retry).await, Outcome::Wait(..)));
    assert_eq!(stored_pair(&f).await, (None, None));
    let mut deleting = f.resource().await;
    assert_eq!(deleting.status.ct_vmid, Some(STALE));
    assert_eq!(deleting.status.task, None);
    assert_eq!(
        deleting.status.pending_create_vmids.as_deref(),
        Some(&[STALE][..])
    );
    for _ in 0..2 {
        assert!(
            matches!(GatewayProvider.delete(&f.ctx(), &mut deleting).await, Outcome::Wait(reason, _) if reason.as_str().starts_with("R4\' settling until"))
        );
        assert_eq!(reserved(&f).await, [STALE as i32]);
        assert_eq!(
            f.status().await.pending_create_vmids.as_deref(),
            Some(&[STALE][..])
        );
    }
    f.pve.assert_finished();
}

#[tokio::test]
async fn inconclusive_stale_lookups_allow_replacement_container_and_network_checks() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::CreateResponseLost,
        Call::Ensure("node-2", false),
        Call::Create("node-2"),
        Call::Task("vzcreate", Some("OK")),
        Call::FindVmidError(ACTIVE, 404),
        Call::Find(Some("node-2")),
        Call::State("running", None),
        Call::Find(Some("node-2")),
        Call::FindVmidError(ACTIVE, 595),
        Call::FindVmid(STALE, Some("node-2")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(STALE, Some("node-2")),
        Call::FindVmidError(ACTIVE, 595),
        Call::FindVmid(STALE, Some("node-2")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(STALE, Some("node-2")),
        Call::FindVmidError(ACTIVE, 404),
    ])
    .await
    else {
        return;
    };
    let old_host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    f.host_with_storage("node-2").await;
    f.put_in_maintenance(old_host).await;
    assert_eq!(f.reconcile(&mut r).await, watching());

    sqlx::query("update hosts set maintenance = false, agent_seen_at = now() where id = $1")
        .bind(old_host)
        .execute(&f.pool)
        .await
        .unwrap();
    for _ in 0..2 {
        assert_eq!(f.reconcile(&mut r).await, watching());
        assert_eq!(stored_pair(&f).await.0, Some(ACTIVE as i32));
    }
    assert_eq!(f.pve.set_nets().len(), 2);
    assert!(matches!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Wait(..)
    ));
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    f.pve.assert_finished();
}
