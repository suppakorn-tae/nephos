//! Exercises linking and unlinking existing Tailscale identities.

use super::*;

async fn selector(ctx: &TsnodeCtx, id: Uuid, device_id: Option<&str>, hostname: Option<&str>) {
    sqlx::query("update tailscale_nodes set adopted = true, adopt_device_id = $2, adopt_hostname = $3 where id = $1")
        .bind(id).bind(device_id).bind(hostname).execute(&ctx.pool).await.unwrap();
}

#[tokio::test]
async fn links_by_id_or_hostname_and_unlinks_without_deleting() {
    for by_id in [true, false] {
        let Some((_test, ctx, id, mock)) = fixture().await else {
            return;
        };
        let hostname = mock.lock().unwrap().hostname.clone();
        mock.lock().unwrap().device = true;
        selector(
            &ctx,
            id,
            by_id.then_some("n-123"),
            (!by_id).then_some(&hostname),
        )
        .await;
        let mut status = TsnodeStatus::default();
        assert_eq!(reconcile(&ctx, id, &mut status).await, Ok(None));
        assert_eq!(reconcile(&ctx, id, &mut status).await, Ok(None));
        let recorded: (String, String, String, bool) = sqlx::query_as("select ts_device_id, ts_hostname, host(tailnet_ip), adopted from tailscale_nodes where id = $1")
            .bind(id).fetch_one(&ctx.pool).await.unwrap();
        assert_eq!(
            recorded,
            ("n-123".into(), hostname, "100.64.0.5".into(), true)
        );
        assert_eq!(removal::delete(&ctx, id).await, Ok(None));
        assert_eq!(removal::delete(&ctx, id).await, Ok(None));
        let state = mock.lock().unwrap();
        assert!(state.device);
        assert_eq!((state.mint, state.joins, state.device_deletes), (0, 0, 0));
    }
}

#[tokio::test]
async fn refuses_missing_untagged_and_already_linked_devices() {
    let Some((_test, ctx, id, mock)) = fixture().await else {
        return;
    };
    selector(&ctx, id, Some("n-123"), None).await;
    let mut status = TsnodeStatus::default();
    assert!(reconcile(&ctx, id, &mut status).await.is_err());
    {
        let mut state = mock.lock().unwrap();
        state.device = true;
        state.untagged = true;
    }
    assert!(reconcile(&ctx, id, &mut status).await.is_err());
    mock.lock().unwrap().untagged = false;
    let other = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name) select $2, project_id, 'tsnode', 'other' from resources where id = $1")
        .bind(id).bind(other).execute(&ctx.pool).await.unwrap();
    sqlx::query("insert into tailscale_nodes (id, connection_id, node_type, vpc_id, ts_device_id) select $2, connection_id, 'network', (select vpc_id from subnets limit 1), 'n-123' from tailscale_nodes where id = $1")
        .bind(id).bind(other).execute(&ctx.pool).await.unwrap();
    assert_eq!(
        reconcile(&ctx, id, &mut status).await,
        Err("the Tailscale device is already linked")
    );
    let state = mock.lock().unwrap();
    assert_eq!((state.mint, state.joins, state.device_deletes), (0, 0, 0));
}
