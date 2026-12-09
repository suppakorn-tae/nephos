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