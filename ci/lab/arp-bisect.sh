#!/usr/bin/env bash
# arp-bisect.sh — triage bisect for the H2 product signal, filed as issue
# #461 ("fix(node): vpc gateway answers arp for its containers on the egress
# master"): the egress MASTER node (node-1) receives the container's ARP
# requests for the anycast gateway 172.16.4.1 on labv and emits no reply
# anywhere, while the identical container on the BACKUP node resolves fine (the
# MTU step's failure-path dump captured this verbatim: three well-formed
# requests on labv + veth10101i0, zero replies on labv/veth/vxlan,
# arp_ignore=0, arp_filter=0, correct dynamic FDB entry).
#
# This script strips the node-1-specific egress MASTER elements one at a time —
# (1) ip rule pref 900, (2) the table-98 routes, (3) the VIP / keepalived MASTER
# role — retesting the container's ARP/ICMP after each, then restores the full
# MASTER state and retests again. Whichever strip makes the gateway answer is
# the culprit; the per-retest wire captures land in this step's log.
#
# Nested lab only. Runs after the MTU step (which leaves container 10101 running
# in the known-failing state and installs tcpdump on the nodes if absent).
set -euo pipefail
. "$(dirname "$0")/lib.sh"

fail() {
  log "ERROR: $*"
  exit 1
}

GATEWAY=172.16.4.1
CT_ID=10101
CT_ID_B=10100 # vpc.sh's container on node-2 — observation only, after strip 3

# --- Preconditions: the lab must be in the known-failing state ---------------
ct_running() { lab_ssh 1 pct status "$CT_ID" 2>/dev/null | grep -q running; }
if ! ct_running; then
  fail "container $CT_ID is not running — the MTU step must run (and create it) first"
fi
# ip rule show prints the priority as "900:" at line start — it never prints
# the literal "pref 900" (that is add/del syntax only).
if ! lab_ssh 1 ip rule show | grep -qE "^900:"; then
  fail "node-1 has no ip rule pref 900 — the egress MASTER state is not in place"
fi

# --- Retest primitive ---------------------------------------------------------
# One retest = a fresh ping from the container (2 attempts), the container's
# neighbour state for the gateway, and a wire capture on labv, so every verdict
# carries verbatim evidence. Prints RETEST_OK / RETEST_FAIL; returns 0 on OK.
retest() { # retest <label>
  local label=$1 out
  log "bisect: retest — $label"
  # Quoted heredoc: the container id and gateway are written out literally, like
  # the rest of the MTU step's failure-path dump.
  out="$(lab_ssh 1 bash -s <<'REMOTE' || true
set -u
tcpdump -eni labv arp or icmp > /tmp/bisect-cap.txt 2>&1 &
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
cat /tmp/bisect-cap.txt
REMOTE
)"
  printf '%s\n' "$out"
  if [ -z "$out" ]; then
    log "bisect: ERROR — the retest produced no output (ssh failure?)"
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

# --- Baseline: the full MASTER state must reproduce the failure ---------------
log "bisect: baseline — full MASTER state (rule 900 + table 98 + VIP + keepalived MASTER)"
if retest "baseline, full MASTER state"; then
  log "bisect: the gateway ANSWERS with the full MASTER state — the bug did not reproduce; nothing to bisect"
  exit 0
fi
record "baseline (full MASTER state)" "FAILS (as expected)"

# --- Strip 1: ip rule pref 900 (table 98 + VIP + keepalived remain) -----------
# Note: rule 900 is an ip rule, not an nft rule; the nft table is installed on
# BOTH nodes (egress.sh's per-node loop) and was ruled out earlier — inet-family
# forward/postrouting hooks only, which ARP never traverses.
log "bisect: STRIP 1 — remove ip rule pref 900 (table 98 + VIP + keepalived MASTER remain)"
lab_ssh 1 ip rule del pref 900
sleep 3
if retest "strip 1: no rule 900, table 98 + VIP + keepalived MASTER remain"; then
  record "ip rule pref 900" "RESOLVES the ARP failure — CULPRIT"
else
  record "ip rule pref 900" "still failing — not the culprit"
fi
restore_master
sleep 3

# --- Strip 2: the table-98 routes (rule 900 + VIP + keepalived remain) --------
log "bisect: STRIP 2 — flush table 98 (rule 900 + VIP + keepalived MASTER remain)"
lab_ssh 1 ip route flush table 98
sleep 3
if retest "strip 2: rule 900 present, table 98 empty"; then
  record "table-98 routes" "RESOLVES the ARP failure — CULPRIT"
else
  record "table-98 routes" "still failing — not the culprit"
fi
restore_master
sleep 3

# --- Strip 3: the VIP / keepalived MASTER role (rule 900 + table 98 remain) ---
# Stopping keepalived on node-1 lets node-2 (priority 100) take the VIP and
# promote itself — the observation via container 10100 then shows whether the
# failure follows the MASTER role to node-2.
log "bisect: STRIP 3 — stop keepalived on node-1 + remove the VIP (rule 900 + table 98 remain; node-2 should take over)"
lab_ssh 1 systemctl stop keepalived
lab_ssh 1 ip addr del 198.51.100.10/24 dev vmbr1.98 2>/dev/null || true
sleep 8 # node-2 notices the silence and promotes (advert_int 1, three misses)
log "bisect: strip 3 state — VIP lines on node-1: $(lab_ssh 1 ip -4 -br addr show dev vmbr1.98 | grep -c 198.51.100.10 || true), on node-2: $(lab_ssh 2 ip -4 -br addr show dev vmbr1.98 | grep -c 198.51.100.10 || true)"
if retest "strip 3: no VIP, keepalived stopped on node-1, rule 900 + table 98 remain"; then
  record "VIP / keepalived MASTER role" "RESOLVES the ARP failure — CULPRIT"
else
  record "VIP / keepalived MASTER role" "still failing — not the culprit"
fi
log "bisect: observation — container $CT_ID_B on node-2 (the new MASTER, if it promoted) pinging the gateway"
lab_ssh 2 pct exec "$CT_ID_B" -- ping -c2 -W2 "$GATEWAY" 2>&1 || true
lab_ssh 2 pct exec "$CT_ID_B" -- ip neigh show "$GATEWAY" 2>&1 || true
log "bisect: restoring — restarting keepalived on node-1 (preemption reclaims the VIP)"
lab_ssh 1 systemctl start keepalived
sleep 8
if ! lab_ssh 1 ip -4 -br addr show dev vmbr1.98 | grep -q 198.51.100.10; then
  fail "bisect: node-1 did not reclaim the VIP after restarting keepalived"
fi
restore_master # the promotion already ran it; this is idempotent belt-and-braces
sleep 3

# --- Final: the full MASTER state must fail again ------------------------------
log "bisect: final — full MASTER state restored, expect the failure again"
if retest "final, full MASTER state restored"; then
  fail "bisect: the gateway ANSWERS after the restore — the bisect itself changed something; results unreliable"
fi
record "final (full MASTER state restored)" "FAILS again (as expected)"

log "bisect: SUMMARY — which element suppresses the ARP reply:"
for v in "${verdicts[@]}"; do
  log "  $v"
done
log "bisect: done — the per-retest wire captures are in this step's log"