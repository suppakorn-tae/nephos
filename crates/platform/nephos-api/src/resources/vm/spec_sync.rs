//! Keeps `resources.spec` and `resources.status` of a VM in step with its `virtual_machines` row (#1027).
//!
//! The engine rehydrates a resource from those two JSONB columns before every
//! reconcile and delete (`engine_to_resource`), so a VM created or edited
//! through the API must have them stored in the typed `VmSpec` / `VmStatus`
//! shape. The row stays the source of truth: the provider re-reads it on every
//! call, so this only has to make the stored JSON deserialize.

use nephos_prov_vm::row;
use sqlx::PgConnection;
use uuid::Uuid;

use super::parse::to_spec_error;
use crate::resources::spec::{SpecError, invalid};

/// Rewrites `resources.spec` from the VM's row, in the caller's transaction.
///
/// `resources.status` is only filled while it is still the empty default: the
/// reconciler owns it afterwards, and rewriting it here would race its writes.
pub(crate) async fn sync_resource_spec(
    conn: &mut PgConnection,
    resource_id: Uuid,
) -> Result<(), SpecError> {
    let Some(row) = row::load(&mut *conn, resource_id)
        .await
        .map_err(to_spec_error)?
    else {
        return Err(invalid("the VM has no spec row", "contact an admin"));
    };
    let unreadable = |_| invalid("the VM spec cannot be stored", "contact an admin");
    let spec = serde_json::to_value(&row.spec).map_err(unreadable)?;
    let status = serde_json::to_value(&row.status).map_err(unreadable)?;
    sqlx::query(
        "update resources set spec = $2, \
         status = case when status = '{}'::jsonb then $3 else status end \
         where id = $1",
    )
    .bind(resource_id)
    .bind(spec)
    .bind(status)
    .execute(&mut *conn)
    .await?;
    Ok(())
}
