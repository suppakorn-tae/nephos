#!/usr/bin/env bash
# The four egress assertions from issue #270, run after ci/lab/egress.sh on the
# nested lab: (1) the CT reaches the internet address, (2) the router netns sees
# the packets with the shared egress source, (3) the guard blocks private ranges,
# (4) keepalived failover moves the address within 30 s and fails back. Each is
# numbered with a clear failure message; the failover time is printed. Runs on
# the runner (it captures in the `router` netns with sudo); never touches a real
# host. Exits non-zero when any assertion fails.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# --- the lab values (issue #270; the same addresses as ci/lab/README.md) ---
ZONE=labz
VRF="vrf_${ZONE}"
CT_ID=10100            # the test container, on node-2
EGRESS_IP=203.0.113.1  # "the internet" — 203.0.113.1/32 on the router netns lo
VIP=198.51.100.10      # the shared egress address keepalived moves
BLOCKED=192.168.10.5   # homelan netns (VLAN 10): the guard must block it
EGRESS_TABLE=98        # the master's local-egress routing table (egress.sh)
FAILOVER_TARGET_S=30

SECONDS=0
failures=""

note_fail() { # note_fail <assertion number> <message>
  failures="$failures $1"
  log "ASSERTION $1 FAILED: $2"
}

ct_ping() { # ct_ping <count> <ip> — ping from inside the test container
  lab_ssh 2 pct exec "$CT_ID" -- ping -c "$1" -W2 "$2" >/dev/null 2>&1
}

vip_on() { # vip_on <1|2> — does this node hold the egress address right now?
  # Any prefix counts (#487): the proto renders virtual_addresses as /32
  # (Vec<Ipv4Addr> cannot express a prefix), so grepping for the hand-written
  # conf's /24 was unpassable — lab run 48467817753 had the VIP held as
  # 198.51.100.10/32 while this reported "does not hold the VIP". The address
  # itself must still match exactly: awk compares the whole address field
  # (198.51.100.10, prefix ignored), so 198.51.100.1 or 198.51.100.100 do not
  # match, and a missing/moved VIP still fails every caller of vip_on.
  lab_ssh "$1" 'ip -4 -o addr show dev vmbr1.98 2>/dev/null' |
    awk -v addr="$VIP" '{ split($4, f, "/"); if (f[1] == addr) found = 1 } END { exit !found }'
}

# guard_pkts <1|2> — "<rule#> <packets>" per rule of the guard chain, parsed
# from the human-readable chain dump (rule order = rule number). Empty when the
# table is missing. (Run #2: parsing the JSON output with perl silently returned
# nothing and masked a working guard — the human format is what nft -j would
# also print, minus the quoting.)
guard_pkts() {
  lab_ssh "$1" 'nft list chain inet nephos guard 2>/dev/null' |
    grep -oE 'counter packets [0-9]+' |
    awk '{ n++; printf "rule%d %d\n", n, $3 }' || true
}

guard_sum() { # guard_sum <1|2> — total packets dropped by the guard on that node
  guard_pkts "$1" | awk '{ s += $2 } END { print s + 0 }'
}

log "checking egress on the lab (CT $CT_ID pings $EGRESS_IP through the VRF)"

# --- assertion 1: the container reaches the internet address ---
# Retried a few times: ARP for the gateway/VIP and the first conntrack entries
# settle right after the SDN and keepalived come up.
ok1=""
for attempt in 1 2 3; do
  if ct_ping 3 "$EGRESS_IP"; then
    ok1=$attempt
    break
  fi
  if [ "$attempt" -lt 3 ]; then sleep 5; fi
done
if [ -n "$ok1" ]; then
  log "ASSERTION 1 OK: container $CT_ID pings $EGRESS_IP (passed on attempt $ok1)"
else
  note_fail 1 "container $CT_ID cannot ping $EGRESS_IP through $VRF after 3 attempts"
fi

# --- assertion 2: the router netns sees the packets with source $VIP ---
# tcpdump runs in the router netns on the runner (the same netns net.sh built);
# it exits at the first ICMP packet whose source is the egress address.
if ! command -v tcpdump >/dev/null 2>&1; then
  log "installing tcpdump on the runner (assertion 2 captures in the router netns)"
  sudo apt-get update -q || true
  sudo apt-get install -y -q tcpdump || true
fi
if ! command -v tcpdump >/dev/null 2>&1; then
  note_fail 2 "tcpdump is not available on the runner and could not be installed"
else
  cap="$(mktemp)"
  sudo ip netns exec router timeout 30 tcpdump -c1 -nn -i rtr0.98 \
    "icmp and src host $VIP" >"$cap" 2>&1 &
  cap_pid=$!
  # The ping drives the capture; assertion 1 already judged the ping itself.
  ct_ping 3 "$EGRESS_IP" || true
  for _ in $(seq 1 35); do
    if ! kill -0 "$cap_pid" 2>/dev/null; then break; fi
    sleep 1
  done
  kill "$cap_pid" 2>/dev/null || true
  wait "$cap_pid" 2>/dev/null || true
  if grep -q "$VIP" "$cap"; then
    log "ASSERTION 2 OK: router netns saw a packet with source $VIP:"
    log "  $(grep "$VIP" "$cap" | head -n 1)"
  else
    note_fail 2 "no packet with source $VIP reached the router netns (see the capture: $(tr '\n' ' ' <"$cap"))"
  fi
  rm -f "$cap"
fi

# --- assertion 3: the guard blocks VRF traffic to private ranges ---
# The ping must fail AND a guard counter must move: a ping can also fail because
# there is simply no route, and then the guard would be unproven.
before1="$(guard_sum 1)"
before2="$(guard_sum 2)"
if ct_ping 2 "$BLOCKED"; then
  note_fail 3 "ping to $BLOCKED SUCCEEDED — the guard is not dropping VRF traffic to private ranges"
else
  after1="$(guard_sum 1)"
  after2="$(guard_sum 2)"
  dropped=$(( (after1 + after2) - (before1 + before2) ))
  if [ "$dropped" -ge 1 ]; then
    log "ASSERTION 3 OK: ping to $BLOCKED failed and the guard dropped $dropped packet(s)"
    log "  node-1 rules: $(guard_pkts 1 | tr '\n' ' ')"
    log "  node-2 rules: $(guard_pkts 2 | tr '\n' ' ')"
  else
    note_fail 3 "ping to $BLOCKED failed but no guard counter moved — something else dropped it; guard node-1: $(guard_pkts 1 | tr '\n' ' '), node-2: $(guard_pkts 2 | tr '\n' ' ')"
  fi
fi

# --- assertion 4: keepalived failover moves the address, egress recovers ---
if ! vip_on 1; then
  note_fail 4 "node-1 does not hold the VIP $VIP before the test — keepalived did not elect it master (node-2 holds it: $(vip_on 2 && echo yes || echo no))"
else
  log "ASSERTION 4: baseline OK (node-1 holds the VIP); stopping keepalived on node-1"
  t0=$SECONDS
  lab_ssh 1 systemctl stop keepalived
  vip_at=""
  recovered=""
  while [ $((SECONDS - t0)) -lt 90 ]; do
    if [ -z "$vip_at" ] && vip_on 2; then
      vip_at=$((SECONDS - t0))
      log "  the VIP moved to node-2 after ${vip_at}s"
    fi
    if ct_ping 1 "$EGRESS_IP"; then
      recovered=$((SECONDS - t0))
      break
    fi
    sleep 1
  done
  if [ -n "$recovered" ]; then
    log "ASSERTION 4 OK: egress recovered ${recovered}s after stopping keepalived on node-1 (target <= ${FAILOVER_TARGET_S}s; the VIP moved to node-2 after ${vip_at:-never}s)"
    if [ "$recovered" -gt "$FAILOVER_TARGET_S" ]; then
      note_fail 4 "failover took ${recovered}s, the target is <= ${FAILOVER_TARGET_S}s"
    fi
  else
    note_fail 4 "egress did not recover within 90s of stopping keepalived on node-1"
  fi

  # Failback: start keepalived on node-1 again. Preemption must bring the VIP
  # back (priority 150 vs 100) and egress must keep working afterwards.
  t1=$SECONDS
  lab_ssh 1 'systemctl start keepalived'
  back=""
  while [ $((SECONDS - t1)) -lt 60 ]; do
    if vip_on 1 && ct_ping 1 "$EGRESS_IP"; then
      back=$((SECONDS - t1))
      break
    fi
    sleep 1
  done
  if [ -n "$back" ]; then
    log "ASSERTION 4 failback OK: node-1 holds the VIP and egress works again after ${back}s (node-2 still holds it: $(vip_on 2 && echo yes || echo no))"
  else
    note_fail 4 "failback did not complete within 60s (node-1 holds the VIP: $(vip_on 1 && echo yes || echo no); egress works: $(ct_ping 1 "$EGRESS_IP" && echo yes || echo no))"
  fi
fi

# --- the state a reader needs, after everything above mutated it ---
log "=== final state ==="
for n in 1 2; do
  log "node-$n: VIP $(vip_on "$n" && echo held || echo not-held), keepalived $(lab_ssh "$n" 'systemctl is-active keepalived' 2>/dev/null || echo unknown)"
  lab_ssh "$n" 'ip route show vrf '"$VRF"' 2>/dev/null | grep -E "^default" || echo "  no default route in the VRF"' || true
  # 'ip rule show' prints priorities zero-padded ('0900: ... lookup 98') — there
  # is no 'pref' token in its output, so match the printed form.
  lab_ssh "$n" 'ip rule show 2>/dev/null | grep -E "^0*900:" || echo "  no egress policy rule (backup state)"; ip route show table '"$EGRESS_TABLE"' 2>/dev/null' || true
  lab_ssh "$n" 'nft list chain inet nephos guard 2>/dev/null; nft list chain inet nephos post 2>/dev/null' |
    grep -E "counter|drop|snat" || true
  lab_ssh "$n" 'tail -n 6 /var/log/nephos-egress-notify.log 2>/dev/null' || true
done

if [ -n "$failures" ]; then
  log "RESULT: FAILED assertions:$failures"
  exit 1
fi
log "RESULT: all four egress assertions passed (${SECONDS}s)"