#!/usr/bin/env bash
# Boots the installed nested Proxmox VE on a throw-away overlay and waits until its API answers.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

[ -s "$PVE_BASE_IMAGE" ] || { log "ERROR: no base image, run install.sh first"; exit 1; }
ACCEL="$(qemu_accel)"
cd "$PVE_WORK"
SECONDS=0

rm -f "$PVE_OVERLAY"
qemu-img create -q -f qcow2 -b "$PVE_BASE_IMAGE" -F qcow2 "$PVE_OVERLAY"
# shellcheck disable=SC2086
qemu-system-x86_64 $ACCEL -machine q35 -smp "$PVE_CPUS" -m "$PVE_MEM" \
  -display none -vga std -daemonize -pidfile "$PVE_WORK/qemu.pid" \
  -serial "file:$PVE_WORK/run-serial.log" \
  -monitor "unix:$PVE_WORK/run-monitor.sock,server,nowait" \
  -drive "file=$PVE_OVERLAY,if=virtio,format=qcow2,cache=unsafe" \
  -nic "user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:${PVE_HTTPS_PORT}-:8006,hostfwd=tcp:127.0.0.1:${PVE_SSH_PORT}-:22"
log "QEMU started (pid $(cat "$PVE_WORK/qemu.pid"))"

wait_for() { # description, timeout, command...
  local what=$1 limit=$2
  shift 2
  local deadline=$(( SECONDS + limit ))
  until "$@" >/dev/null 2>&1; do
    if [ "$SECONDS" -gt "$deadline" ]; then
      log "ERROR: timed out waiting for $what"
      return 1
    fi
    sleep 3
  done
  log "$what is up ($SECONDS s)"
}
wait_for "ssh" 300 pve_ssh true
wait_for "cluster filesystem and API daemons" 300 pve_ssh pvesh get /version
wait_for "web API on 127.0.0.1:${PVE_HTTPS_PORT}" 300 curl --fail --insecure --silent "https://127.0.0.1:${PVE_HTTPS_PORT}/"
