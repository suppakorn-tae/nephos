#!/usr/bin/env bash
# arp-bisect2.sh — follow-up to ci/lab/arp-bisect.sh for issue #461. Bisect 1
# pinned the ARP-reply suppression to `ip rule pref 900 from 172.16.4.0/24
# lookup 98` on the egress MASTER node (removing the rule made the gateway
# answer the container's ARP; the VIP/keepalived MASTER role was exonerated;
# and the failure followed the role to node-2 after its promotion). Bisect 1's
# table-98 strip was confounded by a warm neighbour cache, so this script:
#   a. flushes the container's neighbour before EVERY retest (fresh ARP each
#      time) and reruns the matrix: baseline -> strip rule 900 -> strip table
#      98 (clean cache) -> final restore (must fail again);
#   b. runs two mechanism discriminators with rule 900 intact:
#      D1: an earlier-pref rule sending iif-labv lookups to `main`;
#      D2: table 98's VPC route repointed from `dev vrf_labz` to `dev labv`;
#   c. restores everything and verifies the full MASTER state before ending.
# Nested lab only. Prints a routing/VRF topology snapshot and, per state,
# `ip route get 172.16.4.1 from 172.16.4.11 iif labv` so every verdict carries
# the lookup resolution verbatim.
set -euo pipefail
. "$(dirname "$0")/lib.sh"

fail() {
  log "ERROR: $*"
  exit 1
}

GATEWAY=172.16.4.1
CT_ID=10101

# --- Preconditions: the lab must be in the known-failing state -----------------
ct_state="$(lab_ssh 1 pct status "$CT_ID" 2>/dev/null || true)"
if [[ "$ct_state" != *running* ]]; then
  fail "container $CT_ID is not running on node-1 ($ct_state) — the MTU step must run (and create it) first"
fi
rules="$(lab_ssh 1 ip rule show 2>/dev/null || true)"
if ! printf '%s\n' "$rules" | grep -qE "^900:"; then
  fail "node-1 has no ip rule pref 900 — the egress MASTER state is not in place"
fi

# --- Topology snapshot (verbatim, for issue #461) -------------------------------
log "bisect2: topology snapshot on node-1"
lab_ssh 1 bash -s <<'REMOTE' || true
echo "--- ip rule show ---"
ip rule show
echo "--- ip route show table 98 ---"
ip route show table 98
echo "--- ip route show table 1001 (the VRF table) ---"
ip route show table 1001
echo "--- ip route show table main | grep 172.16.4 ---"
ip route show table main | grep 172.16.4 || true
echo "--- ip vrf show ---"
ip vrf show
echo "--- ip -d link show vrf_labz ---"
ip -d link show vrf_labz
echo "--- ip -d link show labv ---"
ip -d link show labv
echo "--- bridge link show | grep -E 'labv|vrfbr' ---"
bridge link show | grep -E 'labv|vrfbr' || true
REMOTE

# --- Retest primitive: clean cache, fresh ARP, verbatim evidence ----------------
# The neighbour flush forces a fresh ARP resolution every time; the `ip route
# get` with iif shows how the kernel resolves the gateway for a VPC source
# arriving on labv — the lookup the ARP path's locality decision follows.
retest() { # retest <label> — returns 0 when the gateway answers
  local label=$1 out
  log "bisect2: retest — $label (neighbour cache flushed first)"
  out="$(lab_ssh 1 bash -s <<'REMOTE' || true
set -u
pct exec 10101 -- ip neigh flush dev eth0
echo "--- ip route get 172.16.4.1 from 172.16.4.11 iif labv ---"
ip route get 172.16.4.1 from 172.16.4.11 iif labv 2>&1 || true
tcpdump -eni labv arp or icmp > /tmp/bisect2-cap.txt 2>&1 &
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
cat /tmp/bisect2-cap.txt
REMOTE
)"
  printf '%s\n' "$out"
  if [ -z "$out" ]; then
    log "bisect2: ERROR — the retest produced no output (ssh failure?)"
    return 2
  fi
  case "$out" in
    *RETEST_OK*) return 0 ;;
    *) return 1 ;;
  esac
}

restore_master() { # re-run the idempotent master notify script (rule 900 + table 98)
  lab_ssh 1 /usr/local/sbin/nephos-egress-master.sh
}

verdicts=()
record() { verdicts+=("- $1: $2"); }

# --- M0: baseline ---------------------------------------------------------------
log "bisect2: M0 baseline — full MASTER state (rule 900 + table 98 + VIP + keepalived)"
if retest "M0 baseline, full MASTER state"; then
  log "bisect2: the gateway ANSWERS with the full MASTER state — the bug did not reproduce; nothing to bisect"
  exit 0
fi
record "M0 baseline (full MASTER state)" "FAILS (as expected)"

# --- M1: strip rule 900, clean cache (confirms bisect 1's pin) -------------------
log "bisect2: M1 — remove ip rule pref 900 (table 98 + VIP + keepalived remain)"
lab_ssh 1 ip rule del pref 900
sleep 3
if retest "M1 strip: no rule 900, table 98 + VIP + keepalived MASTER remain"; then
  record "M1 rule 900 removed (clean cache)" "RESOLVES — bisect 1's pin confirmed"
else
  record "M1 rule 900 removed (clean cache)" "STILL FAILING — contradicts bisect 1"
fi
restore_master
sleep 3

# --- M2: strip table 98 with rule 900 INTACT (the unconfounded strip-2) ----------
log "bisect2: M2 — flush table 98 (rule 900 + VIP + keepalived remain)"
lab_ssh 1 ip route flush table 98
sleep 3
if retest "M2 strip: rule 900 present, table 98 EMPTY"; then
  record "M2 table 98 emptied (rule 900 kept)" "RESOLVES — table 98's CONTENTS suppress, not the rule's mere presence"
else
  record "M2 table 98 emptied (rule 900 kept)" "STILL FAILING — the rule's presence suppresses regardless of table contents"
fi
restore_master
sleep 3

# --- M3/D1: earlier-pref iif-labv -> main rule (rule 900 + table 98 intact) ------
log "bisect2: M3/D1 — add 'ip rule add pref 850 iif labv lookup main'"
lab_ssh 1 ip rule add pref 850 iif labv lookup main
sleep 3
if retest "M3/D1: iif-labv lookups go to main before rule 900 reaches table 98"; then
  record "M3/D1 iif-labv -> main (rule 900 kept)" "RESOLVES — the lookup carries iif=labv; main's local route answers, table 98's landing does not"
else
  record "M3/D1 iif-labv -> main (rule 900 kept)" "STILL FAILING — the ARP-path lookup does not carry iif=labv, or main's local route does not answer it"
fi
lab_ssh 1 ip rule del pref 850
sleep 3

# --- M4/D2: repoint table 98's VPC route from vrf_labz to labv -------------------
log "bisect2: M4/D2 — 'ip route replace 172.16.4.0/24 dev labv table 98' (rule 900 intact)"
lab_ssh 1 ip route replace 172.16.4.0/24 dev labv table 98
sleep 3
if retest "M4/D2: table 98's /24 points at labv directly instead of vrf_labz"; then
  record "M4/D2 /24 dev labv (rule 900 kept)" "RESOLVES — the VRF re-injection (dev vrf_labz) in table 98 is what makes the lookup non-local"
else
  record "M4/D2 /24 dev labv (rule 900 kept)" "STILL FAILING — any /24 match in table 98 suppresses; the vrf_labz shape is not special"
fi
restore_master
sleep 3

# --- M5: final — full MASTER state must fail again --------------------------------
log "bisect2: M5 final — full MASTER state restored, expect the failure again"
if retest "M5 final, full MASTER state restored"; then
  fail "bisect2: the gateway ANSWERS after the restore — the bisect itself changed something; results unreliable"
fi
record "M5 final (full MASTER state restored)" "FAILS again (as expected)"

# --- Teardown verification: everything back in place ------------------------------
log "bisect2: teardown verification"
final_rules="$(lab_ssh 1 ip rule show 2>/dev/null || true)"
if ! printf '%s\n' "$final_rules" | grep -qE "^900:"; then
  fail "teardown: rule 900 missing after restore"
fi
if printf '%s\n' "$final_rules" | grep -qE "^850:"; then
  fail "teardown: D1 rule 850 still present"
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
log "bisect2: teardown verified — rule 900 + table 98 + VIP all back in place"

log "bisect2: SUMMARY"
for v in "${verdicts[@]}"; do
  log "  $v"
done
log "bisect2: done — the per-retest route-get and wire captures are in this step's log"