#!/usr/bin/env bash
# Runner-side lab network (needs root): the bridge labbr0, the taps lab1/lab2 for the
# two nested PVE nodes, and the namespaces `router` (VLAN 98 + "the internet") and
# `homelan` (VLAN 10). The layout is documented in ci/lab/README.md.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

[ "$(id -u)" -eq 0 ] || { log "ERROR: net.sh must run as root (sudo ci/lab/net.sh)"; exit 1; }

# QEMU runs as the invoking user and opens the pre-created taps through /dev/net/tun
# (a persistent tap owned by that user needs no CAP_NET_ADMIN). Fail early and loudly
# if that user cannot open the device, instead of letting boot.sh time out mysteriously.
LAB_USER="${SUDO_USER:-$(id -un)}"
if ! runuser -u "$LAB_USER" -- test -r /dev/net/tun ||
  ! runuser -u "$LAB_USER" -- test -w /dev/net/tun; then
  # Throw-away CI runner (or a developer machine that opts in); reversible with
  # `sudo chmod 660 /dev/net/tun`.
  log "making /dev/net/tun writable for $LAB_USER"
  chmod a+rw /dev/net/tun
fi

# --- fresh state: drop anything an earlier run left behind, then rebuild ---
ip netns del router 2>/dev/null || true
ip netns del homelan 2>/dev/null || true
ip link del labbr0 2>/dev/null || true
ip link del veth-router 2>/dev/null || true
ip link del veth-homelan 2>/dev/null || true
ip tuntap del dev lab1 mode tap 2>/dev/null || true
ip tuntap del dev lab2 mode tap 2>/dev/null || true

# --- the shared bridge ---
# A plain Linux bridge: 802.1Q tags pass through untouched (the VLAN-aware part is
# done by the nodes themselves, on vmbr1/vmbr1.98), untagged frames (the 10.99.0.x
# cluster underlay) stay on the default VLAN. STP off: no forwarding delay.
ip link add labbr0 type bridge stp_state 0
ip link set dev labbr0 up

# --- the taps for the two nodes, owned by the invoking user (see above) ---
for n in 1 2; do
  ip tuntap add dev "lab$n" mode tap user "$LAB_USER"
  ip link set dev "lab$n" master labbr0
  ip link set dev "lab$n" up
done

# --- namespace `router`: the VLAN-98 uplink, plus 203.0.113.1/32 on lo as "the
# internet". It answers pings to 198.51.100.1 from both nodes (they are on the
# same VLAN-98 segment). ---
ip netns add router
ip link add veth-router type veth peer name rtr0
ip link set veth-router master labbr0
ip link set veth-router up
ip link set rtr0 netns router
ip netns exec router ip link set lo up
ip netns exec router ip link set rtr0 up
ip netns exec router ip link add link rtr0 name rtr0.98 type vlan id 98
ip netns exec router ip addr add 198.51.100.1/24 dev rtr0.98
ip netns exec router ip link set rtr0.98 up
ip netns exec router ip addr add 203.0.113.1/32 dev lo

# --- namespace `homelan`: stands for the home LAN the VPCs must not reach ---
ip netns add homelan
ip link add veth-homelan type veth peer name home0
ip link set veth-homelan master labbr0
ip link set veth-homelan up
ip link set home0 netns homelan
ip netns exec homelan ip link set lo up
ip netns exec homelan ip link set home0 up
ip netns exec homelan ip link add link home0 name home0.10 type vlan id 10
ip netns exec homelan ip addr add 192.168.10.5/24 dev home0.10
ip netns exec homelan ip link set home0.10 up

log "lab network up: labbr0 (bridge), taps lab1/lab2, ns router (198.51.100.1/24 vlan98, 203.0.113.1/32 lo), ns homelan (192.168.10.5/24 vlan10)"