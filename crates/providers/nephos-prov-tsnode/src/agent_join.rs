//! Prepares the guest and hands a one-time key to Tailscale on stdin.

use pve_client::{AgentExec, PveClient};
use time::{Duration, OffsetDateTime};
use ts_client::TsClient;

use crate::{DEVICE_PENDING, TsnodeStatus};

pub(crate) const AGENT_PENDING: &str = "waiting for the Virtual Machine guest agent";
const INSTALL_PENDING: &str = "waiting for Tailscale installation in the Virtual Machine";
const PROBE: &str = r#"
state=$(tailscale status --peers=false --json </dev/null 2>/dev/null) || exit 75
printf '%s\n' "$state" | grep -Eq '^  "BackendState": "(NoState|Starting)",' && exit 75
printf '%s\n' "$state" | grep -q '^  "BackendState": "NeedsLogin",' || exit 42
"#;
const INSTALL: &str = r#"
if command -v cloud-init >/dev/null; then
    timeout 300 cloud-init status --wait </dev/null >/dev/null 2>&1
    [ "$?" -ne 124 ] || exit 75
fi
exec 9>/run/lock/nephos-tailscale-install
flock -w 310 9 || exit 75
if ! command -v tailscale >/dev/null; then
    url=https://tailscale.com/install.sh
    if command -v curl >/dev/null; then
        installer=$(curl --fail --silent --show-error --location --proto-redir =https --max-time 60 "$url") || exit 1
    else
        installer=$(wget --quiet --https-only --timeout=60 --output-document=- "$url") || exit 1
    fi
    timeout 300 sh -c "$installer" </dev/null 9>&- || exit 1
fi
"#;

pub(crate) async fn prepare(
    pve: &PveClient,
    vmid: u32,
    status: &mut TsnodeStatus,
) -> Result<Option<&'static str>, &'static str> {
    if pve.agent_ping(vmid).await.is_err() {
        return Ok(Some(AGENT_PENDING));
    }
    let Some(pid) = status.install_pid else {
        let script = format!("{INSTALL}\n{PROBE}");
        status.install_pid = Some(
            pve.agent_exec(vmid, &AgentExec::new(["sh", "-c", &script]))
                .await
                .map_err(|_| "cannot start Tailscale installation through the guest agent")?,
        );
        return Ok(Some(INSTALL_PENDING));
    };
    let Ok(result) = pve.agent_exec_status(vmid, pid).await else {
        status.install_pid = None;
        return Ok(Some(INSTALL_PENDING));
    };
    if !result.exited {
        return Ok(Some(INSTALL_PENDING));
    }
    status.install_pid = None;
    match result.exitcode {
        Some(0) => Ok(None),
        Some(75) => Ok(Some(INSTALL_PENDING)),
        Some(42) => {
            Err("the Virtual Machine already has a Tailscale identity or is not ready to enroll")
        }
        _ => Err("Tailscale installation in the Virtual Machine failed"),
    }
}

pub(crate) async fn dispatch(
    pve: &PveClient,
    vmid: u32,
    client: &TsClient,
    hostname: &str,
    tag: &str,
) -> Result<Option<u64>, &'static str> {
    let key = client
        .create_auth_key(tag)
        .await
        .map_err(|_| "cannot mint a Tailscale enrollment key")?;
    let now = OffsetDateTime::now_utc();
    if key.expires <= now || key.expires > now + Duration::hours(1) || key.key.is_empty() {
        return Err("Tailscale returned an unusable enrollment key");
    }
    let script = format!(
        "{PROBE}\nexec tailscale up --auth-key=file:/dev/stdin --hostname=\"$1\" --ssh=false --accept-dns=false --timeout=60s >/dev/null 2>&1"
    );
    let exec = AgentExec::new(["sh", "-c", &script, "nephos-tailscale", hostname]).input(key.key);
    // A lost exec response may mean the key is already in use. Discovery
    // remains authoritative and the reservation prevents another dispatch.
    Ok(pve.agent_exec(vmid, &exec).await.ok())
}

pub(crate) async fn observe_join(
    pve: &PveClient,
    vmid: u32,
    pid: Option<u64>,
) -> Result<Option<&'static str>, &'static str> {
    if let Some(pid) = pid
        && let Ok(result) = pve.agent_exec_status(vmid, pid).await
        && result.exited
        && result.exitcode != Some(0)
    {
        return Err("Tailscale enrollment failed in the Virtual Machine");
    }
    Ok(Some(DEVICE_PENDING))
}
