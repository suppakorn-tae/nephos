//! Renders the create-time script snapshot into an immutable vendor snippet.

use nephos_core::addon::Scripts;
use nephos_proto::AddonSnippet;
use sha2::{Digest, Sha256};
use sqlx::{PgExecutor, PgPool, types::Json};
use uuid::Uuid;

use super::{CloudInitAddon, TAILSCALE_STORAGE, render_addon_vendor_data};
use crate::error::{Error, Result};

/// Renders this VM's pinned scripts and Tailscale opt-in in dependency order.
/// VMs without a create-time plan return no snippet.
pub async fn addon_vendor_data_for_vm<'db>(
    db: impl PgExecutor<'db>,
    vm_id: Uuid,
) -> Result<Option<String>> {
    let rows: Vec<(Json<Scripts>, String, String, bool)> = sqlx::query_as(
        "select v.install_scripts, v.version,
                case when a.builtin and a.name in ('nodejs', 'python', 'rust')
                     then m.addon_install_login_user else 'root' end,
                m.addon_install_tailscale
         from vm_addons v join addons a on a.id = v.addon_id
         join virtual_machines m on m.id = v.vm_id
         where v.vm_id = $1 and v.install_order is not null
         order by v.install_order",
    )
    .bind(vm_id)
    .fetch_all(db)
    .await?;
    let Some((_, _, _, install_tailscale)) = rows.first() else {
        return Ok(None);
    };
    let addons = rows
        .iter()
        .map(|(scripts, version, run_as, _)| CloudInitAddon {
            scripts,
            version,
            run_as,
        })
        .collect::<Vec<_>>();
    Ok(render_addon_vendor_data(*install_tailscale, &addons)?)
}

pub(crate) fn addon_vendor_snippet(vm_id: Uuid, content: String) -> (String, AddonSnippet) {
    let checksum = hex::encode(Sha256::digest(content.as_bytes()));
    let filename = format!("addons-{}-{checksum}.yaml", vm_id.simple());
    let volume = format!("{TAILSCALE_STORAGE}:snippets/{filename}");
    let snippet = AddonSnippet {
        volid: format!("{TAILSCALE_STORAGE}:{filename}"),
        content,
        checksum,
    };
    (volume, snippet)
}

pub(crate) async fn queue_addon_snippet(
    pool: &PgPool,
    vm_id: Uuid,
    pve_node: &str,
    snippet: &AddonSnippet,
) -> Result<()> {
    snippet.validate().map_err(Error::AddonSnippet)?;
    // Use the observed Proxmox node, which also owns the storage listing.
    let host_id: Uuid = sqlx::query_scalar("select id from hosts where pve_node = $1")
        .bind(pve_node)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::AddonSnippetHost(pve_node.to_owned()))?;
    sqlx::query(
        "insert into vm_addon_snippets (vm_id, host_id, volid, content, checksum)
         values ($1, $2, $3, $4, $5)
         on conflict (vm_id) do update set
             host_id = excluded.host_id, volid = excluded.volid,
             content = excluded.content, checksum = excluded.checksum
         where (vm_addon_snippets.host_id, vm_addon_snippets.volid)
            is distinct from (excluded.host_id, excluded.volid)",
    )
    .bind(vm_id)
    .bind(host_id)
    .bind(&snippet.volid)
    .bind(&snippet.content)
    .bind(&snippet.checksum)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn clear_addon_snippet(pool: &PgPool, vm_id: Uuid) -> Result<()> {
    sqlx::query("delete from vm_addon_snippets where vm_id = $1")
        .bind(vm_id)
        .execute(pool)
        .await?;
    Ok(())
}
