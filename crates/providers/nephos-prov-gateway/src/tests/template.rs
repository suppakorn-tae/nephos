//! Appliance task checkpoint and recovery tests.

use super::*;

#[tokio::test]
async fn retries_temporary_appliance_errors() {
    let Some(f) = Fixture::new([
        Call::EnsureError("node-1", 503, "appliance catalog unavailable"),
        Call::Ensure("node-1", false),
    ])
    .await
    else {
        return;
    };
    f.host("node-1").await;
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    let first = f.status().await;
    assert_eq!(first.ct_vmid, None);
    assert_eq!(first.template_task, None);
    assert_eq!(first.template, None);

    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    let second = f.status().await;
    assert_eq!(second.ct_vmid, first.ct_vmid);
    assert_eq!(second.template_task, None);
    assert_eq!(second.template.as_deref(), Some(VOLID));
    f.pve.assert_finished();
}

#[tokio::test]
async fn downloads_the_template_once_and_waits_for_the_task() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", true),
        Call::PollError("node-1", 503, "task status unavailable"),
        Call::Poll("node-1", None),
        Call::Poll("node-1", Some("WARNINGS: 1")),
        Call::Ensure("node-1", false),
    ])
    .await
    else {
        return;
    };
    f.host("node-1").await;
    for _ in 0..3 {
        assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
        let status = f.status().await;
        assert_eq!(status.template_task, Some(upid("node-1").to_string()));
        assert_eq!(status.template, None);
    }
    for _ in 0..2 {
        assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
        let status = f.status().await;
        assert_eq!(status.template_task, None);
        assert_eq!(status.template.as_deref(), Some(VOLID));
    }
    f.pve.assert_finished();

    let failed = Fixture::new([
        Call::Ensure("node-2", true),
        Call::Poll("node-2", Some("checksum mismatch")),
    ])
    .await
    .unwrap();
    failed.host("node-2").await;
    assert!(matches!(
        failed.run().await,
        ReconcileOutcome::Waiting { .. }
    ));
    assert_eq!(
        failed.run().await,
        ReconcileOutcome::Errored {
            reason: "gateway template download failed: checksum mismatch".into(),
        }
    );
    let status = failed.status().await;
    assert_eq!(status.template_task, None);
    assert_eq!(status.template, None);
    failed.pve.assert_finished();
}

#[tokio::test]
async fn missing_template_task_checks_storage_before_downloading() {
    let missing_task = r#"Parameter verification failed. {"upid":"no such task"}"#;
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", true),
        Call::PollError("node-1", 400, missing_task),
        Call::Ensure("node-1", false),
    ])
    .await
    else {
        return;
    };
    f.host("node-1").await;
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    assert_eq!(
        f.status().await.template_task,
        Some(upid("node-1").to_string())
    );
    // A worker running the previous version saved the download in task.
    sqlx::query(
        "update resources set status = jsonb_set(status, '{task}', status->'template_task')
         - 'template_task' where id = $1",
    )
    .bind(f.id)
    .execute(&f.pool)
    .await
    .unwrap();

    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    let status = f.status().await;
    assert_eq!(status.template_task, None);
    assert_eq!(status.task, None);
    assert_eq!(status.template.as_deref(), Some(VOLID));
    f.pve.assert_finished();
}

#[tokio::test]
async fn permanent_task_poll_errors_surface_without_restarting_the_download() {
    for (code, message, reason) in [
        (
            401,
            "Login required",
            "Proxmox denied access to the gateway template task",
        ),
        (
            403,
            "Permission check failed",
            "Proxmox denied access to the gateway template task",
        ),
        (
            400,
            r#"Parameter verification failed. {"upid":"unable to parse worker upid"}"#,
            "could not read the Proxmox gateway template task",
        ),
    ] {
        let Some(f) = Fixture::new([
            Call::Ensure("node-1", true),
            Call::PollError("node-1", code, message),
        ])
        .await
        else {
            return;
        };
        f.host("node-1").await;
        assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
        assert_eq!(
            f.run().await,
            ReconcileOutcome::Errored {
                reason: reason.into()
            }
        );
        let status = f.status().await;
        assert_eq!(status.template_task, Some(upid("node-1").to_string()));
        assert_eq!(status.template, None);
        f.pve.assert_finished();
    }
}
