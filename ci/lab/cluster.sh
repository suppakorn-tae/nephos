#!/usr/bin/env bash
# Forms the two-node Proxmox VE cluster `nephos-lab` on the booted lab nodes and waits
# until `pvecm status` shows `Quorate: Yes` with 2 nodes. Idempotent: safe to re-run.
# See ci/lab/README.md for the addresses; out of scope: SDN, egress (next issues).
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

CLUSTER_NAME="nephos-lab"
NODE_NAMES=("node-1" "node-2")
UNDERLAY=("10.99.0.11" "10.99.0.12") # untagged on vmbr1, the corosync link
VLAN98_ADDR=("198.51.100.11" "198.51.100.12") # on vmbr1.98, the lab network

SECONDS=0

cluster_ready() { # pvecm status on node-1 shows Quorate: Yes and 2 member rows
  local out members
  out="$(lab_ssh 1 pvecm status 2>/dev/null)" || return 1
  # pvecm status column-aligns its values ("Quorate:          Yes"), so match on
  # whitespace, not a single literal space.
  grep -qE "Quorate:[[:space:]]+Yes" <<<"$out" || return 1
  members="$(grep -cE '^[[:space:]]*0x[0-9a-f]{8} ' <<<"$out" || true)"
  [ "$members" -ge 2 ]
}

log "waiting for both nodes to answer ssh"
wait_for "node-1 ssh" 300 lab_ssh 1 true
wait_for "node-2 ssh" 300 lab_ssh 2 true

# --- node-2 first (hostname, hosts, certificates), then node-1, as the spec orders ---
for n in 2 1; do
  name="${NODE_NAMES[$((n-1))]}"
  underlay="${UNDERLAY[$((n-1))]}"
  log "node-$n: hostname -> $name, /etc/hosts, cluster certificate"
  lab_ssh "$n" bash -s -- "$name" "$underlay" <<'REMOTE'
set -euo pipefail
name=$1
underlay=$2
touch /etc/hosts
# pvecm updatecerts resolves the node name through get_ip_from_hostname, which
# skips loopback, so the name must map to its real underlay IP. Drop any stale
# 127.0.1.1 line the base image left, keep the Debian convention, and add the
# underlay mapping (the corosync link address).
sed -i "/^127\.0\.1\.1/d" /etc/hosts
printf '127.0.1.1 %s\n' "$name" >>/etc/hosts
grep -qF "$underlay $name" /etc/hosts || printf '%s %s\n' "$underlay" "$name" >>/etc/hosts
getent hosts "$name" >/dev/null ||
  { echo "ERROR: $name does not resolve after /etc/hosts update" >&2; exit 1; }
hostnamectl set-hostname "$name"
getent hosts "$name" >/dev/null ||
  { echo "ERROR: $name does not resolve after the hostname change" >&2; exit 1; }
# The base image's certificate was issued for the installer's hostname.
pvecm updatecerts --force
REMOTE
done

# --- vmbr1 on both nodes: underlay untagged, VLAN-98 subinterface on top ---
for n in 1 2; do
  underlay="${UNDERLAY[$((n-1))]}"
  vlan98="${VLAN98_ADDR[$((n-1))]}"
  if [ "$n" -eq 1 ]; then mac="$LAB_NIC_MAC_1"; else mac="$LAB_NIC_MAC_2"; fi
  log "node-$n: vmbr1 ($underlay/24 untagged) + vmbr1.98 ($vlan98/24)"
  lab_ssh "$n" bash -s -- "$underlay" "$vlan98" "$mac" <<'REMOTE'
set -euo pipefail
underlay=$1
vlan98=$2
mac=$3
# The lab NIC is the VM's second virtio NIC; find it by its fixed MAC (from boot.sh).
nic="$(ip -o link | grep -i "link/ether $mac" | cut -d: -f2 | tr -d ' ' || true)"
[ -n "$nic" ] || { echo "ERROR: no NIC with MAC $mac" >&2; exit 1; }
if ! grep -q '^iface vmbr1 ' /etc/network/interfaces; then
  cat >>/etc/network/interfaces <<INTERFACES

auto vmbr1
iface vmbr1 inet static
    address $underlay/24
    bridge_ports $nic
    bridge_stp off
    bridge_fd 0

auto vmbr1.98
iface vmbr1.98 inet static
    address $vlan98/24
    vlan-raw-device vmbr1
INTERFACES
fi
# Bring it up unless the addresses are already there (re-run safety).
if ! ip -4 addr show dev vmbr1 2>/dev/null | grep -q "$underlay"; then
  ifup vmbr1 vmbr1.98 || ifreload -a
fi
for _ in $(seq 1 15); do
  ip -4 addr show dev vmbr1 2>/dev/null | grep -q "$underlay" &&
    ip -4 addr show dev vmbr1.98 2>/dev/null | grep -q "$vlan98" && break
  sleep 2
done
ip -4 addr show dev vmbr1 2>/dev/null | grep -q "$underlay" ||
  { echo "ERROR: vmbr1 has no $underlay" >&2; exit 1; }
ip -4 addr show dev vmbr1.98 2>/dev/null | grep -q "$vlan98" ||
  { echo "ERROR: vmbr1.98 has no $vlan98" >&2; exit 1; }
REMOTE
done

# --- let both nodes resolve each other by node name over the underlay ---
for n in 1 2; do
  lab_ssh "$n" bash -s -- "${UNDERLAY[0]}" "${NODE_NAMES[0]}" \
    "${UNDERLAY[1]}" "${NODE_NAMES[1]}" <<'REMOTE'
set -euo pipefail
grep -qF "$1 $2" /etc/hosts || echo "$1 $2" >>/etc/hosts
grep -qF "$3 $4" /etc/hosts || echo "$3 $4" >>/etc/hosts
REMOTE
done

# --- root SSH keys between the nodes (pvecm add and the cluster tooling ssh) ---
log "setting up root ssh keys between the nodes"
for n in 1 2; do
  lab_ssh "$n" \
    'mkdir -p /root/.ssh && chmod 700 /root/.ssh && [ -f /root/.ssh/id_ed25519 ] || ssh-keygen -q -t ed25519 -N "" -f /root/.ssh/id_ed25519'
done
KEY1="$(lab_ssh 1 cat /root/.ssh/id_ed25519.pub || true)"
KEY2="$(lab_ssh 2 cat /root/.ssh/id_ed25519.pub || true)"
if [ -z "$KEY1" ] || [ -z "$KEY2" ]; then
  log "ERROR: could not read node ssh keys"
  exit 1
fi
lab_ssh 1 "grep -qF '$KEY2' /root/.ssh/authorized_keys 2>/dev/null || echo '$KEY2' >>/root/.ssh/authorized_keys"
lab_ssh 2 "grep -qF '$KEY1' /root/.ssh/authorized_keys 2>/dev/null || echo '$KEY1' >>/root/.ssh/authorized_keys"
for n in 1 2; do
  lab_ssh "$n" 'chmod 600 /root/.ssh/authorized_keys'
  # Trust the other node's host key now, so nothing prompts during pvecm add.
  lab_ssh "$n" "ssh -o StrictHostKeyChecking=no -o ConnectTimeout=5 root@${UNDERLAY[$((n % 2))]} true"
done

# --- create the cluster on node-1, then join node-2 ---
log "creating cluster $CLUSTER_NAME on node-1 (--link0 ${UNDERLAY[0]})"
if lab_ssh 1 'test -f /etc/pve/corosync.conf'; then
  log "node-1 already has a cluster configuration; skipping pvecm create"
else
  lab_ssh 1 "pvecm create $CLUSTER_NAME --link0 ${UNDERLAY[0]}"
fi

log "joining node-2 (pvecm add ${UNDERLAY[0]} --link0 ${UNDERLAY[1]} --use_ssh)"
until cluster_ready; do
  if [ "$SECONDS" -gt 600 ]; then
    log "ERROR: the cluster is not quorate with 2 nodes after 600s"
    log "node-1 pvecm status:"
    lab_ssh 1 pvecm status || true
    log "node-2 pvecm status:"
    lab_ssh 2 pvecm status || true
    exit 1
  fi
  if ! lab_ssh 2 'test -f /etc/pve/corosync.conf'; then
    lab_ssh 2 "pvecm add ${UNDERLAY[0]} --link0 ${UNDERLAY[1]} --use_ssh 2>&1" |
      tail -n 3 || true
  fi
  sleep 10
done

log "cluster $CLUSTER_NAME is quorate with 2 nodes (${SECONDS}s)"