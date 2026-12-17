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

# --- NAT lab probes shared by check-nat.sh and check-nat-failover.sh (#735, #732) ---
# They read POOL_VLAN, POOL_VIP, LAN_PORT, CT_A_IP and CT_B, which the calling
# script sets (the values are in ci/lab/README.md).

nat_vip_on() { # nat_vip_on <1|2> — does this node hold the VIP on vmbr1.<pool vlan>?
  lab_ssh "$1" 'ip -4 -o addr show dev vmbr1.'"$POOL_VLAN"' 2>/dev/null' |
    awk -v addr="$POOL_VIP" '{ split($4, f, "/"); if (f[1] == addr) found = 1 } END { exit !found }'
}

# rule_840_on <1|2> — the pair's hairpin rule (pref 840) present on this node?
# `ip -4 rule show` prints the destination before the fwmark, so both tokens
# are required on the 840 line without assuming their order.
rule_840_on() {
  lab_ssh "$1" 'ip -4 rule show 2>/dev/null' |
    awk -v ip="$CT_A_IP" '
      $1 ~ /^0*840:$/ && index($0, "0x40000000") && index($0, ip) { found = 1 }
      END { exit !found }'
}

# lan_probe — one HTTP GET from the LAN client (homelan netns, on the pool
# segment) to the public address. Exits 0 when the reply body is NAT-LAB-OK
# (the responder's /tmp/natlab/index.html, nat.sh's 4b).
lan_probe() {
  local out
  out="$(sudo ip netns exec homelan curl -sf --max-time 6 "http://$POOL_VIP:$LAN_PORT/" 2>/dev/null)" &&
    printf '%s\n' "$out" | grep -q '^NAT-LAB-OK$'
}

# hairpin_probe — one HTTP GET from VM-B (in the second VPC) to the public
# address. Exits 0 when the reply carries the responder's 200 OK line. The
# whole remote command goes to lab_ssh as ONE argument: ssh joins its arguments
# with spaces and the remote shell reparses them, so a multi-arg
# `bash -c '<pipeline>'` loses its quoting (the GET string ends up as printf's
# $0 and the `nc` pipe runs host-side with empty stdin). Building the command
# in a variable keeps the container-side pipeline intact.
hairpin_probe() {
  local out remote_cmd
  remote_cmd="pct exec $CT_B -- bash -c 'printf \"GET / HTTP/1.0\\r\\n\\r\\n\" | timeout 6 nc -w5 $POOL_VIP $LAN_PORT'"
  out="$(lab_ssh 1 "$remote_cmd" 2>/dev/null)" &&
    printf '%s\n' "$out" | grep -qi '200 OK'
}
