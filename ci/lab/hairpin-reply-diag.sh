#!/usr/bin/env bash
# Node-1 (VIP owner) reply-path diagnostics for the hairpin flow (#947 question 2),
# sourced by check-nat.sh. The guest's SYN-ACK reaches node-1 over the VPC VXLAN;
# this names what node-1 does with it: the un-SNAT, the routing decision (which
# ip rule / table), and the forward-guard rule that counts or drops it. It also
# adds the kernel's own drop evidence (skb:kfree_skb reasons, nstat deltas) and,
# only when the agent has not installed the reply rule, tries the candidate rule
# on the live host (and removes it again). Every command is
# bounded; nothing here can abort the assertion run (callers use `|| log`).

hairpin_reply_diag() {
  log "ERROR: hairpin reply diagnostics (#947 Q2): node-1 — nft trace of the REPLY (guest -> VIP, then after the un-SNAT guest -> VM-B), guard counter deltas for one probe, ip rule + the return/egress/VRF tables, rp_filter, conntrack zone 4000, then an on-host experiment with a candidate reverse rule (pref 845, removed afterwards)"
  lab_ssh 1 bash -s -- "$CT_A_IP" "$CT_B_IP" "$CT_B" "$POOL_VIP" "$LAN_PORT" <<'REMOTE' 2>&1 || true
set +e
guest=$1; src=$2; ct=$3; vip=$4; port=$5
cleanup() {
  nft delete chain inet nephos hp_trace3 >/dev/null 2>&1
  while ip -4 rule del pref 845 protocol 244 >/dev/null 2>&1; do :; done
}
trap cleanup EXIT
probe() { # one bounded hairpin probe from VM-B; prints nc-rc
  pct exec "$ct" -- bash -c "printf 'GET / HTTP/1.0\r\n\r\n' | timeout 5 nc -w4 $vip $port | head -n 1; echo nc-rc=\${PIPESTATUS[1]}" 2>&1
}
guardcnt() { nft -a list chain inet nephos guard 2>&1 | grep -E 'counter packets' | sed -E 's/^\s+//'; }
echo '--- node-1: ip -4 rule show (860/840/900 and any pref 845) ---'
ip -4 rule show 2>&1
for t in 10400 98; do
  echo "--- node-1: ip route show table $t ---"
  ip -4 route show table "$t" 2>&1 | head -n 20
done
echo '--- node-1: ip vrf show ---'
ip vrf show 2>&1 | head -n 10
echo '--- node-1: every route that mentions a VPC subnet (table all) ---'
ip -4 route show table all 2>&1 | grep -E '172\.16\.(4|6)\.|vrf_laby|vrf_labz' | head -n 30
echo '--- node-1: rp_filter ---'
for d in all default vmbr1.40 vrfbr_labz vrfvx_labz vrf_labz vrfbr_laby vrf_laby layv; do
  printf '%s=%s ' "$d" "$(sysctl -n net.ipv4.conf.$d.rp_filter 2>/dev/null || echo '?')"
done
echo
echo '--- node-1: sysctl bridge-nf-call-iptables (is the un-SNAT done in the bridge layer?) ---'
sysctl net.bridge.bridge-nf-call-iptables 2>&1
guardcnt >/tmp/hp3-guard-before.txt
rm -f /tmp/hp3-trace.txt
tr=/sys/kernel/tracing; [ -d $tr ] || tr=/sys/kernel/debug/tracing
nstat -n >/dev/null 2>&1
for d in layv vrfbr_laby vrfbr_labz vmbr1.40; do
  rm -f "/tmp/hp3-cap-$d.txt"
  ip link show "$d" >/dev/null 2>&1 && timeout 9 tcpdump -ni "$d" -c 12 "tcp port $port or host $src" >"/tmp/hp3-cap-$d.txt" 2>&1 &
done
timeout 10 nft monitor trace >/tmp/hp3-trace.txt 2>&1 &
mon=$!
sleep 1
if [ -d $tr ]; then
  echo 0 >$tr/tracing_on; : >$tr/trace; echo 1 >$tr/events/skb/kfree_skb/enable; echo 1 >$tr/tracing_on
fi
nft delete chain inet nephos hp_trace3 >/dev/null 2>&1
nft add chain inet nephos hp_trace3 '{ type filter hook prerouting priority -301; }' 2>&1
nft add rule inet nephos hp_trace3 ip saddr "$guest" ip daddr "$vip" tcp sport "$port" meta nftrace set 1 2>&1
echo '--- baseline probe (no experimental rule) ---'
probe
sleep 1
nft delete chain inet nephos hp_trace3 2>&1
wait $mon
if [ -d $tr ]; then
  echo 0 >$tr/tracing_on; echo 0 >$tr/events/skb/kfree_skb/enable
  echo '--- node-1: kernel skb:kfree_skb during that probe (location + reason; IP_RPFILTER/IP_NOROUTE/NETFILTER_DROP name the layer) ---'
  grep -E 'kfree_skb' $tr/trace | grep -E 'protocol=2048' | sed -E 's/.*location=([^ ]+).*reason: *([A-Z_0-9]+).*/\1 \2/' | sort | uniq -c | sort -rn | head -n 12
else
  echo '--- node-1: no tracefs, kfree_skb evidence unavailable ---'
fi
echo '--- node-1: nstat IP counters moved during that probe (NoRoutes / AddrErrors / Discards / Hdr) ---'
nstat -z 2>/dev/null | grep -E 'IpInAddrErrors|IpExtInNoRoutes|IpInDiscards|IpInHdrErrors|IpOutNoRoutes|IpOutDiscards|IpForwDatagrams|IpExtInTruncatedPkts' | awk '$2 != 0'
for d in layv vrfbr_laby vrfbr_labz vmbr1.40; do
  echo "--- node-1 capture during the probe: $d ---"
  head -n 14 "/tmp/hp3-cap-$d.txt" 2>&1 | cut -c1-200
done
echo '--- node-1: route simulation for the reply (iif forms; from-forms can answer ENETUNREACH in the simulation) ---'
for i in vrfbr_labz vrf_labz; do
  echo "== iif $i =="
  ip route get "$src" from "$guest" iif "$i" mark 0xc0000000 2>&1 | head -n 3
done
guardcnt >/tmp/hp3-guard-after.txt
echo '--- node-1: guard rules whose counters moved during that one probe (before -> after) ---'
diff /tmp/hp3-guard-before.txt /tmp/hp3-guard-after.txt 2>&1 | grep -E '^[<>]' | cut -c1-260
echo '--- node-1: nft trace of the REPLY (last 60 lines; the verdict line names the rule) ---'
tail -n 60 /tmp/hp3-trace.txt | cut -c1-330
echo '--- node-1: conntrack zone 4000 (the hairpin entry: un-SNAT target and state) ---'
conntrack -L -w 4000 2>/dev/null | grep -E "$src" | head -n 6
# The experiment: the missing reverse route (skipped once the agent installs it).
if ip -4 rule show 2>/dev/null | grep -qE '^845:.*proto 242'; then
  echo '--- the agent already installed the pref-845 reply rule: experiments skipped ---'
  ip -4 rule show 2>&1 | grep -E '^84[56]:'
  ip -4 -j -d -N rule show 2>/dev/null | tr '{' '\n' | grep -E '"priority":84[56]'
  rm -f /tmp/hp3-guard-before.txt /tmp/hp3-guard-after.txt /tmp/hp3-trace.txt /tmp/hp3-cap-*.txt
  exit 0
fi
# Route the reply into the source VPC with the source VRF's own table (same
# shape as the forward pref 840 rule).
tbl=$(ip vrf show vrf_laby 2>/dev/null | awk '$1=="vrf_laby"{print $2}')
echo "--- experiment: vrf_laby table=${tbl:-?}; add pref 845 from $guest/32 to 172.16.6.0/24 fwmark 0x40000000/0x40000000 lookup <vrf_laby table> suppress_prefixlength 0 ---"
if [ -n "$tbl" ]; then
  guardcnt >/tmp/hp3-guard-before.txt
  ip -4 rule add pref 845 from "$guest/32" to 172.16.6.0/24 fwmark 0x40000000/0x40000000 lookup "$tbl" suppress_prefixlength 0 protocol 244 2>&1
  ip -4 rule show 2>&1 | grep -E '^845:'
  probe
  guardcnt >/tmp/hp3-guard-after.txt
  echo '--- node-1 experiment: guard rules whose counters moved ---'
  diff /tmp/hp3-guard-before.txt /tmp/hp3-guard-after.txt 2>&1 | grep -E '^[<>]' | cut -c1-260
  ip -4 rule del pref 845 protocol 244 2>&1
else
  echo 'no vrf_laby table: experiment skipped'
fi
echo '--- experiment 2: the same rule through the egress table 98 (suppress the default) ---'
guardcnt >/tmp/hp3-guard-before.txt
ip -4 rule add pref 845 from "$guest/32" fwmark 0x40000000/0x40000000 lookup 98 suppress_prefixlength 0 protocol 244 2>&1
probe
guardcnt >/tmp/hp3-guard-after.txt
diff /tmp/hp3-guard-before.txt /tmp/hp3-guard-after.txt 2>&1 | grep -E '^[<>]' | cut -c1-260
ip -4 rule del pref 845 protocol 244 2>&1
echo '--- node-1: rules after cleanup (no pref 845 must remain) ---'
ip -4 rule show 2>&1 | grep -cE '^845:'
rm -f /tmp/hp3-guard-before.txt /tmp/hp3-guard-after.txt /tmp/hp3-trace.txt /tmp/hp3-cap-*.txt
REMOTE
}
