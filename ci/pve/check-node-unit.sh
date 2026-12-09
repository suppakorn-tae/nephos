#!/usr/bin/env bash
# Smoke test: prove the nephos-node [Service] sandbox properties still let pct/LXC work.
#
# Copies the sandbox properties of deploy/nephos-node.service into a
# `systemd-run --wait --pipe --collect -p <prop>=<value>` call on the nested Proxmox host
# (via the pve_ssh helper from lib.sh). The commands to run travel as the unit's argv
# (quoted for the remote shell), not via stdin. Inside the sandbox it runs pct list,
# nft list ruleset, ip route show table all and, when a container exists,
# pct exec <ctid> -- true. Exits non-zero if any command fails.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

UNIT="$(cd "$PVE_CI_DIR/../.." && pwd)/deploy/nephos-node.service"
[ -f "$UNIT" ] || { log "ERROR: unit not found at $UNIT"; exit 1; }

# The unit's [Service] sandbox/protection properties: every Key=Value in [Service]
# except the lifecycle and identity keys systemd-run must handle itself. Stays in sync
# with the unit: options added or dropped there are picked up here automatically.
mapfile -t SANDBOX_PROPS < <(awk '
  /^\[Service\]$/ { insvc = 1; next }
  /^\[/ { insvc = 0 }
  insvc && /^[A-Za-z][A-Za-z0-9_-]*=/ { print }
' "$UNIT" | grep -Ev '^(Type|ExecStart|Environment|Restart|RestartSec|User|StateDirectory|StateDirectoryMode)=') || true
[ "${#SANDBOX_PROPS[@]}" -gt 0 ] || { log "ERROR: no sandbox properties found in $UNIT"; exit 1; }

# The commands to run inside the sandbox; the last line is the completion marker the
# outer script checks for, so a unit that never runs the script cannot pass silently.
INNER_SCRIPT="$(cat <<'INNER'
set -e
echo "== pct list =="
pct list
echo "== nft list ruleset =="
nft list ruleset
echo "== ip route show table all =="
ip route show table all
echo "== pct exec (container) =="
CTID="$(pct list | awk 'NR>1 && $3=="running" {print $1; exit}')"
if [ -n "$CTID" ]; then
  pct exec "$CTID" -- true
  echo "pct exec $CTID -- true: ok"
else
  echo "SKIP: no running LXC container in the nested setup; skipping pct exec"
fi
echo SMOKE-DONE
INNER
)"

# Build the systemd-run invocation, %-quoted so spaced and multi-line values survive
# the ssh round trip: pve_ssh sends the string to the remote shell, which re-parses it.
CMD=(systemd-run --wait --pipe --collect)
for p in "${SANDBOX_PROPS[@]}"; do CMD+=(-p "$p"); done
CMD+=(/bin/bash -c "$INNER_SCRIPT")
REMOTE_CMD="$(printf ' %q' "${CMD[@]}")"
REMOTE_CMD="${REMOTE_CMD# }"

log "Running unit sandbox properties on nested PVE via systemd-run"
OUT="$(pve_ssh "$REMOTE_CMD")" || {
  log "ERROR: sandbox smoke check failed on the nested PVE"
  printf '%s\n' "$OUT"
  exit 1
}
printf '%s\n' "$OUT"
grep -qx SMOKE-DONE <<<"$OUT" || { log "ERROR: smoke script did not run to completion"; exit 1; }
log "sandbox smoke check passed"
# --- #257: dnsmasq install into a stock Debian gateway, from the host ---
# Creates a Debian 13 CT on the nested PVE and runs the agent's install mechanism
# (crates/bin/nephos-node/src/gateway/install.rs) inside the unit's sandbox: the
# dpkg-query check, lxc-info for the container's init PID, apt-get --download-only
# resolving against the container's dpkg status, pct push, dpkg -i and
# systemctl enable --now. The nested PVE ships without a CT template, so this
# SKIPs unless one exists.
GATEWAY_CHECK_VMID=19010

gateway_install_check() {
  local template
  template="$(pve_ssh "pveam list local 2>/dev/null" \
    | grep -Eo 'local:vztmpl/debian[^ ]*(trixie|-13)[^ ]*\.tar\.(zst|gz)' \
    | head -n1 || true)"
  if [ -z "$template" ]; then
    echo SKIP
    log "SKIP: no Debian 13 CT template on the nested PVE; gateway install check skipped"
    return 0
  fi

  log "Creating Debian 13 CT $GATEWAY_CHECK_VMID from $template"
  trap 'pve_ssh "pct destroy $GATEWAY_CHECK_VMID --purge 1" >/dev/null 2>&1 || true' EXIT
  pve_ssh "pct create $GATEWAY_CHECK_VMID $template --hostname gw-install-check \
--memory 512 --cores 1 --rootfs local-lvm:2 --net0 name=eth0,bridge=vmbr0 \
--unprivileged 1 --tags nephos-managed"
  pve_ssh "pct start $GATEWAY_CHECK_VMID"
  local ready=0 i
  for i in $(seq 1 30); do
    if pve_ssh "pct exec $GATEWAY_CHECK_VMID -- true" >/dev/null 2>&1; then
      ready=1
      break
    fi
    sleep 2
  done
  if [ "$ready" != 1 ]; then
    log "ERROR: CT $GATEWAY_CHECK_VMID never became usable"
    return 1
  fi

  # The install sequence the agent runs, inside the unit's sandbox; $1 is the CTID.
  local inner
  inner="$(cat <<'INNER'
set -e
CTID="$1"
DIR="/var/lib/nephos-node/pkgs-$CTID"
rm -rf "$DIR"
mkdir -p "$DIR"
if pct exec "$CTID" -- dpkg-query -W -f='${Status}' dnsmasq | grep -q 'install ok installed'; then
  echo 'dnsmasq unexpectedly present in the stock gateway'
  exit 1
fi
PID="$(lxc-info -n "$CTID" -p -H)"
apt-get install --download-only -y --no-install-recommends \
  -o Dir::State::status="/proc/$PID/root/var/lib/dpkg/status" \
  -o Dir::Cache::archives="$DIR" dnsmasq
for deb in "$DIR"/*.deb; do
  pct push "$CTID" "$deb" "/tmp/$(basename "$deb")"
done
pct exec "$CTID" -- sh -c 'dpkg -i /tmp/*.deb'
pct exec "$CTID" -- sh -c 'rm -f /tmp/*.deb'
rm -rf "$DIR"
pct exec "$CTID" -- systemctl enable --now dnsmasq
pct exec "$CTID" -- dpkg-query -W -f='${Status}' dnsmasq | grep -q 'install ok installed'
pct exec "$CTID" -- systemctl is-active dnsmasq
echo INSTALL-DONE
INNER
)"
  local cmd=() remote out
  cmd=(systemd-run --wait --pipe --collect)
  for p in "${SANDBOX_PROPS[@]}"; do cmd+=(-p "$p"); done
  cmd+=(/bin/bash -c "$inner" _ "$GATEWAY_CHECK_VMID")
  remote="$(printf ' %q' "${cmd[@]}")"
  remote="${remote# }"
  log "Running the gateway install inside the unit sandbox on the nested PVE"
  out="$(pve_ssh "$remote")" || {
    log "ERROR: gateway install check failed on the nested PVE"
    printf '%s\n' "$out"
    return 1
  }
  printf '%s\n' "$out"
  grep -qx INSTALL-DONE <<<"$out" || {
    log "ERROR: install script did not run to completion"
    return 1
  }
  log "gateway install check passed"
}

gateway_install_check
