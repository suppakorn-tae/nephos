#!/usr/bin/env bash
# Builds the lab's second VPC (zone labz2, vnet labv2, subnet 172.16.5.0/24, container
# 10102 on node-1) and gives every VPC its FW-01 defaults — allow inside and outbound,
# deny inbound (issue #373). The VPC firewall itself is the REAL provider (#726): the
# node agent's vpc_firewalls section renders the 'ip nephos_vpc' nft table from
# ci/lab/fixtures/firewall-node-<n>.json, applied twice per node (the second run must
# print exactly "nothing to change"). The Proxmox guest firewall below stays as the
# second layer, and the pvesh VNet rules the agent now owns are gone. Guest enforcement
# needs the per-interface firewall=1 flag on every asserted net0 too (#566): the CT
# restarts rebuild the firewall-bridge topology. Runs after vpc.sh, mtu.sh and
# egress.sh; every step is idempotent, safe to re-run. The guest API calls are the
# pvesh equivalents of pve-client's set_vm_firewall_options; docs/firewall-reference.md
# turns these runs into the reference. Never touches a real host; see ci/lab/README.md.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# --- the lab values (issue #373; the first VPC comes from vpc.sh #269 / mtu.sh #355) ---
CONTROLLER=evpn1 # the EVPN controller vpc.sh created; both zones share it
# Second zone: its own VRF VXLAN, vnet and subnet — a second VPC. Exit nodes mirror
# vpc.sh's zone (anycast gateway 172.16.5.1 in vrf_labz2 on both nodes). They do NOT
# weaken the isolation assertion: the VRFs have no route into each other (NET-05's
# first layer), so 172.16.5.x still cannot reach 172.16.4.x.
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

# --- 1. Second zone, vnet and subnet (create-only-when-missing, as vpc.sh) ---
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

# --- 3. Container 10102 on node-1, attached to the labv2 bridge (as mtu.sh's 10101).
if lab_ssh "$CT2_NODE" "test -f /etc/pve/lxc/$CT2_ID.conf"; then
  log "container $CT2_ID already exists"
else
  log "node-$CT2_NODE: refreshing the template list"
  template="$(lab_ssh "$CT2_NODE" bash -s <<'REMOTE'
set -euo pipefail
# silence pveam update's stdout so the capture is exactly the template name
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
    --net0 "name=eth0,bridge=$VNET2,ip=$CT2_IP/24,gw=$GATEWAY2,mtu=$CT_MTU,firewall=1"
fi

ct_running() { lab_ssh "$CT2_NODE" pct status "$CT2_ID" 2>/dev/null | grep -q running; }
if ! ct_running; then
  log "starting container $CT2_ID"
  lab_ssh "$CT2_NODE" pct start "$CT2_ID"
fi
wait_for "container $CT2_ID" 120 ct_running

# The container must resolve the zone-2 gateway's ARP (mtu.sh's signal: the node
# answers the gateway's ARP but not its ICMP echo — a ping would be a false negative).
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

# vrf_labz2 must exist where the container lives (vpc.sh checks vrf_labz the same way).
vrf2_listed() { lab_ssh "$CT2_NODE" ip vrf show 2>/dev/null | grep -qE "^vrf_${ZONE2}([[:space:]]|$)"; }
wait_for "node-$CT2_NODE: vrf_$ZONE2 listed by 'ip vrf show'" 60 vrf2_listed

# --- 4. The router's route into the first VPC (assertion 4's path). The router netns
# has no default route (net.sh: only VLAN-98 + 203.0.113.1/32), so without it a ping
# to 172.16.4.10 dies with "network unreachable" and proves nothing. The route points
# at node-1 (SDN primary exit): received on vmbr1.98, routed into vrf_labz (egress.sh
# main-table route), VXLAN-carried to node-2, where only the guest firewall can still
# drop it. 'ip route replace' keeps a re-run identical (net.sh rebuilds the netns).
log "router: routing $SUBNET1 via the exit node $NODE1_VLAN98"
sudo ip netns exec router ip route replace "$SUBNET1" via "$NODE1_VLAN98" dev rtr0.98

# --- 5. The firewall gate + the node firewall: enable PERMISSIVELY -------------
# Verified in pve-firewall 6.0.9 source: the CLUSTER firewall's enable is the master
# gate (compile() returns empty rulesets while off). IN/OUT policies are CLUSTER
# options; policy_in defaults to DROP, so permissive cluster policies are required
# or VXLAN/keepalived/egress drop. The node endpoint takes no policy_* (run
# 48579082918's --policy_in rejected: not in the host schema).
log "enabling the cluster firewall with permissive policies (the compilation gate)"
lab_ssh 1 pvesh set /cluster/firewall/options --enable 1 --policy_in ACCEPT --policy_out ACCEPT --policy_forward ACCEPT
for n in 1 2; do
  log "enabling the node-$n firewall (enable=1; IN/OUT policy is read from the cluster)"
  lab_ssh "$n" pvesh set "/nodes/node-$n/firewall/options" --enable 1
  log "--- node-$n pve-firewall journal after the enable (daemon woke up?) ---"
  lab_ssh "$n" 'journalctl --since "-3 min" --no-pager -u pve-firewall 2>&1 | tail -20' || true
done

# --- 6. The guest firewalls: the per-VM half of FW-01 ---------------------------
# The guest firewall is the layer that sees traffic routed to a guest and delivered
# to it. Per guest: options enable=1, policy_in=DROP (FW-01 "deny inbound"), one in
# rule for the guest's own VPC range (neighbour traffic arrives as NEW connections),
# policy_out left at Proxmox's default ACCEPT (FW-01 "allow outbound"). #566: the
# .fw enable alone never enforces — pve-firewall compiles guest chains only for
# interfaces carrying firewall=1 — so set_net_fw_flag sets the flag and the CT
# restart rebuilds the fwbr topology (spike #563; identical since PVE 7, not
# nested-specific). The pvesh calls run through fw_ssh: runs 48563542849 + rerun
# died in the first — the path used the lab node NUMBER ("/nodes/2/...") instead of
# its NAME; PVE resolved "2" as IP 0.0.0.2 (inet_aton) and sshed there (exit 255).
# Fixed (run 48571306524); the wrapper stays for the daemon-side truth in the log.
fw_diag() { # fw_diag <ct> — collect the daemon-side truth after a failed guest-firewall call
  log "diagnostics: node-1 daemon journals (pvedaemon/pve-firewall/pvestatd, last 3 min)"
  lab_ssh 1 'journalctl --since "-3 min" --no-pager -u pvedaemon -u pve-firewall -u pvestatd 2>&1 | tail -60' || true
  log "diagnostics: node-1 view of ct $1"
  lab_ssh 1 "pct status $1 2>&1; pct config $1 2>&1 | head -25" || true
}

fw_ssh() { # fw_ssh <ct> <pvesh args...> — must succeed; on failure dump the truth, then exit.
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

# The per-interface firewall flag (#566, spike #563): pve-firewall compiles guest
# chains only for interfaces carrying firewall=1 (`next if !$net->{firewall}` — a
# silent skip) and pve-container builds the fwbr/fwln/fwpr topology — the only path
# into the guest chains — only for such interfaces. Idempotent; read back after.
set_net_fw_flag() { # set_net_fw_flag <node> <ct>
  local node=$1 ct=$2 net0
  net0="$(lab_ssh "$node" pct config "$ct" | sed -n 's/^net0: //p')"
  [ -n "$net0" ] || fail "ct $ct: no net0 in the config"
  if [[ ",$net0," != *",firewall=1,"* ]]; then
    net0="${net0/firewall=0/firewall=1}" # replace if present…
    [[ ",$net0," == *",firewall=1,"* ]] || net0="$net0,firewall=1" # …else append
    log "ct $ct: setting firewall=1 on net0"
    lab_ssh "$node" "pct set $ct -net0 '$net0'"
  fi
  net0="$(lab_ssh "$node" pct config "$ct" | sed -n 's/^net0: //p')" # readback
  [[ ",$net0," == *",firewall=1,"* ]] ||
    fail "ct $ct: firewall=1 missing after pct set (net0: $net0)"
  log "ct $ct: net0 carries firewall=1"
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

fw_enforce_diag() { # fw_enforce_diag <lab-node-number> <ct> — enforcement evidence
  # after every set_guest_fw. #563: a successful compile logs NOTHING (an empty
  # journal is normal) and `nft list ruleset` cannot see the iptables-legacy
  # backend the stock pve-firewall uses — so the evidence is iptables-save (the
  # PVEFW host chains + the guest veth chains), the fwbr topology and the net0
  # readback, next to the .fw file itself.
  local node=$1 ct=$2
  log "=== enforcement diagnostics: ct $ct on node-$node ==="
  log "--- ct $ct net0 (the per-interface firewall flag, #566) ---"
  lab_ssh "$node" "pct config $ct 2>&1 | grep '^net0:'" || true
  log "--- node-$node iptables-save: PVEFW + guest veth chains ---"
  lab_ssh "$node" "iptables-save 2>&1 | grep -E 'PVEFW|veth[0-9]+i[0-9]+-(IN|OUT)' | head -40" || true
  log "--- node-$node firewall-bridge topology (fwbr/fwln/fwpr) ---"
  lab_ssh "$node" "ip -br link 2>&1 | grep -E 'fwbr|fwln|fwpr' || echo '(none)'" || true
  log "--- node-$node guest rules file /etc/pve/firewall/$ct.fw (full) ---"
  lab_ssh "$node" "cat /etc/pve/firewall/$ct.fw 2>&1" || true
}

set_guest_fw() { # set_guest_fw <lab-node-number> <ct> <marker> <subnet>
  local node=$1 ct=$2 marker=$3 subnet=$4

  # stop -> flag -> set -> start, ALWAYS (#566): the per-interface firewall=1 flag
  # AND the .fw config are both required, and the restart is what rebuilds the
  # firewall-bridge topology; runs 48571306524/48575748774 showed neither
  # live-apply nor boot-time config alone ever enforced. Lab-only downtime, safe
  # (keepalived and the egress guard run on the nodes); the assertions run after
  # this section.
  log "ct $ct: stopping it, applying the firewall, starting it again"
  lab_ssh "$node" pct stop "$ct"
  wait_for "container $ct stopped" 60 ct_stopped "$node" "$ct" ||
    log "WARN: ct $ct did not report stopped within 60 s — continuing anyway"
  set_net_fw_flag "$node" "$ct"
  guest_fw_apply "$node" "$ct" "$marker" "$subnet" fw_ssh
  lab_ssh "$node" pct start "$ct"
  wait_for "container $ct running again" 120 ct_up "$node" "$ct"
  fw_enforce_diag "$node" "$ct"
}
set_guest_fw "$CT1_NODE" "$CT1_ID" "$M_GUEST_IN_1" "$SUBNET1"
set_guest_fw "$CT3_NODE" "$CT3_ID" "$M_GUEST_IN_1" "$SUBNET1"
set_guest_fw "$CT2_NODE" "$CT2_ID" "$M_GUEST_IN_2" "$SUBNET2"

# Restart pve-firewall on both nodes AFTER the guest-firewall config: force a full
# ruleset recompile regardless of the change-notification path (harmless if the
# daemon was already awake). #563: a successful compile logs nothing, so the journal
# tail stays daemon-start evidence only — the compiled state is read from
# iptables-save (fw_enforce_diag and section 8).
for n in 1 2; do
  log "restarting pve-firewall on node-$n to force a full recompile"
  lab_ssh "$n" systemctl restart pve-firewall
  lab_ssh "$n" 'journalctl --since "-3 min" --no-pager -u pve-firewall 2>&1 | tail -5' || true
done

# --- 7. The real VPC firewall provider (#726): build nephos-node (release) on the
# runner, copy it and one DesiredHostConfig per node (ci/lab/fixtures/firewall-node-<n>.json:
# the egress sections of node-<n>.json plus vpc_firewalls for both VPCs with the
# FW-01 defaults — no inbound rules, outbound allow) and apply each TWICE; the second
# run must print exactly "nothing to change" (ARC-03, as agent-egress.sh proves).
# The agent owns the 'ip nephos_vpc' table; the later nat.sh fixtures carry the same
# vpc_firewalls so its full apply keeps the table.
lab_scp() { # lab_scp <1|2> <local file> <remote path>
  local node=$1 port
  case "$node" in
    1) port="$LAB_SSH_PORT_1" ;;
    2) port="$LAB_SSH_PORT_2" ;;
    *) fail "lab node must be 1 or 2, got '$node'" ;;
  esac
  sshpass -p "$PVE_ROOT_PASSWORD" scp -P "$port" \
    -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
    "$2" "root@127.0.0.1:$3"
}
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
if ! command -v cargo >/dev/null 2>&1; then
  log "cargo is not on the runner; installing rustup"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi
log "building nephos-node (release)"
(cd "$ROOT" && cargo build -p nephos-node --release)
BIN="$ROOT/target/release/nephos-node"
[ -x "$BIN" ] || fail "the build produced no $BIN"

for n in 1 2; do
  lab_ssh "$n" install -d /usr/local/sbin /usr/local/bin /etc/nephos
  lab_scp "$n" "$BIN" /usr/local/sbin/nephos-node
  lab_ssh "$n" chmod +x /usr/local/sbin/nephos-node
  lab_ssh "$n" 'ln -sf /usr/local/sbin/nephos-node /usr/local/bin/nephos-node'
  lab_scp "$n" "$ROOT/ci/lab/fixtures/firewall-node-$n.json" "/etc/nephos/firewall-node-$n.json"
  log "node-$n: nephos-node apply-file (first run)"
  if ! lab_ssh "$n" /usr/local/sbin/nephos-node apply-file "/etc/nephos/firewall-node-$n.json"; then
    fail "node-$n: the first apply-file failed (its output is above)"
  fi
  log "node-$n: nephos-node apply-file (second run — must change nothing)"
  second="$(lab_ssh "$n" /usr/local/sbin/nephos-node apply-file "/etc/nephos/firewall-node-$n.json")" ||
    fail "node-$n: the second apply-file failed (its output is above)"
  if [ "$second" != "nothing to change" ]; then
    fail "node-$n: the second apply-file was not idempotent; it printed: '$second'"
  fi
  log "node-$n: idempotent — the second run printed 'nothing to change'"
  lab_ssh "$n" nft list table ip nephos_vpc >/dev/null ||
    fail "node-$n: the agent applied the config but 'nft list table ip nephos_vpc' fails"
done

# --- 8. The state every run should leave as evidence (the #269 lesson: verbosity is
# cheap, and docs/firewall-reference.md is written from these logs). ---
log "=== firewall state after setup ==="
log "--- cluster firewall options (the gate + the effective IN/OUT policies) ---"
lab_ssh 1 pvesh get /cluster/firewall/options --output-format json || true
for n in 1 2; do
  log "--- node-$n: the agent-rendered VPC firewall (nft list table ip nephos_vpc) ---"
  lab_ssh "$n" nft list table ip nephos_vpc || true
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
  # #563: the stock backend is iptables-legacy — `nft list ruleset` cannot see it and
  # PVE-FORWARD never existed; the evidence is iptables-save (PVEFW + guest chains).
  log "--- node-$n: the enforcement layer — iptables-save PVEFW + guest chains, fwbr topology ---"
  lab_ssh "$n" 'echo "== PVEFW host + fwbr chains =="; iptables-save 2>&1 | grep -E "PVEFW|PVESIG" | head -40; echo; echo "== guest chains (veth<vmid>i0-IN/OUT) =="; iptables-save 2>&1 | grep -E "veth[0-9]+i[0-9]+-(IN|OUT)" | head -40; echo; echo "== firewall-bridge topology =="; ip -br link 2>&1 | grep -E "fwbr|fwln|fwpr" || echo "(none)"' || true
done

log "firewall setup done: zone $ZONE2/vnet $VNET2 ($SUBNET2) with ct $CT2_ID at $CT2_IP; the agent-rendered nephos_vpc table and guest firewalls (policy_in=DROP + per-interface firewall=1, #566) on both VPCs (${SECONDS} s)"