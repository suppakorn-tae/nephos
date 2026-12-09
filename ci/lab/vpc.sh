#!/usr/bin/env bash
# Builds the lab's EVPN VPC on the two-node cluster (controller, zone, vnet, subnet),
# applies the SDN, and starts a test container inside it (#269). Runs after cluster.sh;
# safe to re-run. The values it creates are documented in ci/lab/README.md.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# --- the VPC (issue #269; egress, NAT and keepalived are out of scope) ---
CONTROLLER=evpn1
CONTROLLER_ASN=65000
# The nodes' vmbr1 underlay addresses from cluster.sh; each node finds itself here.
CONTROLLER_PEERS=10.99.0.11,10.99.0.12
ZONE=labz
# VNI that carries the zone's VRF (vrf_labz) across the underlay.
ZONE_VRF_VXLAN=4000
EXITNODES="node-1,node-2"
EXITNODES_PRIMARY="node-1"
# VXLAN overhead: 1500 on the underlay minus 50.
ZONE_MTU=1450
# PVE names the vnet's bridge exactly after the vnet id, so CTs attach to it.
VNET=labv
VNET_TAG=5000
SUBNET=172.16.4.0/24
# The gateway lands in the zone VRF of both nodes (anycast), so the container
# reaches it through its own node even before the underlay tunnels carry traffic.
GATEWAY=172.16.4.1
CT_ID=10100
CT_IP=172.16.4.10
CT_MTU=1450
TEMPLATE_MATCH=debian-13-standard

SECONDS=0

fail() {
  log "ERROR: $*"
  exit 1
}

# All SDN writes go through node-1 (cluster-wide API). Idempotent: create only
# when missing, then always apply ('pvesh set' with nothing staged is harmless).
sdn_exists() { lab_ssh 1 pvesh get "$1" >/dev/null 2>&1; }

# --- 1. FRR on both nodes: Proxmox EVPN needs it, and SDN apply reloads FRR
# with frr-reload.py from frr-pythontools (which pulls frr in as a dependency).
for n in 1 2; do
  log "node-$n: installing FRR"
  lab_ssh "$n" bash -s <<'REMOTE'
set -euo pipefail
if ! dpkg -s frr-pythontools >/dev/null 2>&1; then
  # The enterprise repository answers 401 without a subscription; the Debian
  # ones are enough (same as ci/pve/provision-remote.sh).
  apt-get update -q || true
  DEBIAN_FRONTEND=noninteractive apt-get install -y -q frr-pythontools
fi
systemctl enable --now frr
REMOTE
done

# --- 2. EVPN controller ---
if sdn_exists "/cluster/sdn/controllers/$CONTROLLER"; then
  log "controller $CONTROLLER already exists"
else
  log "creating EVPN controller $CONTROLLER (ASN $CONTROLLER_ASN, peers $CONTROLLER_PEERS)"
  lab_ssh 1 pvesh create /cluster/sdn/controllers \
    --controller "$CONTROLLER" --type evpn \
    --asn "$CONTROLLER_ASN" --peers "$CONTROLLER_PEERS"
fi

# --- 3. EVPN zone with both nodes as exit nodes ---
if sdn_exists "/cluster/sdn/zones/$ZONE"; then
  log "zone $ZONE already exists"
else
  log "creating EVPN zone $ZONE (VRF VXLAN $ZONE_VRF_VXLAN, exit nodes $EXITNODES, primary $EXITNODES_PRIMARY)"
  lab_ssh 1 pvesh create /cluster/sdn/zones \
    --zone "$ZONE" --type evpn --controller "$CONTROLLER" \
    --vrf-vxlan "$ZONE_VRF_VXLAN" \
    --exitnodes "$EXITNODES" --exitnodes-primary "$EXITNODES_PRIMARY" \
    --mtu "$ZONE_MTU"
fi

# --- 4. VNet and its subnet ---
if sdn_exists "/cluster/sdn/vnets/$VNET"; then
  log "vnet $VNET already exists"
else
  log "creating vnet $VNET in zone $ZONE (VNI $VNET_TAG)"
  lab_ssh 1 pvesh create /cluster/sdn/vnets \
    --vnet "$VNET" --zone "$ZONE" --tag "$VNET_TAG"
fi
if lab_ssh 1 pvesh get "/cluster/sdn/vnets/$VNET/subnets" --output-format json |
  grep -qF "$SUBNET"; then
  log "subnet $SUBNET already exists on $VNET"
else
  # No SNAT: egress and NAT are out of scope for this issue.
  log "creating subnet $SUBNET on $VNET (gateway $GATEWAY)"
  lab_ssh 1 pvesh create "/cluster/sdn/vnets/$VNET/subnets" \
    --type subnet --subnet "$SUBNET" --gateway "$GATEWAY" --snat 0
fi

# --- 5. Apply and wait for the SDN task. Polling mirrors pve-client's wait_task:
# done when the task stops with exit status OK (or WARNINGS).
log "applying the SDN"
# 'pvesh set' streams the apply task's log lines ("node-X: reloading network
# config", ...) before printing the UPID, so keep the whole output for the
# error message but act on the UPID line only.
apply_out="$(lab_ssh 1 pvesh set /cluster/sdn 2>&1)" || true
UPID="$(printf '%s\n' "$apply_out" | grep '^UPID:' | tail -n 1 || true)"
case "$UPID" in
  UPID:*) ;;
  *) fail "no UPID in the response to 'pvesh set /cluster/sdn': $apply_out" ;;
esac

wait_sdn_task() { # wait_sdn_task <upid>
  local upid=$1 node state
  node="${upid#UPID:}"
  node="${node%%:*}"
  local deadline=$((SECONDS + 300))
  while :; do
    state="$(lab_ssh 1 pvesh get "/nodes/$node/tasks/$upid/status" --output-format json 2>/dev/null |
      perl -MJSON::PP -0777 -ne '
        my $t = eval { decode_json($_) };
        next unless $t;
        print(($t->{status} // ""), " ", ($t->{exitstatus} // ""), "\n");' 2>/dev/null)" || state=""
    if [ "${state%% *}" = "stopped" ]; then
      case "${state#stopped }" in
        OK | WARNINGS*)
          log "SDN apply finished ($SECONDS s)"
          return 0
          ;;
        *)
          log "ERROR: SDN apply task ended with exit status '${state#stopped }'"
          log "task log:"
          lab_ssh 1 pvesh get "/nodes/$node/tasks/$upid" || true
          exit 1
          ;;
      esac
    fi
    if [ "$SECONDS" -gt "$deadline" ]; then
      log "ERROR: SDN apply task did not finish within 300 s"
      lab_ssh 1 pvesh get "/nodes/$node/tasks/$upid" || true
      exit 1
    fi
    sleep 3
  done
}
wait_sdn_task "$UPID"

# --- 6. Test container on node-2, attached to the vnet bridge ---
if lab_ssh 2 "test -f /etc/pve/lxc/$CT_ID.conf"; then
  log "container $CT_ID already exists"
else
  log "node-2: refreshing the template list"
  template="$(lab_ssh 2 bash -s <<'REMOTE'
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
)" || fail "could not select a $TEMPLATE_MATCH template on node-2"
  [ -n "$template" ] || fail "no $TEMPLATE_MATCH template listed for node-2"
  # One clean word, or the download guard and 'pveam download' would mangle it.
  [[ "$template" =~ ^[A-Za-z0-9._+-]+$ ]] || fail "unexpected template name: '$template'"
  log "template: $template"
  lab_ssh 2 "test -f /var/lib/vz/template/cache/$template || pveam download local $template"
  # The nested install's 'local' storage carries iso/vztemplate/snippets but no
  # rootdir, so a CT rootfs cannot live there; the repo's proven CT pattern
  # (ci/pve/check-node-unit.sh) puts CT rootfs on local-lvm. Check up front so
  # an image change fails here, loudly, instead of inside 'pct create'.
  if ! lab_ssh 2 pvesh get /storage/local-lvm --output-format json |
    grep -q '"content":"[^"]*rootdir'; then
    fail "node-2: storage local-lvm does not offer rootdir content"
  fi
  log "creating unprivileged container $CT_ID on node-2 (bridge $VNET, rootfs local-lvm:4)"
  lab_ssh 2 pct create "$CT_ID" "local:vztmpl/$template" \
    --unprivileged 1 \
    --rootfs local-lvm:4 \
    --net0 "name=eth0,bridge=$VNET,ip=$CT_IP/24,gw=$GATEWAY,mtu=$CT_MTU"
fi

ct_running() { lab_ssh 2 pct status "$CT_ID" 2>/dev/null | grep -q running; }
if ! ct_running; then
  log "starting container $CT_ID"
  lab_ssh 2 pct start "$CT_ID"
fi
wait_for "container $CT_ID" 120 ct_running

# --- 7. Checks: the zone VRF exists on both nodes, and the container reaches
# the subnet gateway through it.
vrf_listed() { # vrf_listed <node>
  # 'ip vrf show' prints "Name  Table" columns; match tolerating any spacing.
  lab_ssh "$1" ip vrf show 2>/dev/null | grep -qE "^vrf_${ZONE}([[:space:]]|$)"
}
for n in 1 2; do
  wait_for "node-$n: vrf_$ZONE listed by 'ip vrf show'" 60 vrf_listed "$n"
  # The table id is assigned by ifupdown2 ("vrf-table auto"), so record what
  # each node actually reports; 'ip vrf show <name>' prints "<name> <table>".
  table="$(lab_ssh "$n" ip vrf show "vrf_$ZONE" 2>/dev/null | awk '{ print $2 }' || true)"
  [[ "$table" =~ ^[0-9]+$ ]] ||
    fail "node-$n: could not read the routing table of vrf_$ZONE (got '$table')"
  log "node-$n: vrf_$ZONE uses routing table $table"
done

wait_for "container $CT_ID pinging the gateway $GATEWAY" 180 \
  lab_ssh 2 pct exec "$CT_ID" -- ping -c1 -W2 "$GATEWAY"

log "VPC ready: zone $ZONE, vnet $VNET (VNI $VNET_TAG), subnet $SUBNET, gateway $GATEWAY, container $CT_ID at $CT_IP (${SECONDS} s)"