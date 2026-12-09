//! Pure rendering of the whole `keepalived.conf`: one `vrrp_instance` per
//! [`KeepalivedInstance`], in the shape `docs/egress-reference.md` proved.

use nephos_proto::KeepalivedInstance;

/// Where keepalived reads its configuration.
pub const CONF_PATH: &str = "/etc/keepalived/keepalived.conf";

/// Where the `notify` commands write each instance's VRRP state: one file per
/// instance, named after it, holding `MASTER`, `BACKUP` or `FAULT`. The report
/// (#276) reads these files.
pub const STATE_DIR: &str = "/run/nephos-node/vrrp";

/// VRRP advertisement interval in seconds; the reference proves `advert_int 1`.
/// Not in the proto: every instance advertises at the same rate.
const ADVERT_INT: u8 = 1;

/// The whole `keepalived.conf`: a `global_defs` block enabling script security
/// (the notify scripts need it; `--config-test` refuses a conf without it),
/// then one `vrrp_instance` per instance, in the shape `docs/egress-reference.md`
/// proved, with `notify` writing MASTER/BACKUP/FAULT to [`STATE_DIR`]/`<name>`.
///
/// Per the reference, each instance starts in `state BACKUP` (so the higher
/// priority holds the addresses once both nodes run) and preempts: keepalived
/// preempts by default, and the reference's VIP must follow the priority back
/// when node-1 returns, so no `nopreempt` line is written. `advert_int` is the
/// constant above. The `notify_*` commands are inline `sh -c` writes of the
/// state word into [`STATE_DIR`], not the reference's script paths: the scripts
/// there also rebuild policy routing, which belongs to the wiring issues, and
/// this issue's contract is only that the state reaches files the report reads.
///
/// Instances (and the addresses inside one) are sorted, so the same set always
/// renders the same text and a re-run never flaps the VIP. Instance names are
/// embedded verbatim: the proto only requires a non-empty name, and a name
/// keepalived's parser rejects fails `--config-test` before the conf moves into
/// place; a quote inside a name cannot break out of the `sh -c` string because
/// it is shell-escaped (the bytes the shell finally writes to are still the raw
/// name).
pub fn render_conf(instances: &[KeepalivedInstance]) -> String {
    let mut out = String::new();
    out.push_str("# Managed by nephos-node. Do not edit: rebuilt from the stored config.\n");
    // keepalived's global `script_security` defaults to false, and a conf with
    // a notify script but no script security fails `--config-test` with exit 6
    // (SECURITY VIOLATION) — the check `apply_conf` runs (#445). The hand-written
    // reference never hit this because it never ran `--config-test`; the agent's
    // gate is stricter than keepalived's own runtime behaviour, so the conf
    // enables script security rather than the check tolerating the violation.
    out.push_str("global_defs {\n");
    out.push_str("    enable_script_security\n");
    out.push_str("}\n");
    if !instances.is_empty() {
        out.push('\n');
    }
    let mut sorted: Vec<&KeepalivedInstance> = instances.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    for (index, instance) in sorted.into_iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        render_instance(&mut out, instance);
    }
    out
}

fn render_instance(out: &mut String, instance: &KeepalivedInstance) {
    out.push_str(&format!("vrrp_instance {} {{\n", instance.name));
    out.push_str("    state BACKUP\n");
    out.push_str(&format!("    interface {}\n", instance.interface));
    out.push_str(&format!(
        "    virtual_router_id {}\n",
        instance.virtual_router_id
    ));
    out.push_str(&format!("    priority {}\n", instance.priority));
    out.push_str(&format!("    advert_int {ADVERT_INT}\n"));
    out.push_str("    virtual_ipaddress {\n");
    let mut addresses: Vec<_> = instance.virtual_addresses.iter().collect();
    addresses.sort();
    for address in addresses {
        out.push_str(&format!("        {address}\n"));
    }
    out.push_str("    }\n");
    let name = sh_single_quoted(&instance.name);
    for (keyword, state) in [
        ("notify_master", "MASTER"),
        ("notify_backup", "BACKUP"),
        ("notify_fault", "FAULT"),
    ] {
        out.push_str(&format!(
            "    {keyword} \"/bin/sh -c 'printf {state} > {STATE_DIR}/{name}'\"\n"
        ));
    }
    out.push_str("}\n");
}

/// Escape `name` for the single-quoted `sh -c` string: a literal `'` cannot
/// appear inside `'…'`, so each one becomes the shell's `'\''` idiom. What the
/// shell finally sees — and the file path written — is still the raw name.
fn sh_single_quoted(name: &str) -> String {
    name.replace('\'', "'\\''")
}
