#!/usr/bin/env bash
# Gives the lab VPC internet access on both nodes (#270): a VRF default route out
# vmbr1.98, an nftables SNAT to the shared egress address behind a guard that
# blocks private ranges, and keepalived moving that address (VRID 98) between the
# nodes. Runs after vpc.sh; safe to re-run. Prints the state before and after, so
# one run teaches everything — docs/egress-reference.md is built from these
# why-lines. Never touches a real host; see ci/lab/README.md.
#
# What the lab runs taught (the #269 lesson, applied):
#   * The SDN apply already programs exit-node steering: the primary (node-1)
#     originates a default route into the EVPN VRF ('default-originate ipv4' in
#     'router bgp ... vrf vrf_labz'), and the backup (node-2) installs it as
#     'default via <primary-underlay> dev vrfbr_labz proto bgp metric 20 onlink'.
#     So the backup's VPC traffic already rides the VRF-VXLAN to the primary —
#     the steering data path works.
#   * But that steering follows the SDN primary, not the VRRP master. SNAT
#     replies come back to whoever owns the shared egress address, so egress
#     must leave from the VIP owner. Fix: a keepalived notify script installs a
#     policy route on the MASTER only — 'ip rule pref 900 from <vpc-subnet>
#     lookup <egress-table>' with the local-egress default in that table. The
#     rule outranks the l3mdev rule (pref 1000), so the VIP owner's VPC traffic
#     egresses locally; the BACKUP has no rule, so the SDN's BGP steering (in
#     the VRF table) takes over again. This never touches the BGP routes —
#     'ip route replace' of a same-prefix route was observed to displace the
#     BGP-installed one, which a policy route simply never does.
#   * The guard must except the VPC's own subnet: SNAT replies are forwarded
#     back into the VPC (dst <vpc-subnet> ⊂ 172.16.0.0/12) and would otherwise
#     be dropped by the private-range block — run #2 lost every reply this way.
#   * VRF-routed traffic reaches netfilter with the VRF device as iif
#     ('iifname "vrf_labz"'), not the physical bridge; the source-address rule
#     stays as the iif-independent backstop.
#   * Debian guests ship with net.ipv4.ip_forward=0; the nodes must forward.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# --- the lab values (issue #270; the same addresses as ci/lab/README.md) ---
ZONE=labz
VRF="vrf_${ZONE}" # vrf_labz, created by the SDN apply in vpc.sh
VNET=labv         # the vnet bridge the test CT hangs off
SUBNET=172.16.4.0/24
GATEWAY=172.16.4.1 # the VPC anycast gateway, in vrf_labz on both nodes
CT_ID=10100
CT_IP=172.16.4.10  # the test container's address on node-2 (vpc.sh)
EGRESS_IP=203.0.113.1 # "the internet" — 203.0.113.1/32 on the router netns lo
VIP=198.51.100.10 # the shared egress address keepalived moves
VIP_MASK=24
EGRESS_GW=198.51.100.1 # the router netns on VLAN 98 ("the uplink")
VRID=98 # the VRRP group on the VLAN-98 segment
EGRESS_TABLE=98    # routing table with the local-egress default (master only)
UNDERLAY=("10.99.0.11" "10.99.0.12")   # node-1, node-2 on vmbr1
PRIO=("150" "100") # node-1 preempts; it is also the SDN exitnodes-primary

SECONDS=0

fail() {
  log "ERROR: $*"
  exit 1
}

vip_on() { # vip_on <1|2> — does this node hold the egress address right now?
  lab_ssh "$1" 'ip -4 -o addr show dev vmbr1.98 2>/dev/null' |
    grep -q "inet ${VIP}/${VIP_MASK}"
}

# print_state <1|2> <label> — dump everything a run needs to learn from. The lab
# is throw-away, so verbosity is cheap and every CI run should peel one more layer
# (the #269 lesson). 'vtysh -c show running-config' is the key to the spec's open
# question: what the SDN apply (and with it --exitnodes-primary) actually wrote.
print_state() {
  local n=$1 label=$2
  log "=== node-$n state ($label, ${SECONDS}s since egress.sh start) ==="
  lab_ssh "$n" bash -s -- "$VRF" "$VNET" "$EGRESS_TABLE" <<'REMOTE' || true
set -uo pipefail
vrf=$1
vnet=$2
egress_table=$3
echo "-- ip -br a --"
ip -br a
echo "-- $vnet link (enslaved to the VRF?) --"
ip -d link show "$vnet" 2>&1 || true
echo "-- ip vrf show --"
ip vrf show 2>&1
echo "-- ip route show vrf $vrf --"
ip route show vrf "$vrf" 2>&1 || true
echo "-- the VRF's table and its routes --"
t="$(ip vrf show "$vrf" 2>/dev/null | awk '{ print $2 }')"
echo "table $t"
[ -n "$t" ] && ip route show table "$t" 2>&1 || true
echo "-- main table: VPC subnet and vrf-device routes --"
ip route show 2>/dev/null | grep -E "172\.16\.4|vrf" || true
echo "-- ip rule --"
ip rule show
echo "-- egress policy table $egress_table (present only on the VIP owner) --"
ip route show table "$egress_table" 2>&1 || true
echo "-- nft list ruleset --"
nft list ruleset 2>&1
echo "-- keepalived --"
systemctl is-active keepalived 2>&1
journalctl -u keepalived --no-pager -n 6 2>&1 | tail -n 6 || true
echo "-- egress notify log (keepalived state flips) --"
tail -n 10 /var/log/nephos-egress-notify.log 2>/dev/null || true
echo "-- forwarding + rp_filter --"
sysctl net.ipv4.ip_forward net.ipv4.conf.all.rp_filter 2>/dev/null || true
sysctl net.ipv4.conf.vmbr1.98.rp_filter 2>/dev/null || true
echo "-- PVE firewall FORWARD chain (only if the PVE firewall runs) --"
iptables -S PVE-FORWARD 2>&1 | head -n 10 || true
echo "-- vmbr1.98 addresses --"
ip -4 -o addr show dev vmbr1.98 2>&1
echo "-- FRR running config (what the SDN apply wrote; the exitnodes answer) --"
vtysh -c 'show running-config' 2>&1 || true
echo "-- FRR BGP EVPN summary --"
vtysh -c 'show bgp l2vpn evpn summary' 2>&1 | head -n 20 || true
REMOTE
}

# --- 0. state before any change: what did the SDN apply leave behind? ---
for n in 1 2; do print_state "$n" "before egress setup"; done

# --- 1. keepalived on both nodes (the VIP mover; spec: apt-get install -y) ---
for n in 1 2; do
  log "node-$n: installing keepalived (and nft, if the base image lacks it)"
  lab_ssh "$n" bash -s <<'REMOTE'
set -euo pipefail
need=0
dpkg -s keepalived >/dev/null 2>&1 || need=1
dpkg -s nftables >/dev/null 2>&1 || need=1
if [ "$need" = 1 ]; then
  # The enterprise repository answers 401 without a subscription; the Debian
  # ones are enough (same as vpc.sh's FRR install).
  apt-get update -q || true
  pkgs=()
  dpkg -s keepalived >/dev/null 2>&1 || pkgs+=(keepalived)
  dpkg -s nftables >/dev/null 2>&1 || pkgs+=(nftables)
  DEBIAN_FRONTEND=noninteractive apt-get install -y -q "${pkgs[@]}"
fi
REMOTE
done

# --- 2. state that does not depend on who is master: forwarding, the return
# route into the VRF, and the nftables guard+SNAT table. ---
for n in 1 2; do
  log "node-$n: forwarding, VPC return route, nft guard+SNAT"
  lab_ssh "$n" bash -s -- "$VRF" "$SUBNET" <<'REMOTE'
set -euo pipefail
vrf=$1
subnet=$2

# Why: the node must forward packets between the VRF and vmbr1.98 for the CT's
# egress to leave at all; a Debian guest ships with forwarding off.
sysctl -qw net.ipv4.ip_forward=1

# The VRF's routing table: ifupdown2 assigns it ('vrf-table auto'), so read what
# this node actually reports (vpc.sh does the same and records it).
table="$(ip vrf show "$vrf" | awk '{ print $2 }')"
[[ "$table" =~ ^[0-9]+$ ]] || { echo "ERROR: no routing table for $vrf" >&2; exit 1; }
echo "node: $vrf uses routing table $table"

# Why: SNAT replies arrive on the VIP owner's vmbr1.98 destined for the VPC
# address after un-NAT; the main table must hand them back into the VRF, or the
# reply dies here and the container never sees it. The SDN already installs a
# BGP version of this route (metric 20); the static metric-0 route below keeps
# the return path alive even if the BGP session flaps.
ip route replace "$subnet" dev "$vrf"

# Why: one table, replaced atomically with 'nft -f', is the whole NAT+guard
# state (spec). The counters let check-egress.sh prove which rule did what.
# ('counter' must precede 'snat to' — a terminal statement takes nothing after.)
# The guard's first rule (accept traffic destined for the VPC) is what makes it
# survivable: run #2 showed the private-range block also eats the SNAT replies
# coming back into the VPC, because the VPC subnet sits inside 172.16.0.0/12.
nft -f - <<'NFT'
table inet nephos {
    chain guard {
        type filter hook forward priority 0;
        # Why first: SNAT replies are forwarded back into the VPC, and the VPC
        # subnet sits inside 172.16.0.0/12 — run #2's guard dropped every reply
        # and no container ever saw a ping answer. Traffic destined for the VPC
        # itself is never guarded; everything else private stays blocked.
        ip daddr 172.16.4.0/24 accept
        # (a) VRF-routed traffic reaches netfilter with the VRF device as iif
        # (observed on the lab); the source-address rule below is the backstop.
        iifname "vrf_labz" ip daddr { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, 169.254.0.0/16 } counter drop
        # (b) the robust form: match the VPC subnet as source, whatever iif is.
        ip saddr 172.16.4.0/24 ip daddr { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, 169.254.0.0/16 } counter drop
    }
    chain post {
        type nat hook postrouting priority 100;
        # Why: SNAT to the shared egress address, only out the egress interface.
        # It fires exactly where the route points at vmbr1.98 — which is why
        # egress must leave from the VIP owner (the keepalived notify scripts).
        ip saddr 172.16.4.0/24 oifname "vmbr1.98" counter snat to 198.51.100.10
    }
}
NFT
REMOTE
done

# --- 3. the VRRP instance: one vrrp_instance on vmbr1.98, VRID 98, VIP
# 198.51.100.10/24, priority 150 on node-1 and 100 on node-2. Both start BACKUP
# and preemption stays on (the spec's 'nopreempt off'), so node-1 wins the
# election and reclaims the VIP when it comes back. The conf is rewritten only
# when it differs, so a re-run never flaps the VIP. ---
keepalived_conf() { # keepalived_conf <1|2>
  local n=$1
  cat <<EOF
# Nephos lab egress VRRP (issue #270) — generated by ci/lab/egress.sh, do not edit.
# The VIP is the shared egress address: egress may only leave from the node that
# holds it, because SNAT replies come back to whoever owns the address.
global_defs {
    router-id ${UNDERLAY[$((n - 1))]}
}
vrrp_instance nephos_egress {
    state BACKUP
    interface vmbr1.98
    virtual_router_id $VRID
    priority ${PRIO[$((n - 1))]}
    advert_int 1
    virtual_ipaddress {
        $VIP/$VIP_MASK dev vmbr1.98
    }
    # Egress follows the VIP: the master installs a policy route (ip rule pref
    # 900 from the VPC subnet -> table 98 with the local-egress default) that
    # wins over the SDN's BGP steering; the backup removes it, so the steering
    # via the primary exit node takes over again.
    notify_master "/usr/local/sbin/nephos-egress-master.sh"
    notify_backup "/usr/local/sbin/nephos-egress-backup.sh"
}
EOF
}

# The notify scripts are identical on both nodes: they act on the state keepalived
# reports, not on which node they are. Written before keepalived starts so the
# first election already installs the egress policy correctly.
write_notify_scripts() {
  local n=$1
  lab_ssh "$n" 'install -d /usr/local/sbin'
  lab_ssh "$n" 'cat > /usr/local/sbin/nephos-egress-master.sh' <<'REMOTE'
#!/bin/bash
# Generated by ci/lab/egress.sh (issue #270) on the nested lab — runs when
# keepalived promotes this node to MASTER of the egress VRRP group.
# Why: egress must leave from the node that holds the shared egress address,
# because SNAT replies come back to whoever owns it. The SDN steers the backup's
# VRF traffic to the primary exit node (a BGP default route in the VRF table);
# this node instead wins the routing decision with a policy route — 'ip rule'
# pref 900 (below the l3mdev rule at pref 1000) sends all VPC-sourced traffic to
# table 98, whose default egresses locally. The BGP steering route is never
# touched, so the backup's steering survives every failover.
exec >>/var/log/nephos-egress-notify.log 2>&1
echo "$(date -u +%FT%TZ) $(hostname): became MASTER"
# Idempotent: drop any previous policy state, then rebuild it.
ip rule del pref 900 2>/dev/null || true
ip route flush table 98 2>/dev/null || true
# Why: rule 900 below matches EVERY packet sourced from the VPC — the gateway's
# own echo replies (src 172.16.4.1) and cross-host VPC traffic included — so the
# VPC subnet itself must be in this table, handed back into the VRF (the same
# route egress.sh installs in the main table). Without it those packets fall to
# the default and leave via vmbr1.98, where the router drops them (it has no
# route back to the VPC): CT->gateway pings and same-subnet cross-host traffic
# would die here. VPC-internal destinations must reach the VRF's BGP/EVPN routes.
ip route replace 172.16.4.0/24 dev vrf_labz table 98 || exit 1
ip route add 198.51.100.0/24 dev vmbr1.98 scope link table 98 || exit 1
ip route add default via 198.51.100.1 dev vmbr1.98 table 98 || exit 1
# Exemption: the gateway IP's lookups must resolve in the VRF table (which
# carries the `local` route for 172.16.4.1), not table 98. Rule 900 matches
# the ARP request's sender (a VPC address), so without this the kernel's ARP
# locality check enters table 98 first, finds a non-local match for its own
# gateway address, and stops answering ARP for 172.16.4.1. pref 850 < 900, so
# the gateway wins; container-to-container traffic still matches table 98.
# The VRF table id is read dynamically (ifupdown2 assigns it via
# 'vrf-table auto'; never hardcode — docs/egress-reference.md mandates the
# dynamic read).
table="$(ip vrf show vrf_labz | awk '{ print $2 }')"
[[ "$table" =~ ^[0-9]+$ ]] || { echo "ERROR: no routing table for vrf_labz" >&2; exit 1; }
ip rule del pref 850 2>/dev/null || true
ip rule add pref 850 to 172.16.4.1 lookup "$table" || exit 1
ip rule add pref 900 from 172.16.4.0/24 lookup 98 || exit 1
echo "$(date -u +%FT%TZ) $(hostname): local-egress policy installed (rule 900 -> table 98, gateway exemption rule 850 -> VRF table)"
REMOTE
  lab_ssh "$n" 'cat > /usr/local/sbin/nephos-egress-backup.sh' <<'REMOTE'
#!/bin/bash
# Generated by ci/lab/egress.sh (issue #270) on the nested lab — runs when
# keepalived demotes this node to BACKUP: remove the local-egress policy so the
# SDN's BGP-steered default route (via the primary exit node) takes over again.
exec >>/var/log/nephos-egress-notify.log 2>&1
echo "$(date -u +%FT%TZ) $(hostname): became BACKUP"
# The gateway exemption (pref 850) stays: ARP reachability of 172.16.4.1 is
# independent of which node owns the egress VIP. Rule 900 (local egress) is
# removed so the SDN's BGP steering resumes. Idempotent: del-then-add.
table="$(ip vrf show vrf_labz | awk '{ print $2 }')"
[[ "$table" =~ ^[0-9]+$ ]] || { echo "ERROR: no routing table for vrf_labz" >&2; exit 1; }
ip rule del pref 850 2>/dev/null || true
ip rule add pref 850 to 172.16.4.1 lookup "$table" || exit 1
ip rule del pref 900 2>/dev/null || true
ip route flush table 98 2>/dev/null || true
echo "$(date -u +%FT%TZ) $(hostname): local-egress policy removed (rule 900 gone; gateway exemption rule 850 -> VRF table kept)"
REMOTE
  lab_ssh "$n" 'chmod +x /usr/local/sbin/nephos-egress-master.sh /usr/local/sbin/nephos-egress-backup.sh'
}

apply_keepalived() { # apply_keepalived <1|2>
  local n=$1 new cur was_active
  new="$(keepalived_conf "$n")"
  cur="$(lab_ssh "$n" 'cat /etc/keepalived/keepalived.conf 2>/dev/null' || true)"
  was_active="$(lab_ssh "$n" 'systemctl is-active keepalived 2>/dev/null' || true)"
  if [ "$new" = "$cur" ]; then
    log "node-$n: keepalived.conf already in place (service ${was_active:-unknown})"
  else
    log "node-$n: writing keepalived.conf (priority ${PRIO[$((n - 1))]})"
    printf '%s\n' "$new" |
      lab_ssh "$n" 'install -d /etc/keepalived && cat > /etc/keepalived/keepalived.conf'
  fi
  if [ "$was_active" = "active" ] && [ "$new" != "$cur" ]; then
    lab_ssh "$n" systemctl restart keepalived
  else
    lab_ssh "$n" 'systemctl enable --now keepalived >/dev/null'
  fi
}

for n in 1 2; do
  write_notify_scripts "$n"
  apply_keepalived "$n"
done

# node-1 (priority 150) must win the election before the routes matter: the
# checks below assume the VIP is where egress is supposed to leave from.
wait_for "node-1 holding the VIP $VIP" 60 vip_on 1

# --- 4. initial egress state, matching the election: run the notify scripts once
# more so the policy is in place whether or not the election fired them (a re-run
# with an unchanged keepalived.conf must not depend on a new election). Both
# scripts are idempotent (del-then-add). ---
log "node-1: applying the master policy (it holds the VIP)"
lab_ssh 1 /usr/local/sbin/nephos-egress-master.sh

log "node-2: applying the backup policy (no local egress; the SDN's steering stays)"
lab_ssh 2 /usr/local/sbin/nephos-egress-backup.sh

# --- 5. probe + state after the change: the diff is the reference material, and
# the probe's effect on the nft counters shows which node SNATed the traffic ---
log "probe: one ping from the CT through the VRF (the counters below show how far it got)"
if lab_ssh 2 pct exec "$CT_ID" -- ping -c1 -W3 "$EGRESS_IP" >/dev/null 2>&1; then
  log "probe OK: container $CT_ID reached $EGRESS_IP"
else
  log "probe: container $CT_ID could not reach $EGRESS_IP yet (check-egress.sh will judge; the counters below show how far the packet got)"
fi

for n in 1 2; do print_state "$n" "after egress setup"; done

# --- 6. gateway-ARP-reachability check (issue #461) — HARD assertions ---
# The bug: rule 900 matches the ARP request's sender (a VPC address), so on the
# node carrying it the kernel's ARP locality check for the gateway IP enters
# table 98 first, finds a non-local match, and stops answering ARP for
# 172.16.4.1. The fix is the pref-850 exemption (the VRF table read
# dynamically), installed by the master script and kept by the backup script
# across failover. Round 4 (issue comments) verified it on the MASTER node:
# the route-get flips to 'local ... table vrf_labz', the container's neighbour
# goes FAILED -> REACHABLE, the wire shows the gateway's ARP reply, egress
# stays up, and removing the rule re-breaks it. This check proves the same on
# every run, and it FAILS the script: the four #277 assertions were green
# WITHOUT the fix (they never exercised the gateway's ARP path), so this is
# the assertion that makes CI catch a regression — the workflow runs this
# script and check-egress.sh in one step, so failing here fails CI the same
# way.
#   (a) the exemption rule is in place on BOTH nodes, and on the VIP owner —
#       the node carrying rule 900, where the bug lives — the bisect's own
#       discriminator holds: 'ip route get <gw> from <vpc-ip> iif labv'
#       (the ARP target + the ARP sender as source = the kernel's locality
#       lookup) resolves in the VRF table (local), not table 98. Round 4's
#       victim container lived on the MASTER node; the permanent lab's only
#       container is on node-2, so the master side is proven by the
#       discriminator + the rule's presence, not by a container.
#   (b) from the test container — on node-2, where it lives and where its own
#       node answers the gateway's anycast ARP (vpc.sh: the gateway lands in
#       both nodes' VRF) — with a FRESH neighbour cache and the full policy
#       state, the container resolves the gateway (neighbour REACHABLE, the
#       bisect's signal) and egress through the gateway works. The
#       container's ping to the gateway only provokes ARP; its result is NOT
#       the signal — under the full policy state the node does not answer ICMP
#       echo for 172.16.4.1 (a separate, pre-existing behaviour), so gating
#       on a ping-to-gateway would be a false negative (round 4).
log "check: gateway exemption rule 850 present on both nodes (issue #461)"
for n in 1 2; do
  if ! lab_ssh "$n" ip rule show |
    grep -qE "^850:[[:space:]]+from all to ${GATEWAY//./\\.} lookup "; then
    fail "node-$n: gateway exemption rule 'pref 850 to $GATEWAY' is missing; ip rule shows: $(lab_ssh "$n" ip rule show | tr '\n' '; ')"
  fi
done
log "check: gateway-ARP discriminator on the VIP owner (node holding the egress policy) — the gateway IP's lookup must resolve local, not table 98"
vip_owner=1
if vip_on 2; then vip_owner=2; fi
route_get="$(lab_ssh "$vip_owner" "ip route get $GATEWAY from $CT_IP iif $VNET 2>&1" || true)"
if ! printf '%s\n' "$route_get" | grep -q '^local '; then
  fail "node-$vip_owner: 'ip route get $GATEWAY from $CT_IP iif $VNET' resolved to '$(printf '%s ' "$route_get")' — with the full policy state the gateway IP's lookup must hit the VRF table (local), not table 98; the exemption rule is not working"
fi
log "check: gateway-ARP discriminator OK on node-$vip_owner: the gateway IP's lookup resolves local (round-4 M6 state)"
log "check: container resolves the gateway with a fresh neighbour cache (CT $CT_ID on node-2)"
# Fresh neighbour cache — inside the container, where the resolution lives.
# (Flushing the node's table would prove nothing: 172.16.4.1 is local to the
# node — the anycast gateway — so the node needs no neighbour entry for it.)
lab_ssh 2 pct exec "$CT_ID" -- ip neigh flush dev eth0 >/dev/null 2>&1 || true
# Provoke ARP from the CT; the ping result is ignored — see the comment above.
lab_ssh 2 pct exec "$CT_ID" -- ping -c2 -W2 "$GATEWAY" >/dev/null 2>&1 || true
# Wait for the container's neighbour to resolve to REACHABLE.
resolved=""
for _ in $(seq 1 10); do
  if lab_ssh 2 pct exec "$CT_ID" -- ip neigh show "$GATEWAY" 2>/dev/null |
    grep -q REACHABLE; then
    resolved=1
    break
  fi
  sleep 1
done
if [ -z "$resolved" ]; then
  fail "container $CT_ID did not resolve the gateway $GATEWAY with a fresh neighbour cache (full policy state): $(lab_ssh 2 pct exec "$CT_ID" -- ip neigh show "$GATEWAY" 2>&1 || true)"
fi
log "gateway-ARP OK: container $CT_ID's neighbour for $GATEWAY is REACHABLE (fresh cache)"
# Egress through the gateway must work with the full policy state (retried —
# like check-egress.sh assertion 1: the first entries settle right after the
# cache flush).
egress_ok=""
for attempt in 1 2 3; do
  if lab_ssh 2 pct exec "$CT_ID" -- ping -c1 -W3 "$EGRESS_IP" >/dev/null 2>&1; then
    egress_ok=$attempt
    break
  fi
  if [ "$attempt" -lt 3 ]; then sleep 3; fi
done
if [ -z "$egress_ok" ]; then
  fail "container $CT_ID could not reach $EGRESS_IP through the gateway after 3 attempts (fresh neighbour cache, full policy state)"
fi
log "gateway-egress OK: container $CT_ID reached $EGRESS_IP through the gateway (attempt $egress_ok)"

log "egress setup done on both nodes (${SECONDS} s): VIP $VIP, VRID $VRID, local egress via ip rule pref 900 -> table 98 on the VIP owner, guard+SNAT in table inet nephos, policy flip via keepalived notify scripts; gateway-ARP exemption rule 850 -> VRF table on both nodes"
