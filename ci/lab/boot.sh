#!/usr/bin/env bash
# Boots the two nested Proxmox VE lab nodes (node-1, node-2) on throw-away overlays of
# the cached base image and waits until each node's ssh, cluster filesystem and web API
# answer. The base image is never written; run ci/lab/stop.sh afterwards.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

[ -s "$PVE_BASE_IMAGE" ] || { log "ERROR: no base image, run ci/pve/install.sh first"; exit 1; }
ACCEL="$(qemu_accel)"
mkdir -p "$PVE_WORK"
cd "$PVE_WORK"
SECONDS=0

# Refuse to start while a previous run is still up (its forwarded ports would clash).
for n in 1 2; do
  pidfile="$(lab_pidfile "$n")"
  if [ -s "$pidfile" ] && kill -0 "$(cat "$pidfile")" 2>/dev/null; then
    log "ERROR: node-$n is already running (pid $(cat "$pidfile")); run ci/lab/stop.sh first"
    exit 1
  fi
done

boot_node() { # <1|2> <ssh port> <https port> <tap name> <lab NIC mac>
  local n=$1 ssh_port=$2 https_port=$3 tap=$4 mac=$5
  local overlay pidfile
  overlay="$(lab_overlay "$n")"
  pidfile="$(lab_pidfile "$n")"
  rm -f "$overlay" "$pidfile" "$PVE_WORK/lab-$n-monitor.sock"
  qemu-img create -q -f qcow2 -b "$PVE_BASE_IMAGE" -F qcow2 "$overlay"
  # NIC 1: user-net — internet plus the ssh/https forwards to the runner's localhost.
  # NIC 2: tap on labbr0 — the lab network (cluster underlay + VLAN 98/10).
  # shellcheck disable=SC2086
  qemu-system-x86_64 $ACCEL -machine q35 -smp "$LAB_CPUS" -m "$LAB_MEM" \
    -display none -vga std -daemonize -pidfile "$pidfile" \
    -serial "file:$PVE_WORK/lab-$n-serial.log" \
    -monitor "unix:$PVE_WORK/lab-$n-monitor.sock,server,nowait" \
    -drive "file=$overlay,if=virtio,format=qcow2,cache=unsafe" \
    -nic "user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:${ssh_port}-:22,hostfwd=tcp:127.0.0.1:${https_port}-:8006" \
    -nic "tap,model=virtio-net-pci,ifname=$tap,script=no,downscript=no,macaddr=$mac"
  log "node-$n QEMU started (pid $(cat "$pidfile"))"
}

# Both nodes boot at once; the waits below then run per node.
SSH_PORTS=("$LAB_SSH_PORT_1" "$LAB_SSH_PORT_2")
HTTPS_PORTS=("$LAB_HTTPS_PORT_1" "$LAB_HTTPS_PORT_2")
boot_node 1 "${SSH_PORTS[0]}" "${HTTPS_PORTS[0]}" lab1 "$LAB_NIC_MAC_1"
boot_node 2 "${SSH_PORTS[1]}" "${HTTPS_PORTS[1]}" lab2 "$LAB_NIC_MAC_2"

for n in 1 2; do
  ssh_port="${SSH_PORTS[$((n-1))]}"
  https_port="${HTTPS_PORTS[$((n-1))]}"
  wait_for "node-$n ssh on 127.0.0.1:${ssh_port}" 300 lab_ssh "$n" true
  wait_for "node-$n cluster filesystem and API daemons" 300 lab_ssh "$n" pvesh get /version
  wait_for "node-$n web API on 127.0.0.1:${https_port}" 300 \
    curl --fail --insecure --silent "https://127.0.0.1:${https_port}/"
done

log "both lab nodes are up ($SECONDS s)"