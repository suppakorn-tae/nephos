//! Plans create-time add-ons against the VM image and local catalog cache.

use nephos_proto::ADDON_SNIPPET_MAX_BYTES;
use nephos_prov_addon::install::{Error, Plan, VmAddonSelection};
use nephos_prov_vm::cloudinit::addon_vendor_data_for_vm;

use super::*;

/// Plans create-time add-on selections against the VM image and catalog.
pub async fn plan(
    conn: &mut PgConnection,
    image_build: Uuid,
    selections: Option<Value>,
) -> Result<Option<Plan>, SpecError> {
    let Some(selections) = selections else {
        return Ok(None);
    };
    let selections: Vec<VmAddonSelection> = serde_json::from_value(selections).map_err(|e| {
        invalid(
            format!("invalid add-on selection: {e}"),
            "send an array of {id, version?}",
        )
    })?;
    if selections.is_empty() {
        return Ok(None);
    }
    let distro: Option<String> = sqlx::query_scalar(
        "select r.distro from image_builds b join image_releases r on r.id = b.release_id
         where b.id = $1 and b.test_result = 'full'",
    )
    .bind(image_build)
    .fetch_optional(&mut *conn)
    .await?;
    let distro = distro.ok_or_else(|| {
        invalid(
            "add-ons require an image with full cloud-init support",
            "pick a Full image",
        )
    })?;
    Plan::resolve(conn, &distro, &selections)
        .await
        .map(Some)
        .map_err(refused)
}

pub(super) fn refused(error: Error) -> SpecError {
    match error {
        Error::Database(error) => SpecError::Database(error),
        other => invalid(
            other.to_string(),
            "check the selection against the add-on catalog",
        ),
    }
}

/// Pins the renderer inputs and checks their byte size before admission commits.
pub(in crate::resources) async fn pin_and_validate_vendor_data(
    conn: &mut PgConnection,
    vm_id: Uuid,
    install_tailscale: bool,
) -> Result<(), SpecError> {
    sqlx::query(
        "update virtual_machines
         set addon_install_tailscale = $2, addon_install_login_user = login_user where id = $1",
    )
    .bind(vm_id)
    .bind(install_tailscale)
    .execute(&mut *conn)
    .await?;
    let data = addon_vendor_data_for_vm(conn, vm_id)
        .await
        .map_err(|error| match error {
            nephos_prov_vm::Error::Db(error) => SpecError::Database(error),
            other => invalid(other.to_string(), "check the selected add-ons"),
        })?;
    if data.is_some_and(|data| data.len() > ADDON_SNIPPET_MAX_BYTES) {
        return Err(invalid(
            format!("rendered add-on vendor data exceeds {ADDON_SNIPPET_MAX_BYTES} bytes"),
            "select fewer add-ons",
        ));
    }
    Ok(())
}
