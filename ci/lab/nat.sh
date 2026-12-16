#!/usr/bin/env bash
# The 1:1 NAT lab (#735): a pseudo-public pool (VLAN 40, 10.10.40.0/24) that the
# LAN side can reach, and a second VPC (zone laby / vnet layv / 172.16.6.0/24)
# so the hairpin case exists. The real agent (nephos-node, built on the runner)
# applies one DesiredHostConfig per node (ci/lab/fixtures/nat-node-<n>.json)
# twice — the second run must print exactly "nothing to change" — and nothing
# here hand-writes nft/ip/keepalived rules: they are all the agent's to render.
# The pair targets CT 10100 (VM-A, 172.16.4.10, the existing vpc.sh container)
# and the hairpin source is CT 10103 (VM-B, 172.16.6.20, created here). The
# pool's VLAN rides vmbr1.<vlan> (the lab-facing bridge, same as the egress
# step's vmbr1.98); the nodes' vmbr0 is the user-net management bridge with no
# path to the runner's labbr0. Runs after agent-egress.sh on the nested lab;
# never touches a real host — see ci/lab/README.md. check-nat.sh judges the
# four assertions afterwards.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# --- the lab values (issue #735; documented in ci/lab/README.md) ---
# pseudo-public pool: VLAN 40 on vmbr0, the LAN client reaches it on-link
POOL_VLAN=40
POOL_SUBNET=10.10.40.0/24
POOL_GATEWAY=10.10.40.1    # in the runner `router` netns (rtr0.40)
POOL_VIP=10.10.40.101       # the pair's public address, keepalived holds it
LAN_CLIENT=10.10.40.50      # in the runner `homelan` netns (home0.40)
LAN_PORT=8080
# the pair target: the existing vpc.sh container on node-2 (VM-A)
CT_A=10100
CT_A_IP=172.16.4.10
# the hairpin source VPC (VM-B), as the issue refines it: vrf_laby / vnet layv.
# labz2/labv2 (firewall.sh) already take VRF VXLAN 4001 / vnet tag 5001 and the
# 172.16.5.0/24 subnet, so this VPC gets the next free values (4002 / 5002) and
# its own 172.16.6.0/24 subnet — no overlap with any other lab VPC.
ZONE_B=laby
ZONE_B_VRF_VXLAN=4002
VNET_B=layv
VNET_B_TAG=5002
SUBNET_B=172.16.6.0/24
GATEWAY_B=172.16.6.1
CT_B=10103
CT_B_IP=172.16.6.20
CT_B_NODE=1
CT_MTU=1450
TEMPLATE_MATCH=debian-13-standard
# VPC1's VNI, the pair's vrf_id/realm (vpc.sh: zone labz, vrf-vxlan 4000)
PAIR_VNI=4000
# the pair's keepalived instance (same on both nodes; priorities differ)
NAT_INSTANCE=nat-735b0001

SECONDS=0

fail() {
  log "ERROR: $*"
  exit 1
}

lab_scp() { # lab_scp <1|2> <local file> <remote path>
  local node=$1 port
  case "$node" in
    1) port="$LAB_SSH_PORT_1" ;;
    2) port="$LAB_SSH_PORT_2" ;;
    *)
      log "ERROR: lab node must be 1 or 2, got '$node'"
      return 1
      ;;
  esac
  sshpass -p "$PVE_ROOT_PASSWORD" scp -P "$port" \
    -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
    "$2" "root@127.0.0.1:$3"
}

# --- 0. Runner-side: the pool's VLAN inside the existing netns. The router
# netns holds the pool gateway 10.10.40.1 (the "upstream"); the homelan netns
# is the LAN client at 10.10.40.50, which reaches 10.10.40.101 on-link. net.sh
# rebuilt both netns, so create the VLAN subinterfaces here, idempotently.
router_vlan40() { sudo ip netns exec router ip link show rtr0.40 >/dev/null 2>&1; }
if router_vlan40; then
  log "runner: rtr0.40 (pool gateway $POOL_GATEWAY) already present"
else
  log "runner: adding rtr0.40 (VLAN $POOL_VLAN) to the router netns with $POOL_GATEWAY"
  sudo ip netns exec router ip link add link rtr0 name rtr0.40 type vlan id "$POOL_VLAN"
  sudo ip netns exec router ip addr add "$POOL_GATEWAY/24" dev rtr0.40
  sudo ip netns exec router ip link set rtr0.40 up
fi
homelan_vlan40() { sudo ip netns exec homelan ip link show home0.40 >/dev/null 2>&1; }
if homelan_vlan40; then
  log "runner: home0.40 (LAN client $LAN_CLIENT) already present"
else
  log "runner: adding home0.40 (VLAN $POOL_VLAN) to the homelan netns with $LAN_CLIENT"
  sudo ip netns exec homelan ip link add link home0 name home0.40 type vlan id "$POOL_VLAN"
  sudo ip netns exec homelan ip addr add "$LAN_CLIENT/24" dev home0.40
  sudo ip netns exec homelan ip link set home0.40 up
fi

# --- 1. Nodes: the keepalived/nftables packages the agent's planes run (the
# same prerequisite shape agent-egress.sh covers), and the pool interface
# vmbr1.<vlan> with the node's own pool address — keepalived will put the VIP
# on it, and the pair's bind() and return routes need the device to exist.
# vmbr1 is the lab-facing bridge (same as the egress step's vmbr1.98); vmbr0
# is the user-net management bridge the runner cannot reach.
for n in 1 2; do
  log "node-$n: packages + pool interface vmbr1.$POOL_VLAN"
  lab_ssh "$n" bash -s -- "$n" "$POOL_VLAN" <<'REMOTE'
set -euo pipefail
n=$1
vlan=$2
need=0
dpkg -s keepalived >/dev/null 2>&1 || need=1
dpkg -s nftables >/dev/null 2>&1 || need=1
if [ "$need" = 1 ]; then
  apt-get update -q || true
  pkgs=()
  dpkg -s keepalived >/dev/null 2>&1 || pkgs+=(keepalived)
  dpkg -s nftables >/dev/null 2>&1 || pkgs+=(nftables)
  DEBIAN_FRONTEND=noninteractive apt-get install -y -q "${pkgs[@]}"
fi
if ! ip link show "vmbr1.$vlan" >/dev/null 2>&1; then
  ip link add link vmbr1 name "vmbr1.$vlan" type vlan id "$vlan"
fi
# 10.10.40.1 n → 10.10.40.11 (node-1) / .12 (node-2); replace keeps it idempotent.
ip addr replace "10.10.40.1$n/24" dev "vmbr1.$vlan"
ip link set "vmbr1.$vlan" up
REMOTE
done

# --- 2. The second VPC (hairpin source): zone laby, vnet layv, subnet
# 172.16.6.0/24, gateway 172.16.6.1 — the same SDN calls vpc.sh makes, then
# container 10103 (VM-B) on node-1 attached to the layv bridge. All writes via
# node-1; create only when missing, so re-runs are identical.
sdn_exists() { lab_ssh 1 pvesh get "$1" >/dev/null 2>&1; }

if sdn_exists "/cluster/sdn/zones/$ZONE_B"; then
  log "zone $ZONE_B already exists"
else
  log "creating zone $ZONE_B (VRF VXLAN $ZONE_B_VRF_VXLAN, exit nodes node-1,node-2, primary node-1)"
  lab_ssh 1 pvesh create /cluster/sdn/zones \
    --zone "$ZONE_B" --type evpn --controller evpn1 \
    --vrf-vxlan "$ZONE_B_VRF_VXLAN" \
    --exitnodes "node-1,node-2" --exitnodes-primary "node-1" \
    --mtu "$CT_MTU"
fi
if sdn_exists "/cluster/sdn/vnets/$VNET_B"; then
  log "vnet $VNET_B already exists"
else
  log "creating vnet $VNET_B in zone $ZONE_B (VNI $VNET_B_TAG)"
  lab_ssh 1 pvesh create /cluster/sdn/vnets \
    --vnet "$VNET_B" --zone "$ZONE_B" --tag "$VNET_B_TAG"
fi
if lab_ssh 1 pvesh get "/cluster/sdn/vnets/$VNET_B/subnets" --output-format json |
  grep -qF "$SUBNET_B"; then
  log "subnet $SUBNET_B already exists on $VNET_B"
else
  log "creating subnet $SUBNET_B on $VNET_B (gateway $GATEWAY_B)"
  lab_ssh 1 pvesh create "/cluster/sdn/vnets/$VNET_B/subnets" \
    --type subnet --subnet "$SUBNET_B" --gateway "$GATEWAY_B" --snat 0
fi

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

# vrf_laby must exist on both nodes before the agent resolves hairpin VRFs.
for n in 1 2; do
  vrf_b_listed() { lab_ssh "$n" ip vrf show 2>/dev/null | grep -qE "^vrf_${ZONE_B}([[:space:]]|$)"; }
  wait_for "node-$n: vrf_$ZONE_B listed by 'ip vrf show'" 60 vrf_b_listed
done

if lab_ssh "$CT_B_NODE" "test -f /etc/pve/lxc/$CT_B.conf"; then
  log "container $CT_B already exists"
else
  log "node-$CT_B_NODE: refreshing the template list"
  template="$(lab_ssh "$CT_B_NODE" bash -s <<'REMOTE'
set -euo pipefail
pveam update >/dev/null || true
pveam available --section system |
  awk '$1 == "system" && $2 ~ /^debian-13-standard_/ && $3 == "amd64" { print $2 }' |
  sort -V | tail -n 1
REMOTE
)" || fail "could not select a $TEMPLATE_MATCH template on node-$CT_B_NODE"
  [ -n "$template" ] || fail "no $TEMPLATE_MATCH template listed for node-$CT_B_NODE"
  [[ "$template" =~ ^[A-Za-z0-9._+-]+$ ]] || fail "unexpected template name: '$template'"
  log "template: $template"
  lab_ssh "$CT_B_NODE" "test -f /var/lib/vz/template/cache/$template || pveam download local $template"
  if ! lab_ssh "$CT_B_NODE" pvesh get /storage/local-lvm --output-format json |
    grep -q '"content":"[^"]*rootdir'; then
    fail "node-$CT_B_NODE: storage local-lvm does not offer rootdir content"
  fi
  log "creating unprivileged container $CT_B on node-$CT_B_NODE (bridge $VNET_B, rootfs local-lvm:4, mtu $CT_MTU)"
  lab_ssh "$CT_B_NODE" pct create "$CT_B" "local:vztmpl/$template" \
    --unprivileged 1 \
    --rootfs local-lvm:4 \
    --net0 "name=eth0,bridge=$VNET_B,ip=$CT_B_IP/24,gw=$GATEWAY_B,mtu=$CT_MTU"
fi

ct_running() { lab_ssh "$CT_B_NODE" pct status "$CT_B" 2>/dev/null | grep -q running; }
if ! ct_running; then
  log "starting container $CT_B"
  lab_ssh "$CT_B_NODE" pct start "$CT_B"
fi
wait_for "container $CT_B" 120 ct_running
wait_for "container $CT_B pinging the gateway $GATEWAY_B" 180 \
  lab_ssh "$CT_B_NODE" pct exec "$CT_B" -- ping -c1 -W2 "$GATEWAY_B"

# --- 3. The real agent: build nephos-node (release) on the runner, copy it and
# one full DesiredHostConfig per node (egress + the pool pair + both VPCs)
# to both nodes, and apply each TWICE — the second run must print exactly
# "nothing to change" (ARC-03), the same proof agent-egress.sh makes. The
# keepalived notify hooks exec '/usr/local/bin/nephos-node keepalived-pairs'
# (the deployed layout, docs/operations/upgrade.md), so the binary must be
# there too, not only at the /usr/local/sbin path apply-file is invoked from.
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
  # The hooks' fixed path: a symlink keeps both names on the same binary.
  lab_ssh "$n" 'ln -sf /usr/local/sbin/nephos-node /usr/local/bin/nephos-node'
  lab_scp "$n" "$ROOT/ci/lab/fixtures/nat-node-$n.json" "/etc/nephos/nat-node-$n.json"
done

for n in 1 2; do
  log "node-$n: nephos-node apply-file (first run)"
  if ! lab_ssh "$n" /usr/local/sbin/nephos-node apply-file "/etc/nephos/nat-node-$n.json"; then
    fail "node-$n: the first apply-file failed (its output is above)"
  fi
  # Let keepalived elect a master and the keepalived-pairs hook install the
  # pair policy BEFORE the second apply judges idempotency: the keepalived
  # section's current() compares the live tenant with the journal, so a second
  # run inside the election window would legitimately re-apply (a false failed
  # idempotency proof, not a real one).
  log "node-$n: waiting 15 s for the VRRP election + pair-policy hook to settle"
  sleep 15
  log "node-$n: nephos-node apply-file (second run — must change nothing)"
  second="$(lab_ssh "$n" /usr/local/sbin/nephos-node apply-file "/etc/nephos/nat-node-$n.json")" ||
    fail "node-$n: the second apply-file failed (its output is above)"
  if [ "$second" != "nothing to change" ]; then
    fail "node-$n: the second apply-file was not idempotent; it printed: '$second'"
  fi
  log "node-$n: idempotent — the second run printed 'nothing to change'"
done

# --- 4. The two test VMs: VM-A (CT $CT_A, the pair target) must run and answer
# on port $LAN_PORT; VM-B (CT $CT_B) is the hairpin source. netcat-openbsd is
# pushed into VM-B via the node (mtu.sh's pattern: the CTs have no route to
# the Debian mirrors); VM-A's HTTP responder runs on the node instead (4b).
install_netcat() { # install_netcat <node> <ct>
  local n=$1 ct=$2
  if lab_ssh "$n" "pct exec $ct -- dpkg -s netcat-openbsd" >/dev/null 2>&1; then
    log "node-$n: container $ct already has netcat-openbsd"
    return 0
  fi
  log "node-$n: downloading netcat-openbsd and pushing it into container $ct"
  lab_ssh "$n" bash -s -- "$ct" <<'REMOTE'
set -euo pipefail
ct=$1
cd /root
apt-get update -q >/dev/null 2>&1 || true
apt-get download netcat-openbsd >/dev/null
deb="$(ls -1 netcat-openbsd_*_amd64.deb 2>/dev/null | sort -V | tail -n 1 || true)"
[ -n "$deb" ] || { echo "no netcat-openbsd .deb downloaded into /root" >&2; exit 1; }
pct push "$ct" "$deb" /tmp/netcat-openbsd.deb
pct exec "$ct" -- dpkg -i /tmp/netcat-openbsd.deb
rm -f "$deb"
REMOTE
}
install_netcat 1 "$CT_B" || fail "netcat-openbsd could not be installed in container $CT_B"

if ! lab_ssh 2 pct status "$CT_A" 2>/dev/null | grep -q running; then
  log "starting container $CT_A"
  lab_ssh 2 pct start "$CT_A"
fi

# --- 4b. The HTTP responder. Deterministic: the NODE's python3 serves the
# container's network namespace (nsenter -n, pid from lxc-info — the same read
# check-node-unit.sh makes), so the answer does not depend on nc's listen-mode
# stdin semantics inside the CT — a plain `nc -l -p` loop listened but its
# probe never connected on the lab (run 49606822898): printf closes stdin at
# once, OpenBSD nc sees EOF and exits ~1 s later, so the listener was only up
# in short gaps. Entering only the net namespace keeps the node's mount ns, so
# the node's python3 serves the node's /tmp/natlab — the CT needs nothing. The
# start command's output is captured and the remote self-checks the listener:
# if it does not come up, the responder log and the node's tooling state land
# in the job log instead of dying silently (run 49617046480 lost the reason
# that way). The guest firewall from the firewall step only lets the probes
# through once the accept rule added below is live.
CT_PID="$(lab_ssh 2 lxc-info -n "$CT_A" -p -H 2>/dev/null | tr -d '[:space:]' || true)"
[[ "$CT_PID" =~ ^[0-9]+$ ]] ||
  fail "could not read the init pid of container $CT_A (lxc-info -n $CT_A -p -H on node-2)"
log "node-2: container $CT_A init pid $CT_PID; starting the HTTP responder in its netns"
responder_out="$(lab_ssh 2 bash -s -- "$CT_PID" "$LAN_PORT" <<'REMOTE' 2>&1
set -euo pipefail
pid=$1
port=$2
# The responder lives on the node but binds inside the container's network
# namespace; setsid detaches it from the ssh session. The bracket in the
# pattern keeps pkill from matching its own parent.
pkill -f "http.server ${port%?}[${port: -1}]" 2>/dev/null || true
# PVE ships python3; if this node lacks it, install it (the nodes have apt
# access — the same shape as the package step above; the CT stays untouched).
if ! dpkg -s python3 >/dev/null 2>&1; then
  apt-get update -q || true
  DEBIAN_FRONTEND=noninteractive apt-get install -y -q python3
fi
mkdir -p /tmp/natlab
printf 'NAT-LAB-OK\n' > /tmp/natlab/index.html
: >/tmp/nat-http.log
setsid nsenter --target "$pid" --net -- \
  python3 -m http.server "$port" --bind 0.0.0.0 --directory /tmp/natlab \
  >>/tmp/nat-http.log 2>&1 &
# Self-check: the listener must answer inside the netns within 5 s. On failure
# the log and the tooling state go to this script's stderr (the captured
# responder_out), so a missing binary or bind error is visible in the job log.
i=0
while [ "$i" -lt 5 ]; do
  sleep 1
  i=$((i + 1))
  if nsenter --target "$pid" --net -- ss -H -ltn 2>/dev/null | grep -q ":$port "; then
    exit 0
  fi
done
{
  echo "ERROR: nothing listened on :$port inside the container netns after 5 s"
  echo "--- /tmp/nat-http.log ---"
  tail -n 20 /tmp/nat-http.log 2>/dev/null || true
  echo "--- tooling ---"
  command -v python3 nsenter ss curl || echo "(one of the tools above is missing)"
  python3 -V || true
} >&2
exit 1
REMOTE
)" || fail "the responder did not start on node-2 — its self-check output: $responder_out"
responder_listening() { # layer 1: :8080 is in LISTEN inside the CT's netns
  lab_ssh 2 nsenter --target "$CT_PID" --net -- ss -ltn 2>/dev/null |
    grep -q ":$LAN_PORT "
}
responder_ok() { # layer 2: a loopback request inside the CT's netns answers
  # NAT-LAB-OK (loopback, so the guest firewall on the veth cannot hide a
  # dead responder)
  lab_ssh 2 nsenter --target "$CT_PID" --net -- \
    curl -s --max-time 2 "127.0.0.1:$LAN_PORT" 2>/dev/null |
    grep -q '^NAT-LAB-OK$'
}
if ! wait_for "VM-A container $CT_A listening on port $LAN_PORT inside its netns (ss -ltn)" 30 responder_listening; then
  log "diagnostics: responder log and processes on node-2"
  lab_ssh 2 "tail -n 20 /tmp/nat-http.log 2>/dev/null; echo ---; ps aux 2>/dev/null | grep -E 'http.server|nsenter' | grep -v grep || echo '(no responder processes)'" 2>&1 || true
  fail "layer 1: no listener on port $LAN_PORT inside container $CT_A's netns after 30 s — see the diagnostics above"
fi
if ! wait_for "VM-A (container $CT_A) loopback curl printing NAT-LAB-OK on port $LAN_PORT" 60 responder_ok; then
  log "diagnostics: responder log and processes on node-2, container $CT_A config"
  lab_ssh 2 "tail -n 20 /tmp/nat-http.log 2>/dev/null; echo ---; ps aux 2>/dev/null | grep http.server | grep -v grep || echo '(no responder processes)'" 2>&1 || true
  lab_ssh 2 "pct config $CT_A" 2>&1 | head -n 20 || true
  fail "layer 2: container $CT_A listens on port $LAN_PORT but its loopback curl did not print NAT-LAB-OK — see the log above"
fi
log "VM-A container $CT_A answers on 10.10.40.101:$LAN_PORT via the pair (self-check OK)"

# The firewall step (#373/#566) set this container's guest firewall to
# policy_in=DROP, so the pair's inbound probes (DNAT'd to 172.16.4.10) would be
# dropped before the responder. Add one explicit accept for the responder port
# from the pool subnet: the LAN client (10.10.40.50) and the hairpin source
# (SNAT'd to the public 10.10.40.101) both arrive from 10.10.40.0/24. Same API
# shape the firewall check uses (check-firewall.sh's ensure_ssh22_rule);
# idempotent by marker, and pve-firewall picks it up on its next refresh.
NAT_RULE_MARKER="nephos-lab:nat-735b-http"
if lab_ssh 1 pvesh get "/nodes/node-2/lxc/$CT_A/firewall/rules" --output-format json |
  grep -qF "$NAT_RULE_MARKER"; then
  log "inbound accept for tcp/$LAN_PORT from $POOL_SUBNET into container $CT_A already in place"
else
  log "adding inbound accept rule: tcp/$LAN_PORT from $POOL_SUBNET into container $CT_A ($NAT_RULE_MARKER)"
  lab_ssh 1 pvesh create "/nodes/node-2/lxc/$CT_A/firewall/rules" \
    --type in --action ACCEPT --proto tcp --dport "$LAN_PORT" \
    --source "$POOL_SUBNET" --comment "$NAT_RULE_MARKER" --enable 1
fi

# --- 5. Wait for keepalived to elect a master and install the pair policy:
# the VIP on vmbr1.$POOL_VLAN and the pref-840 hairpin rule on the owner. If
# the MASTER hook cannot run (missing /usr/local/bin/nephos-node) or the pair
# policy never installs, this times out with the state printed, so the pve-lab
# step fails with the reason, not a silent check failure.
nat_vip_on() { # nat_vip_on <1|2> — does this node hold 10.10.40.101 on vmbr1.40?
  lab_ssh "$1" 'ip -4 -o addr show dev vmbr1.'"$POOL_VLAN"' 2>/dev/null' |
    awk -v addr="$POOL_VIP" '{ split($4, f, "/"); if (f[1] == addr) found = 1 } END { exit !found }'
}
rule_840_on() { # rule_840_on <1|2> — the pair's hairpin rule (pref 840) present?
  # `ip -4 rule show` prints the destination before the fwmark ("840:	from
  # all to 172.16.4.10 fwmark 0x40000000/0x40000000 lookup ..."), so require
  # both tokens on the 840 line without assuming their order — run
  # 49620540992: the rule was installed (MASTER at 19:06:08, the dump below
  # shows it) but the old mark-before-dest pattern could never match it.
  lab_ssh "$1" 'ip -4 rule show 2>/dev/null' |
    awk -v ip="$CT_A_IP" '
      $1 ~ /^0*840:$/ && index($0, "0x40000000") && index($0, ip) { found = 1 }
      END { exit !found }'
}
log "waiting for keepalived to hold $POOL_VIP on vmbr1.$POOL_VLAN (election + pair policy)"
wait_for "keepalived holding $POOL_VIP on node-1's vmbr1.$POOL_VLAN" 90 nat_vip_on 1 ||
  fail "no node holds $POOL_VIP after 90 s (node-1: $(nat_vip_on 1 && echo yes || echo no), node-2: $(nat_vip_on 2 && echo yes || echo no)) — keepalived did not elect or the VIP is stuck"
if ! wait_for "pref-840 hairpin rule (fwmark 0x40000000 -> $CT_A_IP) on the VIP owner" 60 rule_840_on 1; then
  log "ERROR: diagnostics on the VIP owner (node-1): journal, the agent binary, keepalived-pairs --help, the notify scripts, the conf's notify lines, the rules and the zone chain"
  lab_ssh 1 bash -s <<'REMOTE' || true
echo '--- journalctl -u keepalived -n 60 ---'
journalctl -u keepalived --no-pager -n 60 2>&1
echo '--- the agent the notify scripts exec ---'
ls -l /usr/local/bin/nephos-node /usr/local/sbin/nephos-node 2>&1
echo '--- keepalived-pairs --help (exit code below; no side effects) ---'
/usr/local/bin/nephos-node keepalived-pairs --help 2>&1
echo "help-rc=$?"
echo '--- the notify scripts the agent wrote (/usr/local/sbin/<slug>-<state>.sh) ---'
ls -l /usr/local/sbin/*.sh 2>&1
for f in /usr/local/sbin/*master*.sh; do
  [ -f "$f" ] || continue
  echo "== $f =="
  cat "$f"
done
echo '--- keepalived.conf: instance + notify lines ---'
grep -nE 'vrrp_instance|notify_' /etc/keepalived/keepalived.conf 2>&1
echo '--- ip -4 rule show ---'
ip -4 rule show 2>&1
echo '--- nft list chain inet nephos zone ---'
nft list chain inet nephos zone 2>&1
REMOTE
  fail "the MASTER's pref-840 hairpin rule for $CT_A_IP did not appear after 60 s — see the diagnostics banner above"
fi

# The full pair path from the LAN side, proven before check-nat.sh runs: the
# guest firewall rule above has to propagate (pve-firewall refreshes on its own
# timer, the firewall step measured 6-11 s) before a probe passes the veth.
nat_lan_probe() { # one HTTP GET from the LAN client netns to the public address
  local out
  out="$(sudo ip netns exec homelan curl -sf --max-time 6 "http://$POOL_VIP:$LAN_PORT/" 2>/dev/null)" &&
    [ "$out" = "NAT-LAB-OK" ]
}
if ! wait_for "LAN client $LAN_CLIENT reaching $POOL_VIP:$LAN_PORT (pair + guest firewall rule)" 90 nat_lan_probe; then
  log "ERROR: diagnostics: the LAN path — bounded captures (10 s) while one probe runs: home0.40, node-1 (incl. the outer VXLAN), node-2 (inner + outer, room for the guest's reply hops), the routing decisions, the nft counters, conntrack, the guest firewall and the responder"
  command -v tcpdump >/dev/null 2>&1 || log "tcpdump is missing on the runner — the home0.40 capture below will say so"
  # Both node captures start first and end by themselves (10 s or the packet
  # count); the runner-side probe below runs inside that window. node-1's
  # filter includes udp port 4789 so the outer VXLAN packet (10.99.0.11 ->
  # 10.99.0.12) is visible too — the inner copy keeps src $LAN_CLIENT.
  # node-2's count is generous (30) so the guest's SYN-ACK hops after the
  # probe are not cut off by the cap the way run 6's -c 12 nearly was.
  lab_ssh 1 "rm -f /tmp/nat-lab-cap.txt; setsid timeout 10 tcpdump -ni any -c 20 'host $LAN_CLIENT or arp or udp port 4789' >/tmp/nat-lab-cap.txt 2>&1 &" >/dev/null 2>&1 || true
  lab_ssh 2 "rm -f /tmp/nat-ct-cap.txt; setsid timeout 10 tcpdump -ni any -c 30 'tcp port $LAN_PORT or arp or udp port 4789' >/tmp/nat-ct-cap.txt 2>&1 &" >/dev/null 2>&1 || true
  sleep 1
  echo '--- homelan: ip route get / ip neigh for the VIP (before the probe) ---'
  sudo ip netns exec homelan ip route get "$POOL_VIP" 2>&1 | head -n 3 || true
  sudo ip netns exec homelan ip neigh show "$POOL_VIP" 2>&1 || true
  sudo ip netns exec homelan timeout 6 tcpdump -ni home0.40 -c 5 'tcp port '"$LAN_PORT"' or arp' >/tmp/nat-homelan-cap.txt 2>&1 &
  homelan_cap=$!
  sleep 1
  lan_diag_ping=down
  if sudo ip netns exec homelan ping -c1 -W1 "$POOL_VIP" >/dev/null 2>&1; then lan_diag_ping=up; fi
  curl_rc=0
  sudo ip netns exec homelan curl -v --max-time 5 "http://$POOL_VIP:$LAN_PORT/" >/tmp/nat-homelan-curl.txt 2>&1 || curl_rc=$?
  wait "$homelan_cap" 2>/dev/null || true
  echo '--- homelan: ping / curl -v / tcpdump on home0.40 (arp + tcp/'"$LAN_PORT"') ---'
  log "homelan: ping $POOL_VIP -> $lan_diag_ping; curl rc -> $curl_rc"
  cat /tmp/nat-homelan-curl.txt 2>/dev/null || true
  cat /tmp/nat-homelan-cap.txt 2>/dev/null || true
  sleep 4 # let both node captures finish (10 s cap) before reading them
  node1_cap="$(lab_ssh 1 'cat /tmp/nat-lab-cap.txt 2>/dev/null' 2>/dev/null || true)"
  node2_cap="$(lab_ssh 2 'cat /tmp/nat-ct-cap.txt 2>/dev/null' 2>/dev/null || true)"
  echo '--- node-1: tcpdump on any (host '"$LAN_CLIENT"' or arp or udp/4789 — the outer VXLAN) ---'
  printf '%s\n' "$node1_cap"
  echo '--- node-2: tcpdump on any (tcp/'"$LAN_PORT"' or arp or udp/4789 — inner after decap + outer) ---'
  printf '%s\n' "$node2_cap"
  echo '--- node-1: ip -4 rule show (all preferences) + ip vrf show ---'
  lab_ssh 1 'ip -4 rule show 2>&1; echo ---; ip vrf show 2>&1' 2>&1 || true
  echo '--- node-1: how the kernel routes the DNAT-ed probe packet (iif vmbr1.'"$POOL_VLAN"' triggers pref-800) ---'
  lab_ssh 1 'ip route get '"$CT_A_IP"' from '"$LAN_CLIENT"' 2>&1; echo ---; ip route get '"$CT_A_IP"' iif vmbr1.'"$POOL_VLAN"' 2>&1; echo ---; ip route get '"$CT_A_IP"' from '"$LAN_CLIENT"' iif vmbr1.'"$POOL_VLAN"' 2>&1' 2>&1 || true
  echo '--- node-1: nft -a list ruleset (table inet nephos, with counters) ---'
  lab_ssh 1 'nft -a list ruleset 2>/dev/null' | sed -n '/table inet nephos/,/^}/p' || true
  echo '--- node-1: conntrack entries for the LAN client (if conntrack-tools exist) ---'
  lab_ssh 1 'command -v conntrack >/dev/null 2>&1 && conntrack -L 2>/dev/null | grep '"$LAN_CLIENT"' || echo "(no entry, or conntrack-tools missing)"' 2>&1 || true
  echo '--- node-2: the guest firewall rules in iptables (is the accept for tcp/'"$LAN_PORT"' from '"$POOL_SUBNET"' active?) ---'
  fw8080="$(lab_ssh 2 'iptables-save 2>/dev/null | grep -nE "8080|'"$CT_A"'|10\.10\.40\.0" | head -n 30' 2>/dev/null || true)"
  printf '%s\n' "${fw8080:-(no iptables line mentions 8080, $CT_A or the pool subnet)}"
  echo '--- node-2: reply-path chains (post + zone) ---'
  lab_ssh 2 'nft list chain inet nephos post 2>&1; echo ---; nft list chain inet nephos zone 2>&1' 2>&1 || true
  echo '--- node-2: reply route gets (plain + marked + the iif form). NOTE: the earlier "from '"$CT_A_IP"'" form is gone — ip route get answers ENETUNREACH for ANY foreign source address even when a route exists (kernel source validation in the simulation, verified on the runner), so it proved nothing about node-2 ---'
  lab_ssh 2 'ip route get '"$LAN_CLIENT"' 2>&1; echo ---; ip route get '"$LAN_CLIENT"' mark 0x80000000 2>&1; echo ---; ip route get '"$CT_A_IP"' iif vrfbr_labz 2>&1' 2>&1 || true
  echo '--- node-2: the guest'"'"'s own view — default route + neighbour table (which MAC did the reply use for its gateway?) ---'
  lab_ssh 2 'pct exec '"$CT_A"' -- ip route 2>&1 | head -n 5; echo ---; pct exec '"$CT_A"' -- ip neigh 2>&1 | head -n 6' 2>&1 || true
  echo '--- node-2: bridge fdb — is the gateway MAC local, a remote VTEP (EVPN hairpin), or unknown? ---'
  lab_ssh 2 'bridge fdb show dev labv 2>&1 | head -n 12; echo ---; bridge fdb show dev vrfbr_labz 2>&1 | head -n 8' 2>&1 || true
  echo '--- node-2: guest-firewall per-rule counters (which rule, if any, saw the reply?) ---'
  lab_ssh 2 'for c in veth'"$CT_A"'i0-IN veth'"$CT_A"'i0-OUT PVEFW-FWBR-IN PVEFW-FWBR-OUT; do echo "== $c =="; iptables -nvL "$c" 2>&1 | head -n 14; done' 2>&1 || true
  echo '--- node-2: nft guard chain + every nft rule that counted packets (the exact rule that eats the packet, if any) ---'
  lab_ssh 2 'nft -a list chain inet nephos guard 2>&1; echo ---; nft -a list ruleset 2>/dev/null | grep -E "counter packets [1-9]"' 2>&1 || true
  echo '--- node-2: ip -4 rule show (the pair rules 800/801/840/860/900 are VIP-owner only — expect none here) ---'
  lab_ssh 2 'ip -4 rule show 2>&1' 2>&1 || true
  echo '--- node-2: conntrack (reply-direction state), dmesg tail, drop/error counters on the datapath devices ---'
  lab_ssh 2 'command -v conntrack >/dev/null 2>&1 && conntrack -L 2>/dev/null | grep -E "'"$LAN_CLIENT|$CT_A_IP"'" | head -n 6 || echo "(no conntrack entry, or conntrack-tools missing)"; echo ---; dmesg 2>/dev/null | tail -n 15; echo ---; for d in vrfvx_labz vrfbr_labz labv veth'"$CT_A"'i0 fwln'"$CT_A"'i0 fwpr'"$CT_A"'p0 vmbr1.'"$POOL_VLAN"'; do ip -s link show "$d" 2>/dev/null | sed -n "1p;/RX:/,+1p;/TX:/,+1p"; done' 2>&1 || true
  echo '--- node-2: the responder log, VM-A addresses, the responder on the CT loopback ---'
  lab_ssh 2 'tail -n 10 /tmp/nat-http.log 2>/dev/null; echo ---; pct exec '"$CT_A"' -- ip -4 addr 2>&1 | head -n 8' 2>&1 || true
  resp_body="$(lab_ssh 2 nsenter --target "$CT_PID" --net -- curl -s --max-time 3 "127.0.0.1:$LAN_PORT" 2>/dev/null || true)"
  # the one-line summary: which hop breaks
  arp_state="$(sudo ip netns exec homelan ip neigh show "$POOL_VIP" 2>/dev/null | awk '{ print $NF }' | head -n 1 || true)"
  [ -n "$arp_state" ] || arp_state=no-entry
  hom_syn="$(grep -c 'Flags \[S\]' /tmp/nat-homelan-cap.txt 2>/dev/null || true)"
  n1_syn="$(printf '%s\n' "$node1_cap" | grep -c 'Flags \[S\]' || true)"
  n1_vx="$(printf '%s\n' "$node1_cap" | grep -c '4789' || true)"
  n2_syn="$(printf '%s\n' "$node2_cap" | grep -c 'Flags \[S\]' || true)"
  n2_vx="$(printf '%s\n' "$node2_cap" | grep -c '4789' || true)"
  n2_synack="$(printf '%s\n' "$node2_cap" | grep -c 'Flags \[S\.' || true)"
  n2_pair="$(lab_ssh 2 'ip -4 rule show 2>/dev/null | grep -cE "^(800|801|840|860|900):" || true)"
  n2_pair="${n2_pair:-0}"
  # the guest-gateway neighbour facts are a nice-to-have in the one-liner; the
  # run-7 banner died here under set -u ("ct_gw_ip: unbound variable") before
  # the LAN DIAG line, so every reference below carries a default and the
  # assignments are re-anchored after the command substitutions.
  ct_gw_ip="$(lab_ssh 2 'pct exec '"$CT_A"' -- ip route 2>/dev/null | awk "/^default/ {print \$3; exit}"' 2>/dev/null || true)"
  ct_gw_ip="${ct_gw_ip:-}"
  ct_gw="$(lab_ssh 2 'pct exec '"$CT_A"' -- ip neigh 2>/dev/null | grep -m1 "^${ct_gw_ip} " 2>/dev/null || true)"
  ct_gw="${ct_gw:-}"
  [ -n "$ct_gw" ] || ct_gw="no-neigh-entry"
  fw_hits="$(printf '%s\n' "$fw8080" | grep -c '8080' || true)"
  dnat_line="$(lab_ssh 1 'nft -a list ruleset 2>/dev/null' | grep -E 'dnat ip to '"$CT_A_IP" | head -n 1 || true)"
  [ -n "$dnat_line" ] || dnat_line="no-dnat-rule"
  ct_line="$(lab_ssh 1 'command -v conntrack >/dev/null 2>&1 && conntrack -L 2>/dev/null | grep '"$LAN_CLIENT"' | head -n 1' 2>/dev/null || true)"
  [ -n "$ct_line" ] || ct_line="no-entry-or-no-conntrack"
  log "LAN DIAG: arp=$arp_state ping=$lan_diag_ping curl-rc=$curl_rc hom-syn=$hom_syn | node-1: syn=$n1_syn vx-out=$n1_vx | node-2: syn=$n2_syn vx-in=$n2_vx synack=$n2_synack pair-rules=$n2_pair | fw-8080-lines=$fw_hits | ct-gw: ${ct_gw:0:70} | dnat: $dnat_line | ct: ${ct_line:0:140} | responder: ${resp_body:-DEAD}"
  fail "the LAN client $LAN_CLIENT could not reach $POOL_VIP:$LAN_PORT in 90 s — see the LAN DIAG line above"
fi

# --- the state a reader needs, before check-nat.sh judges the assertions ---
log "=== NAT setup state ==="
for n in 1 2; do
  log "node-$n: VIP $POOL_VIP $(nat_vip_on "$n" && echo held || echo not-held) on vmbr1.$POOL_VLAN; keepalived $(lab_ssh "$n" 'systemctl is-active keepalived' 2>/dev/null || echo unknown)"
  log "node-$n: vrf tables: $(lab_ssh "$n" 'ip vrf show 2>/dev/null | tr "\n" " "')"
  log "node-$n: rules:"
  lab_ssh "$n" 'ip -4 rule show 2>/dev/null' | grep -E '^0*(800|801|840|860|900):' ||
    log "  (no pair/egress policy rules)"
done
log "pool segment: router netns rtr0.40 = $POOL_GATEWAY (pool $POOL_SUBNET), homelan home0.40 = $LAN_CLIENT; pair $POOL_VIP -> $CT_A_IP (VNI $PAIR_VNI on vmbr1.$POOL_VLAN, instance $NAT_INSTANCE); hairpin source CT $CT_B ($CT_B_IP, $VNET_B)"

log "NAT setup complete (${SECONDS} s); check-nat.sh judges the four assertions next"