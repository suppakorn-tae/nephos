#!/usr/bin/env bash
# Builds the second test container (10101) on node-1, attached to the vnet bridge
# with MTU 1450 (#355), so check-mtu.sh can prove the VXLAN MTU between two
# hosts and to the internet. Runs after vpc.sh; safe to re-run. The values it
# creates are documented in ci/lab/README.md.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# --- the lab values (issue #355; the same addresses as ci/lab/README.md) ---
VNET=labv
GATEWAY=172.16.4.1
CT_ID=10101
CT_IP=172.16.4.11
CT_MTU=1450
CT_PEER=10100  # the first test container, on node-2 (created by vpc.sh, #269)
TEMPLATE_MATCH=debian-13-standard

SECONDS=0

fail() {
  log "ERROR: $*"
  exit 1
}

# --- 1. Second container on node-1, attached to the vnet bridge. Same pattern
# as vpc.sh's container 10100 on node-2: the vnet already exists, so the CT only
# needs the bridge, an address in the subnet and the zone's MTU.
if lab_ssh 1 "test -f /etc/pve/lxc/$CT_ID.conf"; then
  log "container $CT_ID already exists"
else
  log "node-1: refreshing the template list"
  template="$(lab_ssh 1 bash -s <<'REMOTE'
set -euo pipefail
# 'pveam update' prints "update successful" on stdout; silence it so the
# captured output is exactly the template name (a stale index is fine: the
# empty-list check below reports it).
pveam update >/dev/null || true
# The output is column-aligned; awk splits on any run of whitespace, and only
# lines whose first column is the section match (the arch is the third column).
pveam available --section system |
  awk '$1 == "system" && $2 ~ /^debian-13-standard_/ && $3 == "amd64" { print $2 }' |
  sort -V | tail -n 1
REMOTE
)" || fail "could not select a $TEMPLATE_MATCH template on node-1"
  [ -n "$template" ] || fail "no $TEMPLATE_MATCH template listed for node-1"
  # One clean word, or the download guard and 'pveam download' would mangle it.
  [[ "$template" =~ ^[A-Za-z0-9._+-]+$ ]] || fail "unexpected template name: '$template'"
  log "template: $template"
  lab_ssh 1 "test -f /var/lib/vz/template/cache/$template || pveam download local $template"
  # The nested install's 'local' storage carries iso/vztemplate/snippets but no
  # rootdir, so a CT rootfs cannot live there; the repo's proven CT pattern
  # (ci/pve/check-node-unit.sh) puts CT rootfs on local-lvm. Check up front so
  # an image change fails here, loudly, instead of inside 'pct create'.
  if ! lab_ssh 1 pvesh get /storage/local-lvm --output-format json |
    grep -q '"content":"[^"]*rootdir'; then
    fail "node-1: storage local-lvm does not offer rootdir content"
  fi
  log "creating unprivileged container $CT_ID on node-1 (bridge $VNET, rootfs local-lvm:4, mtu $CT_MTU)"
  lab_ssh 1 pct create "$CT_ID" "local:vztmpl/$template" \
    --unprivileged 1 \
    --rootfs local-lvm:4 \
    --net0 "name=eth0,bridge=$VNET,ip=$CT_IP/24,gw=$GATEWAY,mtu=$CT_MTU"
fi

ct_running() { lab_ssh 1 pct status "$CT_ID" 2>/dev/null | grep -q running; }
if ! ct_running; then
  log "starting container $CT_ID"
  lab_ssh 1 pct start "$CT_ID"
fi
wait_for "container $CT_ID" 120 ct_running

# --- 1b. PVE's net0 'mtu=1450' sets the host-side veth but NOT the container's
# eth0, which keeps the distro default 1500. The zone ceiling would then bite at
# the veth — a downstream "frag needed and DF set" — instead of at the container
# (a local EMSGSIZE), and assertion 1 (eth0 carries the zone MTU) could never
# pass. Put the zone MTU on eth0 inside BOTH test containers (10101 above, 10100
# from vpc.sh) and read it back from the kernel so a silent no-op fails here. ---
set_ct_mtu() { # set_ct_mtu <node> <ct> — force eth0 to the zone MTU inside the CT
  local n=$1 ct=$2 got
  lab_ssh "$n" pct exec "$ct" -- ip link set dev eth0 mtu "$CT_MTU" >/dev/null 2>&1 ||
    fail "could not set eth0 mtu $CT_MTU in container $ct on node-$n"
  got="$(lab_ssh "$n" pct exec "$ct" -- cat /sys/class/net/eth0/mtu 2>/dev/null || echo '?')"
  [ "$got" = "$CT_MTU" ] ||
    fail "container $ct on node-$n reports eth0 mtu '$got', expected $CT_MTU"
  log "container $ct on node-$n: eth0 mtu is $CT_MTU"
}
set_ct_mtu 1 "$CT_ID"   # 10101 on node-1, created above
set_ct_mtu 2 "$CT_PEER" # 10100 on node-2, from vpc.sh (#269)

# --- 2. The container resolves the subnet gateway's ARP (the same signal
# vpc.sh and egress.sh use: the SDN steering needs a moment to settle). The
# gateway 172.16.4.1 is an anycast address in the zone VRF; under the full
# egress policy the node answers its ARP — via the pref-850 exemption — but
# NOT its ICMP echo (issue #461, round 4; see ci/lab/egress.sh), so gating on
# a ping-to-gateway is a false negative that can never pass. The neighbour
# reaching REACHABLE is the real signal that the container's eth0 got its
# address and the L2 path to the gateway works. On timeout the dump below
# (ARP-aware) shows why.
# Fresh neighbour cache so the resolution is provably fresh (issue #461).
lab_ssh 1 pct exec "$CT_ID" -- ip neigh flush dev eth0 >/dev/null 2>&1 || true
gw_resolves() {
  # Provoke a fresh ARP exchange; the ping result is deliberately ignored.
  lab_ssh 1 pct exec "$CT_ID" -- ping -c1 -W2 "$GATEWAY" >/dev/null 2>&1 || true
  lab_ssh 1 pct exec "$CT_ID" -- ip neigh show "$GATEWAY" 2>/dev/null |
    grep -q REACHABLE
}
if ! wait_for "container $CT_ID resolving the gateway $GATEWAY (ARP)" 180 gw_resolves; then
  log "diagnostics: one visible ping attempt from container $CT_ID"
  lab_ssh 1 pct exec "$CT_ID" -- ping -c2 -W2 "$GATEWAY" 2>&1 || true
  log "diagnostics: container $CT_ID network state"
  lab_ssh 1 pct exec "$CT_ID" -- ip -br a 2>&1 || true
  lab_ssh 1 pct exec "$CT_ID" -- ip route 2>&1 || true
  lab_ssh 1 pct exec "$CT_ID" -- ip neigh 2>&1 || true
  lab_ssh 1 pct exec "$CT_ID" -- cat /etc/network/interfaces 2>&1 || true
  log "diagnostics: node-1 L2 and policy state for $VNET"
  lab_ssh 1 pct config "$CT_ID" 2>&1 || true
  lab_ssh 1 bridge link show 2>&1 || true
  lab_ssh 1 ip neigh show dev "$VNET" 2>&1 || true
  lab_ssh 1 sysctl net.ipv4.conf.all.arp_ignore net.ipv4.conf.all.arp_filter \
    "net.ipv4.conf.$VNET.arp_ignore" "net.ipv4.conf.$VNET.arp_filter" 2>&1 || true
  lab_ssh 1 ip route get "$GATEWAY" from "$CT_IP" iif "$VNET" 2>&1 || true
  # Mechanism evidence for the ARP failure (product-signal triage): where the
  # container's MAC lives in each node's FDB (local veth or VXLAN tunnel), the
  # full IPv4 picture on node-1 (gateway vs egress VIP), and the wire-level ARP
  # exchange during a fresh ping — captured on labv, the container's veth and
  # the VXLAN device, so a reply node-1 emits but the bridge misdirects into
  # the tunnel shows up as labv TX without veth RX.
  log "diagnostics: FDB on node-1 and node-2 (where does the container's MAC point?)"
  lab_ssh 1 bridge fdb show 2>&1 || true
  lab_ssh 2 bridge fdb show 2>&1 || true
  log "diagnostics: node-1 IPv4 addresses (gateway $GATEWAY vs the egress VIP)"
  lab_ssh 1 ip -4 -br addr 2>&1 || true
  log "diagnostics: wire capture during a fresh ping (labv, veth, vxlan)"
  # Quoted heredoc: the container id, gateway and device names below are this
  # script's own values, written out literally like the rest of the dump.
  lab_ssh 1 bash -s <<'REMOTE' 2>&1 || true
set -u
# veth10101i0 is PVE's host-side name for container 10101's net0 (confirmed in
# this run's 'bridge link' output); a missing device degrades to an error line
# in the capture file rather than failing the dump.
command -v tcpdump >/dev/null 2>&1 || {
  apt-get update -qq >/dev/null 2>&1 || true
  apt-get install -y -q tcpdump >/dev/null 2>&1 || true
}
cap() { timeout 20 tcpdump -eni "$1" arp or icmp 2>&1; }
cap labv > /tmp/mtu-cap-labv.txt &
p1=$!
cap veth10101i0 > /tmp/mtu-cap-veth.txt &
p2=$!
cap vxlan_labv > /tmp/mtu-cap-vxlan.txt &
p3=$!
sleep 1
pct exec 10101 -- ping -c2 -W2 172.16.4.1 || true
sleep 2
wait "$p1" "$p2" "$p3" 2>/dev/null || true
echo "--- capture on labv ---"; cat /tmp/mtu-cap-labv.txt
echo "--- capture on veth10101i0 ---"; cat /tmp/mtu-cap-veth.txt
echo "--- capture on vxlan_labv ---"; cat /tmp/mtu-cap-vxlan.txt
REMOTE
  fail "container $CT_ID cannot resolve the gateway $GATEWAY (ARP) (state dumped above)"
fi

log "second test container ready: $CT_ID at $CT_IP on node-1 (bridge $VNET, mtu $CT_MTU, ${SECONDS} s)"