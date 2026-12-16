#!/usr/bin/env bash
# The end-to-end proof (#278): the real agent, not a hand-written setup, gives
# this lab internet. Builds nephos-node (release) on the runner, copies it and
# one DesiredHostConfig per node (ci/lab/fixtures/node-<n>.json, the lab values
# of docs/egress-reference.md) to both nodes, and applies each with
# `apply-file` — twice, because the second run must print exactly "nothing to
# change" (apply_file.rs's text for an all-in-place config), which proves the
# agent idempotent (ARC-03) before anything judges the result. Everything
# egress-related — forwarding, the VRF route, the nft table, keepalived — is
# the agent's to apply; this script prepares only what the agent does not own:
# the keepalived/nftables packages, the same prerequisite shape vpc.sh covers
# for FRR. After the apply it also directly exercises the #490 pref-850
# gateway-ARP exemption (section 3, issue #515) — the fresh-cache check the
# hand-written path used to prove — so the script is more than package prep +
# an idempotency proof. check-egress.sh then judges the four assertions,
# unchanged. Runs after vpc.sh on a lab that has NOT been set up by hand;
# never touches a real host — see ci/lab/README.md.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

SECONDS=0

fail() {
  log "ERROR: $*"
  exit 1
}

lab_scp() { # lab_scp <1|2> <local file> <remote path>
  local node=$1 port
  case "$node" in
    1) port="$LAB_SSH_PORT_1" ;;
    2) port="$LAB_SSH_PORT_2" ;;
    *)
      log "ERROR: lab node must be 1 or 2, got '$node'"
      return 1
      ;;
  esac
  sshpass -p "$PVE_ROOT_PASSWORD" scp -P "$port" \
    -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
    "$2" "root@127.0.0.1:$3"
}

# --- 0. The packages the agent's own commands need but do not install (its
# keepalived plane runs `keepalived --config-test`; the egress plane runs
# `nft`). Prerequisite only — nothing here configures egress. ---
for n in 1 2; do
  log "node-$n: installing keepalived (and nftables, if the base image lacks it)"
  lab_ssh "$n" bash -s <<'REMOTE'
set -euo pipefail
need=0
dpkg -s keepalived >/dev/null 2>&1 || need=1
dpkg -s nftables >/dev/null 2>&1 || need=1
if [ "$need" = 1 ]; then
  # The enterprise repository answers 401 without a subscription; the Debian
  # ones are enough (same as egress.sh's install).
  apt-get update -q || true
  pkgs=()
  dpkg -s keepalived >/dev/null 2>&1 || pkgs+=(keepalived)
  dpkg -s nftables >/dev/null 2>&1 || pkgs+=(nftables)
  DEBIAN_FRONTEND=noninteractive apt-get install -y -q "${pkgs[@]}"
fi
REMOTE
done

# --- 1. Build the agent on the runner (rust-toolchain.toml pins the toolchain;
# rustup honours it) and copy it, with one config per node, to both nodes. ---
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
  lab_ssh "$n" install -d /usr/local/sbin /etc/nephos
  lab_scp "$n" "$BIN" /usr/local/sbin/nephos-node
  lab_scp "$n" "$ROOT/ci/lab/fixtures/node-$n.json" "/etc/nephos/node-$n.json"
  lab_ssh "$n" chmod +x /usr/local/sbin/nephos-node
  # The keepalived notify scripts — the plane writes them as files under
  # /usr/local/sbin (#496) — exec '/usr/local/bin/nephos-node keepalived-pairs'
  # (the deployed layout, docs/dev-decisions.md), so the binary must be there
  # too, not only at the /usr/local/sbin path apply-file is invoked from.
  # Without it the MASTER/BACKUP/FAULT hooks silently fail and the egress
  # policy (pref-900 lookup, table 98) never installs after the election.
  lab_ssh "$n" 'ln -sf /usr/local/sbin/nephos-node /usr/local/bin/nephos-node'
done

# --- 2. Apply, twice per node. The first run must exit 0 (apply-file prints
# the sections it changed); the second must print exactly "nothing to change"
# — the real text of apply_file.rs when no section differed and none failed.
# A second run that changes anything is a failed idempotency proof, not a
# pass: the check below matches the agent's actual output, so it can fail. ---
for n in 1 2; do
  log "node-$n: nephos-node apply-file (first run)"
  if ! lab_ssh "$n" /usr/local/sbin/nephos-node apply-file "/etc/nephos/node-$n.json"; then
    fail "node-$n: the first apply-file failed (its output is above)"
  fi
  log "node-$n: nephos-node apply-file (second run — must change nothing)"
  second="$(lab_ssh "$n" /usr/local/sbin/nephos-node apply-file "/etc/nephos/node-$n.json")" ||
    fail "node-$n: the second apply-file failed (its output is above)"
  if [ "$second" != "nothing to change" ]; then
    fail "node-$n: the second apply-file was not idempotent; it printed: '$second'"
  fi
  log "node-$n: idempotent — the second run printed 'nothing to change'"
done

# --- 3. The #490 pref-850 gateway-ARP exemption, directly (issue #515). The
# hand-written path (ci/lab/egress.sh) proved it with this fresh-cache check;
# the agent path dropped it, so it is restored here: the exemption is what lets
# the nodes answer the anycast gateway's ARP under the full egress policy.
# Flush the neighbour cache INSIDE the container — flushing the node's table
# proves nothing, the gateway is an anycast address local to each node — then
# provoke ARP and wait for the neighbour to reach REACHABLE (the gw_resolves +
# wait_for shape #355's gateway gate uses, not egress.sh's fixed 10x1s loop).
# The ping result is NOT the signal: under the full policy the node answers
# the gateway's ARP but not its ICMP echo (#461), so gating on the ping would
# be a false negative. ---
GATEWAY=172.16.4.1 # the VPC anycast gateway (the value vpc.sh/check-egress.sh use)
CT_ID=10100        # the test container, on node-2 (vpc.sh)

# Fresh neighbour cache so the resolution is provably fresh (#490).
lab_ssh 2 pct exec "$CT_ID" -- ip neigh flush dev eth0 >/dev/null 2>&1 || true
gw_resolves() {
  # Provoke a fresh ARP exchange; the ping result is deliberately ignored.
  lab_ssh 2 pct exec "$CT_ID" -- ping -c1 -W2 "$GATEWAY" >/dev/null 2>&1 || true
  lab_ssh 2 pct exec "$CT_ID" -- ip neigh show "$GATEWAY" 2>/dev/null |
    grep -q REACHABLE
}
if ! wait_for "container $CT_ID resolving the gateway $GATEWAY (fresh cache, agent-applied policy)" 120 gw_resolves; then
  log "diagnostics: container $CT_ID neighbour table"
  lab_ssh 2 pct exec "$CT_ID" -- ip neigh show 2>&1 || true
  fail "container $CT_ID did not resolve the gateway $GATEWAY with a fresh neighbour cache under the agent-applied policy — the #490 pref-850 gateway-ARP exemption is not working"
fi
log "gateway-ARP check passed: container $CT_ID resolved $GATEWAY with a fresh neighbour cache under the agent-applied policy (#490 pref-850 exemption works)"

log "agent egress applied on both nodes (${SECONDS} s); check-egress.sh judges the four assertions next"
