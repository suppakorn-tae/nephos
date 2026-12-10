//! Pure rendering of the whole `keepalived.conf`: one `vrrp_instance` per
//! [`KeepalivedInstance`], in the shape `docs/egress-reference.md` proved,
//! with `notify` lines referencing the script files [`notify`](super::notify)
//! writes — they carry the egress policy route (#486) in their bodies.

use nephos_proto::KeepalivedInstance;

use super::notify;

/// Where keepalived reads its configuration.
pub const CONF_PATH: &str = "/etc/keepalived/keepalived.conf";

/// The header line every file the plane writes carries: these are machine
/// owned, and a hand edit would be overwritten by the next apply.
pub(crate) const MANAGED: &str =
    "Managed by nephos-node. Do not edit: rebuilt from the stored config.";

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
/// Every `notify` line references the script file [`notify`](super::notify)
/// writes for that event, by full path, and names `root` as the per-line user
/// (the third token). The file form is what keeps the scripts running:
/// keepalived 2.3.3 under `enable_script_security` validates a script's path
/// — every component a directory, the file root-owned and not group/world-
/// writable — and silently inhibits anything that fails, which is what the
/// inline `/bin/sh -c '…'` form tripped on in lab run 48477563441 (`/bin` is
/// a symlink on Debian). A real root-owned 0755 file with a `#!/bin/sh`
/// shebang passes every check. The per-line `root` is mandatory: with script
/// security on, a line without the user token runs as `keepalived_script`,
/// which can write neither [`STATE_DIR`] (root-owned, created by the agent)
/// nor run `ip rule`/`ip route`.
///
/// The conf text depends only on the instances: the egress policy route
/// (#486) rides in the script bodies [`notify::render_scripts`] renders from
/// the derived [`EgressPolicy`](super::policy::EgressPolicy), so a config
/// that changes only the egress sections rewrites the scripts, not the conf.
///
/// Per the reference, each instance starts in `state BACKUP` (so the higher
/// priority holds the addresses once both nodes run) and preempts: keepalived
/// preempts by default, and the reference's VIP must follow the priority back
/// when node-1 returns, so no `nopreempt` line is written. `advert_int` is the
/// constant above.
///
/// Instances (and the addresses inside one) are sorted, so the same set always
/// renders the same text and a re-run never flaps the VIP. Instance names and
/// device names are embedded verbatim: the proto only requires non-empty
/// values, and a value keepalived's parser rejects fails `--config-test`
/// before the conf moves into place. The same name becomes a script file name
/// through [`notify`](super::notify)'s escaping, which can never let it steer
/// the plane's write outside the script directory.
pub fn render_conf(instances: &[KeepalivedInstance]) -> String {
    let mut out = String::new();
    out.push_str(&format!("# {MANAGED}\n"));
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
    // The notify lines reference the script files the plane writes (#496), by
    // full path and with the per-line `root` user; their bodies are rendered
    // by `notify::render_scripts`. The conf never inlines a command: the
    // inline `/bin/sh -c '…'` form is what keepalived 2.3.3 inhibited under
    // `enable_script_security` in lab run 48477563441.
    for (keyword, state) in notify::EVENTS {
        out.push_str(&format!(
            "    {keyword} \"{}\" root\n",
            notify::script_path(&instance.name, state)
        ));
    }
    out.push_str("}\n");
}

/// Escape `name` as a single-quoted shell word: a literal `'` cannot appear
/// inside `'…'`, so each one becomes the shell's `'\''` idiom. The notify
/// script bodies embed the escaped name (the state-file path) and the policy
/// commands embed it (the device name); the bytes the shell finally runs — or
/// writes to a file — are still the raw value.
pub(crate) fn sh_single_quoted(name: &str) -> String {
    name.replace('\'', "'\\''")
}
