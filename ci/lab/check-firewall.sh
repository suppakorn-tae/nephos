#!/usr/bin/env bash
# The seven firewall assertions (the six of issue #373 plus the provider proof of
# #726), run after ci/lab/firewall.sh on the nested lab. The VPC firewall is the real
# node agent's 'ip nephos_vpc' table (7): the inbound accept of 5 and 6 is an agent
# apply of a variant fixture, not a hand-written rule. The first six: (1) inside one VPC the two containers ping each other, (2) outbound
# reaches "the internet" (203.0.113.1), (3) traffic between the two VPCs fails in
# both directions, (4) inbound from outside the VPC — the router netns pinging
# 172.16.4.10 via the exit node — fails, (5) an explicit inbound accept rule (tcp 22
# from the router's address) makes only that work, (6) a rule change takes effect
# within 10 s (FW-03), measured and printed, (7) the agent's nft table exists on both
# nodes with the default-deny inbound chain. #566: before judging, the script
# verifies each guest's compiled enforcement state with iptables-save — the
# legacy-backend view the stock pve-firewall uses (`nft list ruleset` is blind to
# it) — and assertion 4 passes only when the inbound block coincides with compiled,
# hooked guest chains. Each assertion is numbered with a clear failure message;
# never touches a real host. Exits non-zero when any assertion fails.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# --- the lab values (issue #373; ci/lab/firewall.sh builds all of it) ---
CT_A_ID=10100 # node-2, 172.16.4.10 (vpc.sh, zone labz / vnet labv)
CT_A_NODE=2
CT_A_IP=172.16.4.10
CT_B_ID=10101 # node-1, 172.16.4.11 (mtu.sh, the same VPC)
CT_B_NODE=1
CT_B_IP=172.16.4.11
CT_C_ID=10102 # node-1, 172.16.5.10 (firewall.sh, zone labz2 / vnet labv2)
CT_C_NODE=1
CT_C_IP=172.16.5.10
EGRESS_IP=203.0.113.1 # "the internet" — 203.0.113.1/32 on the router netns lo (#270)
ROUTER_IP=198.51.100.1 # the router netns on VLAN 98 (net.sh)
FW03_LIMIT_S=10 # FW-03: a rule change must take effect within 10 s
SSH22_MARKER="nephos-lab:fw03-ssh22" # the explicit inbound rule assertion 5 adds
SSH22_BASE="/nodes/node-$CT_A_NODE/lxc/$CT_A_ID/firewall" # the node NAME, not the lab number

SECONDS=0
failures=""

note_fail() { # note_fail <assertion number> <message>
  failures="$failures $1"
  log "ASSERTION $1 FAILED: $2"
}

ct_running() { lab_ssh "$1" pct status "$2" 2>/dev/null | grep -q running; }

# ping_ct <node> <ct> <ip> — ping inside a container; the output goes to stdout so a
# failure message can quote it, the exit status is ping's.
ping_ct() {
  lab_ssh "$1" pct exec "$2" -- ping -c2 -W2 "$3" 2>&1
}

# tcp_open <ip> <port> <timeout-s> — from the router netns, try to open a TCP
# connection. The containers run no listener, so "got past the firewall" shows up as
# an immediate refusal (the container's kernel answers the SYN with RST, which the
# firewall's outbound policy — Proxmox's default ACCEPT — lets back) and "dropped by
# the firewall" as a timeout. That difference is the signal assertions 5 and 6
# measure; it needs no package inside the container. Exit 0 = past the firewall
# (refused or connected), 1 = timed out (dropped).
tcp_open() {
  local rc=0
  sudo ip netns exec router timeout "$3" \
    bash -c "exec 3<>/dev/tcp/$1/$2" >/dev/null 2>&1 || rc=$?
  if [ "$rc" -eq 124 ]; then
    return 1
  fi
  return 0
}

# The inbound accept of assertions 5 and 6 has two layers: the guest firewall (a pvesh
# rule on 10100, which the agent does not own) and the VPC firewall (the agent's nft
# table). ensure_ssh22_rule adds the guest rule, idempotent by marker.
ensure_ssh22_rule() {
  if lab_ssh 1 pvesh get "$SSH22_BASE/rules" --output-format json |
    grep -qF "$SSH22_MARKER"; then
    log "the tcp/22 guest inbound rule ($SSH22_MARKER) is already in place"
  else
    log "adding the guest inbound accept rule: tcp/22 from $ROUTER_IP into $CT_A_ID ($SSH22_MARKER)"
    lab_ssh 1 pvesh create "$SSH22_BASE/rules" \
      --type in --action ACCEPT --proto tcp --dport 22 \
      --source "$ROUTER_IP" --comment "$SSH22_MARKER" --enable 1
  fi
}

# agent_apply <base|ssh22> — apply a firewall fixture on both nodes with the agent
# firewall.sh installed. 'base' is ci/lab/fixtures/firewall-node-<n>.json (FW-01
# defaults); 'ssh22' is the same plus one inbound accept (tcp/22 from the router into
# the first VPC), made with jq. The agent's exit status must be 0 (fail-closed).
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TMPD="$(mktemp -d)"
trap 'rm -rf "$TMPD"' EXIT
agent_apply() {
  local variant=$1 n src
  for n in 1 2; do
    src="$ROOT/ci/lab/fixtures/firewall-node-$n.json"
    if [ "$variant" = ssh22 ]; then
      jq --arg peer "$ROUTER_IP/32" '(.vpc_firewalls[] | select(.subnets == ["172.16.4.0"]) | .inbound) += [{action: "accept", protocol: "tcp", peer_cidr: $peer, port_range: [22, 22]}]' \
        "$src" >"$TMPD/fw-$n.json" || return 1
      src="$TMPD/fw-$n.json"
    fi
    sshpass -p "$PVE_ROOT_PASSWORD" scp -P "$(if [ "$n" = 1 ]; then echo "$LAB_SSH_PORT_1"; else echo "$LAB_SSH_PORT_2"; fi)" \
      -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
      "$src" "root@127.0.0.1:/etc/nephos/firewall-$variant-node-$n.json" || return 1
    lab_ssh "$n" /usr/local/sbin/nephos-node apply-file "/etc/nephos/firewall-$variant-node-$n.json" || return 1
  done
}

# All three containers must exist and run (ci/lab/firewall.sh creates 10102 and
# configures all three); without them the assertions below could not pass.
wait_for "container $CT_A_ID running on node-2" 120 ct_running "$CT_A_NODE" "$CT_A_ID" || {
  log "ERROR: container $CT_A_ID is not running — run ci/lab/vpc.sh and ci/lab/firewall.sh first"
  exit 1
}
wait_for "container $CT_B_ID running on node-1" 120 ct_running "$CT_B_NODE" "$CT_B_ID" || {
  log "ERROR: container $CT_B_ID is not running — run ci/lab/mtu.sh and ci/lab/firewall.sh first"
  exit 1
}
wait_for "container $CT_C_ID running on node-1" 120 ct_running "$CT_C_NODE" "$CT_C_ID" || {
  log "ERROR: container $CT_C_ID is not running — run ci/lab/firewall.sh first"
  exit 1
}

log "checking the VPC firewall on the lab (containers $CT_A_ID and $CT_B_ID in the first VPC, $CT_C_ID in the second)"

# --- the enforcement state (#566 / spike #563): what "enforcing" looks like ------
# Guest filtering is compiled only for interfaces carrying firewall=1: pve-firewall's
# compile loop does `next if !$net->{firewall}` per interface, and pve-container
# builds the fwbr/fwln/fwpr firewall-bridge topology — the only path into the guest
# chains — only for such interfaces. The stock backend is iptables-legacy (the
# pve-firewall unit forces it via update-alternatives), so iptables-save is the only
# view that sees it: `nft list ruleset` shows just the SDN's nft table, and
# PVE-FORWARD is a chain pve-firewall has never created. Real names: the PVEFW host
# chain family (PVEFW-INPUT/OUTPUT/FORWARD — PVEFW-PREROUTING exists only when
# protection_synflood is enabled or nf_conntrack_helpers is set, both default off),
# PVEFW-FWBR-IN/OUT, and the per-interface chains veth<vmid>i0-IN/OUT.
# fw_state <node> <vmid> — print one summary line of the compiled state and return 0
# only when the guest is fully compiled: host family + FWBR chains declared, both
# guest chains declared AND jumped to, and the fwbr<vmid> topology present.
fw_state() {
  local node=$1 vmid=$2
  local save chain s="node-$node ct $vmid:" rc=0
  save="$(lab_ssh "$node" iptables-save 2>/dev/null)" || save=""
  if ! printf '%s\n' "$save" | grep -q '^:PVEFW-INPUT '; then
    # the unit forces iptables-legacy; if that ever drifts, the explicit legacy
    # view is the fallback (#563 V1)
    save="$(lab_ssh "$node" iptables-legacy-save 2>/dev/null)" || save=""
  fi
  # pve-firewall 6.0.9 creates PVEFW-PREROUTING only when protection_synflood != 0
  # or nf_conntrack_helpers is set (both default off), so it is informational, not
  # required; the five chains below are unconditional with the firewall enabled.
  for chain in PVEFW-INPUT PVEFW-OUTPUT PVEFW-FORWARD \
    PVEFW-FWBR-IN PVEFW-FWBR-OUT; do
    if printf '%s\n' "$save" | grep -qE "^:${chain} "; then
      s+=" ${chain#PVEFW-}:ok"
    else
      s+=" ${chain#PVEFW-}:MISSING"; rc=1
    fi
  done
  if printf '%s\n' "$save" | grep -qE '^:PVEFW-PREROUTING '; then
    s+=" PREROUTING:ok"
  else
    s+=" PREROUTING:absent"
  fi
  for chain in "veth${vmid}i0-IN" "veth${vmid}i0-OUT"; do
    if printf '%s\n' "$save" | grep -qE "^:${chain} " &&
      printf '%s\n' "$save" | grep -qE "^-A .*-j ${chain}( |\$)"; then
      s+=" ${chain}:hooked"
    else
      s+=" ${chain}:MISSING"; rc=1
    fi
  done
  if lab_ssh "$node" ip link 2>/dev/null | grep -q "fwbr${vmid}"; then
    s+=" fwbr-topology:yes"
  else
    s+=" fwbr-topology:MISSING"; rc=1
  fi
  printf '%s\n' "$s"
  return "$rc"
}

# fw_preflight <node> <vmid> — log the net0 readback (the flag itself) and the
# compiled state; the daemon compiles every 10 s (and on restart), so give the
# chains a bounded wait before judging them missing.
fw_preflight() {
  local node=$1 vmid=$2
  log "--- ct $vmid (node-$node): net0 (the per-interface firewall flag, #566) ---"
  lab_ssh "$node" pct config "$vmid" 2>/dev/null | grep '^net0:' ||
    log "  (no net0 found)"
  wait_for "ct $vmid guest firewall chains on node-$node" 60 fw_state "$node" "$vmid" ||
    log "WARN: ct $vmid's guest firewall chains are not fully compiled after 60 s — the assertions below report the state"
  log "ct $vmid (node-$node) compiled state: $(fw_state "$node" "$vmid" 2>&1 || true)"
}
fw_preflight "$CT_A_NODE" "$CT_A_ID"
fw_preflight "$CT_B_NODE" "$CT_B_ID"
fw_preflight "$CT_C_NODE" "$CT_C_ID"

# With firewall=1 every CT hangs behind its own fwbr<vmid>i0 bridge, and traffic delivered
# to the CT crosses the forward hook with that bridge as ingress (#982). The node agent
# sends every fwbr* ingress to the inside chain itself, so the fixtures do not list them.
# --- assertion 1: inside one VPC, 10100 <-> 10101 ping works (FW-01 "allow inside") ---
# Both directions: the request crosses as a NEW connection (covered by the guest's
# in rule for the VPC range, if the guest firewall sees it at all), the reply is
# established traffic (which Proxmox accepts by itself). Retried a few times: the
# first conntrack entries settle right after the containers come up (the pattern of
# check-mtu.sh assertion 2).
ok1=""
for attempt in 1 2 3; do
  if ping_ct "$CT_A_NODE" "$CT_A_ID" "$CT_B_IP" >/dev/null &&
    ping_ct "$CT_B_NODE" "$CT_B_ID" "$CT_A_IP" >/dev/null; then
    ok1=$attempt
    break
  fi
  if [ "$attempt" -lt 3 ]; then sleep 5; fi
done
if [ -n "$ok1" ]; then
  log "ASSERTION 1 OK: $CT_A_ID ($CT_A_IP) and $CT_B_ID ($CT_B_IP) ping each other (passed on attempt $ok1)"
else
  note_fail 1 "$CT_A_ID and $CT_B_ID cannot ping each other after 3 attempts — FW-01 'allow inside' is broken (guest in rule or VNet forward rule is not matching)"
fi

# --- assertion 2: outbound, 10100 -> 203.0.113.1 (FW-01 "allow outbound") --------
# The egress path of #270 must survive the firewall: if PVE applies the VNet forward
# chain to routed egress, the forward-out rule keeps it alive; the replies are
# established traffic the guest firewall accepts by itself.
ok2=""
for attempt in 1 2 3; do
  if ping_ct "$CT_A_NODE" "$CT_A_ID" "$EGRESS_IP" >/dev/null; then
    ok2=$attempt
    break
  fi
  if [ "$attempt" -lt 3 ]; then sleep 5; fi
done
if [ -n "$ok2" ]; then
  log "ASSERTION 2 OK: $CT_A_ID reaches $EGRESS_IP through the egress (passed on attempt $ok2)"
else
  note_fail 2 "$CT_A_ID cannot reach $EGRESS_IP after 3 attempts — the firewall broke outbound (check the VNet forward-out rule and the guest policy_out)"
fi

# --- assertion 3: between VPCs, both directions fail (NET-05/NET-14) -------------
# The two VPCs live in separate VRFs (vrf_labz / vrf_labz2) with no route between
# them — the first isolation layer; the agent's nephos_vpc table is the second (NET-05). A ping
# that gets through here would mean the isolation has a hole.
out_fwd="$(ping_ct "$CT_A_NODE" "$CT_A_ID" "$CT_C_IP")" && fwd_up=1 || fwd_up=0
out_rev="$(ping_ct "$CT_C_NODE" "$CT_C_ID" "$CT_A_IP")" && rev_up=1 || rev_up=0
if [ "$fwd_up" = 1 ] || [ "$rev_up" = 1 ]; then
  note_fail 3 "traffic between the VPCs got through: $CT_A_ID->$CT_C_IP $([ "$fwd_up" = 1 ] && echo SUCCEEDED || echo failed), $CT_C_ID->$CT_A_IP $([ "$rev_up" = 1 ] && echo SUCCEEDED || echo failed)"
else
  log "ASSERTION 3 OK: $CT_A_ID -> $CT_C_IP fails ($(printf '%s' "$out_fwd" | tail -n 1)) and $CT_C_ID -> $CT_A_IP fails ($(printf '%s' "$out_rev" | tail -n 1)) — the VPCs cannot reach each other"
fi

# --- assertion 4: inbound from outside the VPC fails (FW-01 "deny inbound") ------
# The router netns pings 172.16.4.10 via the exit node (firewall.sh's route: the
# packet arrives at node-1, rides the VXLAN to node-2 and is delivered to the
# container). Only the guest firewall's policy_in=DROP can stop it (the host
# firewall is permissive in this lab and the egress guard accepts VPC-destined
# traffic). A pass must prove enforcement, not the absence of filtering (#566):
# the guest's chains must be compiled AND hooked for the block to be the guest
# firewall's doing — a ping that fails while the guest firewall was never compiled
# proves nothing and must not pass. The route line is logged so a pass can never
# hide behind "no route": the ping must really travel the path and be dropped.
route_get="$(sudo ip netns exec router ip route get "$CT_A_IP" 2>&1 | head -n 1)" || true
log "ASSERTION 4: the router's route into the VPC: $route_get"
state_a="$(fw_state "$CT_A_NODE" "$CT_A_ID")" && a_ok=1 || a_ok=0
if sudo ip netns exec router ping -c2 -W2 "$CT_A_IP" >/dev/null 2>&1; then
  note_fail 4 "the router's ping to $CT_A_IP SUCCEEDED — inbound from outside the VPC is not denied (policy_in=DROP is not filtering the delivered traffic); compiled state: $state_a"
elif [ "$a_ok" != 1 ]; then
  note_fail 4 "the router's ping to $CT_A_IP fails, but $CT_A_ID's guest firewall is not fully compiled ($state_a) — the block cannot be credited to the guest firewall (a pass must not hide behind a firewall that was never compiled)"
else
  log "ASSERTION 4 OK: the router's ping to $CT_A_IP via the exit node fails and $CT_A_ID's guest chains are compiled and hooked — inbound from outside the VPC is denied by the guest firewall"
fi
# state_note: appended to the 5/6 failure messages when the guest firewall is not
# compiled — then their failures carry the context, and their passes stay honest.
state_note=""
if [ "$a_ok" != 1 ]; then
  state_note=" (note: $CT_A_ID's guest firewall is not fully compiled — $state_a)"
fi

# --- assertion 5: an explicit inbound accept rule makes ONLY that work -----------
# tcp/22 from the router's address into 10100, on top of the default deny: the guest
# rule (pvesh) plus the VPC firewall rule applied by the real agent on both nodes (the
# SYN crosses node-1's forward hook and node-2's bridge hook). The SYN must get through
# (an immediate refusal proves it reached the container's kernel), while icmp and
# another tcp port stay dropped.
ensure_ssh22_rule
agent_apply ssh22 || note_fail 5 "the agent could not apply the tcp/22 inbound rule (see the output above)"
ok5_22=""
for _ in $(seq 1 15); do
  if tcp_open "$CT_A_IP" 22 2; then
    ok5_22=1
    break
  fi
  sleep 1
done
if [ -z "$ok5_22" ]; then
  note_fail 5 "tcp/22 from the router to $CT_A_IP never got through after the agent applied the accept rule — the inbound rule does not work (or the guest rule reload is slower than 15 s)${state_note}"
else
  ping_ok=0
  sudo ip netns exec router ping -c2 -W2 "$CT_A_IP" >/dev/null 2>&1 && ping_ok=1
  other_open=0
  tcp_open "$CT_A_IP" 23 3 && other_open=1
  if [ "$ping_ok" = 1 ] || [ "$other_open" = 1 ]; then
    note_fail 5 "the rule lets through more than tcp/22: ping $([ "$ping_ok" = 1 ] && echo SUCCEEDED || echo failed), tcp/23 $([ "$other_open" = 1 ] && echo OPEN || echo closed)${state_note}"
  else
    log "ASSERTION 5 OK: tcp/22 from the router reaches $CT_A_ID (refused fast — past the firewall), while ping and tcp/23 stay dropped — only that works"
  fi
fi

# --- assertion 6: a rule change takes effect within 10 s (FW-03) ----------------
# Measured in both directions with the agent: apply the base fixture (the tcp/22
# rule is removed) and measure until the SYN stops getting through; apply the ssh22
# fixture again and measure until it does. Each time is taken from the END of the
# apply (the rule is then in force) to the START of the first probe that sees the new
# state: a failed probe only reports after its 2 s timeout, and the loop sleeps 1 s
# between probes. The guest rule stays in place throughout, so only the agent's table
# changes.
log "ASSERTION 6 (FW-03): the agent removes the rule (base fixture), measuring until tcp/22 stops getting through"
if ! agent_apply base; then
  note_fail 6 "the agent could not apply the base fixture to remove the tcp/22 rule (see the output above)"
else
  t0=$SECONDS
  blocked_s=""
  while [ $((SECONDS - t0)) -le 30 ]; do
    ts=$SECONDS
    if ! tcp_open "$CT_A_IP" 22 2; then
      blocked_s=$((ts - t0))
      break
    fi
    sleep 1
  done
  log "ASSERTION 6 (FW-03): the agent adds the rule back, measuring until tcp/22 gets through again"
  agent_apply ssh22 || note_fail 6 "the agent could not re-apply the tcp/22 rule (see the output above)"
  t1=$SECONDS
  open_s=""
  while [ $((SECONDS - t1)) -le 30 ]; do
    ts=$SECONDS
    if tcp_open "$CT_A_IP" 22 2; then
      open_s=$((ts - t1))
      break
    fi
    sleep 1
  done
  log "ASSERTION 6 (FW-03): measured — the block took ${blocked_s:-never}s, the allow took ${open_s:-never}s (limit ${FW03_LIMIT_S}s)"
  if [ -z "$blocked_s" ]; then
    note_fail 6 "tcp/22 kept getting through 30 s after the agent removed the rule — the rule change did not take effect${state_note}"
  elif [ "$blocked_s" -gt "$FW03_LIMIT_S" ]; then
    note_fail 6 "the block took ${blocked_s}s, the limit is ${FW03_LIMIT_S}s (FW-03)${state_note}"
  elif [ -z "$open_s" ]; then
    note_fail 6 "tcp/22 did not get through again within 30 s of re-adding the rule${state_note}"
  elif [ "$open_s" -gt "$FW03_LIMIT_S" ]; then
    note_fail 6 "the allow took ${open_s}s, the limit is ${FW03_LIMIT_S}s (FW-03)${state_note}"
  else
    log "ASSERTION 6 OK: the rule change took effect in both directions within ${FW03_LIMIT_S}s (block ${blocked_s}s, allow ${open_s}s)"
  fi
fi
# Leave the lab on the FW-01 defaults (no inbound rule), whatever 5 and 6 did.
agent_apply base || note_fail 6 "the agent could not restore the base fixture at the end"

# --- assertion 7: the real provider's table is in place on both nodes (FW-01) ----
# 'nft list table ip nephos_vpc' must exist on both nodes (the agent applied it,
# firewall.sh), carry both VPCs' interfaces and end its inbound chains in 'drop' —
# the default deny that makes inter-VPC and outside-in traffic fail closed.
ok7=1
for n in 1 2; do
  tbl="$(lab_ssh "$n" nft list table ip nephos_vpc 2>&1)" || {
    note_fail 7 "node-$n: 'nft list table ip nephos_vpc' failed: $tbl"
    ok7=0
    continue
  }
  for want in '"vrf_labz"' '"labv"' '"vrf_labz2"' '"labv2"' 'jump vpc_'; do
    if ! printf '%s\n' "$tbl" | grep -qF "$want"; then
      note_fail 7 "node-$n: the nephos_vpc table lacks $want:
$tbl"
      ok7=0
    fi
  done
  if ! printf '%s\n' "$tbl" | grep -qE '^[[:space:]]*drop$'; then
    note_fail 7 "node-$n: the nephos_vpc table has no default 'drop' verdict"
    ok7=0
  fi
done
[ "$ok7" = 1 ] && log "ASSERTION 7 OK: 'nft list table ip nephos_vpc' exists on both nodes with both VPCs' interfaces and the default-deny drop"

if [ -n "$failures" ]; then
  log "RESULT: FAILED assertions:$failures"
  exit 1
fi
log "RESULT: all seven firewall assertions passed (${SECONDS}s)"