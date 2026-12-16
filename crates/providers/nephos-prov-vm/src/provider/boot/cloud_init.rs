//! Applies the VM's cloud-init config after its requested vendor snippet is visible.

use super::*;
use crate::cloudinit::{
    TAILSCALE_STORAGE, TAILSCALE_VOLUME, addon_vendor_data_for_vm, addon_vendor_snippet,
    clear_addon_snippet, cloud_init_with_vendor, queue_addon_snippet,
};

impl VmProvider {
    // ---- step 4: cloud-init ------------------------------------------------

    pub(crate) async fn step_cloud_init(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        vm: &Vm,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        let addon_vendor = if row.restore_snapshot_id.is_none() {
            addon_vendor_data_for_vm(&ctx.pool, row.id)
                .await?
                .map(|data| addon_vendor_snippet(row.id, data))
        } else {
            None
        };
        let input = self
            .cloud_init_input(ctx, r, row, addon_vendor.is_some())
            .await?;
        let update = if row.restore_snapshot_id.is_some() {
            crate::cloudinit::restore_cloud_init_update(&input, vm)
        } else if let Some((volume, snippet)) = &addon_vendor {
            let expected = format!("vendor={volume}");
            if vm
                .config_str("cicustom")
                .is_some_and(|value| value != expected)
            {
                return Err(Error::AddonCloudInitConflict);
            }
            // Only attach a vendor reference once PVE can see the staged file.
            let waiting = match ctx
                .pve
                .storage_content(&vm.node, TAILSCALE_STORAGE, None)
                .await
            {
                Ok(volumes) if volumes.iter().any(|item| &item.volid == volume) => None,
                Ok(_) => Some("waiting for the add-on cloud-init snippet".to_owned()),
                Err(
                    error @ pve_client::Error::Api {
                        status: 404 | 500 | 503,
                        ..
                    },
                ) => Some(format!(
                    "waiting for the add-on cloud-init snippet: {error}"
                )),
                Err(error) => return Err(error.into()),
            };
            if let Some(reason) = waiting {
                queue_addon_snippet(&ctx.pool, row.id, &vm.node, snippet).await?;
                return Ok(wait(reason, VISIBLE_POLL));
            }
            cloud_init_with_vendor(&input, vm, volume)
        } else {
            (!cloud_init_applied(&input, vm)).then(|| cloud_init_update(&input))
        };
        let Some(update) = update else {
            if addon_vendor.is_some() {
                clear_addon_snippet(&ctx.pool, row.id).await?;
            }
            ensure_true(
                r,
                ConditionType::Configured,
                Some("cloud-init applied".to_owned()),
                now,
            );
            return Ok(Outcome::Progress(Step {
                seq: 3,
                name: "cloud-init",
                outcome: StepOutcome::Skipped,
            }));
        };
        if input.install_tailscale && addon_vendor.is_none() {
            let expected = format!("vendor={TAILSCALE_VOLUME}");
            if vm
                .config_str("cicustom")
                .is_some_and(|value| value != expected)
            {
                return Err(Error::TailscaleCloudInit(
                    "the image already has custom cloud-init data",
                ));
            }
            let volumes = ctx
                .pve
                .storage_content(&vm.node, TAILSCALE_STORAGE, None)
                .await
                .map_err(|_| {
                    Error::TailscaleCloudInit(
                        "cannot read the nephos-snippets storage on the VM host",
                    )
                })?;
            if !volumes
                .iter()
                .any(|volume| volume.volid == TAILSCALE_VOLUME)
            {
                return Err(Error::TailscaleCloudInit(
                    "tailscale-vendor.yaml is missing from nephos-snippets",
                ));
            }
        }
        ctx.pve.set_vm_config(row.status.vmid, &update).await?;
        if addon_vendor.is_some() {
            clear_addon_snippet(&ctx.pool, row.id).await?;
        }
        ensure_true(
            r,
            ConditionType::Configured,
            Some("cloud-init applied".to_owned()),
            now,
        );
        Ok(Outcome::Progress(Step {
            seq: 3,
            name: "cloud-init",
            outcome: StepOutcome::Ok,
        }))
    }

    /// The cloud-init input: the spec, the keys from `vm_ssh_keys`, the
    /// gateway address (AD-06) and the VPC search domain (ARC-09).
    pub(crate) async fn cloud_init_input(
        &self,
        ctx: &VmCtx,
        r: &Resource<VmSpec, VmStatus>,
        row: &VmRow,
        has_addon_plan: bool,
    ) -> Result<CloudInitInput> {
        let (vpc_id, cidr_text): (Uuid, String) =
            sqlx::query_as("select vpc_id, cidr::text from subnets where id = $1")
                .bind(row.spec.subnet_id)
                .fetch_one(&ctx.pool)
                .await
                .map_err(|_| Error::SubnetGone {
                    subnet: row.spec.subnet_id,
                })?;
        let cidr: Ipv4Net = cidr_text.parse().map_err(|_| Error::BadRowValue {
            column: "cidr",
            value: cidr_text,
        })?;
        let vpc_name: Option<String> =
            sqlx::query_scalar("select name from resources where id = $1 and kind = 'vpc'")
                .bind(vpc_id)
                .fetch_optional(&ctx.pool)
                .await?;
        let ssh_keys: Vec<String> = sqlx::query_scalar(
            "select public_key from vm_ssh_keys where vm_id = $1 order by added_at, fingerprint",
        )
        .bind(r.id.as_uuid())
        .fetch_all(&ctx.pool)
        .await?;
        let (login_user, password_hash): (String, Option<String>) = sqlx::query_as(
            "select case when $2 then coalesce(addon_install_login_user, login_user) else login_user end,
                    case when password_login then password_hash end
             from virtual_machines where id = $1",
        )
        .bind(row.id)
        .bind(has_addon_plan)
        .fetch_one(&ctx.pool)
        .await?;
        let install_tailscale = !has_addon_plan
            && sqlx::query_scalar(
                "select exists (select 1 from tailscale_nodes t join resources r on r.id = t.id
                 where t.vm_id = $1 and t.node_type = 'machine' and r.deleting_at is null)",
            )
            .bind(row.id)
            .fetch_one(&ctx.pool)
            .await?;
        Ok(CloudInitInput {
            login_user,
            ssh_keys,
            password_hash: password_hash.map(PasswordHash),
            hostname: r.name.clone(),
            // The VPC gateway at `.2` runs dnsmasq (NET-11, #246).
            nameserver: Some(nephos_ipam::gateway_leg_address(cidr)),
            search_domain: vpc_name.map(|n| format!("{n}.internal")),
            package_upgrade: row.spec.package_upgrade,
            serial_console: row.spec.serial_console,
            install_tailscale,
        })
    }
}
