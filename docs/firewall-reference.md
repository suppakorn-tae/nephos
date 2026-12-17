# Firewall reference — the VPC firewall the provider copies

Issue #373 (FW-01, FW-03, NET-05, NET-14, PRJ-03). This document lists the exact
Proxmox API calls that give every VPC its safe defaults — **allow inside and
outbound, deny inbound** — and blocks traffic between VPCs, in the order they must
run. Every call ran (or will run, until the first green run says otherwise) on the
nested two-node Proxmox VE lab (the `pve-lab` workflow, driven by `ci/lab/firewall.sh`
and judged by `ci/lab/check-firewall.sh`). The scripts are the executable version of
this reference. **Never run anything here against a real host from CI or from an
agent** — the lab exists so this document is written from evidence, not guesses.

> **Status (root cause found — spike #563; lab fix landed as #566; step now blocking — flipped per #570):**
> The "nested-PVE build anomaly" this status used to cite was **wrong**, and #563
> dissolved it — source-verified against pve-firewall 4.2/5.0/6.0, pve-container
> 6.1.9, libpve-common-perl 9.2.9 and the PVE 9.3.1 admin guide. **(1) Guest
> enforcement needs a per-interface `firewall=1` flag on each guest NIC in addition
> to the `.fw` `enable: 1`:** pve-firewall's compile loop skips interfaces without
> it (`next if !$net->{firewall}` — silent, identical since PVE 7), and
> pve-container only builds the `fwbr`/`fwln`/`fwpr` firewall-bridge topology — the
> only path into the guest chains — for such interfaces. The lab never set the
> flag, so `policy_in: DROP` was never compiled or enforceable, with a perfectly
> healthy daemon. **(2) The run's evidence was invalid:** the stock backend is
> iptables-legacy (the pve-firewall unit forces it via `update-alternatives`), which
> `nft list ruleset` cannot see; `PVE-FORWARD` is a chain pve-firewall has never
> created; and a successful compile logs nothing, so an empty journal proves nothing
> either way. **#566** sets `firewall=1` on every asserted net0 (read back after the
> write), restarts the CTs so pve-container rebuilds the topology, and
> `check-firewall.sh` verifies enforcement with `iptables-save` and the real chain
> names — `PVEFW-INPUT/OUTPUT/FORWARD`, `PVEFW-FWBR-IN/OUT`, `veth<vmid>i0-IN/OUT`
> hooked, `fwbr<vmid>i0` present (`PVEFW-PREROUTING` is **not** required: it exists
> only when `protection_synflood` is enabled or `nf_conntrack_helpers` is set — both
> default off; its absence is informational, not a failure).
>
> **Decision (Tae, 2026-12-11, #373; flip executed per #570):** the CI firewall step
> was kept **non-blocking** (`continue-on-error` in `pve-lab.yml`) until a green CI run
> proved enforcement with the flag set; two consecutive green runs (48622788700 and
> nightly 48633054957, both passing all six assertions on their own) proved it, so the
> step is now **blocking** — `continue-on-error` removed per #570 and an enforcement
> regression fails the workflow. Also corrected by
> #563: VNet-level firewall rules are **ignored by the stock pve-firewall** (API-only;
> only the nft backend consumes them), so assertions 1–3 pass via the SDN `nephos` nft
> table, not the VNet rules. The configuration below is what `ci/lab/firewall.sh`
> applies; the six assertions are judged by `ci/lab/check-firewall.sh`. The "what the
> first run taught" section grows with every CI round.

## Lab topology (the values used)

| What | Value |
|---|---|
| Nodes | `node-1` (underlay 10.99.0.11, VLAN-98 198.51.100.11), `node-2` (10.99.0.12, 198.51.100.12) |
| VPC 1 | zone `labz`, vnet `labv` (VNI 5000), subnet `172.16.4.0/24`, anycast gateway `172.16.4.1`, VRF `vrf_labz`; CT 10100 (`172.16.4.10`, node-2), CT 10101 (`172.16.4.11`, node-1) |
| VPC 2 | zone `labz2`, vnet `labv2` (VNI 5001), subnet `172.16.5.0/24`, anycast gateway `172.16.5.1`, VRF `vrf_labz2`; CT 10102 (`172.16.5.10`, node-1) |
| "The internet" | `203.0.113.1/32` on the router netns loopback (#270) |
| Router | netns on the runner, `198.51.100.1/24` on VLAN 98; `firewall.sh` adds `172.16.4.0/24 via 198.51.100.11` (the exit node) so inbound tests really travel the path |

All API calls go through **node-1** (`pvesh` is a cluster-wide API there, the same
node `vpc.sh` uses for every SDN write).

## What Proxmox does by itself (nothing to call)

These are the reasons the call list below is short — each piece of FW-01 that
Proxmox already provides:

- **Stateful inspection.** Every PVE firewall ruleset (host, guest, VNet) accepts
  `ct state established,related` before its policy. Return traffic — a ping reply,
  an SNAT reply coming back into the VPC — needs **no rule**. The lab's "established
  traffic" requirement is this, not an API call.
- **Guest outbound default.** A guest firewall's `policy_out` defaults to `ACCEPT`;
  FW-01's "allow outbound" at the guest layer is the default, never set.
- **Rule application.** `pve-firewall` reloads its rulesets when a rule or option
  changes — there is no "apply" call (FW-03; the lab measures the reload, assertion
  6).
- **ARP and the gateway.** The VNet firewall filters IP; ARP for the anycast gateway
  is never touched by it, so container → gateway resolution keeps working.

And what Proxmox does by itself that must be **changed** (the defaults are open):

- The VNet firewall is **off**; with it untouched, `policy_forward` would be ACCEPT —
  everything forwarded across the VNet passes.
- A guest firewall is **off** and `policy_in` would be ACCEPT — anything that can
  route to the guest reaches it.
- A guest NIC's `firewall` flag is **off** by default, and the `.fw` `enable` alone
  never enforces: PVE compiles a guest's chains and builds its firewall-bridge
  topology only for interfaces carrying `firewall=1` (#566, spike #563 — see the
  guest-layer prerequisite below).

## The calls, in order — per VNet (the VPC-level layer)

> **Since #726 the lab no longer applies these VNet calls:** the real provider
> (the agent's `vpc_firewalls` section, below) renders the VPC firewall as the
> `ip nephos_vpc` nft table, and `ci/lab/firewall.sh` applies it from
> `ci/lab/fixtures/firewall-node-<n>.json`. The calls stay documented as the
> pve-client equivalents; on the stock backend they were inert anyway.

Run once per VNet (`labv`, `labv2`; the provider runs them per VPC). pve-client
equivalents in parentheses.

> **Correction (#563):** the stock pve-firewall (the iptables backend) **ignores
> VNet-level firewall rules** — `load_vnetfw_conf()` is called only from the API
> layer, never from `compile()`; only the nft backend consumes
> `/etc/sdn/firewall/*.fw` (PVE admin guide: "Any VNet-level rules will be ignored
> by the stock pve-firewall and have no effect!"). The calls below are what
> pve-client implements and what the lab configures, but on the lab's stock backend
> they are inert — assertions 1–3 pass via the SDN `nephos` nft table instead.

1. **Options** — `set_vnet_firewall_options`:

   ```
   pvesh set /cluster/sdn/vnets/{vnet}/firewall/options \
     --enable 1 --policy_forward DROP
   ```

   Why: the VNet firewall **is** the VPC firewall. `policy_forward=DROP` makes
   forwarded traffic denied by default — FW-01's "deny" at this layer.

2. **Forward rule: inside** — `ensure_vnet_firewall_rule` (comment = rule identity,
   the `nephos:<id>` marker pattern):

   ```
   pvesh create /cluster/sdn/vnets/{vnet}/firewall/rules \
     --type forward --action ACCEPT \
     --source {vpc-subnet} --dest {vpc-subnet} \
     --comment nephos:<id> --enable 1
   ```

   Why: FW-01 "allow inside" — both ends in the VPC's own range.

3. **Forward rule: outbound** — `ensure_vnet_firewall_rule`:

   ```
   pvesh create /cluster/sdn/vnets/{vnet}/firewall/rules \
     --type forward --action ACCEPT \
     --source {vpc-subnet} \
     --comment nephos:<id> --enable 1
   ```

   Why: FW-01 "allow outbound". *Observed (#563):* the stock backend never applies
   VNet forward chains at all (see the correction above), so on this backend the
   rule is inert and egress (assertion 2) does not depend on it. Where chains do
   land is read from `iptables-save` on both nodes — not `nft list ruleset` (blind
   to iptables-legacy) and never `PVE-FORWARD` (a chain pve-firewall never created).

## Agent-managed VPC enforcement (#876)

The stock-backend delivery path uses an agent-owned IPv4 table,
`table ip nephos_vpc`. The lab's `table inet nephos` guard and SNAT are
installed by `ci/lab/egress.sh`. Those controls and the guest firewall run
independently of the VPC table and can still drop a packet it accepts.

| Chain | Traffic and verdicts |
| --- | --- |
| `forward_out` | Forward hook at priority -10. Dispatches by source /24 to the source VPC. Other traffic passes this hook. |
| `forward_in` | Forward hook at priority -9. Dispatches by destination /24 to the destination VPC, including after destination NAT. Other traffic passes this hook. |
| `vpc_<uuid without hyphens>_out` | Allows established and related flows, then evaluates outbound rules in storage order. The peer is the destination. Default is accept. |
| `vpc_<uuid without hyphens>_in` | Allows established and related flows, then evaluates inbound rules in storage order. The peer is the source. The default is drop except for traffic from the VPC's own SDN interfaces and source subnets. Traffic entering on a Proxmox guest firewall bridge (`fwbr*`) also goes to `inside`, because a guest with `firewall=1` sits behind its own `fwbr<vmid>i<n>` bridge that the panel cannot list. |
| `vpc_<uuid without hyphens>_inside` | Checks the source /24 for the inbound same-VPC default. Drops traffic with a source outside this VPC. |

NET-02 guarantees disjoint /24s, so subnet dispatch works when a routed
packet shows an interface other than the VRF at the forward hook. The
same-VPC default also checks ingress interface ownership so an outside source
address alone cannot claim that default. These chains cover routed IPv4 at the
host forward hook. SDN isolation and guest policy remain responsible for
traffic switched inside a VNet and traffic terminated on the host or gateway.

1. Validate the entire snapshot before invoking nft. Reject invalid ports,
   unsafe interface names, duplicate VPCs or assignments, invalid /24
   addresses, and VPC entries lacking subnet or interface scope. A refusal
   preserves the previously installed table.
2. Sort VPCs by ID, subnets by address, and interfaces by name. Keep each
   direction's rules in storage order with the first match taking effect.
   Port ranges match the destination port in both directions. Rule comments
   remain panel metadata.
3. Replace the table with one `nft -f -` transaction that destroys the old
   table if present and declares the complete new table. Compare the full
   `nft -y -p list table ip nephos_vpc` output against the rendered table,
   ignoring whitespace. An unchanged live table needs no write. Drift or a
   missing table is reconciled on the next cycle. The agent reports a
   read-back mismatch as an apply failure.

### Lab proof (#726)

`ci/lab/firewall.sh` applies `firewall-node-<n>.json` (both VPCs, no inbound
rules, outbound accept) with the real agent twice per node; the second run
prints "nothing to change". `ci/lab/check-firewall.sh` then asserts that
`nft list table ip nephos_vpc` exists on both nodes with the default `drop`,
that `172.16.5.10` and `172.16.4.x` cannot reach each other, that traffic
inside a VPC and outbound still work, and that an inbound rule changes
behaviour within 10 s (FW-03) when the agent applies it. The NAT step's
fixtures carry the same `vpc_firewalls` (plus the tcp/8080 inbound accepts its
probes need), so its full apply keeps the table.

### Desired-config delivery for #722

Send `DesiredHostConfig.vpc_firewalls` at protocol **1.1** to each enrolled
host that can forward the VPC's routed traffic, including both exit nodes
and any node hosting its VNets that routes between subnets. Resolve the
assignments from the VPC's SDN placement when building each host's config.
Include one entry per local VPC with a subnet, even when its stored lists are
empty, so it still gets the defaults. Each entry carries:

- `vpc_id` from `vpcs.id`;
- `subnets`, the network addresses of all the VPC's allocated /24 CIDRs;
- `interfaces`, the VPC's SDN VRF device (`vrf_<sdn_zone>`) and VNet names on
  the target host that can appear as ingress;
- `inbound` and `outbound` from `vpc_firewall_rules`, ordered by ascending
  `position` within each direction. Map `action` (`accept`, `drop`, `reject`),
  `protocol` (`any`, `tcp`, `udp`, `icmp`), optional IPv4 `peer_cidr` and
  optional inclusive `port_range` (`[first, last]`).

Send a complete snapshot and bump `hosts.config_version` on every policy or
placement change for all affected hosts, including hosts losing assignments.
Protocol 1.1 requires an explicit array. `[]` clears the table. A missing
or `null` field causes the agent to reject the revision before touching the
table. Protocol 1.0 omits the field and leaves the table in place. Dispatch
firewall revisions only to agents that support 1.1 and use their applied
revisions to confirm convergence. The panel continues serving its existing
1.0 config until the #722 producer supplies these snapshots.

## The calls, in order — per guest (the VM-level layer)

Run once per VM/container. pve-client's `set_vm_firewall_options` is the same call on
the qemu path (`/nodes/{node}/qemu/{vmid}/firewall/...`); the lab's test machines are
containers, so the lxc path is used here.

**Prerequisite — the per-interface firewall flag (#566; the gate everything below
passes through).** The `.fw` enable is necessary but **not sufficient**: PVE compiles
a guest's chains and builds its `fwbr`/`fwln`/`fwpr` firewall-bridge topology (the
only path into those chains) only for interfaces carrying `firewall=1`. Admin guide:
"Each virtual network device has its own firewall enable flag… **required in
addition to the general firewall enable option.**" Set it on every NIC the VPC
firewall must protect, then restart the guest so pve-container rebuilds the
topology:

```
pct set {vmid} -net0 {existing net0 options},firewall=1
pct reboot {vmid}
```

The `.fw` options endpoint never sets it (`set_options` only writes the `.fw` file);
the flag lives in the guest's `netX` config (GUI: the per-device **"Firewall"**
checkbox). The provider needs an equivalent net-device update call; the lab does it
in `firewall.sh` (`set_net_fw_flag`, read back after the write) inside each guest's
stop → apply → start window.

4. **Options** — `set_vm_firewall_options`:

   ```
   pvesh set /nodes/{node}/lxc/{vmid}/firewall/options \
     --enable 1 --policy_in DROP
   ```

   Why: FW-01 "deny inbound" at the layer that sees traffic actually delivered to
   the guest — including traffic routed to it through the VRF/VXLAN, which the VNet
   forward policy may not cover. `policy_in=DROP` drops silently (no ICMP reply to
   strangers).

5. **In rule: inside** — `ensure_vm_firewall_rule`:

   ```
   pvesh create /nodes/{node}/lxc/{vmid}/firewall/rules \
     --type in --action ACCEPT --source {vpc-subnet} \
     --comment nephos:<id> --enable 1
   ```

   Why: FW-01 "allow inside" — neighbour traffic can arrive as a NEW connection at
   the destination guest (the reply direction is established and accepted by
   Proxmox itself); without this rule, a same-VPC ping could be dropped even with
   the VNet layer open.

6. **Customer rules on top** (the product's FW-02 security groups / FW-03 user
   rules) are plain `ensure_vm_firewall_rule` / `ensure_vnet_firewall_rule` calls
   with the customer's fields; assertion 5 of the lab is exactly this pattern:

   ```
   pvesh create /nodes/{node}/lxc/{vmid}/firewall/rules \
     --type in --action ACCEPT --proto tcp --dport 22 \
     --source {router-address} \
     --comment nephos:<id> --enable 1
   ```

## What is the same for every VPC

Everything above is parameterised by exactly four values — `{vnet}`, `{vpc-subnet}`,
`{node}` and `{vmid}` — plus the rule markers. The provider copies this list per
VPC without variation:

- the same two VNet calls (options `enable=1, policy_forward=DROP`; inside +
  outbound forward rules for the VPC's own subnet);
- the same two guest calls per VM (options `enable=1, policy_in=DROP`; in rule for
  the VPC's own subnet);
- nothing else: no cluster firewall change (`enable_cluster_firewall` stays the
  installer's one-time decision, dev-decisions 2026-12-05), no `policy_out`, no
  established rule (Proxmox's statefulness covers it), no apply call.

  **One prerequisite the provider does not copy per VPC, on which all of it
  depends:** PVE enforces no firewall rules at all until the **cluster** firewall
  is switched on once — with it off, `compile()` returns empty rulesets and the
  calls above are inert (what runs #2–#4 were seeing). Switching it on is the
  installer's one-time decision (#24: `enable_cluster_firewall` "also turns on
  every node's host firewall"). When it is on, the cluster's `policy_in`
  (default DROP) becomes every node's inbound policy, so the cluster must carry
  permissive policies (`policy_in/out/forward = ACCEPT`) or the nodes' own VXLAN /
  management traffic is dropped; the per-VPC `policy_forward=DROP` /
  `policy_in=DROP` above are the actual FW-01 filtering. The lab switches the
  cluster on permissively as a setup step (see "what the first run taught").

Between VPCs there is **no call and no rule**: the second VPC simply never appears
in the first VPC's subnets. Isolation is structural — separate zones, separate VRFs,
no route between them (NET-05's first layer) — and the firewalls above are the
second layer. Lab assertion 3 proves both directions fail.

## The six assertions (ci/lab/check-firewall.sh)

| # | Assertion | Expected |
|---|---|---|
| 1 | `10100` ↔ `10101` ping (inside one VPC, both directions) | pass — inside rules + established |
| 2 | `10100` → `203.0.113.1` (outbound through the egress of #270) | pass — forward-out rule + established replies |
| 3 | `10100` → `172.16.5.10` and `10102` → `172.16.4.10` | fail (that is the assertion) — observed: PVE blackholes the other VPC's subnet in each VRF |
| 4 | router netns pings `172.16.4.10` via the exit node | fail (that is the assertion) — guest `policy_in=DROP` |
| 5 | explicit tcp/22 accept from `198.51.100.1`; only that works | tcp/22 through (fast refusal = past the firewall), ping and tcp/23 still dropped |
| 6 | rule change takes effect within 10 s (FW-03) | measured in both directions (block and allow) |

With the #566 flag set, assertions 4–6 judge real guest filtering: before them,
`check-firewall.sh` verifies each guest's compiled enforcement state with
`iptables-save` — the PVEFW host/fwbr chains declared, the `veth<vmid>i0-IN/OUT`
chains declared **and** jumped to, the `fwbr<vmid>i0` topology present — and
assertion 4 passes only when the inbound block coincides with compiled, hooked
chains, so a pass can never hide behind a firewall that was never compiled.

## What the first run taught

*(grows with every CI round — each failed run records what Proxmox actually does,
and the call list above is corrected to match the observed behaviour)*

- attempt #1 (run 48563542849, original and rerun — identical both times, ~75 s
  each): the run died in the guest-firewall section with
  `proxy handler failed: ssh: connect to host 0.0.0.2 port 22: Connection
  refused`, no trace in either node's journal, and the diagnostics' own SSH
  calls succeeding milliseconds later. The cause was in the lab script, not in
  Proxmox: it built the pvesh path with the lab's node **number**
  (`/nodes/2/lxc/10100/firewall/options`) instead of the node **name**
  (`/nodes/node-2/...`); PVE resolved `2` as the IP `0.0.0.2` (the classic
  `inet_aton` short form) and tried to ssh there — an immediate refusal, hence
  an RST, not a firewall drop. **Lesson for the provider:** the `{node}` in
  every `/nodes/{node}/...` call must be the node's actual name as PVE knows
  it; a numeric or unknown value is not rejected cleanly — it turns into an
  ssh attempt against a garbage address.
- The same run did confirm, before dying: the second VPC builds cleanly
  (zone `labz2`, vnet `labv2`, ct 10102, `vrf_labz2` listed), and the VNet
  layer applies through the same SSH transport without incident (options +
  four forward rules) — the failure was specific to the guest-level call and
  its bad node parameter.
- Run 48571306524 (attempt #2) **confirmed the node-name fix**: every
  guest-firewall call succeeded, the readback shows `enable=1, policy_in=DROP`
  on all three containers, and assertion 3 failed as asserted — with the
  mechanism now observed: PVE installs a `blackhole` route for the other
  VPC's subnet in each VRF (`blackhole 172.16.5.0/24` in `vrf_labz`, and the
  mirror in `vrf_labz2`), so the between-VPC isolation is a routing-level
  guarantee that Proxmox provides by itself.
- But assertions 4/5 then failed the other way: the router's ping to
  `172.16.4.10` **succeeded** and tcp/23 was OPEN — the guest firewall config
  was written but **not enforced**. The live-apply attempt had succeeded (the
  stop → set → start fallback never fired), so in this nested build a
  **live-applied guest firewall does not enforce delivered traffic within the
  assertion window**. Assertions 1/2 "passing" in that run is consistent with
  a fully inactive firewall (nothing filtered = trivially passes). Two
  candidate mechanisms were logged for: (a) the lab's node firewall being off
  gating pve-firewall's compilation entirely; (b) only boot-time application
  (stop → set → start) enforcing.
- Lab behaviour (updated after run 48571306524): `ci/lab/firewall.sh` applies
  the guest firewall with stop → set → start **always**, and logs the
  enforcement diagnostics after each container.
- Run 48575748774 (attempt #3) **killed (b)**: the stop → set → start path ran
  for all three containers and assertions 4/5/6 still failed — boot-time
  application alone does not enforce either (assertion 6 measured tcp/22 still
  getting through 30 s after the rule was deleted). The staged diagnostics
  were decisive: `pve-firewall` **active** on both nodes, its journal **empty**
  ("-- No entries --" over three minutes), and the node firewall options an
  empty-file digest — unconfigured. The daemon runs but never compiles the
  guest rulesets. Surviving hypothesis (a): the unconfigured/disabled node
  firewall gates pve-firewall's compilation work on that node. The lab now
  tests it directly: `firewall.sh` enables the node firewall **permissively**
  on both nodes (`enable=1`, every policy ACCEPT — the node firewall must not
  filter host-originated or forwarded traffic; VXLAN, keepalived, the egress
  guard and the VRF routing all run on the nodes) before the guest-firewall
  config, then restarts `pve-firewall` on both nodes to force a full
  recompile; the journal is logged after each step, so the run shows which one
  woke the daemon.
- Diagnostic lesson from the same run: the propagation check asked for
  `/etc/pve/firewall/<vmid>.rules` and found nothing — PVE's guest firewall
  file is `<vmid>.fw`. The config was there all along (pvesh proved it); the
  diagnostic's filename was wrong. Fixed.
- The same run exposed a second lab-script bug (not Proxmox): `rule_pos` in
  `ci/lab/check-firewall.sh` passed the rule marker as a trailing perl
  argument, so perl treated it as an input FILENAME, never parsed the rules
  JSON from STDIN, and assertion 6's rule lookup always came up empty
  (`Can't open nephos-lab:fw03-ssh22: No such file or directory.` was perl's
  error). Fixed by passing the marker via an environment variable. Same
  family as the node-number mistake: a value meant as data landed where the
  tool read a path.
- Assertion 6 is deliberately **not** weakened: it measures live rule-change
  enforcement (delete the tcp/22 rule, measure the block; re-add, measure the
  allow; both ≤ 10 s). If live changes also do not enforce after boot-time
  setup, assertion 6 will fail with measured data — that failure is a finding
  (FW-03 live enforcement in this nested build), recorded here and possibly a
  decision for Tae, not something to paper over. Run 48575748774 exercised
  exactly that path and the measurement is recorded above; it will be
  re-measured once enforcement works.
- Run 48579082918 (attempt #4) **died before it could test anything**: the
  firewall step's node-firewall enable called
  `pvesh set /nodes/node-N/firewall/options --enable 1 --policy_in ACCEPT ...` and
  pvesh's Getopt rejected the three policy flags (`Unknown option: policy_in`,
  `400 unable to parse option`, exit 255). The step died at the enable — before the
  pve-firewall restart and before the assertions — so both enforcement hypotheses
  (node-firewall-gates, restart-forces-recompile) stayed untested. Everything ahead
  of it worked: egress 4/4, MTU 5/5, and — in the new step order — sdn-apply passed
  with a worst apply gap of 1.10 s, reproducing the #521 citation.
- The fix was verified against the **source** (pve-firewall 6.0.9 / PVE 9.3.1,
  `PVE/Firewall.pm`), not guessed. Three facts. (1) The **cluster** firewall's
  `enable` is the master compile gate: `compile()` starts with
  `return ({}, {}, {}, {}) if !$cluster_conf->{options}->{enable}`, and the daemon's
  `update()` then calls `remove_pvefw_chains()` — that is run 48575748774's silence,
  and the reason no guest/VNet rule was ever enforced. (2) `policy_in`,
  `policy_out` and `policy_forward` are **cluster** options: the node endpoint's
  option schema (`$host_option_properties`) declares only `enable`, log levels and
  the conntrack/synflood/nftables toggles, so pvesh's "Unknown option" was correct —
  the node firewall reads its IN/OUT policy from the cluster config. (3) `policy_in`
  **defaults to DROP** (`$cluster_options->{policy_in} || 'DROP'`) while `policy_out`
  defaults to ACCEPT, so enabling the cluster firewall without permissive policies
  would drop the nodes' own inbound VXLAN (4789) / BGP (179) / management traffic.
- Lab fix (this round): `firewall.sh` enables the **cluster** firewall with
  `--enable 1 --policy_in ACCEPT --policy_out ACCEPT --policy_forward ACCEPT` (the
  gate, opened permissively so node traffic is never filtered), then each node
  firewall with `--enable 1` alone (valid — the policies come from the cluster), then
  restarts pve-firewall on both nodes as before. A `pvesh get
  /cluster/firewall/options` dump joins the evidence section so the next run's log
  shows the effective policies next to the compiled chains.
- Run 48584844134 (attempt #5) **confirmed the fix and narrowed the gap to the
  enforcement layer**: the diagnostics show the cluster firewall
  `{"enable":1,"policy_in":"ACCEPT","policy_out":"ACCEPT","policy_forward":"ACCEPT"}`
  (gate open, permissive), both node firewalls enabled, the guest rules file
  `/etc/pve/firewall/10102.fw` present with `policy_in: DROP` (the `.fw` filename
  fix working), and pve-firewall restarted cleanly on both nodes — yet assertions
  4/5/6 still failed: router inbound was not dropped and FW-03 rule changes did not
  take effect. Every documented gate is open and lab-confirmed; the config layer is
  exhausted. What no run had inspected is where enforcement physically lives: the
  kernel nft ruleset. The next (final characterization) run adds `nft list ruleset`
  on both nodes and a full `.fw` dump. Two readings: (a) the guest chains are
  missing or unhooked → pve-firewall is not compiling them despite every documented
  gate being open; (b) the chains are present, hooked and populated, yet traffic is
  unfiltered → a nested-environment quirk and the six assertions are untestable on
  this nested PVE 9 LXC build — a finding for Tae, not a script bug. Either way the
  scripts' config side is fully verified.
- Attempt #6 (run 48588615468) **observed what looked like an anomaly**: the config
  side applied end to end, yet `nft list ruleset` on both nodes showed only the SDN's
  `table inet nephos` with zero `PVEFW*`/guest chains, `iptables PVE-FORWARD` did not
  exist, and the pve-firewall journal was empty. The run concluded "nested-PVE build
  anomaly — not a script bug", and the step was landed non-blocking (Tae's decision,
  still standing).
- Spike #563 + lab fix #566 (this round) **dissolved the anomaly**: every observation
  above was real, but the readings were wrong. Re-read against the shipped source
  (pve-firewall 4.2/5.0/6.0, pve-container 6.1.9, libpve-common-perl 9.2.9, PVE 9.3.1
  admin guide): the daemon was healthy all along; guest chains were never generated
  because no interface carried `firewall=1` (`next if !$net->{firewall}` — a silent
  skip, identical since PVE 7, and pve-container never built the
  `fwbr`/`fwln`/`fwpr` topology — the only path into the guest chains); `nft list
  ruleset` cannot see the iptables-legacy backend the stock unit forces; `PVE-FORWARD`
  is a chain pve-firewall has never created; and a successful compile logs nothing, so
  the empty journal proved nothing either way. **Lesson for the provider:** the guest
  firewall is two gates — `.fw` `enable: 1` **and** the per-NIC `firewall=1` flag —
  and the provider must set the flag on every net device it protects. Lab fix:
  `firewall.sh` sets `firewall=1` on every asserted net0 (`set_net_fw_flag`, read back
  after the write) and restarts each CT inside its stop → apply → start window;
  `check-firewall.sh` verifies the compiled state with `iptables-save` (real chain
  names) and gates assertion 4 on it. The step stays **non-blocking** until a green
  run proves enforcement; flipping it to blocking is a lead/Tae call after that — the
  CI implications are reported on #566.
- Flip (2026-12-11, #570): the promised green runs arrived — 48622788700 and nightly
  48633054957, two consecutive pve-lab runs on main, both passing all six assertions
  on their own — proving the #566 enforcement fix. `continue-on-error` was removed
  from the firewall step in `pve-lab.yml`: the step is now **blocking**, so an
  enforcement regression fails the workflow.