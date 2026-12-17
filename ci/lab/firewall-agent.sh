#!/usr/bin/env bash
# The real VPC firewall provider step of the lab (#726), called by firewall.sh: builds
# nephos-node and applies ci/lab/fixtures/firewall-node-<n>.json twice per node. Never
# touches a real host; see ci/lab/README.md.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

fail() {
  log "ERROR: $*"
  exit 1
}

# --- 7. The real VPC firewall provider (#726): build nephos-node (release) on the
# runner, copy it and one DesiredHostConfig per node (ci/lab/fixtures/firewall-node-<n>.json:
# the egress sections of node-<n>.json plus vpc_firewalls for both VPCs with the
# FW-01 defaults — no inbound rules, outbound allow) and apply each TWICE; the second
# run must print exactly "nothing to change" (ARC-03, as agent-egress.sh proves).
# The agent owns the 'ip nephos_vpc' table; the later nat.sh fixtures carry the same
# vpc_firewalls so its full apply keeps the table.
lab_scp() { # lab_scp <1|2> <local file> <remote path>
  local node=$1 port
  case "$node" in
    1) port="$LAB_SSH_PORT_1" ;;
    2) port="$LAB_SSH_PORT_2" ;;
    *) fail "lab node must be 1 or 2, got '$node'" ;;
  esac
  sshpass -p "$PVE_ROOT_PASSWORD" scp -P "$port" \
    -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
    "$2" "root@127.0.0.1:$3"
}
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
if ! command -v cargo >/dev/null 2>&1; then
  log "cargo is not on the runner; installing rustup"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi
log "building nephos-node (release)"
(cd "$ROOT" && cargo build -p nephos-node --release)
BIN="$ROOT/target/release/nephos-node"
[ -x "$BIN" ] || fail "the build produced no $BIN"

for n in 1 2; do
  lab_ssh "$n" install -d /usr/local/sbin /usr/local/bin /etc/nephos
  lab_scp "$n" "$BIN" /usr/local/sbin/nephos-node
  lab_ssh "$n" chmod +x /usr/local/sbin/nephos-node
  lab_ssh "$n" 'ln -sf /usr/local/sbin/nephos-node /usr/local/bin/nephos-node'
  lab_scp "$n" "$ROOT/ci/lab/fixtures/firewall-node-$n.json" "/etc/nephos/firewall-node-$n.json"
  log "node-$n: nephos-node apply-file (first run)"
  if ! lab_ssh "$n" /usr/local/sbin/nephos-node apply-file "/etc/nephos/firewall-node-$n.json"; then
    fail "node-$n: the first apply-file failed (its output is above)"
  fi
  log "node-$n: nephos-node apply-file (second run — must change nothing)"
  second="$(lab_ssh "$n" /usr/local/sbin/nephos-node apply-file "/etc/nephos/firewall-node-$n.json")" ||
    fail "node-$n: the second apply-file failed (its output is above)"
  if [ "$second" != "nothing to change" ]; then
    fail "node-$n: the second apply-file was not idempotent; it printed: '$second'"
  fi
  log "node-$n: idempotent — the second run printed 'nothing to change'"
  lab_ssh "$n" nft list table ip nephos_vpc >/dev/null ||
    fail "node-$n: the agent applied the config but 'nft list table ip nephos_vpc' fails"
done
