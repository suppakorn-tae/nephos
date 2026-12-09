#!/usr/bin/env bash
# arp-bisect3.sh — round 3 for issue #461: verify the H2 fix candidate on the
# lab. Round 2 (ci/lab/arp-bisect2.sh) pinned the mechanism: rule
# "900: from 172.16.4.0/24 lookup 98" matches the ARP request's SENDER (the
# container), so the kernel's locality check for the ARP target (the gateway
# 172.16.4.1) enters table 98 before the local table, where table 98's
# 172.16.4.0/24 route matches first and returns non-local — the gateway never
# answers its own ARP. The device shape is irrelevant (vrf_labz and labv both
# suppress); the VRF local table is not the problem.
#
# Fix candidate: ip rule add pref 850 to 172.16.4.1 lookup local — a narrower
# rule before 900 that sends the gateway IP's lookups to the local table, so
# the locality check hits `local 172.16.4.1 dev labv` before rule 900 is
# reached. This script verifies, from the full MASTER state:
#   M0  baseline — full MASTER, clean cache — must FAIL (the known state);
#       also shows CT 10101's internet egress is DOWN without the fix, so the
#       M6 egress result is meaningful
#   M6  candidate — add the pref-850 rule, clean cache — must RESOLVE
#   +   route-get must show `local 172.16.4.1`
#   +   egress must stay intact (CT 10101 pings 203.0.113.1 — traffic that
#       does NOT match `to 172.16.4.1` still follows rule 900 -> table 98)
#   +   container-to-container must work both ways (10101 <-> 10100)
#   -   teardown: remove the pref-850 rule, verify the full state is back,
#       and the failure must return
# Nested lab only.
set -euo pipefail
. "$(dirname "$0")/lib.sh"

fail() {
  log "ERROR: $*"
  exit 1
}

GATEWAY=172.16.4.1
CT_ID=10101           # node-1's container — the H2 victim
CT_ID_B=10100         # node-2's container
EGRESS_IP=203.0.113.1 # "the internet" — /32 on the router netns lo (net.sh)

# --- Preconditions: the lab must be in the known-failing state -----------------
ct_state="$(lab_ssh 1 pct status "$CT_ID" 2>/dev/null || true)"
if [[ "$ct_state" != *running* ]]; then
  fail "container $CT_ID is not running on node-1 ($ct_state) — the MTU step must run (and create it) first"
fi
rules="$(lab_ssh 1 ip rule show 2>/dev/null || true)"
if ! printf '%s\n' "$rules" | grep -qE "^900:"; then
  fail "node-1 has no ip rule pref 900 — the egress MASTER state is not in place"
fi

# --- Helpers --------------------------------------------------------------------
# ping_retry <node> <ct-id> <ip> <tries> — ping from inside a container, with
# retries (the first attempt can lose the ARP warm-up), like check-egress.sh.
ping_retry() {
  local node=$1 ct=$2 ip=$3 tries=$4 i
  for ((i = 1; i <= tries; i++)); do
    if lab_ssh "$node" pct exec "$ct" -- ping -c3 -W2 "$ip" >/dev/null 2>&1; then
      return 0
    fi
    sleep 2
  done
  return 1
}

# retest <label> — the bisect-2 primitive: flush the container's neighbour
# (fresh ARP every time), print how the kernel resolves the gateway for a VPC
# source arriving on labv, capture the wire, ping the gateway, and print the
# container's neighbour state. Returns 0 when the gateway answers.
retest() {
  local label=$1 out
  log "bisect3: retest — $label (neighbour cache flushed first)"
  out="$(lab_ssh 1 bash -s <<'REMOTE' || true
set -u
pct exec 10101 -- ip neigh flush dev eth0
echo "--- ip route get 172.16.4.1 from 172.16.4.11 iif labv ---"
ip route get 172.16.4.1 from 172.16.4.11 iif labv 2>&1 || true
tcpdump -eni labv arp or icmp > /tmp/bisect3-cap.txt 2>&1 &
cap=$!
sleep 1
if pct exec 10101 -- ping -c2 -W2 172.16.4.1 >/dev/null 2>&1; then
  echo RETEST_OK
else
  echo RETEST_FAIL
fi
echo "--- container neighbour state for 172.16.4.1 ---"
pct exec 10101 -- ip neigh show 172.16.4.1 2>&1 || true
sleep 1
kill "$cap" 2>/dev/null || true
wait "$cap" 2>/dev/null || true
echo "--- wire (labv) during retest ---"
cat /tmp/bisect3-cap.txt
REMOTE
)"
  printf '%s\n' "$out"
  if [ -z "$out" ]; then
    log "bisect3: ERROR — the retest produced no output (ssh failure?)"
    return 2
  fi
  case "$out" in
    *RETEST_OK*) return 0 ;;
    *) return 1 ;;
  esac
}

verdicts=()
record() { verdicts+=("- $1: $2"); }

# --- M0: baseline — full MASTER state -------------------------------------------
log "bisect3: M0 baseline — full MASTER state (rule 900 + table 98 + VIP + keepalived)"
if retest "M0 baseline, full MASTER state"; then
  log "bisect3: the gateway ANSWERS with the full MASTER state — the bug did not reproduce; nothing to verify"
  exit 0
fi
record "M0 baseline (full MASTER state)" "gateway ARP FAILS (as expected)"

log "bisect3: M0 egress — CT 10101 pings $EGRESS_IP without the fix (expected DOWN)"
if ping_retry 1 "$CT_ID" "$EGRESS_IP" 2; then
  record "M0 egress (no fix)" "UNEXPECTEDLY UP — the egress check is not meaningful; continuing anyway"
else
  record "M0 egress (no fix)" "DOWN (as expected — no ARP, no egress)"
fi

# --- M6: the fix candidate -------------------------------------------------------
log "bisect3: M6 — add the fix candidate 'ip rule add pref 850 to 172.16.4.1 lookup local'"
lab_ssh 1 ip rule add pref 850 to 172.16.4.1 lookup local
sleep 3
log "bisect3: rule table in the M6 state"
lab_ssh 1 ip rule show || true
if retest "M6 candidate: pref-850 local-table exemption for the gateway IP"; then
  record "M6 gateway ARP (pref-850 to 172.16.4.1 lookup local)" "RESOLVES — the gateway answers its own ARP with the candidate in place"
else
  record "M6 gateway ARP (pref-850 to 172.16.4.1 lookup local)" "STILL FAILING — the candidate does NOT fix the suppression"
fi

log "bisect3: M6 egress — CT 10101 pings $EGRESS_IP through table 98's default (the exemption must not break it)"
if ping_retry 1 "$CT_ID" "$EGRESS_IP" 3; then
  record "M6 egress (CT 10101 -> $EGRESS_IP)" "UP — traffic that does not match 'to 172.16.4.1' still egresses via rule 900 -> table 98"
else
  record "M6 egress (CT 10101 -> $EGRESS_IP)" "DOWN — the exemption broke egress (or egress was already broken)"
fi

log "bisect3: M6 container-to-container — 10101 -> 172.16.4.10 and 10100 -> 172.16.4.11"
if ping_retry 1 "$CT_ID" 172.16.4.10 3; then
  record "M6 CT 10101 -> CT 10100 (172.16.4.10)" "UP"
else
  record "M6 CT 10101 -> CT 10100 (172.16.4.10)" "DOWN"
fi
if ping_retry 2 "$CT_ID_B" 172.16.4.11 3; then
  record "M6 CT 10100 -> CT 10101 (172.16.4.11)" "UP"
else
  record "M6 CT 10100 -> CT 10101 (172.16.4.11)" "DOWN"
fi

# --- Teardown: remove the candidate, verify the full state, failure returns ------
log "bisect3: teardown — remove the pref-850 rule and verify the full MASTER state"
lab_ssh 1 ip rule del pref 850
sleep 3
final_rules="$(lab_ssh 1 ip rule show 2>/dev/null || true)"
if ! printf '%s\n' "$final_rules" | grep -qE "^900:"; then
  fail "teardown: rule 900 missing after restore"
fi
if printf '%s\n' "$final_rules" | grep -qE "^850:"; then
  fail "teardown: the pref-850 candidate rule is still present"
fi
final_t98="$(lab_ssh 1 ip route show table 98 2>/dev/null || true)"
if ! printf '%s\n' "$final_t98" | grep -q "dev vrf_labz"; then
  fail "teardown: table 98 lost the vrf_labz route ($final_t98)"
fi
if ! printf '%s\n' "$final_t98" | grep -q "default via 198.51.100.1"; then
  fail "teardown: table 98 lost the default route"
fi
addr="$(lab_ssh 1 ip -4 -br addr show dev vmbr1.98 2>/dev/null || true)"
if ! printf '%s\n' "$addr" | grep -q 198.51.100.10; then
  fail "teardown: node-1 lost the VIP"
fi
log "bisect3: teardown verified — rule 900 + table 98 + VIP all back in place"

if retest "teardown: full MASTER state restored (candidate removed)"; then
  fail "bisect3: the gateway ANSWERS after removing the candidate — the results are unreliable"
fi
record "teardown (candidate removed)" "gateway ARP FAILS again (as expected)"

log "bisect3: SUMMARY"
for v in "${verdicts[@]}"; do
  log "  $v"
done
log "bisect3: done — the retest route-get and wire captures are in this step's log"