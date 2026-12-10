//! Pure rendering of the whole `keepalived.conf`: one `vrrp_instance` per
//! [`KeepalivedInstance`], in the shape `docs/egress-reference.md` proved,
//! with the egress policy route (#486) embedded in the notify scripts.

use nephos_proto::KeepalivedInstance;

use super::policy::EgressPolicy;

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
/// The MASTER and BACKUP scripts also install and tear down the egress policy
/// route (#486): the [`EgressPolicy`] derived from the config becomes the `ip`
/// commands after the state write, so the VIP and the egress path move
/// together. Every `notify` line names `root` as its user (the third token):
/// with `enable_script_security` on, keepalived runs a script as the user named
/// on its line, and without the token the scripts would run as
/// `keepalived_script` — which cannot write [`STATE_DIR`] (root-owned, created
/// by the agent) nor run `ip rule`/`ip route`. `/bin/sh` itself passes the
/// security check (root-owned 0755), so naming `root` keeps the check happy.
///
/// Per the reference, each instance starts in `state BACKUP` (so the higher
/// priority holds the addresses once both nodes run) and preempts: keepalived
/// preempts by default, and the reference's VIP must follow the priority back
/// when node-1 returns, so no `nopreempt` line is written. `advert_int` is the
/// constant above. The `notify_*` commands are inline `sh -c` strings, not the
/// reference's script paths: one line per state keeps the conf self-contained
/// and `--config-test`-checked.
///
/// Instances (and the addresses inside one) are sorted, so the same set always
/// renders the same text and a re-run never flaps the VIP. Instance names and
/// device names are embedded verbatim: the proto only requires non-empty
/// values, and a value keepalived's parser rejects fails `--config-test`
/// before the conf moves into place; a quote inside one cannot break out of
/// the `sh -c` string because it is shell-escaped (the bytes the shell finally
/// runs — or writes to a file — are still the raw value).
pub fn render_conf(instances: &[KeepalivedInstance], policy: &EgressPolicy) -> String {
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
        render_instance(&mut out, instance, policy);
    }
    out
}

fn render_instance(out: &mut String, instance: &KeepalivedInstance, policy: &EgressPolicy) {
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
    let state_file = format!("{STATE_DIR}/{name}");
    // The state write comes first so the report sees the state even when a
    // later policy command fails; the policy commands then follow in order
    // (#486). `notify_fault` carries no policy commands: a faulted instance
    // neither installs nor tears anything down.
    for (keyword, state, commands) in [
        ("notify_master", "MASTER", policy.master_commands()),
        ("notify_backup", "BACKUP", policy.backup_commands()),
        ("notify_fault", "FAULT", Vec::new()),
    ] {
        let mut script = format!("printf {state} > {state_file}");
        for command in commands {
            script.push_str("; ");
            script.push_str(&command);
        }
        out.push_str(&format!("    {keyword} \"/bin/sh -c '{script}'\" root\n"));
    }
    out.push_str("}\n");
}

/// Escape `name` for the single-quoted `sh -c` string: a literal `'` cannot
/// appear inside `'…'`, so each one becomes the shell's `'\''` idiom. What the
/// shell finally sees — and the file path written, or the device name handed
/// to `ip` — is still the raw value.
pub(crate) fn sh_single_quoted(name: &str) -> String {
    name.replace('\'', "'\\''")
}
