# Egress reference — proven on the nested lab

Issue #270 (spike for the egress work: NET-04, NET-12, NET-13, R-01). Every command in
this document ran on the nested two-node Proxmox VE lab (the `pve-lab` workflow, driven
by `ci/lab/egress.sh` and judged by `ci/lab/check-egress.sh`) and passed the issue's four
assertions **twice in a row** (runs 48335770740 and 48336788578, 2026-12-09, on commit
711590c). The agent code (`nephos-node`, phase 2) copies these commands, adjusted to the
real host's values. **Never run anything here against a real host from CI or from an
agent** — the lab exists so this document is written from evidence, not guesses.

The scripts themselves are the executable version of this reference: `ci/lab/egress.sh`
applies everything below (idempotent, safe to re-run) and prints the state before and
after, so every CI run adds evidence.

## Lab topology (the values used)

| What | Value |
|---|---|
| Nodes | `node-1` (underlay 10.99.0.11, VLAN-98 198.51.100.11), `node-2` (10.99.0.12, 198.51.100.12) |
| Egress VLAN | 98 on `vmbr1.98`; the router is a netns on the runner, `198.51.100.1/24` on `rtr0.98` |
| Shared egress address (VIP) | `198.51.100.10/24`, moved by keepalived VRID 98 |
| VRF / VPC | `vrf_labz` (routing table **1001**, assigned by ifupdown2), subnet `172.16.4.0/24`, anycast gateway `172.16.4.1` |
| Test container | CT 10100, `172.16.4.10`, **on node-2** |
| "The internet" | `203.0.113.1/32` on the router netns loopback (TEST-NET-3, unroutable for real) |
| Blocked target | `192.168.10.5` in the `homelan` netns (VLAN 10) |

## The spec's open question, answered: SDN primary vs VRRP master

The spec asked: the CT is on node-2 but egress must leave via the VRRP master — does
`--exitnodes-primary node-1` already send all VRF egress to node-1, and what happens
after failover?

**Yes, the SDN steers — but it follows the SDN primary, not the VRRP master, and the two
can disagree after a failover.** The dumps from run #1 show exactly what the SDN apply
(#269) programs:

- On the primary (node-1), FRR gets `router bgp 65000 vrf vrf_labz` with
  `address-family l2vpn evpn` / `default-originate ipv4` — the primary *originates* a
  default route into the EVPN VRF.
- On the backup (node-2), the VRF table gains
  `default via 10.99.0.11 dev vrfbr_labz proto bgp metric 20 onlink` — the backup's VPC
  traffic rides the VRF-VXLAN (`vrfbr_labz`/`vrfvx_labz`) to the primary. The data path
  works (run #2 proved it: the steered packet arrived at node-1 and was SNATed).
- Both nodes' main tables also get the VPC subnet via the VRF device
  (`172.16.4.0/24 dev vrf_labz proto bgp metric 20`) and, on the node that is *not*
  hosting a CT, a per-CT host route (`172.16.4.10 via 10.99.0.12 dev vrfbr_labz proto
  bgp metric 20 onlink`) — the return path for SNAT replies.

So steering is BGP-driven and follows `exitnodes-primary`. When keepalived moves the VIP
to a node that is *not* the SDN primary, steering and SNAT ownership disagree: replies
come back to the VIP owner, but traffic was steered to the primary. **The fix (proven
here): make egress follow the VIP with a policy route on the VIP owner** — see "Master
only" below. The keepalived `notify_master`/`notify_backup` scripts install/remove it
with the election. An equivalent agent formulation: install the local-egress route only
on the master.

Do **not** try to win by replacing the default route inside the VRF table: run #2
observed `ip route replace` of a same-prefix route *displacing* the BGP-installed one
(the static `/24` return route removed PVE's `proto bgp metric 20` version), and the
interaction with the BGP default is ambiguous. A policy route never touches the BGP
routes, so the backup's steering survives every failover untouched.

## The commands, in order

### On both nodes — identical

1. `sysctl -w net.ipv4.ip_forward=1`
   *Why:* a Debian guest ships with forwarding off; without this the VRF→`vmbr1.98`
   forward never happens and nothing egresses. (Persist it with a `/etc/sysctl.d` drop-in
   on real hosts; the lab sets it per run.)

2. `ip route replace 172.16.4.0/24 dev vrf_labz` (main table)
   *Why:* SNAT replies arrive on the VIP owner's `vmbr1.98` destined for the VPC address
   after un-NAT; the main table must hand them back into the VRF or the reply dies and
   the container never sees an answer. This static metric-0 route coexists with (and in
   run #2 was observed to replace) PVE's BGP version — harmless either way, because the
   per-CT `/32` host routes are more specific, and the static route keeps the return path
   alive even if the BGP session flaps.

3. `nft -f -` with the whole table below (atomic replace of all NAT+guard state):

   ```
   table inet nephos {
       chain guard {
           type filter hook forward priority 0;
           ip daddr 172.16.4.0/24 accept
           iifname "vrf_labz" ip daddr { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, 169.254.0.0/16 } counter drop
           ip saddr 172.16.4.0/24 ip daddr { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, 169.254.0.0/16 } counter drop
       }
       chain post {
           type nat hook postrouting priority 100;
           ip saddr 172.16.4.0/24 oifname "vmbr1.98" counter snat to 198.51.100.10
       }
   }
   ```

   *Why the first guard rule:* **the guard must except the VPC's own subnet.** Run #2's
   guard had only the two drop rules, and every ping answer died: SNAT replies are
   forwarded back into the VPC, and `172.16.4.0/24` sits inside the blocked
   `172.16.0.0/12` — node-2's guard counter showed 30 dropped reply packets. Traffic
   destined for the VPC itself is never guarded; everything else private stays blocked.
   *Why two drop rules:* VRF-routed traffic reaches netfilter with the **VRF device as
   `iif`** (`iifname "vrf_labz"` matches — observed on the lab, not assumed); the
   source-address rule is the iif-independent backstop. *Why `counter` before `snat to`:*
   a terminal statement takes nothing after it — run #1 died on
   `snat to 198.51.100.10 counter`. The counters are what let `check-egress.sh` prove
   *which* rule did the dropping (assertion 3) and which node SNATed (the post counter
   moves only on the node whose route points at `vmbr1.98`).

4. keepalived: `apt-get install -y keepalived`, then one `vrrp_instance` per node on
   `vmbr1.98`: VRID 98, VIP `198.51.100.10/24`, `advert_int 1`, priority **150 on
   node-1** and **100 on node-2**, `state BACKUP` on both, preemption on (no `nopreempt`
   — node-1 reclaims the VIP when it returns), and
   `notify_master "/usr/local/sbin/nephos-egress-master.sh"` /
   `notify_backup "/usr/local/sbin/nephos-egress-backup.sh"`.
   *Why:* the VIP is the shared egress address; egress may only leave from the node that
   holds it, because SNAT replies come back to whoever owns the address. The conf is
   rewritten only when it differs, so a re-run never flaps the VIP. (The Debian package
   logs `SECURITY VIOLATION - scripts are being executed but script_security not
   enabled` — harmless on the lab, the scripts run; harden with `enable_script_security`
   and a script user in the agent.)

5. The two notify scripts, identical files on both nodes (they act on the state
   keepalived reports, not on which node they are):

   `nephos-egress-master.sh` — *Why:* this node just became the VIP owner; make VPC
   traffic egress locally from here. Idempotent (drop any previous policy, rebuild):

   ```
   ip rule del pref 900 2>/dev/null || true
   ip route flush table 98 2>/dev/null || true
   # #447 re-injection: hand the VPC subnet back into the VRF from table 98 so
   # VPC-internal destinations (including the gateway) are reached via the VRF
   # instead of being sent out vmbr1.98 where the router has no return route.
   ip route replace 172.16.4.0/24 dev vrf_labz table 98
   ip route add 198.51.100.0/24 dev vmbr1.98 scope link table 98
   ip route add default via 198.51.100.1 dev vmbr1.98 table 98
   # #461 exemption: the gateway IP's lookups must resolve in the VRF table
   # (which carries the `local` route for 172.16.4.1), not table 98. Rule 900
   # matches the ARP request's sender (a VPC address), so without this the
   # kernel's ARP locality check enters table 98 first, finds a non-local match
   # for its own gateway address, and stops answering ARP for 172.16.4.1.
   # pref 850 < 900, so the gateway wins; container-to-container traffic still
   # matches table 98. The VRF table id is read dynamically
   # (`ip vrf show vrf_labz | awk '{ print $2 }'`; 1001 in the lab), never
   # hardcoded.
   table="$(ip vrf show vrf_labz | awk '{ print $2 }')"
   ip rule del pref 850 2>/dev/null || true
   ip rule add pref 850 to 172.16.4.1 lookup "$table"
   ip rule add pref 900 from 172.16.4.0/24 lookup 98
   ```

   The connected route is there so the default's nexthop (the router on VLAN 98) is
   reachable inside table 98. The re-injection route (`172.16.4.0/24 dev vrf_labz`
   in table 98, #447) hands VPC-internal destinations back into the VRF so they are
   not sent out vmbr1.98 where the router has no return route. The rule's preference
   (900) is below the kernel's l3mdev rule (1000), so VPC-sourced traffic — arriving
   either on `labv` or steered in via `vrfbr_labz` — is routed by table 98 before the
   VRF table is ever consulted. The `from <vpc-subnet>` selector keeps it surgical:
   replies (src = the internet address) and everything else follow the normal tables.

   The exemption rule (`pref 850 to 172.16.4.1 lookup <vrf-table>`, #461) exists
   because rule 900 matches the ARP request's sender (a VPC address in
   172.16.4.0/24). Without it, the kernel's ARP locality check for its own gateway
   address (172.16.4.1) enters table 98 before the `local` table, finds a non-local
   match (the connected route in table 98), and stops answering ARP for 172.16.4.1.
   With pref 850 < 900, the gateway's lookups resolve in the VRF table — which
   carries the `local` route for 172.16.4.1 — and ARP works. Container-to-container
   traffic still matches table 98. The VRF table id is read dynamically, never
   hardcoded.

   `nephos-egress-backup.sh` — *Why:* this node lost the VIP; hand egress back to the
   SDN — but keep the gateway exemption (#461): ARP reachability of 172.16.4.1 is a
   property of the gateway's locality, not of the egress policy, so the rule stays in
   every state (idempotent, del-then-add; the VRF table read dynamically):

   ```
   table="$(ip vrf show vrf_labz | awk '{ print $2 }')"
   ip rule del pref 850 2>/dev/null || true
   ip rule add pref 850 to 172.16.4.1 lookup "$table"
   ip rule del pref 900 2>/dev/null || true
   ip route flush table 98 2>/dev/null || true
   ```

   With rule 900 gone, the VRF table's BGP-steered default (via the SDN primary) takes
   over again — that route was never touched, so steering survives every failover.

### What differs per node

Everything above except the keepalived priority (150 node-1 / 100 node-2) and the
`router-id` (the node's underlay address) is identical on both nodes; which of
master/backup applies is decided by the election, not by the node. The lab's initial
apply runs the master script on node-1 and the backup script on node-2 once, so the
state is correct even if a re-run does not trigger a new election.

## What Proxmox already does — the agent must NOT redo it

- **Exit-node steering** (zone `--exitnodes` + `--exitnodes-primary`): the VRF, the
  `vrfbr_labz`/`vrfvx_labz` VRF-VXLAN, the FRR `default-originate ipv4` on the primary,
  the backup's `default via <primary> dev vrfbr_labz proto bgp metric 20 onlink`, and
  the per-CT `/32` host routes. The agent adds only: forwarding, the static return
  `/24`, the nft table, keepalived, the master's policy route, and the gateway-ARP
  exemption rule (#461 — kept in both the master and the backup state).
- **The VRF routing-table id** is assigned by ifupdown2 (`vrf-table auto`) — read it
  dynamically (`ip vrf show <vrf> | awk '{print $2}'`; 1001 in the lab), never hardcode.
- **`rp_filter=2` (loose)** ships on the nodes — fine as is; no change needed.
- **The PVE firewall does not hook FORWARD** on these nodes (verified: no `PVE-FORWARD`
  chain), so the guard chain is the only forward filter. On a host where it does, keep
  the guard's `accept`-first ordering in mind so VPC return traffic is never guarded.
- **Conntrack zones per VRF** (R-01's "if replies get mixed up"): not needed in the lab
  — SNAT is per-node and the VIP owner always holds the conntrack entry for its own
  flows. Revisit on real hosts running several VRFs per node.

## Measured failover (nested lab, 2026-12-09, identical in both green runs)

- **Failover:** `systemctl stop keepalived` on node-1 → the VIP appeared on node-2
  after **1 s**; the CT's ping to 203.0.113.1 worked again after **2 s** (target ≤ 30 s;
  the number is printed by `check-egress.sh` assertion 4). The notify log shows the
  policy flip: node-2 installed the rule at ~T+1 s, node-1 removed it at ~T+2 s.
- **Failback:** `systemctl start keepalived` on node-1 → preemption (150 > 100) brought
  the VIP and working egress back after **5 s**.

## Lessons from the failed runs (why the reference looks like this)

- **Run 1** (48330357982): nft syntax — `counter` must precede the terminal `snat`
  statement. Everything else it proved held: the election works (node-1 held the VIP
  18 s after start), `ip route ... vrf <name>` is accepted, forwarding was off,
  `rp_filter` is loose.
- **Run 2** (48333154439): the guard ate the SNAT replies (VPC subnet inside the blocked
  range) — one root cause for the failed probe, assertion 1 and the failed failback; the
  routes were correct. Side-lessons: VRF traffic shows the VRF as netfilter `iif`;
  `ip route replace` displaces BGP-installed same-prefix routes; and a counter parser
  that reads `nft -j` output must be tested against real output (the perl/JSON parser
  silently returned nothing and masked a working guard — the reference check script
  parses the human-readable chain dump instead).
- **Run 3 + 4** (48335770740, 48336788578): all four assertions pass, twice in a row,
  with the policy-route design above.