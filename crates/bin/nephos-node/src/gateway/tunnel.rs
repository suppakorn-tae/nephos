//! Reconcile the gateway's cloudflared service without exposing its token in argv.

use nephos_proto::TunnelConfig;

use super::{GatewayError, Pct, exec};

const CHECK_PRESENT: &str = r#"test "$(stat -c %u:%a /etc/nephos)" = 0:700 && test -f /etc/nephos/cloudflared-token && test "$(stat -c %u:%a /etc/nephos/cloudflared-token)" = 0:600 && cmp -s /etc/nephos/cloudflared-token - && systemctl is-enabled --quiet nephos-cloudflared.service && systemctl is-active --quiet nephos-cloudflared.service && test -f /etc/systemd/system/nephos-cloudflared.service"#;
const CHECK_ABSENT: &str = r#"test ! -e /etc/nephos/cloudflared-token && test ! -e /etc/nephos/.cloudflared-token.tmp && ! systemctl is-active --quiet nephos-cloudflared.service && ! systemctl is-enabled --quiet nephos-cloudflared.service"#;
const START: &str = r#"set -eu
if systemctl is-active --quiet nephos-cloudflared.service; then systemctl stop nephos-cloudflared.service; fi
install -d -m 700 /etc/nephos
test "$(stat -c %u:%a /etc/nephos)" = 0:700
umask 077
rm -f /etc/nephos/.cloudflared-token.tmp
# Exclusive creation rejects symlinks, and fsync completes before the rename.
trap 'rm -f /etc/nephos/.cloudflared-token.tmp' EXIT
dd of=/etc/nephos/.cloudflared-token.tmp conv=excl,fsync status=none
mv -fT /etc/nephos/.cloudflared-token.tmp /etc/nephos/cloudflared-token
if ! test "$(stat -c %u:%a /etc/nephos/cloudflared-token)" = 0:600; then
    rm -f /etc/nephos/cloudflared-token
    exit 1
fi
cat > /etc/systemd/system/nephos-cloudflared.service <<'UNIT'
[Unit]
Description=Nephos Cloudflare tunnel
After=network-online.target
Wants=network-online.target
[Service]
ExecStart=/usr/bin/cloudflared tunnel run --token-file /etc/nephos/cloudflared-token
Restart=on-failure
[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable nephos-cloudflared.service
systemctl start nephos-cloudflared.service"#;
const STOP: &str = r#"set -eu
if systemctl is-active --quiet nephos-cloudflared.service; then systemctl stop nephos-cloudflared.service; fi
if systemctl is-enabled --quiet nephos-cloudflared.service; then systemctl disable nephos-cloudflared.service; fi
rm -f /etc/nephos/cloudflared-token /etc/nephos/.cloudflared-token.tmp"#;

pub(super) fn in_place(
    pct: &dyn Pct,
    vmid: u32,
    tunnel: Option<&TunnelConfig>,
) -> Result<bool, GatewayError> {
    let (script, stdin) = match tunnel {
        Some(tunnel) => (CHECK_PRESENT, Some(tunnel.token.expose().as_bytes())),
        None => (CHECK_ABSENT, None),
    };
    Ok(exec(pct, vmid, &["sh", "-c", script], stdin)?.success)
}

pub(super) fn apply(
    pct: &dyn Pct,
    vmid: u32,
    tunnel: Option<&TunnelConfig>,
) -> Result<bool, GatewayError> {
    if in_place(pct, vmid, tunnel)? {
        return Ok(false);
    }
    let (script, stdin) = match tunnel {
        Some(tunnel) => (START, Some(tunnel.token.expose().as_bytes())),
        None => (STOP, None),
    };
    let out = exec(pct, vmid, &["sh", "-c", script], stdin)?;
    if !out.success {
        return Err(GatewayError::Failed {
            vmid,
            step: "reconcile cloudflared",
            stderr: "service reconciliation failed".to_owned(),
        });
    }
    Ok(true)
}

#[cfg(test)]
#[path = "tunnel_tests.rs"]
mod tests;
