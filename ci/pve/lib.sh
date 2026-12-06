#!/usr/bin/env bash
# Shared settings and helpers for the nested Proxmox VE scripts (sourced, not run).
set -euo pipefail

# --- pinned inputs: changing any of these changes the cache key of the image ---
PVE_ISO_VERSION="9.3-1"
PVE_ISO_SHA256="cc4fc97b9ac3a5712ad5b665195753571923a18e11f5c2ebb113fdc29a50bd36"
PVE_ISO_URL="https://download.proxmox.com/iso/proxmox-ve_${PVE_ISO_VERSION}.iso"
# proxmox-auto-install-assistant (Debian trixie build; runs on Ubuntu 24.04, glibc >= 2.39)
ASSISTANT_VERSION="9.2.9"
ASSISTANT_SHA256="ceb1a220ec03d5287f2826fffaa963543bec830fbccaa2eafd0a5d4304de5b75"
ASSISTANT_URL="https://download.proxmox.com/debian/pve/dists/trixie/pve-no-subscription/binary-amd64/proxmox-auto-install-assistant_${ASSISTANT_VERSION}_amd64.deb"

# --- the nested VM (only reachable on these forwarded localhost ports) ---
PVE_ROOT_PASSWORD="nephos-contract-ci" # must match answer.toml; the VM is throw-away
PVE_HTTPS_PORT="${PVE_HTTPS_PORT:-8006}"
PVE_SSH_PORT="${PVE_SSH_PORT:-2222}"
PVE_MEM="${PVE_MEM:-6144}"
PVE_CPUS="${PVE_CPUS:-4}"
PVE_DISK_SIZE="${PVE_DISK_SIZE:-32G}"

# --- where things live ---
PVE_CI_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PVE_WORK="${PVE_WORK:-$HOME/pve-nested}"
PVE_BASE_IMAGE="$PVE_WORK/pve-base.qcow2" # the cached, freshly installed disk
PVE_OVERLAY="$PVE_WORK/pve-run.qcow2"     # per-run copy-on-write layer on top of the base

log() { printf '[pve-ci %s] %s\n' "$(date -u +%H:%M:%S)" "$*"; }

# KVM flags for QEMU. Without /dev/kvm the install takes hours, so refuse unless asked.
qemu_accel() {
  if [ -w /dev/kvm ]; then
    echo "-enable-kvm -cpu host"
  elif [ "${PVE_ALLOW_TCG:-0}" = 1 ]; then
    log "WARNING: no /dev/kvm, falling back to software emulation (very slow)" >&2
    echo "-cpu max"
  else
    log "ERROR: /dev/kvm is not writable; see ci/pve/README.md (PVE_ALLOW_TCG=1 forces emulation)" >&2
    return 1
  fi
}

pve_ssh() {
  sshpass -p "$PVE_ROOT_PASSWORD" ssh -p "$PVE_SSH_PORT" \
    -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
    -o ConnectTimeout=5 root@127.0.0.1 "$@"
}
