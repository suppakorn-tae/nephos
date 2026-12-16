#!/usr/bin/env bash
# The four NAT assertions from issue #735, run after ci/lab/nat.sh on the
# nested lab: (1) a LAN-side client reaches the pseudo-public address
# 10.10.40.101 (SNAT/DNAT + VRRP VIP on the master), (2) a VM in a second VPC
# reaches the same address (hairpin: mark 0x40000000, routing realm, guard
# accept, source-translated to the public address), (3) the same access fails
# closed while the VIP is not installed (keepalived stopped on both nodes), (4)
# the agent-rendered table on the master carries the hairpin zone/pre/guard/post
# lines, the pref-840 pair rule stands in `ip rule show`, and keepalived holds
# the VIP. Each assertion is numbered with a clear failure message; never
# touches a real host. Exits non-zero when any assertion fails.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
# shellcheck source=ci/lab/hairpin-reply-diag.sh
. "$(dirname "${BASH_SOURCE[0]}")/hairpin-reply-diag.sh"

# --- the lab values (issue #735; the same addresses as ci/lab/README.md) ---
POOL_VLAN=40
POOL_VIP=10.10.40.101       # the pair's public address (keepalived VIP)
POOL_GATEWAY=10.10.40.1     # in the runner `router` netns
LAN_CLIENT=10.10.40.50      # in the runner `homelan` netns
LAN_PORT=8080
PAIR_VNI=4000               # the pair's vrf_id / conntrack zone / realm (labz)
CT_A=10100                  # VM-A: the pair target, on node-2 (vpc.sh)
CT_A_IP=172.16.4.10
CT_B=10103                  # VM-B: the hairpin source, on node-1 (nat.sh)
CT_B_IP=172.16.6.20
ZONE_B=laby
VNET_B=layv
VIP_TIMEOUT_S=90            # how long a VIP move may take (assertion 3)

SECONDS=0
failures=""

note_fail() { # note_fail <assertion number> <message>
  failures="$failures $1"
  log "ASSERTION $1 FAILED: $2"
}

nat_vip_on() { # nat_vip_on <1|2> — does this node hold 10.10.40.101 on vmbr1.40?
  lab_ssh "$1" 'ip -4 -o addr show dev vmbr1.'"$POOL_VLAN"' 2>/dev/null' |
    awk -v addr="$POOL_VIP" '{ split($4, f, "/"); if (f[1] == addr) found = 1 } END { exit !found }'
}

# lan_probe <outfile> — one HTTP GET from the LAN client (homelan netns, on the
# pool segment) to the public address. Exits 0 when the reply body is
# NAT-LAB-OK (the responder's /tmp/natlab/index.html, nat.sh's 4b).
lan_probe() {
  local out
  out="$(sudo ip netns exec homelan curl -sf --max-time 6 "http://$POOL_VIP:$LAN_PORT/" 2>/dev/null)" &&
    printf '%s\n' "$out" | grep -q '^NAT-LAB-OK$'
}

# hairpin_probe — one HTTP GET from VM-B (in the second VPC) to the public
# address. Exits 0 when the reply carries the responder's 200 OK line. The
# whole remote command goes to lab_ssh as ONE argument: ssh joins its arguments
# with spaces and the remote shell reparses them, so a multi-arg
# `bash -c '<pipeline>'` loses its quoting — the GET string ends up as printf's
# $0 and the `nc` pipe runs host-side on node-1 with empty stdin, so the probe
# never sends a request (that is what made every earlier assertion-2 run fail
# before the hairpin path was ever exercised). Building the command in a
# variable keeps the container-side pipeline intact.
hairpin_probe() {
  local out remote_cmd
  remote_cmd="pct exec $CT_B -- bash -c 'printf \"GET / HTTP/1.0\\r\\n\\r\\n\" | timeout 6 nc -w5 $POOL_VIP $LAN_PORT'"
  out="$(lab_ssh 1 "$remote_cmd" 2>/dev/null)" &&
    printf '%s\n' "$out" | grep -qi '200 OK'
}

# hairpin_diag — bounded diagnostics for the assertion-2 hairpin path, run only
# when the (fixed) probe still fails. Mirrors nat.sh's LAN banner: start the
# node-1 captures first, run one probe inside the window, read the captures,
# then the routing decisions, the nft counters, conntrack and the guest view,
# and finish with a one-line HAIRPIN DIAG naming the first broken hop. Called
# as `hairpin_diag || log ...` so nothing here can abort the assertion run.
hairpin_diag() {
  log "ERROR: hairpin diagnostics: bounded captures (10 s) on node-1 and node-2 while one probe runs from VM-B — node-1: layv, vrfbr_laby, vmbr1.$POOL_VLAN, vrfbr_labz, labv + the outer VXLAN; node-2: vrfvx_labz, vrfbr_labz, labv, vmbr1.$POOL_VLAN, the PVE guest-firewall devices (veth/fwln/fwpr ${CT_A}) + the outer VXLAN; then the nft counters (zone/pre/guard/post), the rules, conntrack and the guest view"
  log "ERROR: hairpin diagnostics (#946): node-2 also gets the per-rule iptables counters (veth${CT_A}i0-IN/OUT, PVEFW-FORWARD, PVEFW-FWBR-IN/OUT), the nft rules that counted (the zone foreign_drop), the rp_filter values, conntrack -S, the fwbr topology and a bounded nft monitor trace of the REPLY tuple (guest -> VIP) at prerouting -301"
  log "ERROR: hairpin diagnostics (#947): node-2 adds the reply-routing probes — ip route get VIP with mark 0x80000000 and iif labv/vrfbr_labz, the realm-4000 return table (10400), and every table carrying 10.10.40.0/24 or a default (the BGP/EVPN reachability); node-1 adds the vrfvx_labz capture, the VIP in the flow conntrack (the un-SNAT), foreign_guard in the nft dump and the post-un-SNAT route to VM-B"
  # Per-interface captures (an ABSENT bridge is itself a finding) + one `any`
  # capture for the outer VXLAN. All end by themselves (10 s or the cap).
  lab_ssh 1 "rm -f /tmp/hp-cap-*.txt; for i in layv vrfbr_laby vmbr1.$POOL_VLAN vrfbr_labz vrfvx_labz labv; do if ip link show \"\$i\" >/dev/null 2>&1; then setsid timeout 10 tcpdump -ni \"\$i\" -c 15 'tcp port $LAN_PORT or arp or host $CT_B_IP or host $CT_A_IP' >/tmp/hp-cap-\$i.txt 2>&1 & else echo \"\$i: ABSENT on node-1\" >/tmp/hp-cap-\$i.txt; fi; done; setsid timeout 10 tcpdump -ni any -c 20 'udp port 4789 or tcp port $LAN_PORT' >/tmp/hp-cap-any.txt 2>&1 &" >/dev/null 2>&1 || true
  sleep 1
  echo '--- VM-B (container '"$CT_B"', '"$CT_B_IP"'): ip route + ip neigh (before the probe) ---'
  lab_ssh 1 'pct exec '"$CT_B"' -- ip route 2>&1 | head -n 5; echo ---; pct exec '"$CT_B"' -- ip neigh 2>&1 | head -n 6' 2>&1 || true
  # #944: one bounded `nft monitor trace` window around one probe. A temporary
  # chain just before `zone` (priority -301, one below raw) marks only this
  # hairpin tuple, so the trace shows the rule-by-rule path (zone -> pre ->
  # guard -> post) and which guard rule fired. The chain is deleted before the
  # next probe; a failure here is not fatal.
  hp_trace="$(lab_ssh 1 bash -s -- "$CT_B" "$POOL_VIP" "$LAN_PORT" <<'REMOTE' 2>&1 || true
set +e
ct=$1; vip=$2; port=$3
rm -f /tmp/hp-nft-trace.txt
timeout 9 nft monitor trace >/tmp/hp-nft-trace.txt 2>&1 &
monitor=$!
sleep 1
nft add chain inet nephos hp_trace '{ type filter hook prerouting priority -301; }' 2>&1
nft add rule inet nephos hp_trace iifname "layv" ip daddr "$vip" meta nftrace set 1 2>&1
pct exec "$ct" -- bash -c "printf 'GET / HTTP/1.0\r\n\r\n' | timeout 5 nc -w5 $vip $port; echo nc-rc=\$?" 2>&1
sleep 1
nft delete chain inet nephos hp_trace 2>&1
wait $monitor
echo '--- node-1: nft monitor trace for the hairpin probe (temporary hp_trace chain; last 220 lines) ---'
tail -n 220 /tmp/hp-nft-trace.txt
REMOTE
)"
  printf '%s\n' "$hp_trace"
  # #939 reply-path: start the node-2 (target-side) captures for the same probe
  # window. node-2 is where the guest reply has to appear (labv), be forwarded
  # (vrfbr_labz) and hairpin to the VIP owner (vmbr1.$POOL_VLAN). #946 adds the
  # PVE guest-firewall devices (veth/fwln/fwpr ${CT_A}) — the reply is seen on
  # veth${CT_A}i0 but not on labv, so the hops between them are captured too;
  # an ABSENT device is itself a finding. These run for 10 s and cover the probe
  # below.
  lab_ssh 2 "rm -f /tmp/hp2-cap-*.txt; for i in vrfvx_labz vrfbr_labz labv vmbr1.$POOL_VLAN veth${CT_A}i0 fwln${CT_A}i0 fwpr${CT_A}p0; do if ip link show \"\$i\" >/dev/null 2>&1; then setsid timeout 10 tcpdump -ni \"\$i\" -c 15 'tcp port $LAN_PORT or arp or host $POOL_VIP or host $CT_A_IP' >/tmp/hp2-cap-\$i.txt 2>&1 & else echo \"\$i: ABSENT on node-2\" >/tmp/hp2-cap-\$i.txt; fi; done; setsid timeout 10 tcpdump -ni any -c 44 'udp port 4789 or tcp port $LAN_PORT' >/tmp/hp2-cap-any.txt 2>&1 &" >/dev/null 2>&1 || true
  # #946: a bounded `nft monitor trace` on node-2 for the REPLY tuple (guest ->
  # VIP), at prerouting -301 like node-1's hp_trace. It answers whether the
  # reply ever reaches the IP prerouting hook (and with which iif/mark) or dies
  # in the PVE bridged layer before it — the zone chain's foreign_drop and the
  # PVEFW-FORWARD INVALID drop are the two dst-keyed drops it separates. The
  # probe below runs inside the window; the chain is deleted after it and the
  # monitor is given time to flush before the file is read. Not fatal.
  lab_ssh 2 "rm -f /tmp/hp2-nft-trace.txt; setsid timeout 12 nft monitor trace >/tmp/hp2-nft-trace.txt 2>&1 &" >/dev/null 2>&1 || true
  sleep 1
  lab_ssh 2 "nft delete chain inet nephos hp_trace2 2>/dev/null; nft add chain inet nephos hp_trace2 '{ type filter hook prerouting priority -301; }' && nft add rule inet nephos hp_trace2 ip saddr $CT_A_IP tcp sport $LAN_PORT ip daddr $POOL_VIP meta nftrace set 1" >/dev/null 2>&1 ||
    log "WARNING: the node-2 reply trace chain could not be added — the layer evidence falls back to the counters"
  # One probe inside the capture window, with its exit code and raw output.
  hp_probe_out="$(lab_ssh 1 "pct exec $CT_B -- bash -c 'printf \"GET / HTTP/1.0\\r\\n\\r\\n\" | timeout 6 nc -w5 $POOL_VIP $LAN_PORT; echo nc-rc=\$?'" 2>/dev/null || true)"
  echo '--- VM-B probe (nc to the VIP from inside the container, raw output + exit code) ---'
  printf '%s\n' "${hp_probe_out:-(no output)}"
  # #946: stop the node-2 reply trace; the monitor exits at its 12 s cap and
  # flushes on exit — the wait loop below gives it time before the file is read.
  lab_ssh 2 'nft delete chain inet nephos hp_trace2 2>/dev/null; true' >/dev/null 2>&1 || true
  sleep 8 # let the node-1 captures finish (10 s cap) before reading them
  for _ in $(seq 1 12); do
    lab_ssh 2 'pgrep -x timeout >/dev/null 2>&1' || break
    sleep 1
  done
  hp_cap_layv="$(lab_ssh 1 'cat /tmp/hp-cap-layv.txt 2>/dev/null' 2>/dev/null || true)"
  hp_cap_laby="$(lab_ssh 1 'cat /tmp/hp-cap-vrfbr_laby.txt 2>/dev/null' 2>/dev/null || true)"
  hp_cap_pool="$(lab_ssh 1 "cat /tmp/hp-cap-vmbr1.$POOL_VLAN.txt 2>/dev/null" 2>/dev/null || true)"
  hp_cap_labz="$(lab_ssh 1 'cat /tmp/hp-cap-vrfbr_labz.txt 2>/dev/null' 2>/dev/null || true)"
  hp_cap_labz_vx="$(lab_ssh 1 'cat /tmp/hp-cap-vrfvx_labz.txt 2>/dev/null' 2>/dev/null || true)"
  hp_cap_labv="$(lab_ssh 1 'cat /tmp/hp-cap-labv.txt 2>/dev/null' 2>/dev/null || true)"
  hp_cap_any="$(lab_ssh 1 'cat /tmp/hp-cap-any.txt 2>/dev/null' 2>/dev/null || true)"
  echo '--- node-1 capture: layv (VM-B'"'"'s bridge — the probe leaves / the reply returns here) ---'
  printf '%s\n' "${hp_cap_layv:-(empty)}"
  echo '--- node-1 capture: vrfbr_laby ---'
  printf '%s\n' "${hp_cap_laby:-(empty)}"
  echo "--- node-1 capture: vmbr1.$POOL_VLAN (the pool/VIP bridge) ---"
  printf '%s\n' "${hp_cap_pool:-(empty)}"
  echo '--- node-1 capture: vrfbr_labz (hairpin egress toward node-2 + reply ingress) ---'
  printf '%s\n' "${hp_cap_labz:-(empty)}"
  echo '--- node-1 capture: vrfvx_labz (node-1 side of the labz VXLAN — where the reply from node-2 lands) ---'
  printf '%s\n' "${hp_cap_labz_vx:-(empty)}"
  echo '--- node-1 capture: labv (ABSENT on node-1 is expected — VM-B lives on layv) ---'
  printf '%s\n' "${hp_cap_labv:-(empty)}"
  echo '--- node-1 capture: any (udp/4789 = the outer VXLAN to/from node-2) ---'
  printf '%s\n' "${hp_cap_any:-(empty)}"
  echo '--- node-1: ip -4 rule show (is pref-840 "to '"$CT_A_IP"' fwmark 0x40000000" present?) ---'
  hp_rules="$(lab_ssh 1 'ip -4 rule show 2>&1' || true)"
  printf '%s\n' "$hp_rules"
  echo '--- node-1: routing decisions for the hairpin target. NOTE: the "from '"$CT_B_IP"'" form answers ENETUNREACH for ANY foreign source (kernel source validation in the simulation, verified on the runner), so the mark/iif forms are the meaningful ones ---'
  lab_ssh 1 'ip route get '"$CT_A_IP"' 2>&1; echo ---; ip route get '"$CT_A_IP"' mark 0x40000000 2>&1; echo ---; ip route get '"$CT_A_IP"' from '"$CT_B_IP"' 2>&1; echo ---; ip route get '"$CT_A_IP"' iif layv 2>&1; echo ---; ip route get '"$CT_B_IP"' 2>&1; echo ---; ip route get '"$CT_B_IP"' mark 0x80000000 2>&1' 2>&1 || true
  echo '--- node-1: nft counters (zone/pre/guard/post — which rule saw the hairpin packet?) ---'
  hp_nft="$(lab_ssh 1 'nft -a list chain inet nephos zone 2>&1; echo ---; nft -a list chain inet nephos pre 2>&1; echo ---; nft -a list chain inet nephos guard 2>&1; echo ---; nft -a list chain inet nephos foreign_guard 2>&1; echo ---; nft -a list chain inet nephos post 2>&1' 2>&1 || true)"
  printf '%s\n' "$hp_nft"
  echo '--- node-1: conntrack for the hairpin flow (VM-B and VM-A addresses) ---'
  hp_ct="$(lab_ssh 1 'command -v conntrack >/dev/null 2>&1 && conntrack -L 2>/dev/null | grep -E "'"$CT_B_IP|$CT_A_IP|$POOL_VIP"'" | head -n 12 || echo "(no entry, or conntrack-tools missing)"' 2>&1 || true)"
  printf '%s\n' "$hp_ct"
  # --- node-2 (the target side): the reply path the node-1 captures cannot see.
  # Names whether node-2 (i) never saw the guest's reply, (ii) dropped it in
  # guard (which rule), or (iii) has no route to the VIP / return-mark missing.
  hp_n2_labv="$(lab_ssh 2 'cat /tmp/hp2-cap-labv.txt 2>/dev/null' 2>/dev/null || true)"
  hp_n2_labz="$(lab_ssh 2 'cat /tmp/hp2-cap-vrfbr_labz.txt 2>/dev/null' 2>/dev/null || true)"
  hp_n2_vx="$(lab_ssh 2 'cat /tmp/hp2-cap-vrfvx_labz.txt 2>/dev/null' 2>/dev/null || true)"
  hp_n2_pool="$(lab_ssh 2 "cat /tmp/hp2-cap-vmbr1.$POOL_VLAN.txt 2>/dev/null" 2>/dev/null || true)"
  hp_n2_any="$(lab_ssh 2 'cat /tmp/hp2-cap-any.txt 2>/dev/null' 2>/dev/null || true)"
  echo '--- node-2 capture: labv (VM-A'"'"'s bridge — the guest reply should appear here) ---'
  printf '%s\n' "${hp_n2_labv:-(empty)}"
  echo '--- node-2 capture: vrfbr_labz (reply forwarding toward the pool) ---'
  printf '%s\n' "${hp_n2_labz:-(empty)}"
  echo '--- node-2 capture: vrfvx_labz (outer VXLAN from node-1) ---'
  printf '%s\n' "${hp_n2_vx:-(empty)}"
  echo "--- node-2 capture: vmbr1.$POOL_VLAN (the reply should hairpin to the VIP owner here) ---"
  printf '%s\n' "${hp_n2_pool:-(empty)}"
  echo '--- node-2 capture: any (udp/4789 + tcp/8080) ---'
  printf '%s\n' "${hp_n2_any:-(empty)}"
  echo '--- node-2: conntrack for the hairpin flow (VIP and VM-A addresses) ---'
  hp_n2_ct="$(lab_ssh 2 'command -v conntrack >/dev/null 2>&1 && conntrack -L 2>/dev/null | grep -E "'"$POOL_VIP|$CT_A_IP"'" | head -n 8 || echo "(no entry, or conntrack-tools missing)"' 2>&1 || true)"
  printf '%s\n' "$hp_n2_ct"
  echo '--- node-2: return route to the VIP (the reply must reach the VIP owner) ---'
  hp_n2_route="$(lab_ssh 2 "echo == ip -4 rule show ==; ip -4 rule show 2>&1 | grep -E '^(800|840|860|900):'; echo ---; ip route get $POOL_VIP 2>&1; echo ---; ip route get $POOL_VIP from $CT_A_IP 2>&1; echo ---; ip route get $POOL_VIP mark 0x80000000 2>&1; echo ---; ip route get $POOL_VIP mark 0x80000000 iif labv 2>&1; echo ---; ip route get $POOL_VIP mark 0x80000000 iif vrfbr_labz 2>&1; echo == ip route show table 10400 ==; ip route show table 10400 2>&1; echo == ip route show table all ==; ip route show table all 2>/dev/null | grep -E '10[.]10[.]40|default'" 2>&1 || true)"
  printf '%s\n' "$hp_n2_route"
  echo '--- node-2: guard/post counters (which rule saw or dropped the reply?) ---'
  hp_n2_nft="$(lab_ssh 2 'nft -a list chain inet nephos guard 2>&1; echo ---; nft -a list chain inet nephos post 2>&1' 2>&1 || true)"
  printf '%s\n' "$hp_n2_nft"
  # --- #946: the missing node-2 layers between the guest veth and labv. The
  # reply is generated (seen on veth${CT_A}i0) but never reaches labv; these
  # reads name the exact rule/layer that eats it: the per-hop captures, the
  # node-2 reply trace, the PVE iptables per-rule counters, the nft rules that
  # counted (the zone foreign_drop), rp_filter, conntrack -S, the fwbr topology
  # and the guest's own view (which MAC the reply uses for its gateway).
  hp_n2_fw_hops=""
  hp_n2_veth_reply_n=0; hp_n2_fwln_reply_n=0; hp_n2_fwpr_reply_n=0
  for i in veth"$CT_A"i0 fwln"$CT_A"i0 fwpr"$CT_A"p0; do
    hp_n2_fwcap="$(lab_ssh 2 "cat /tmp/hp2-cap-$i.txt 2>/dev/null" 2>/dev/null || true)"
    echo "--- node-2 capture: $i (the reply's hop toward labv) ---"
    printf '%s\n' "${hp_n2_fwcap:-(empty)}"
    hp_n2_fw_n="$(printf '%s\n' "${hp_n2_fwcap:-}" | grep -c "$CT_A_IP\.$LAN_PORT > $POOL_VIP" || true)"
    hp_n2_fw_hops="$hp_n2_fw_hops $i=$hp_n2_fw_n"
    case "$i" in
      veth*) hp_n2_veth_reply_n="$hp_n2_fw_n" ;;
      fwln*) hp_n2_fwln_reply_n="$hp_n2_fw_n" ;;
      fwpr*) hp_n2_fwpr_reply_n="$hp_n2_fw_n" ;;
    esac
  done
  echo '--- node-2: nft trace for the reply tuple (prerouting -301 — did the reply reach the IP layer, and with which iif/mark?) ---'
  hp_n2_trace="$(lab_ssh 2 'tail -n 120 /tmp/hp2-nft-trace.txt 2>/dev/null' 2>/dev/null || true)"
  printf '%s\n' "${hp_n2_trace:-(empty)}"
  hp_n2_trace_n="$(lab_ssh 2 "grep -c '$CT_A_IP' /tmp/hp2-nft-trace.txt 2>/dev/null || true" 2>/dev/null || true)"
  hp_n2_trace_n="${hp_n2_trace_n:-0}"
  echo "node-2 trace lines mentioning the guest: $hp_n2_trace_n"
  echo '--- node-2: PVE guest-firewall per-rule counters (iptables -nvL) — which rule saw or dropped the reply? ---'
  hp_n2_ipt="$(lab_ssh 2 'for c in veth'"$CT_A"'i0-IN veth'"$CT_A"'i0-OUT PVEFW-FORWARD PVEFW-FWBR-IN PVEFW-FWBR-OUT; do echo "== $c =="; iptables -nvL "$c" 2>&1 | head -n 30; done' 2>&1 || true)"
  printf '%s\n' "$hp_n2_ipt"
  # iptables -nvL (legacy) does not print the match text, so the INVALID drop is
  # identified by position: it is the first rule of PVEFW-FORWARD (iptables-save
  # order: INVALID DROP, RELATED/ESTABLISHED ACCEPT, then the two physdev jumps).
  hp_n2_ipt_invalid="$(printf '%s\n' "$hp_n2_ipt" | awk '/^== PVEFW-FORWARD ==$/{f=1;next} /^== /{f=0} f && /^ *[0-9]/{print $1; exit}')"
  hp_n2_ipt_invalid="${hp_n2_ipt_invalid:-?}"
  hp_n2_ipt_counted="$(printf '%s\n' "$hp_n2_ipt" | awk '/^== /{c=$2} /^ *[1-9]/{n[c]++} END{for(k in n) printf "%s:%d ", k, n[k]}')"
  echo '--- node-2: the same chains as iptables-save (rule identity) + the mangle marks (mark=10100 on the conntrack entry) ---'
  lab_ssh 2 'iptables-save 2>/dev/null | grep -E "PVEFW-FWBR|veth'"$CT_A"'i0" | head -n 30; echo "-- mangle --"; iptables-save -t mangle 2>/dev/null | head -n 20' 2>&1 | sed 's/^/    /' || true
  echo '--- node-2: every nft rule that counted packets (the zone foreign_drop and friends) ---'
  hp_n2_nftcnt="$(lab_ssh 2 'nft -a list ruleset 2>/dev/null | grep -E "counter packets [1-9]"' 2>&1 || true)"
  printf '%s\n' "${hp_n2_nftcnt:-(none)}"
  # The zone chain's foreign_drop is the only counted rule with `iifname !=`
  # (it drops daddr-VIP packets arriving on any interface outside the bridge set).
  hp_n2_foreign_n="$(printf '%s\n' "$hp_n2_nftcnt" | grep 'iifname !=' | sed -n 's/.*counter packets \([0-9]*\).*/\1/p' | head -n 1)"
  hp_n2_foreign_n="${hp_n2_foreign_n:-0}"
  echo '--- node-2: rp_filter (source validation) on the reply datapath ---'
  hp_n2_rpf="$(lab_ssh 2 'for d in all default vmbr1.'"$POOL_VLAN"' vrfbr_labz labv veth'"$CT_A"'i0 fwln'"$CT_A"'i0 fwpr'"$CT_A"'p0 fwbr'"$CT_A"'i0; do printf "%s=" "$d"; sysctl -n "net.ipv4.conf.$d.rp_filter" 2>/dev/null || echo "?"; done | tr "\n" " "' 2>&1 || true)"
  printf '%s\n' "$hp_n2_rpf"
  echo '--- node-2: conntrack -S (stats — where packets die in conntrack) ---'
  hp_n2_cts="$(lab_ssh 2 'command -v conntrack >/dev/null 2>&1 && conntrack -S 2>&1 | head -n 2 || echo "(conntrack-tools missing)"' 2>&1 || true)"
  printf '%s\n' "$hp_n2_cts"
  echo '--- node-2: the fwbr topology, labv ports/FDB and the guest view (which MAC does the reply use for its gateway?) ---'
  lab_ssh 2 'ip -br link 2>&1 | grep -E "fwbr|fwln|fwpr|veth'"$CT_A"'i0|labv"; echo --; bridge link show 2>&1 | grep -E "fwbr'"$CT_A"'|labv" | head -n 12; echo --; bridge fdb show dev labv 2>&1 | head -n 8; echo --; pct exec '"$CT_A"' -- ip route 2>&1 | head -n 3; echo --; pct exec '"$CT_A"' -- ip neigh 2>&1 | head -n 5' 2>&1 | sed 's/^/    /' || true
  echo '--- VM-B: ip neigh (after the probe — did the VIP/gateway resolve?) ---'
  lab_ssh 1 'pct exec '"$CT_B"' -- ip neigh 2>&1 | head -n 6' 2>&1 || true
  # --- the one-line summary: name the first broken hop ---
  hp_layv_n="$(printf '%s\n' "${hp_cap_layv:-}" | grep -c '8080' || true)"
  hp_labz_n="$(printf '%s\n' "${hp_cap_labz:-}" | grep -c '8080' || true)"
  hp_any_n="$(printf '%s\n' "${hp_cap_any:-}" | grep -cE '4789|8080' || true)"
  hp_layv_reply_n="$(printf '%s\n' "${hp_cap_layv:-}" | grep -c "> $CT_B_IP" || true)"
  hp_rule840_n="$(printf '%s\n' "$hp_rules" | grep -cE '^0*840:' || true)"
  hp_guard_drops_n="$(printf '%s\n' "$hp_nft" | awk '/chain guard/,/^}/' | grep -E 'counter packets [1-9]' | grep -c 'drop' || true)"
  hp_probe_rc="$(printf '%s\n' "$hp_probe_out" | sed -n 's/.*nc-rc=\([0-9]*\).*/\1/p' | head -n 1)"
  # node-2 reply-path counters: did the guest reply reach node-2, did guard drop
  # it, and did it hairpin out toward the VIP owner?
  hp_n2_guest_reply_n="$(printf '%s\n' "${hp_n2_labv:-}" | grep -c "$CT_A_IP\." || true)"
  hp_n2_guard_drops_n="$(printf '%s\n' "$hp_n2_nft" | awk '/chain guard/,/^}/' | grep -E 'counter packets [1-9]' | grep -c 'drop' || true)"
  hp_n2_pool_n="$(printf '%s\n' "${hp_n2_pool:-}" | grep -c "$POOL_VIP" || true)"
  hp_broken="all outbound hops had traffic — see the captures/counters above for the reply path"
  hp_n2_broken="see the node-2 captures/counters above"
  if [ "${hp_layv_n:-0}" -eq 0 ]; then
    hp_broken="VM-B/layv: the probe never left VM-B (guest route/neigh, or the probe itself never ran)"
  elif [ "${hp_labz_n:-0}" -eq 0 ]; then
    hp_broken="node-1 zone-mark/DNAT/rule-840: the hairpin packet never reached vrfbr_labz (mark not set, DNAT missing, or realm routing failed)"
  elif [ "${hp_any_n:-0}" -eq 0 ]; then
    hp_broken="VXLAN: the packet reached vrfbr_labz but never left as udp/4789"
  elif [ "${hp_layv_reply_n:-0}" -eq 0 ]; then
    hp_broken="reply path: traffic went out (vrfbr_labz + VXLAN) but no reply reached VM-B on layv (reply-mark/860/conntrack-unSNAT/route-to-laby, or node-2 never answered)"
  fi
  # #946: the node-2 hop chain, most-specific first: veth -> fwln -> fwpr ->
  # labv (per-hop capture counts), then the two dst-keyed drops that can eat a
  # reply between veth and labv — the zone chain's foreign_drop (nft, prerouting)
  # and the PVEFW-FORWARD INVALID drop (iptables, bridged forward) — then the
  # reply-trace silence (never reached the IP hooks) and the guard/post counters.
  if [ "${hp_n2_veth_reply_n:-0}" -eq 0 ] && [ "${hp_n2_guest_reply_n:-0}" -eq 0 ]; then
    hp_n2_broken="node-2 never saw a reply from the guest ($CT_A_IP) — not even on veth${CT_A}i0/labv: VM-A did not answer, or the SYN never reached it"
  elif [ "${hp_n2_veth_reply_n:-0}" -gt 0 ] && [ "${hp_n2_fwln_reply_n:-0}" -eq 0 ]; then
    hp_n2_broken="node-2 PVE firewall bridge: the reply entered on veth${CT_A}i0 but never reached fwln${CT_A}i0 — dropped in the fwbr${CT_A}i0 layer (PVEFW-FORWARD INVALID-drop=${hp_n2_ipt_invalid:-?} pkts, PVEFW-FWBR-OUT counted rules:${hp_n2_ipt_counted:-none} — see the dumps above)"
  elif [ "${hp_n2_fwln_reply_n:-0}" -gt 0 ] && [ "${hp_n2_fwpr_reply_n:-0}" -eq 0 ]; then
    hp_n2_broken="node-2: the reply left fwln${CT_A}i0 but never reached fwpr${CT_A}p0 (the veth pair into labv)"
  elif [ "${hp_n2_fwpr_reply_n:-0}" -gt 0 ] && [ "${hp_n2_guest_reply_n:-0}" -eq 0 ]; then
    hp_n2_broken="node-2: the reply reached fwpr${CT_A}p0 but never appeared on labv (bridge forwarding / vnet layer)"
  elif [ "${hp_n2_guard_drops_n:-0}" -gt 0 ]; then
    hp_n2_broken="node-2 dropped the reply in guard ($hp_n2_guard_drops_n rule(s) with counters — see the node-2 guard dump above)"
  elif [ "${hp_n2_foreign_n:-0}" -gt 0 ]; then
    hp_n2_broken="node-2 zone chain foreign_drop counted $hp_n2_foreign_n packet(s): the reply (daddr $POOL_VIP) arrived on an interface outside the allowed bridge set and was dropped at prerouting"
  elif [ "${hp_n2_trace_n:-0}" -eq 0 ]; then
    hp_n2_broken="node-2: the reply never reached the IP prerouting hook (nft trace silent, foreign_drop=${hp_n2_foreign_n:-0}) — the drop is in the PVE bridged layer (PVEFW-FORWARD INVALID-drop=${hp_n2_ipt_invalid:-?} pkts) or L2; see the dumps above"
  elif [ "${hp_n2_pool_n:-0}" -eq 0 ]; then
    hp_n2_broken="node-2 accepted the reply but it never egressed vmbr1.$POOL_VLAN — no route to the VIP ($POOL_VIP) / return-mark-860 missing"
  fi
  log "HAIRPIN DIAG: probe-rc=${hp_probe_rc:-?} rule840=${hp_rule840_n:-0} guard-drop-rules-with-counters=${hp_guard_drops_n:-0} | layv-flow=${hp_layv_n:-0} layv-reply=${hp_layv_reply_n:-0} vrfbr_labz=${hp_labz_n:-0} vxlan-any=${hp_any_n:-0} | node-2: guest-reply=${hp_n2_guest_reply_n:-0} fw-hops${hp_n2_fw_hops} guard-drops=${hp_n2_guard_drops_n:-0} pool-egress=${hp_n2_pool_n:-0} ipt-invalid=${hp_n2_ipt_invalid:-?} ipt-counted=${hp_n2_ipt_counted:-none} nft-foreign-drop=${hp_n2_foreign_n:-0} trace=${hp_n2_trace_n:-0} rpfilter=${hp_n2_rpf:-?} | node-1 broken-hop: $hp_broken | node-2 broken-hop: $hp_n2_broken"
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

log "checking NAT on the lab ($POOL_VIP -> $CT_A_IP in VPC 1, hairpin source $CT_B_IP in VPC 2; pool gateway $POOL_GATEWAY)"

# --- assertion 1: the LAN client reaches VM-A through the public address ---
# Retried a few times: ARP for the VIP and the first conntrack entries settle
# right after keepalived elects a master (same shape as check-egress's probe).
ok1=""
for attempt in 1 2 3; do
  if lan_probe; then
    ok1=$attempt
    break
  fi
  if [ "$attempt" -lt 3 ]; then sleep 5; fi
done
if [ -n "$ok1" ]; then
  log "ASSERTION 1 OK: the LAN client $LAN_CLIENT reached $POOL_VIP:$LAN_PORT and got the reply back (passed on attempt $ok1)"
else
  note_fail 1 "the LAN client $LAN_CLIENT could not reach $POOL_VIP:$LAN_PORT (VM-A $CT_A_IP) after 3 attempts — SNAT/DNAT or the VIP on the master is not working"
fi

# --- assertion 2: VM-B in the second VPC reaches the same address (hairpin) ---
ok2=""
for attempt in 1 2 3; do
  if hairpin_probe; then
    ok2=$attempt
    break
  fi
  if [ "$attempt" -lt 3 ]; then sleep 5; fi
done
if [ -n "$ok2" ]; then
  log "ASSERTION 2 OK: VM-B (container $CT_B, $CT_B_IP in $VNET_B/$ZONE_B) reached $POOL_VIP:$LAN_PORT (hairpin) and got the reply back (passed on attempt $ok2)"
else
  note_fail 2 "VM-B (container $CT_B, $CT_B_IP) could not reach $POOL_VIP:$LAN_PORT (hairpin) after 3 attempts — the 0x40000000 mark, realm 4000 guard accept or source translation is not working"
  hairpin_diag || log "HAIRPIN diagnostics block hit an error (non-fatal) — see the output above"
  hairpin_reply_diag || log "HAIRPIN reply diagnostics block hit an error (non-fatal) — see the output above"
fi

# --- assertion 3: the same access fails closed while the VIP is not installed.
# Stopping keepalived on BOTH nodes removes the VIP everywhere (a single stop
# would just fail the address over to the other node, #732 territory). With the
# VIP gone, the zone chain drops the LAN probe (fib type != local) and the
# hairpin reply can no longer be delivered (no owner for 10.10.40.101), so a
# pass here proves the test cannot ride on a stale table or a leftover VIP.
if ! nat_vip_on 1 && ! nat_vip_on 2; then
  note_fail 3 "no node holds $POOL_VIP before the negative test — the positive assertions above cannot have passed"
else
  log "ASSERTION 3: stopping keepalived on both nodes; the probes below must FAIL (fails closed)"
  # A failed stop is not fatal here: the VIP-gone wait below reports it as a
  # failed assertion, and the restart still runs at the end of this block.
  lab_ssh 1 systemctl stop keepalived || true
  lab_ssh 2 systemctl stop keepalived || true
  gone=""
  t0=$SECONDS
  while [ $((SECONDS - t0)) -lt $VIP_TIMEOUT_S ]; do
    if ! nat_vip_on 1 && ! nat_vip_on 2; then
      gone=$((SECONDS - t0))
      break
    fi
    sleep 1
  done
  if [ -z "$gone" ]; then
    note_fail 3 "$POOL_VIP is still installed after stopping keepalived on both nodes ($VIP_TIMEOUT_S s)"
  else
    log "  $POOL_VIP disappeared after ${gone}s"
    if lan_probe; then
      note_fail 3 "the LAN probe to $POOL_VIP SUCCEEDED while no node held the VIP — traffic does not fail closed"
    else
      log "  LAN probe failed as expected while the VIP was down"
    fi
    if hairpin_probe; then
      note_fail 3 "the hairpin probe from VM-B ($CT_B) to $POOL_VIP SUCCEEDED while no node held the VIP — hairpin traffic does not fail closed"
    else
      log "  hairpin probe failed as expected while the VIP was down"
    fi
  fi
  # Restore: start keepalived on both nodes; priority 150 preempts on node-1.
  # A failed start is reported by the VIP-return wait below, not by set -e.
  log "  restarting keepalived on both nodes"
  lab_ssh 1 systemctl start keepalived || true
  lab_ssh 2 systemctl start keepalived || true
  ok_back=""
  t1=$SECONDS
  while [ $((SECONDS - t1)) -lt $VIP_TIMEOUT_S ]; do
    if nat_vip_on 1; then
      ok_back=$((SECONDS - t1))
      break
    fi
    sleep 1
  done
  if [ -n "$ok_back" ]; then
    log "  keepalived re-elected node-1 after ${ok_back}s; $POOL_VIP is held again"
  else
    note_fail 3 "keepalived did not bring $POOL_VIP back to node-1 within $VIP_TIMEOUT_S s of the restart"
  fi
fi

# --- assertion 4: the agent-rendered table and policy on the master ---
{
  log "ASSERTION 4: checking the rendered table and rules on node-1 (the master)"
  zone="$(lab_ssh 1 'nft list chain inet nephos zone 2>/dev/null' || true)"
  pre="$(lab_ssh 1 'nft list chain inet nephos pre 2>/dev/null' || true)"
  guard="$(lab_ssh 1 'nft list chain inet nephos guard 2>/dev/null' || true)"
  post="$(lab_ssh 1 'nft list chain inet nephos post 2>/dev/null' || true)"
  rules="$(lab_ssh 1 'ip -4 rule show 2>/dev/null' || true)"
  missing=0
  printf '%s\n' "$zone" | grep -q 'meta mark set meta mark | 0x40000000' ||
    { note_fail 4 "zone chain lacks the hairpin mark line (meta mark set meta mark | 0x40000000)"; missing=1; }
  printf '%s\n' "$zone" | grep -qF "\"$VNET_B\"" ||
    { note_fail 4 "zone chain lacks the hairpin source bridge \"$VNET_B\" (VM-B's VPC)"; missing=1; }
  printf '%s\n' "$pre" | grep -q "dnat ip to $CT_A_IP" ||
    { note_fail 4 "pre chain lacks the DNAT line for $CT_A_IP"; missing=1; }
  # nft re-renders the 0x0000ffff mask as decimal 65535 in `nft list` output
  # (run 7's node-2 guard dump shows "rt classid & 65535 == 4000"), so match
  # the mask in either rendering instead of the template's hex form only.
  printf '%s\n' "$guard" | grep -qE "rt classid & (65535|0x0*ffff) == $PAIR_VNI" ||
    { note_fail 4 "guard chain lacks the realm-$PAIR_VNI accept (rt classid & 65535/0xffff == $PAIR_VNI)"; missing=1; }
  printf '%s\n' "$guard" | grep -q '0x40000000' ||
    { note_fail 4 "guard chain lacks the hairpin mark (0x40000000) accepts"; missing=1; }
  printf '%s\n' "$post" | grep -q "snat ip to $POOL_VIP" ||
    { note_fail 4 "post chain lacks the source translation to $POOL_VIP"; missing=1; }
  # The destination prints before the fwmark, so match both tokens on the 840
  # line without assuming their order (nat.sh's rule_840_on has the details).
  printf '%s\n' "$rules" |
    awk -v ip="$CT_A_IP" '
      $1 ~ /^0*840:$/ && index($0, "0x40000000") && index($0, ip) { found = 1 }
      END { exit !found }' ||
    { note_fail 4 "ip rule show lacks the pref-840 hairpin rule (fwmark 0x40000000 to $CT_A_IP)"; missing=1; }
  printf '%s\n' "$rules" | grep -E '^0*800:.*'"$CT_A_IP" ||
    { note_fail 4 "ip rule show lacks the pref-800 ingress rule (iif vmbr1.$POOL_VLAN to $CT_A_IP)"; missing=1; }
  printf '%s\n' "$rules" | grep -E '^0*860:.*'"$CT_A_IP" ||
    { note_fail 4 "ip rule show lacks the pref-860 return rule (from $CT_A_IP)"; missing=1; }
  # #947: the hairpin reply rule carries the guest's reply back into the second
  # VPC's VRF table (VM-B's subnet); print its JSON row so the exact identity
  # the agent matches on stays visible in the log.
  printf '%s\n' "$rules" | grep -E '^0*845:.*from '"$CT_A_IP"'.* to 172\.16\.6\.0/24 .*fwmark 0x40000000' ||
    { note_fail 4 "ip rule show lacks the pref-845 hairpin reply rule (from $CT_A_IP to 172.16.6.0/24 fwmark 0x40000000)"; missing=1; }
  printf '%s\n' "$rules" | grep -E '^0*846:.*to '"$CT_A_IP"' iif '"$VNET_B"' ' ||
    { note_fail 4 "ip rule show lacks the pref-846 source-check rule (iif $VNET_B to $CT_A_IP)"; missing=1; }
  lab_ssh 1 'ip -4 -j -d -N rule show 2>/dev/null | tr "{" "\n" | grep -E "\"priority\":84[56]"' || true
  if nat_vip_on 1; then
    log "ASSERTION 4 OK: zone/pre/guard/post carry the hairpin and pair lines, ip rule show carries the pref-800/840/845/846/860 policy for $CT_A_IP, and node-1 holds the VIP $POOL_VIP"
  else
    note_fail 4 "node-1 does not hold $POOL_VIP on vmbr1.$POOL_VLAN — keepalived is not the master (the nft/rule checks above still ran: missing=$missing)"
  fi
}

# --- the state a reader needs, after everything above mutated it ---
log "=== final state ==="
for n in 1 2; do
  log "node-$n: VIP $POOL_VIP $(nat_vip_on "$n" && echo held || echo not-held) on vmbr1.$POOL_VLAN; keepalived $(lab_ssh "$n" 'systemctl is-active keepalived' 2>/dev/null || echo unknown)"
  log "node-$n: rules:"
  lab_ssh "$n" 'ip -4 rule show 2>/dev/null' | grep -E '^0*(800|801|840|860|900):' ||
    log "  (no pair/egress policy rules)"
  lab_ssh "$n" 'nft list chain inet nephos guard 2>/dev/null; nft list chain inet nephos post 2>/dev/null' |
    grep -E '0x40000000|dnat|snat|rt classid' || true
  lab_ssh "$n" 'tail -n 6 /var/log/nephos-egress-notify.log 2>/dev/null' || true
done

if [ -n "$failures" ]; then
  log "RESULT: FAILED assertions:$failures"
  exit 1
fi
log "RESULT: all four NAT assertions passed (${SECONDS}s)"