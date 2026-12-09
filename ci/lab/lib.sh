#!/usr/bin/env bash
# Shared settings and helpers for the two-node nested Proxmox VE lab (sourced, not run).
# Reuses ci/pve/lib.sh: the same pinned inputs, the same cached base image and root password.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/../pve/lib.sh"

# --- the two lab nodes (reachable only on these forwarded localhost ports) ---
LAB_SSH_PORT_1="${LAB_SSH_PORT_1:-2221}"
LAB_SSH_PORT_2="${LAB_SSH_PORT_2:-2222}"
LAB_HTTPS_PORT_1="${LAB_HTTPS_PORT_1:-8011}"
LAB_HTTPS_PORT_2="${LAB_HTTPS_PORT_2:-8012}"
LAB_MEM="${LAB_MEM:-5120}"
LAB_CPUS="${LAB_CPUS:-2}"

# The lab NIC (NIC 2 of each VM, tapped into labbr0) has a fixed MAC so cluster.sh
# can find it whatever interface name the guest happens to pick. Used by boot.sh
# and cluster.sh, which source this file (shellcheck does not follow sources).
# shellcheck disable=SC2034
LAB_NIC_MAC_1="52:54:00:ab:00:01"
# shellcheck disable=SC2034
LAB_NIC_MAC_2="52:54:00:ab:00:02"

# Per-run state lives next to ci/pve's (the cached base image is shared, never written).
lab_overlay() { printf '%s/lab-node%s.qcow2\n' "$PVE_WORK" "$1"; }
lab_pidfile() { printf '%s/qemu-lab%s.pid\n' "$PVE_WORK" "$1"; }

# wait_for <description> <timeout seconds> <command...> — uses $SECONDS as the clock
# (the caller must set SECONDS=0 first). Same shape as ci/pve/boot.sh.
wait_for() {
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

lab_ssh() { # lab_ssh <1|2> <cmd...>
  local node=$1 port
  shift
  case "$node" in
    1) port="$LAB_SSH_PORT_1" ;;
    2) port="$LAB_SSH_PORT_2" ;;
    *)
      log "ERROR: lab node must be 1 or 2, got '$node'"
      return 1
      ;;
  esac
  sshpass -p "$PVE_ROOT_PASSWORD" ssh -p "$port" \
    -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
    -o ConnectTimeout=5 root@127.0.0.1 "$@"
}