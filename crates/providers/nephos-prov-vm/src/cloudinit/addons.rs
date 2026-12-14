//! Renders the create-time script snapshot into an immutable vendor snippet.

use nephos_core::addon::Scripts;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

use super::{CloudInitAddon, CloudInitInput, TAILSCALE_STORAGE, addon_vendor_data};
use crate::error::Result;

/// Renders this VM's pinned scripts in dependency order, including Tailscale
/// when requested. Earlier VMs without a create-time plan return no snippet.
pub async fn addon_vendor_data_for_vm(
    pool: &PgPool,
    vm_id: Uuid,
    input: &CloudInitInput,
) -> Result<Option<String>> {
    let rows: Vec<(Json<Scripts>, String, bool)> = sqlx::query_as(
        "select v.install_scripts, v.version,
                a.builtin and a.name in ('nodejs', 'python', 'rust')
         from vm_addons v join addons a on a.id = v.addon_id
         where v.vm_id = $1 and v.install_order is not null
         order by v.install_order",
    )
    .bind(vm_id)
    .fetch_all(pool)
    .await?;
    let addons = rows
        .iter()
        .map(|(scripts, version, per_user)| CloudInitAddon {
            scripts,
            version,
            run_as: if *per_user { &input.login_user } else { "root" },
        })
        .collect::<Vec<_>>();
    Ok(addon_vendor_data(input, &addons)?)
}

pub(crate) fn addon_vendor_volume(vm_id: Uuid, data: &str) -> String {
    let digest = hex::encode(Sha256::digest(data.as_bytes()));
    format!(
        "{TAILSCALE_STORAGE}:snippets/addons-{}-{digest}.yaml",
        vm_id.simple()
    )
}
