#!/usr/bin/env bash
# The keepalived failover check from issue #732, run after check-nat.sh on the
# nested lab: the pseudo-public address 10.10.40.101 keeps working when the
# MASTER exit node loses keepalived. (1) exactly one node holds the VIP and the
# LAN probe works through it; (2) after `systemctl stop keepalived` on the
# MASTER only, within 90 s the VIP sits on the other node, (3) that node
# carries the pref-840 hairpin rule, and (4) the LAN probe and (5) the hairpin
# probe from VM-B work again; (6) after keepalived is started again on the old
# MASTER, exactly one node holds the VIP, the LAN probe works and the hairpin
# probe works while the VIP owner is VM-B's node. The hairpin is owner-local
# (docs/dev-decisions.md #947: a hairpin from a VM on a node that does not own
# the VIP is not carried; rule 840 is owner-only), so 5 is judged only when the
# new MASTER is the node hosting VM-B, otherwise it is reported as a known gap
# (fail closed: the lab does not claim what the agent does not do). A
# trap starts keepalived on both nodes whatever happens, so the lab is left
# as it was found. Every wait is bounded; never touches a real host. Exits
# non-zero when any assertion fails.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# --- the lab values (issue #735; the same addresses as ci/lab/README.md) ---
POOL_VLAN=40
POOL_VIP=10.10.40.101       # the pair's public address (keepalived VIP)
LAN_CLIENT=10.10.40.50      # in the runner `homelan` netns
LAN_PORT=8080
CT_A=10100                  # VM-A: the pair target, on node-2 (vpc.sh)
CT_A_IP=172.16.4.10
CT_B=10103                  # VM-B: the hairpin source, on node-1 (nat.sh)
CT_B_IP=172.16.6.20
CT_B_NODE=1                 # the node hosting VM-B (the hairpin source)
FAILOVER_BOUND_S=90         # the whole failover (VIP, rule, both probes) must fit
SETTLE_BOUND_S=90           # how long the old MASTER may take to come back

SECONDS=0
failures=""

note_fail() { # note_fail <assertion number> <message>
  failures="$failures $1"
  log "ASSERTION $1 FAILED: $2"
}

vip_holders() { # which nodes hold the VIP right now, e.g. "1" or "1 2" or ""
  local n out=""
  for n in 1 2; do
    if nat_vip_on "$n"; then out="$out $n"; fi
  done
  printf '%s\n' "${out# }"
}

# keepalived always runs on both nodes when this script exits, pass or fail.
restore_keepalived() {
  local n
  for n in 1 2; do
    lab_ssh "$n" systemctl start keepalived >/dev/null 2>&1 ||
      log "WARNING: could not start keepalived on node-$n during cleanup"
  done
}
trap restore_keepalived EXIT

# retry_until <deadline in $SECONDS> <command...> — runs the command until it
# succeeds or the deadline passes; echoes nothing, returns its last status.
retry_until() {
  local deadline=$1
  shift
  while true; do
    if "$@"; then return 0; fi
    if [ "$SECONDS" -ge "$deadline" ]; then return 1; fi
    sleep 2
  done
}

# --- the setup must be complete before the assertions mean anything ---
wait_for "VM-A host container $CT_A running on node-2" 60 \
  lab_ssh 2 pct status "$CT_A" 2>/dev/null || {
  log "ERROR: container $CT_A is not running on node-2 — run ci/lab/nat.sh first"
  exit 1
}
wait_for "VM-B host container $CT_B running on node-1" 60 \
  lab_ssh 1 pct status "$CT_B" 2>/dev/null || {
  log "ERROR: container $CT_B is not running on node-1 — run ci/lab/nat.sh first"
  exit 1
}

# Both keepalived instances must be running and one of them must hold the VIP
# (check-nat.sh leaves it that way); give a freshly restarted pair time to elect.
restore_keepalived
holders=""
t0=$SECONDS
while [ $((SECONDS - t0)) -lt 60 ]; do
  holders="$(vip_holders)"
  case "$holders" in 1 | 2) break ;; esac
  sleep 2
done

# --- assertion 1: one MASTER holds the VIP and the LAN probe works through it ---
case "$holders" in
  1) master=1; backup=2 ;;
  2) master=2; backup=1 ;;
  *)
    note_fail 1 "expected exactly one node to hold $POOL_VIP before the failover, got '${holders:-none}' — check-nat.sh did not leave a healthy pair"
    log "RESULT: FAILED assertions:$failures"
    exit 1
    ;;
esac
if retry_until $((SECONDS + 30)) lan_probe; then
  log "ASSERTION 1 OK: node-$master holds $POOL_VIP (MASTER) and the LAN client $LAN_CLIENT reaches $POOL_VIP:$LAN_PORT through it"
else
  note_fail 1 "node-$master holds $POOL_VIP but the LAN client $LAN_CLIENT cannot reach $POOL_VIP:$LAN_PORT before the failover"
  log "RESULT: FAILED assertions:$failures"
  exit 1
fi

# --- assertions 2-5: stop keepalived on the MASTER only; the other node takes over ---
log "stopping keepalived on node-$master (the MASTER) only; node-$backup must take over within $FAILOVER_BOUND_S s"
lab_ssh "$master" systemctl stop keepalived ||
  log "WARNING: 'systemctl stop keepalived' on node-$master returned an error — the assertions below judge the result"
stop_at=$SECONDS
deadline=$((stop_at + FAILOVER_BOUND_S))

if retry_until "$deadline" nat_vip_on "$backup"; then
  log "ASSERTION 2 OK: node-$backup holds $POOL_VIP $((SECONDS - stop_at)) s after keepalived stopped on node-$master"
else
  note_fail 2 "node-$backup does not hold $POOL_VIP within $FAILOVER_BOUND_S s of stopping keepalived on node-$master (holders: '$(vip_holders)')"
fi

if retry_until "$deadline" rule_840_on "$backup"; then
  log "ASSERTION 3 OK: node-$backup carries the pref-840 hairpin rule (fwmark 0x40000000 to $CT_A_IP) $((SECONDS - stop_at)) s after the stop"
else
  note_fail 3 "node-$backup has no pref-840 hairpin rule (fwmark 0x40000000 to $CT_A_IP) within $FAILOVER_BOUND_S s of the stop — the MASTER notify hook did not install the pair policy"
  lab_ssh "$backup" 'ip -4 rule show 2>&1; journalctl -u keepalived --no-pager -n 20 2>&1' || true
fi

if retry_until "$deadline" lan_probe; then
  log "ASSERTION 4 OK: the LAN client reaches $POOL_VIP:$LAN_PORT again $((SECONDS - stop_at)) s after the stop"
else
  note_fail 4 "the LAN client $LAN_CLIENT cannot reach $POOL_VIP:$LAN_PORT within $FAILOVER_BOUND_S s of the stop (VIP holders: '$(vip_holders)')"
fi

if [ "$backup" -ne "$CT_B_NODE" ]; then
  log "ASSERTION 5 SKIPPED (known gap): the new MASTER node-$backup does not host VM-B (node-$CT_B_NODE); a hairpin from a VM on a node that does not own the VIP is not carried (rule 840 is owner-only, docs/dev-decisions.md #947) — it is judged in assertion 6 once node-$CT_B_NODE owns the VIP again"
elif retry_until "$deadline" hairpin_probe; then
  log "ASSERTION 5 OK: VM-B (container $CT_B) reaches $POOL_VIP:$LAN_PORT again (hairpin) $((SECONDS - stop_at)) s after the stop"
else
  note_fail 5 "VM-B (container $CT_B) cannot reach $POOL_VIP:$LAN_PORT (hairpin) within $FAILOVER_BOUND_S s of the stop (VIP holders: '$(vip_holders)')"
fi

# --- assertion 6: keepalived back on the old MASTER; one holder, LAN probe works ---
log "starting keepalived again on node-$master; exactly one node must hold $POOL_VIP"
lab_ssh "$master" systemctl start keepalived ||
  log "WARNING: 'systemctl start keepalived' on node-$master returned an error — the assertion below judges the result"
one_holder() { case "$(vip_holders)" in 1 | 2) return 0 ;; *) return 1 ;; esac; }
start_at=$SECONDS
if retry_until $((start_at + SETTLE_BOUND_S)) one_holder; then
  sleep 5 # a preempting MASTER and the node it replaces may overlap for a moment
  holders="$(vip_holders)"
  case "$holders" in
    1 | 2)
      if ! retry_until $((SECONDS + 60)) lan_probe; then
        note_fail 6 "node-$holders holds $POOL_VIP after keepalived returned on node-$master but the LAN client cannot reach $POOL_VIP:$LAN_PORT"
      elif [ "$holders" -eq "$CT_B_NODE" ] && ! retry_until $((SECONDS + 60)) rule_840_on "$holders"; then
        note_fail 6 "node-$holders owns $POOL_VIP again but has no pref-840 hairpin rule (fwmark 0x40000000 to $CT_A_IP) after 60 s"
      elif [ "$holders" -eq "$CT_B_NODE" ] && ! retry_until $((SECONDS + 60)) hairpin_probe; then
        note_fail 6 "node-$holders owns $POOL_VIP again but VM-B (container $CT_B) cannot reach $POOL_VIP:$LAN_PORT (hairpin) after 60 s"
      else
        log "ASSERTION 6 OK: after keepalived returned on node-$master only node-$holders holds $POOL_VIP, the LAN probe works$([ "$holders" -eq "$CT_B_NODE" ] && echo ', the pref-840 rule is back and the hairpin probe works')"
      fi
      ;;
    *)
      note_fail 6 "after keepalived returned on node-$master the VIP holders are '${holders:-none}', expected exactly one (split brain or no MASTER)"
      ;;
  esac
else
  note_fail 6 "no node held $POOL_VIP within $SETTLE_BOUND_S s of starting keepalived on node-$master (holders: '$(vip_holders)')"
fi

# --- the state a reader needs, after everything above mutated it ---
log "=== final state ==="
for n in 1 2; do
  log "node-$n: VIP $POOL_VIP $(nat_vip_on "$n" && echo held || echo not-held) on vmbr1.$POOL_VLAN; keepalived $(lab_ssh "$n" 'systemctl is-active keepalived' 2>/dev/null || echo unknown)"
done

if [ -n "$failures" ]; then
  log "RESULT: FAILED assertions:$failures"
  exit 1
fi
log "RESULT: all failover assertions passed (a SKIPPED 5 is the documented owner-only hairpin gap) (${SECONDS}s)"
