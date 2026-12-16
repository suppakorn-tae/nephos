//! The last rebuild step: clear the request and log the event, in one transaction.

use super::*;
use nephos_store::audit::{self, ActorKind, NewAuditEntry};
use nephos_store::events::{self, NewEvent, Topic};
use serde_json::json;

impl VmProvider {
    /// Clears the four `rebuild_*` columns and logs "rebuilt from build
    /// <serial>" (audit log and event stream) in one transaction. A request
    /// already cleared by an earlier run logs nothing a second time.
    pub(super) async fn finish_rebuild(&self, ctx: &VmCtx, row: &VmRow, build: Uuid) -> Result<()> {
        let serial: String = sqlx::query_scalar("select serial from image_builds where id = $1")
            .bind(build)
            .fetch_one(&ctx.pool)
            .await
            .map_err(|_| Error::BuildGone { build })?;
        let project: Uuid = sqlx::query_scalar("select project_id from resources where id = $1")
            .bind(row.id)
            .fetch_one(&ctx.pool)
            .await?;
        let message = format!("rebuilt from build {serial}");
        let mut tx = ctx.pool.begin().await?;
        if row::clear_rebuild(&mut *tx, row.id, build).await? {
            let entry = NewAuditEntry {
                actor_kind: ActorKind::System,
                actor_id: None,
                actor_name: "nephos".to_owned(),
                project_id: Some(project),
                action: "vm.rebuilt".to_owned(),
                target_kind: Some("virtual_machine".to_owned()),
                target_id: Some(row.id),
                operation_id: None,
                outcome: audit::Outcome::Ok,
                source_ip: None,
                detail: Some(json!({ "message": message, "build_id": build, "serial": serial })),
            };
            audit::record(&mut *tx, &entry).await?;
            let event = NewEvent {
                project_id: Some(project),
                topic: Topic::Resource,
                payload: json!({ "resource_id": row.id, "kind": "vm", "event": message }),
            };
            events::publish(&mut *tx, &event).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
