#!/usr/bin/env bash
# Builds the lab's second VPC (zone labz2, vnet labv2, subnet 172.16.5.0/24, container
# 10102 on node-1) and configures the Proxmox firewall that gives every VPC its FW-01
# defaults — allow inside and outbound, deny inbound (issue #373). Runs after vpc.sh,
# mtu.sh and egress.sh; every step is idempotent, safe to re-run. The API calls are
# the pvesh equivalents of pve-client's set_vnet_firewall_options,
# ensure_vnet_firewall_rule and set_vm_firewall_options; docs/firewall-reference.md
# turns these runs into the reference the provider copies. Never touches a real host;
# see ci/lab/README.md.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# --- the lab values (issue #373; the first VPC comes from vpc.sh #269 / mtu.sh #355) ---
CONTROLLER=evpn1 # the EVPN controller vpc.sh created; both zones share it
# Second zone: its own VRF VXLAN, vnet and subnet — a second VPC. The exit nodes
# mirror vpc.sh's zone (the proven pattern: the anycast gateway 172.16.5.1 lands in
# vrf_labz2 on both nodes, so the container reaches it through its own node). They
# do NOT weaken the isolation assertion: the VRFs have no route into each other
# (NET-05's first layer), so 172.16.5.x still cannot reach 172.16.4.x even with a
# default route in vrf_labz2.
ZONE2=labz2
ZONE2_VRF_VXLAN=4001
ZONE2_MTU=1450 # the same VXLAN overhead as zone labz (underlay 1500 - 50)
ZONE2_EXITNODES="node-1,node-2"
ZONE2_EXITNODES_PRIMARY="node-1"
VNET2=labv2
VNET2_TAG=5001
SUBNET2=172.16.5.0/24
GATEWAY2=172.16.5.1 # anycast gateway in vrf_labz2, like 172.16.4.1 in vrf_labz
CT2_ID=10102
CT2_IP=172.16.5.10
CT2_NODE=1 # the issue places 10102 on node-1
CT_MTU=1450
TEMPLATE_MATCH=debian-13-standard
# The first VPC's pieces, which the firewall configuration below covers as well:
VNET1=labv
SUBNET1=172.16.4.0/24
CT1_ID=10100 # vpc.sh, on node-2
CT1_NODE=2
CT3_ID=10101 # mtu.sh, on node-1
CT3_NODE=1
# The router's side of the VLAN-98 segment (net.sh): node-1 is the SDN primary exit
# node; assertion 4 of check-firewall.sh routes the VPC through it.
NODE1_VLAN98=198.51.100.11
# Rule markers: a rule's comment is its identity, so a re-run finds its own rules
# again (the same trick pve-client uses with its 'nephos:<id>' marker; the lab uses
# its own prefix so it can never match a product rule).
M_VNET_INSIDE_1="nephos-lab:fw01-forward-inside-1"
M_VNET_OUT_1="nephos-lab:fw01-forward-out-1"
M_VNET_INSIDE_2="nephos-lab:fw01-forward-inside-2"
M_VNET_OUT_2="nephos-lab:fw01-forward-out-2"
M_GUEST_IN_1="nephos-lab:fw01-in-1"
M_GUEST_IN_2="nephos-lab:fw01-in-2"
M_GUEST_IN_3="nephos-lab:fw01-in-3"

SECONDS=0

fail() {
  log "ERROR: $*"
  exit 1
}

# All SDN and firewall API writes go through node-1 (cluster-wide API, same as vpc.sh).
sdn_exists() { lab_ssh 1 pvesh get "$1" >/dev/null 2>&1; }

# --- 1. Second zone, vnet and subnet (the same create-only-when-missing pattern as
# vpc.sh: re-running changes nothing). ---
if sdn_exists "/cluster/sdn/zones/$ZONE2"; then
  log "zone $ZONE2 already exists"
else
  log "creating zone $ZONE2 (VRF VXLAN $ZONE2_VRF_VXLAN, controller $CONTROLLER, exit nodes $ZONE2_EXITNODES, primary $ZONE2_EXITNODES_PRIMARY)"
  lab_ssh 1 pvesh create /cluster/sdn/zones \
    --zone "$ZONE2" --type evpn --controller "$CONTROLLER" \
    --vrf-vxlan "$ZONE2_VRF_VXLAN" \
    --exitnodes "$ZONE2_EXITNODES" --exitnodes-primary "$ZONE2_EXITNODES_PRIMARY" \
    --mtu "$ZONE2_MTU"
fi
if sdn_exists "/cluster/sdn/vnets/$VNET2"; then
  log "vnet $VNET2 already exists"
else
  log "creating vnet $VNET2 in zone $ZONE2 (VNI $VNET2_TAG)"
  lab_ssh 1 pvesh create /cluster/sdn/vnets \
    --vnet "$VNET2" --zone "$ZONE2" --tag "$VNET2_TAG"
fi
if lab_ssh 1 pvesh get "/cluster/sdn/vnets/$VNET2/subnets" --output-format json |
  grep -qF "$SUBNET2"; then
  log "subnet $SUBNET2 already exists on $VNET2"
else
  log "creating subnet $SUBNET2 on $VNET2 (gateway $GATEWAY2)"
  lab_ssh 1 pvesh create "/cluster/sdn/vnets/$VNET2/subnets" \
    --type subnet --subnet "$SUBNET2" --gateway "$GATEWAY2" --snat 0
fi

# --- 2. Apply the SDN and wait for the task (the same polling as vpc.sh: done when
# the task stops with exit status OK or WARNINGS). ---
log "applying the SDN"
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

# --- 3. Container 10102 on node-1, attached to the labv2 bridge (the same pattern
# as mtu.sh's 10101 on node-1). ---
if lab_ssh "$CT2_NODE" "test -f /etc/pve/lxc/$CT2_ID.conf"; then
  log "container $CT2_ID already exists"
else
  log "node-$CT2_NODE: refreshing the template list"
  template="$(lab_ssh "$CT2_NODE" bash -s <<'REMOTE'
set -euo pipefail
# 'pveam update' prints "update successful" on stdout; silence it so the captured
# output is exactly the template name (a stale index is fine: the empty-list check
# below reports it).
pveam update >/dev/null || true
pveam available --section system |
  awk '$1 == "system" && $2 ~ /^debian-13-standard_/ && $3 == "amd64" { print $2 }' |
  sort -V | tail -n 1
REMOTE
)" || fail "could not select a $TEMPLATE_MATCH template on node-$CT2_NODE"
  [ -n "$template" ] || fail "no $TEMPLATE_MATCH template listed for node-$CT2_NODE"
  [[ "$template" =~ ^[A-Za-z0-9._+-]+$ ]] || fail "unexpected template name: '$template'"
  log "template: $template"
  lab_ssh "$CT2_NODE" "test -f /var/lib/vz/template/cache/$template || pveam download local $template"
  # Same storage check as vpc.sh/mtu.sh: the CT rootfs cannot live on 'local'.
  if ! lab_ssh "$CT2_NODE" pvesh get /storage/local-lvm --output-format json |
    grep -q '"content":"[^"]*rootdir'; then
    fail "node-$CT2_NODE: storage local-lvm does not offer rootdir content"
  fi
  log "creating unprivileged container $CT2_ID on node-$CT2_NODE (bridge $VNET2, rootfs local-lvm:4, mtu $CT_MTU)"
  lab_ssh "$CT2_NODE" pct create "$CT2_ID" "local:vztmpl/$template" \
    --unprivileged 1 \
    --rootfs local-lvm:4 \
    --net0 "name=eth0,bridge=$VNET2,ip=$CT2_IP/24,gw=$GATEWAY2,mtu=$CT_MTU"
fi

ct_running() { lab_ssh "$CT2_NODE" pct status "$CT2_ID" 2>/dev/null | grep -q running; }
if ! ct_running; then
  log "starting container $CT2_ID"
  lab_ssh "$CT2_NODE" pct start "$CT2_ID"
fi
wait_for "container $CT2_ID" 120 ct_running

# The container must resolve the zone-2 gateway's ARP — the same signal mtu.sh uses
# (under the full policy the node answers the anycast gateway's ARP but not its ICMP
# echo, so a ping-to-gateway would be a false negative).
lab_ssh "$CT2_NODE" pct exec "$CT2_ID" -- ip neigh flush dev eth0 >/dev/null 2>&1 || true
gw_resolves() {
  lab_ssh "$CT2_NODE" pct exec "$CT2_ID" -- ping -c1 -W2 "$GATEWAY2" >/dev/null 2>&1 || true
  lab_ssh "$CT2_NODE" pct exec "$CT2_ID" -- ip neigh show "$GATEWAY2" 2>/dev/null |
    grep -q REACHABLE
}
if ! wait_for "container $CT2_ID resolving the gateway $GATEWAY2 (ARP)" 180 gw_resolves; then
  log "diagnostics: container $CT2_ID state"
  lab_ssh "$CT2_NODE" pct exec "$CT2_ID" -- ip -br a 2>&1 || true
  lab_ssh "$CT2_NODE" pct exec "$CT2_ID" -- ip route 2>&1 || true
  lab_ssh "$CT2_NODE" pct config "$CT2_ID" 2>&1 || true
  fail "container $CT2_ID cannot resolve the gateway $GATEWAY2 (ARP)"
fi

# vrf_labz2 must exist where the container lives (vpc.sh checks vrf_labz the same
# way); node-2 only gets a log line — nothing in this issue runs on it for zone 2.
vrf2_listed() { lab_ssh "$CT2_NODE" ip vrf show 2>/dev/null | grep -qE "^vrf_${ZONE2}([[:space:]]|$)"; }
wait_for "node-$CT2_NODE: vrf_$ZONE2 listed by 'ip vrf show'" 60 vrf2_listed

# --- 4. The router's route into the first VPC (assertion 4's path). Why: the router
# netns has no default route (net.sh gives it only the VLAN-98 segment and
# 203.0.113.1/32), so without this route a ping to 172.16.4.10 would die in the
# router with "network unreachable" and prove nothing about the firewall. The route
# points at node-1, the SDN primary exit node: node-1 receives on vmbr1.98 and routes
# into vrf_labz (egress.sh's main-table route), the VXLAN carries it to node-2, and
# only the guest firewall on node-2 can still drop it. 'ip route replace' keeps a
# re-run identical; net.sh rebuilds the netns from scratch every run anyway.
log "router: routing $SUBNET1 via the exit node $NODE1_VLAN98"
sudo ip netns exec router ip route replace "$SUBNET1" via "$NODE1_VLAN98" dev rtr0.98

# --- 5. The VNet firewalls: the VPC-level half of FW-01 -------------------------
# Why: the VNet firewall IS the VPC firewall — pve-client's set_vnet_firewall_options
# and ensure_vnet_firewall_rule target exactly these endpoints. What Proxmox does by
# itself: the VNet firewall is OFF and would forward everything (policy_forward
# defaults to ACCEPT) — with it untouched, FW-01's "deny" would not exist at this
# layer. Two calls per VNet: (a) options enable=1, policy_forward=DROP — forwarded
# traffic denied by default; (b) forward rules allowing the VNet's own VPC range: an
# "inside" rule (source AND destination in the VPC's own subnet) and an "outbound"
# rule (source in the VPC, destination anywhere) — FW-01 says allow inside and
# outbound. The outbound rule matters if PVE applies the forward chain to routed
# egress; assertion 2 of check-firewall.sh judges whether egress survives.
# Established traffic needs no rule and no call: the Proxmox firewall is stateful —
# its generated rulesets accept 'ct state established,related' before the policy
# (assertion 1's ping replies are the evidence).
# 'pvesh set' with unchanged values is harmless, so no digest dance is needed here.
set_vnet_fw() { # set_vnet_fw <vnet> <inside-marker> <out-marker> <subnet>
  local vnet=$1 m_in=$2 m_out=$3 subnet=$4
  local base="/cluster/sdn/vnets/$vnet/firewall"
  log "$vnet: enabling the VNet firewall (enable=1, policy_forward=DROP)"
  lab_ssh 1 pvesh set "$base/options" --enable 1 --policy_forward DROP
  # ensure_rule: create only when no rule with this comment exists yet.
  if lab_ssh 1 pvesh get "$base/rules" --output-format json | grep -qF "$m_in"; then
    log "$vnet: rule $m_in already present"
  else
    log "$vnet: creating forward rule $m_in (ACCEPT, source=dest=$subnet)"
    lab_ssh 1 pvesh create "$base/rules" \
      --type forward --action ACCEPT --source "$subnet" --dest "$subnet" \
      --comment "$m_in" --enable 1
  fi
  if lab_ssh 1 pvesh get "$base/rules" --output-format json | grep -qF "$m_out"; then
    log "$vnet: rule $m_out already present"
  else
    log "$vnet: creating forward rule $m_out (ACCEPT, source=$subnet)"
    lab_ssh 1 pvesh create "$base/rules" \
      --type forward --action ACCEPT --source "$subnet" \
      --comment "$m_out" --enable 1
  fi
}
set_vnet_fw "$VNET1" "$M_VNET_INSIDE_1" "$M_VNET_OUT_1" "$SUBNET1"
set_vnet_fw "$VNET2" "$M_VNET_INSIDE_2" "$M_VNET_OUT_2" "$SUBNET2"

# --- 6. The firewall gate + the node firewall: enable PERMISSIVELY -------------
# Verified in pve-firewall 6.0.9 source (PVE/Firewall.pm): the CLUSTER firewall's
# enable is the master gate — compile() returns empty rulesets while it is off and
# the daemon removes every PVEFW chain (run 48575748774's silence). IN/OUT policies
# are CLUSTER options the node reads; policy_in defaults to DROP, so permissive
# cluster policies are required or VXLAN/keepalived/egress drop. The node endpoint
# takes no policy_* (run 48579082918's --policy_in rejected: not in host schema).
log "enabling the cluster firewall with permissive policies (the compilation gate)"
lab_ssh 1 pvesh set /cluster/firewall/options --enable 1 --policy_in ACCEPT --policy_out ACCEPT --policy_forward ACCEPT
for n in 1 2; do
  log "enabling the node-$n firewall (enable=1; IN/OUT policy is read from the cluster)"
  lab_ssh "$n" pvesh set "/nodes/node-$n/firewall/options" --enable 1
  log "--- node-$n pve-firewall journal after the enable (daemon woke up?) ---"
  lab_ssh "$n" 'journalctl --since "-3 min" --no-pager -u pve-firewall 2>&1 | tail -20' || true
done

# --- 7. The guest firewalls: the per-VM half of FW-01 ---------------------------
# Why: policy_forward=DROP at the VNet level does not necessarily cover traffic that
# is routed to a guest and delivered to it (through the VRF/VXLAN to its veth); the
# guest firewall is the layer that sees it. pve-client's set_vm_firewall_options is
# the same call on the qemu path; the lab's test machines are containers, so the lxc
# path is the pvesh equivalent here. What Proxmox does by itself: a guest's firewall
# is OFF and policy_in defaults to ACCEPT — without this, anything that can route to
# the guest reaches it, and assertion 4 would fail. Per guest: options enable=1,
# policy_in=DROP (deny inbound), plus one in rule allowing the guest's own VPC range
# (neighbour traffic can arrive as a NEW connection, so established-accept alone may
# not cover it). policy_out is deliberately NOT set: Proxmox's default ACCEPT is
# FW-01's "allow outbound".
# The guest-firewall pvesh calls run through fw_ssh: runs 48563542849 + rerun died
# inside the first such call — this script built the path with the lab node NUMBER
# ("/nodes/2/...") instead of the node NAME ("/nodes/node-2/..."); PVE resolved "2"
# as IP 0.0.0.2 (inet_aton) and sshed there (RST, exit 255). Fixed (confirmed by run
# 48571306524); the wrapper stays so a future misbehaving call leaves the
# daemon-side truth in the log, not just an exit code.
fw_diag() { # fw_diag <ct> — collect the daemon-side truth after a failed guest-firewall call
  log "diagnostics: node-1 daemon journals (pvedaemon/pve-firewall/pvestatd, last 3 min)"
  lab_ssh 1 'journalctl --since "-3 min" --no-pager -u pvedaemon -u pve-firewall -u pvestatd 2>&1 | tail -60' || true
  log "diagnostics: node-1 view of ct $1"
  lab_ssh 1 "pct status $1 2>&1; pct config $1 2>&1 | head -25" || true
}

fw_ssh() { # fw_ssh <ct> <pvesh args...> — a guest-firewall call that must succeed:
  # on failure, dump the daemon-side truth, then exit.
  local ct=$1 rc=0
  shift
  lab_ssh 1 pvesh "$@" || rc=$?
  if [ "$rc" -eq 0 ]; then
    return 0
  fi
  log "ERROR: the guest-firewall call on ct $ct failed (exit $rc): pvesh $*"
  fw_diag "$ct"
  exit 1
}

guest_fw_apply() { # guest_fw_apply <node> <ct> <marker> <subnet> <runner>
  local node=$1 ct=$2 marker=$3 subnet=$4 runner=$5
  local base="/nodes/node-$node/lxc/$ct/firewall" # the node NAME, not the lab number
  log "ct $ct (node-$node): enabling the guest firewall (enable=1, policy_in=DROP)"
  "$runner" "$ct" set "$base/options" --enable 1 --policy_in DROP || return $?
  if lab_ssh 1 pvesh get "$base/rules" --output-format json | grep -qF "$marker"; then
    log "ct $ct: rule $marker already present"
  else
    log "ct $ct: creating in rule $marker (ACCEPT, source=$subnet)"
    "$runner" "$ct" create "$base/rules" \
      --type in --action ACCEPT --source "$subnet" \
      --comment "$marker" --enable 1 || return $?
  fi
}

ct_up() { lab_ssh "$1" pct status "$2" 2>/dev/null | grep -q running; }
ct_stopped() { ! lab_ssh "$1" pct status "$2" 2>/dev/null | grep -q running; }

fw_enforce_diag() { # fw_enforce_diag <lab-node-number> <ct> — always-on enforcement
  # diagnostics after every set_guest_fw: the node firewall options, the pve-firewall
  # unit state, the guest's rules file on the node (.fw — run 48575748774's diagnostic
  # asked for .rules and found nothing), and the pve-firewall journal.
  local node=$1 ct=$2
  log "=== enforcement diagnostics: ct $ct on node-$node ==="
  log "--- node-$node firewall options ---"
  lab_ssh "$node" "pvesh get /nodes/node-$node/firewall/options --output-format json 2>&1 | head -8" || true
  log "--- node-$node pve-firewall unit state ---"
  lab_ssh "$node" "systemctl is-active pve-firewall 2>&1" || true
  log "--- node-$node guest rules file /etc/pve/firewall/$ct.fw (full) ---"
  lab_ssh "$node" "cat /etc/pve/firewall/$ct.fw 2>&1" || true
  log "--- node-$node pve-firewall journal (last 3 min) ---"
  lab_ssh "$node" 'journalctl --since "-3 min" --no-pager -u pve-firewall 2>&1 | tail -20' || true
}

set_guest_fw() { # set_guest_fw <lab-node-number> <ct> <marker> <subnet>
  local node=$1 ct=$2 marker=$3 subnet=$4

  # stop -> set -> start, ALWAYS. Run 48571306524: the live-apply attempt wrote
  # the config but assertions 4/5 proved it did not ENFORCE; run 48575748774:
  # boot-time application alone does not enforce either — the node-firewall
  # enable (section 6) + the pve-firewall restart below are what force
  # compilation. A few seconds' downtime per container, lab-only and safe
  # (keepalived and the egress guard run on the nodes). The assertions run
  # after this section; the wait_for guarantees every container is running.
  log "ct $ct: stopping it, applying the firewall, starting it again"
  lab_ssh "$node" pct stop "$ct"
  wait_for "container $ct stopped" 60 ct_stopped "$node" "$ct" ||
    log "WARN: ct $ct did not report stopped within 60 s — continuing anyway"
  guest_fw_apply "$node" "$ct" "$marker" "$subnet" fw_ssh
  lab_ssh "$node" pct start "$ct"
  wait_for "container $ct running again" 120 ct_up "$node" "$ct"
  fw_enforce_diag "$node" "$ct"
}
set_guest_fw "$CT1_NODE" "$CT1_ID" "$M_GUEST_IN_1" "$SUBNET1"
set_guest_fw "$CT3_NODE" "$CT3_ID" "$M_GUEST_IN_1" "$SUBNET1"
set_guest_fw "$CT2_NODE" "$CT2_ID" "$M_GUEST_IN_2" "$SUBNET2"

# Restart pve-firewall on both nodes AFTER the guest-firewall config: force a full
# ruleset recompile regardless of whether this nested build's change-notification
# path works. If the section-6 enable alone woke the daemon, the restart is
# harmless belt-and-suspenders; if notifications are broken, the restart IS the
# fix. The journal tails show which step triggered compilation (entries appearing
# = awake; silent = still idle).
for n in 1 2; do
  log "restarting pve-firewall on node-$n to force a full recompile"
  lab_ssh "$n" systemctl restart pve-firewall
  log "--- node-$n pve-firewall journal after the restart (rulesets compiled?) ---"
  lab_ssh "$n" 'journalctl --since "-3 min" --no-pager -u pve-firewall 2>&1 | tail -20' || true
done

# --- 8. The state every run should leave as evidence (the #269 lesson: verbosity is
# cheap, and docs/firewall-reference.md is written from these logs). ---
log "=== firewall state after setup ==="
log "--- cluster firewall options (the gate + the effective IN/OUT policies) ---"
lab_ssh 1 pvesh get /cluster/firewall/options --output-format json || true
for vnet in "$VNET1" "$VNET2"; do
  log "--- vnet $vnet: options ---"
  lab_ssh 1 pvesh get "/cluster/sdn/vnets/$vnet/firewall/options" --output-format json || true
  log "--- vnet $vnet: rules ---"
  lab_ssh 1 pvesh get "/cluster/sdn/vnets/$vnet/firewall/rules" --output-format json || true
done
for pair in "$CT1_NODE $CT1_ID $SUBNET1" "$CT3_NODE $CT3_ID $SUBNET1" "$CT2_NODE $CT2_ID $SUBNET2"; do
  # shellcheck disable=SC2086
  set -- $pair
  log "--- ct $2 (node-$1): options ---"
  lab_ssh 1 pvesh get "/nodes/node-$1/lxc/$2/firewall/options" --output-format json || true
  log "--- ct $2 (node-$1): rules ---"
  lab_ssh 1 pvesh get "/nodes/node-$1/lxc/$2/firewall/rules" --output-format json || true
done
for n in 1 2; do
  log "--- node-$n: the enforcement layer — iptables PVE-FORWARD + full nft ruleset ---"
  lab_ssh "$n" 'echo "== iptables PVE-FORWARD =="; iptables -S PVE-FORWARD 2>&1 | head -n 20; echo; echo "== nft list ruleset (PVEFW chains, hooks, guest chains, rules) =="; nft list ruleset 2>&1' || true
done

log "firewall setup done: zone $ZONE2/vnet $VNET2 ($SUBNET2) with ct $CT2_ID at $CT2_IP; VNet firewalls (policy_forward=DROP) and guest firewalls (policy_in=DROP) on both VPCs (${SECONDS} s)"