# Development decisions

Decisions made after the design docs, newest first. Format: date — decision (why). Agents add answers to `needs-decision` issues here.

## 2026-12-20 — Hosts has no per-storage disk cap (#1087)

- The Hosts page exposes a thread limit and a memory limit only. `deploy/README.md` had documented a per-storage disk cap "in GiB" that no panel control, API field or settings key implements, so the claim is removed rather than the feature invented.
- A per-storage placement cap stays an open idea, not a promise: if it is wanted, it needs its own issue with an engine and API design.

## 2026-12-20 — Nephos adopts AGPL-3.0-only (#1091)

- At Tae's request, Nephos moved from PolyForm Shield 1.0.0 to AGPL-3.0-only. Copyleft and the section 13 network source requirement replace the non-compete clause.
- Operators can run Nephos for any purpose, including commercial hosting. If they run a modified version for users over a network, they must offer those users the corresponding source at no charge.
- Contributors can use AGPL-compatible code and dependencies. When they distribute Nephos modifications, the AGPL's copyleft terms apply.

## 2026-12-17 — A subnet waits for its parent VPC instead of failing (#992)

- **Problem.** The default VPC and subnet are created together, so the subnet can reconcile before the VPC has its `vpcs` row. The `subnets_vpc_id_fkey` violation came back as `Failed("allocation failed: ...")`.
- **Decision (ANT FORGE orchestrator, delegated by Tae).** A parent VPC that is not ready yet makes the subnet **wait** (`Wait("waiting for the VPC")`, retry after 5 s). A parent that is gone or Failed fails the subnet with a message naming the VPC.
- **Where.** Before step 1 (allocate) the provider reads the VPC's `resources` row joined with `vpcs`: no `vpcs` row (or no `sdn_zone`) waits; no `resources` row, phase `error`, or a set `deleting_at` fails. The same wait covers a foreign-key violation on `subnets_vpc_id_fkey` at insert (VPC removed between check and insert) and a missing zone in step 2.
- **Fail-closed choices.** A VPC that is being deleted fails the subnet (it could never become ready). A database error while reading the parent waits and retries; it never fails the subnet. The check runs only before allocation: once a subnet holds its /24, a VPC that later turns Failed does not fail it (step 2 only waits for the zone).

## 2026-12-17 — The API stores the VPC and subnet spec at create time (#990)

- **Problem.** A VPC or subnet created through the API kept `resources.spec = '{}'` (the spec stores wrote only the `vpcs` / `subnets` rows), so the reconciler failed with "stored spec is not valid JSON" every ~60 s and the resource never provisioned. Migration 0045 (#978) only fixes rows that exist when it runs.
- **Decision (orchestrator, delegated by Tae).** Write the spec in the API, in the same transaction as the kind row, with the shape #978 uses. The reconciler is unchanged.
- **One builder.** `nephos_engine::project::{vpc_spec, subnet_spec}` (in `defaults.rs`, now public) build the JSON for both the default resources and the API. VPC: `{"name": <name>}`. Subnet: `{"vpc_id", "snat", "cidr", "vni"}`; the default subnet passes no `cidr`/`vni`.
- **Subnet values come from the row.** After the allocator runs, `resources.spec` is rebuilt from the `subnets` row (the source of truth): the allocated `cidr` and `vni` and the parsed `snat` (default true). A PATCH of `snat` rewrites the same way after it updates the row, so the two never differ. `cidr` and `vni` stay immutable.
- **Not changed.** A VPC rename does not rewrite `spec.name` (a rename never touches the spec or the provider). The provider reads only the `vpcs` row for the zone, so this is harmless today; the default VPC from #978 behaves the same.

## 2026-12-17 — Default VPC and subnet rows carry their typed spec (#978)

- **Problem.** `create_default_resources` inserted the default VPC and subnet with the column default `spec = '{}'`. The reconciler deserializes `resources.spec` into the kind's typed spec (`VpcSpec` needs `name`, the subnet `Spec` needs `vpc_id`), so both rows ended in `reconcile job finished Errored { reason: "stored spec is not valid JSON ..." }` every minute and the project's SDN never came up.
- **Decision (orchestrator, delegated by Tae).** Write the spec on insert and backfill existing rows with a migration. The reconciler does not skip empty specs: that would hide the bug.
- **Spec written.** VPC: `{"name": "default-vpc"}` (no range, so the configured default range applies). Subnet: `{"vpc_id": <default VPC id>, "snat": true}`: no `cidr` and no `vni`, so the allocator still picks the next free /24, and internet access is on, the default of a user-created subnet (the API parser and `subnets.internet_access` both default to true; a VM on the default subnet needs the internet for its add-ons). The JSON is built in `nephos-engine/src/project/defaults.rs` because the providers depend on the engine, so the engine cannot name their types; the tests deserialize it into the real `VpcSpec` and subnet `Spec`.
- **Adoption.** An existing default row whose spec is still `'{}'` gets the spec filled in on the next `create_default_resources`; a spec that is already set is never replaced (same ids, same row count: ARC-03).
- **Migration `0045_default_resource_specs.sql`.** Only rows of kind `vpc` or `subnet` whose spec is exactly `'{}'` change. A VPC gets `{"name": <name>}`. A subnet gets `vpc_id` from `parent_id`, and when its `subnets` row exists also `cidr`, `vni` and `snat` (= `internet_access`), because that row is the source of truth for an allocated subnet. A subnet that was never allocated has no row and gets `snat: true`, the same default. The statement is safe to re-run.
- **Cannot be filled (fail closed).** A `subnet` resource with no parent VPC (`parent_id is null`) has nothing to build `vpc_id` from, so its spec stays `'{}'` and keeps failing in the reconciler with the same message. No such row is created by Nephos code (the API requires a parent for a subnet).
- **Related, not changed here.** The API's create path for VPCs and subnets also leaves `resources.spec` at `'{}'` (its spec stores write only the `vpcs`/`subnets` rows), so a VPC or subnet created through the API has the same gap until it is backfilled. The migration fills those rows once; a fix in the API's create path is tracked in a follow-up issue (API create path).

## 2026-12-16 — The hairpin reply is routed into the source VPC on the VIP owner (#947)

- **Question 1 — why does the guest's node send the reply into the VXLAN?** Because that is where it belongs. DNAT, the source translation and the conntrack entry of a hairpin (and of a LAN) flow live on the VIP owner, so every reply of a DNAT'd flow must travel back to it over the fabric (`default via 10.99.0.11 dev vrfbr_labz proto bgp` in `vrf_labz` on the guest's node). The first fix attempt installed the return policy (pref 860 + the managed return table) on both exit nodes; run 49740096523 showed the cost: with 860 on the guest's node the reply left through the pool directly, was never un-NAT'd, and the LAN assertion regressed (`LAN DIAG: ... node-2: syn=16 synack=12 ... dnat counter 13`, `curl-rc=28`). The return policy therefore stays on the VIP owner only, as before.
- **Question 2 — why does the VIP owner not deliver it to VM-B?** Run 49743975612 (diagnostics only) traced it on node-1: the SYN-ACK arrives on `vrfvx_labz`/`vrfbr_labz` (conntrack `SYN_RECV`, zone 4000, so the reply is matched and un-SNAT'd to `172.16.6.20`), then the route lookup falls into pref 860 (`from 172.16.4.10 fwmark 0x80000000`) and the managed return table 10400 (`default via 10.10.40.1 dev vmbr1.40`). The `nft monitor trace` ends with `guard packet: iif "vrf_labz" oif "vmbr1.40" ... ip daddr 172.16.6.20` and `guard rule oifname "vmbr1.40" meta mark & 0x40000000 == 0x40000000 ct status != dnat counter ... drop (verdict drop)`; the counter moved 46 to 52 for one probe (six SYN-ACKs). The pool never carries the reply (`vmbr1.40` captured 0 packets), `layv` sees 0. Nothing routes a hairpin reply into the source VPC: #730 recorded this as "the reply back into the source VRF belongs to the keepalived pair policy" and #934 only added the forward rule (pref 840).
- **Fix, part 1: pref 845.** For every other VPC named by a subnet SNAT rule the VIP owner installs `pref 845 from <guest>/32 to <subnet>/24 fwmark 0x40000000/0x40000000 lookup <source VRF table> suppress_prefixlength 0`, the mirror of pref 840: it sits behind 840 and ahead of 860 (the reply carries both marks), uses the source VPC's own VRF table with the default route suppressed, and matches only marked packets of the paired guest. Source VRF tables come from the same `ip -j -d link show type vrf` read that already blocks VRF tables from the return-table allocator. A source VPC without a VRF on the host, or sharing the guest's table, gets no rule: its hairpin reply stays unrouted (fail closed). The guest's own VPC needs none: the return table already `throw`s its subnets.
- **Fix, part 2: pref 846.** With 845 alone the kernel drops the reply as `IP_RPFILTER` (run 49746548982: `skb:kfree_skb` `br_nf_pre_routing_finish+0x1fb IP_RPFILTER` x6, no guard counter moves). The reply's destination changes in the un-SNAT, so bridge-netfilter routes it itself, with the VXLAN bridge `vrfbr_labz` (no IPv4 address) as input device. Loose rp_filter (`all=2`) reverse-routes the guest from the reply's *output* device; that lookup (`iif layv`, `from 172.16.6.20`, `to 172.16.4.10`) used to match pref 800 (`iif vmbr1.40`) when the reply left through the pool, and now lands in the egress rule `pref 900 from 172.16.6.0/24 lookup 98`, whose route leaves through `vrf_labz`, not through the input bridge, so `dev_match` fails and `no_addr` ends in `-IP_RPFILTER` (`fib_validate_source`, Linux 6.14). `pref 846 iif <source bridge> to <guest>/32 lookup <guest table> suppress_prefixlength 0 realms <vni>` answers that lookup from the guest's own table, like pref 800 does for the pool. It is keyed on the source VPC bridges (from the VRF's enslaved bridges, the same set `zone`/`pre` use) and matches only packets routed with such a bridge as input device, which only the bridge-netfilter hook produces for a hairpin flow, and pref 840 catches those first.
- **Fix, part 3: the guest node must not re-zone the reply (nft).** With 845 and 846 the SYN-ACK reached VM-B (run 49749651936: `layv` captured `10.10.40.101.8080 > 172.16.6.20` and the guard accept counter for the reply moved, rule 33), but the HTTP headers never did: the guest's ACK and data segments disappeared on node-2 while its SYN-ACK and FIN were forwarded. The node-2 `nft monitor trace` shows why: for the data segment (`flags == 0x18`) at `iif "labv"`, `zone rule ... ip daddr 10.10.40.101 meta mark set ... ct zone set 4000`, then `pre rule iifname { "labv", "vrfbr_labz" } ip daddr 10.10.40.101 ct zone 4000 ... dnat ip to 172.16.4.10` and `foreign_guard` already sees `ip daddr 172.16.4.10`. The hairpin zone line matched every packet to the public address, the guest's replies included. On the node that hosts the guest but does not own the VIP, the request created its conntrack entry in zone 0 (it arrives with the VIP as source), so a reply in zone 4000 found nothing: with `nf_conntrack_tcp_loose` an ACK or data segment is picked up as a new entry and `pre` DNATs it back to the guest; a SYN-ACK or FIN is invalid as a first packet, bypasses NAT and is forwarded. That is why one reply in three survived and `conntrack -S` counted `invalid=16`. The VIP owner needs the reply in zone 4000 because its entry lives there; the guest line (`fib daddr . mark oifname <pool>`, true only when the return table routes through the pool) already zoned it, and now also sets the hairpin mark `0x40000000` that pref 845, the reply accepts and `post` rely on. The hairpin lines exclude the pair's own guest (`ip saddr != <guest>`), so on the guest node the reply stays in the zone of the forwarded request and #946's stateful reply accept covers it. Every other source keeps the hairpin behaviour. A guest that connects to its own public address from a node that does not own the VIP is no longer DNAT'd to itself there; it is carried to the owner like any other flow (not a supported scenario before either).
- **Ownership and cleanup.** Both rules follow pref 840 exactly: installed only while the node holds the VIP, after the forward rule and the ingress rule, withdrawn first on VIP loss, retire and teardown (entry paths before the return rule), idempotent, recovered after journal loss (unclaimed 845/846 rows are retired like unclaimed 800/840 rows, and the recovered pair owns the ones it matches). `Target` and `PairPolicy` gained `#[serde(default)]` fields, so an older journal still loads and simply reinstalls. The earlier attempt's gap fixes (close entry paths on VIP loss, no 801 window, no duplicate 860 after journal loss) only existed because the return policy lived on the backup; under VIP-owner-only ownership the main-branch behaviour already withdraws the whole pair when the VIP is lost, so none of them is needed.
- **Not changed.** #942's reply accept, #944's uplink drop and #946's `foreign_guard` accept stand as they are; only the `zone` chain changed (one guest line, an `ip saddr !=` on the hairpin lines), with the golden fixture `one_to_one.nft` updated and checked with `nft --debug=parser`. Hairpin sources are the VPCs a subnet SNAT rule names; a VPC that only owns a pair and has no SNAT rule gets no reply rule (documented fail-closed gap). A hairpin from a VM on a node that does not own the VIP is not carried (the forward rule 840 is owner-only as well).
- **Proof.** `egress/tests_hairpin.rs` pins the zone lines (the hairpin line excludes the guest, the guest's reply line is gated by the fib check and still last-writer ordered). `pair_policy/tests/hairpin_reply.rs` pins the rule arguments, the 840 < 845/846 < 860 order, the owner-only install, the withdrawal order on VIP loss and detach, idempotence, a changed source set, a missing source VRF and journal-loss recovery (no duplicate, stale rows retired). #735's `pve-lab` run is the end-to-end proof.

## 2026-12-16 — The hairpin reply is carried on the non-VIP exit node (#946)

- **The bug, measured.** #735's lab showed the hairpin probe's SYN-ACK dying on the node that hosts the guest but does not own the VIP. Run 49691826962 added the node-2 layers the earlier runs lacked — per-rule iptables counters, an `nft -a` counter grep, rp_filter sysctls, `conntrack -S`, and a bounded `nft monitor trace` of the reply tuple — and pinned the drop in one run. The trace shows the guest's SYN-ACK (`saddr 172.16.4.10 daddr 10.10.40.101`, `iif "fwbr10100i0"`) entering the `zone` chain and being dropped by `ip daddr 10.10.40.101 iifname != { "labv", "layv", "vmbr1.40", "vrfbr_laby", "vrfbr_labz" } counter drop` (verdict drop; the node-2 counter grep counts 46 packets on it). The one-liner confirms it is the only thing that moved: `nft-foreign-drop=46`, `ipt-invalid=0`, `rpfilter=all=2` (loose), and the only other counting rule is the #941 guard accept that carried the LAN reply. The reply was never conntracked (`[UNREPLIED]`), never SNAT'd, never sent back; assertion 1 (LAN) passes only because its reply's `daddr` is not the VIP, so it never matches the drop.
- **Why the rule fired.** `foreign_drop` keeps the pseudo-public address unreachable from every interface that is neither a hairpin source nor the pool. A guest's reply to the VIP arrives on the PVE guest-firewall bridge (`fwbr10100i0`) of the node that hosts the guest — a bridge that is not a hairpin source — so the rule matched and dropped it. The rule sat in the `zone` chain at prerouting priority -300 (raw), *before* conntrack (-200), so at that hook the packet is still untracked and the rule cannot tell a legitimate reply from foreign traffic.
- **Chosen shape: move the drop after conntrack and accept the reply first.** `foreign_drop` leaves the `zone` chain for a new `foreign_guard` chain (`type filter hook prerouting priority filter;`), rendered only when a pair exists, and each pair gets `ip saddr <guest> ip daddr <public> ct state established,related ct direction reply counter accept` ahead of its drop. This is the same pair-scoped, stateful, reply-direction shape #941 established for the guard: only the return leg of a flow this node already tracked is admitted, so a guest still cannot initiate anything and everything else fails closed into the drop. The #942 reply accept and the #944 uplink-scoped drop are untouched.
- **Why a new chain and not a rule inside `zone`.** The reply is dropped at -300, before conntrack has run, so no `ct state` match can rescue it there; the accept has to live at a hook after -200. Keeping the drop in its own chain leaves the `zone` chain's remaining text — and the no-pair output — unchanged apart from the removed line, and the accept is pair-scoped, so a subnet-only config stays byte-identical to its golden fixture.
- **Proof.** `fixtures/one_to_one.nft` is regenerated (the drop moves out of `zone` into `foreign_guard`, with the accept ahead of it); `tests_hairpin.rs` pins that the guard runs after conntrack, that the accept precedes the drop for every pair, that the `zone` chain no longer carries the foreign drop, and that the chain holds exactly one hook plus one accept and one drop per pair. `nft --debug=parser` accepts the fixture, `cargo fmt`/`clippy -D warnings`/`test -p nephos-node` pass, and #735's `pve-lab` run is what proves assertion 2 end to end.

## 2026-12-16 — The hairpin guard drop is uplink-scoped (#944)

- **The bug, measured.** #735's lab localized the hairpin failure to the VIP owner's forward `guard`. Run 49668539468 showed `pre` DNAT'ing the VM-B → VIP flow (handle 21, 25 packets) while the first guard rule — `meta mark & 0x40000000 == 0x40000000 ct status != dnat counter drop` (handle 28) — counted the same packets and dropped them; the zone-scoped hairpin accepts (handles 33/35) stayed at 0 and `vrfbr_labz` saw nothing. The bounded `nft monitor trace` in run 49676185428 shows one SYN's path: `zone` sets mark `0x40000000` and `ct zone set 4000`, `pre` DNATs to 172.16.4.10 (verdict accept), the packet reaches `guard` with `iif "vrf_laby" oif "vrfbr_labz"`, and the blanket rule fires with verdict drop.
- **Why the rule was wrong.** The DNAT is committed in the pair's conntrack zone (4000), and every hairpin accept spells `ct zone 4000 ct status dnat` out. The blanket drop did not: at the forward hook its `ct status` was evaluated without that zone, so the DNAT'd hairpin packet still looked non-DNAT and was dropped before the accepts could take it. It was also broader than the #933 leak it was meant to close — it dropped marked packets on *any* output interface, including the target VPC bridge.
- **Chosen shape.** Scope the drop to the uplinks the pairs name: `oifname {uplinks} meta mark & 0x40000000 == 0x40000000 ct status != dnat counter drop`, rendered only when a pair exists. A marked packet without `ct status dnat` still cannot leave an uplink — and the per-uplink `oifname <uplink> meta mark … counter drop` behind it still drops every marked egress to the pool — but a marked DNAT'd packet forwarded into a VPC bridge no longer hits it and reaches the zone/realm-checked accepts. No-pair output stays byte-identical (`guard()` returns empty).
- **Fail-closed.** Assertion 3 still fails closed: with the VIP unowned, the hairpin reply cannot be delivered (nothing answers ARP for the pseudo-public address on the pool), so the probe still fails. The guard keeps the realm, zone, mark and private-range checks; this change only removes the interface-independent drop that ate the hairpin forward path.
- **Proof.** `fixtures/one_to_one.nft` is the golden; `tests_hairpin.rs` pins that the scoped drop precedes the per-uplink drop, the blanket form is gone, and the DNAT'd hairpin accept comes before the generic DNAT drop. `nft --debug=parser` accepts both fixtures, `cargo fmt`/`clippy`/`test -p nephos-node` pass, and #735's `pve-lab` run is what proves assertion 2 end to end.

## 2026-12-16 — The 1:1 NAT reply exception in the egress guard (#941)

- **The bug, measured.** A 1:1 NAT flow whose guest sits on the **non-VIP exit node** worked end to end except for the reply: node-1 DNAT'd it (counter 13), node-2's pair accept carried it to the guest (counter 72), the guest answered — and node-2's `guard` dropped the SYN-ACK on `ip saddr 172.16.4.0/24 ip daddr { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, 169.254.0.0/16 } counter drop` (115 packets / 6900 bytes, lab run 49650057147, #735's branch). The pair's own reply accept cannot save it: that rule requires `ct status dnat` and `ct zone <vni>`, and only the VIP owner DNATs the flow and installs the zone/pair policy, by design. The VIP owner never shows the drop because its realm-checked reply accept fires first.
- **Chosen shape: one pair-scoped, stateful, reply-direction rule.** Last in each pair's `guard` block, ahead of every per-SNAT rule: `ip saddr <guest>/32 ct state established,related ct direction reply counter accept`. It is pair-scoped rather than the issue's first choice (`ip saddr <snat.subnet>/24 …`) for two reasons: a subnet-wide exception would change the guard text of a subnet-only config, which must stay byte-identical to the reference `docs/egress-reference.md` proved on the lab, and the guest's `/32` is the exact tuple the lab shows being dropped — the narrower match opens less. `counter` stays for the same reason as everywhere else in this chain: it is how `ci/lab/check-egress.sh` proves which rule decided a packet.
- **Why `ct direction reply` and not `ct state established` alone.** Conntrack creates an entry for a packet *before* the forward filter decides it, so a guest that starts a new connection into a guarded range does get an entry even though the guard drops its SYN. Without the direction match, the peer's SYN-ACK would be `established` (accepted), and the guest's ACK — also `established` — would be accepted too, and the connection would open anyway: the exception would have quietly become a hole in the private-range block. With `ct direction reply` only the return leg of a flow the node already saw in the original direction is admitted, so a guest cannot initiate anything. `related` is kept for ICMP errors and helpers, which are only useful on the return leg as well.
- **Fail-closed ordering.** The rule is appended *after* the pair's own drops (`rt classid`, `ct state invalid,untracked`, `ct zone !=`, the tracked-DNAT-reply drop and the uplink restriction) and after the hairpin rules, so every check that must win still does; it only rescues packets that would otherwise fall through to the generic SNAT guard. It renders only when a pair exists — no pair, no rule — so a subnet-only or empty config keeps its text byte for byte and the existing golden fixtures for those cases are untouched. The VIP owner's path is unchanged: its pair accepts still come first and decide there.
- **Not proven here.** Nothing was run against real hosts. The rule is what the lab evidence points at; #735's `pve-lab` run is what proves assertions 1 and 2 pass with it. `docs/egress-reference.md`'s pair section still describes the guard without this rule — a docs-only follow-up, outside this issue's Touches.

## 2026-12-16 — Settle catalog clones that crashed before pool assignment (#938)

- **Out-of-pool catalog clone → operator action.** A reserved catalog clone that is named, unlocked and not a pool member (Proxmox clears `lock: clone` before `add_vm_to_pool`, so a hard crash in that window lands here) must not be `DELETE`d by the scoped token: the token is read-only on guests outside its pool and Proxmox returns 403. `delete_reserved_catalog_clone` now checks the destination's pool membership before issuing DELETE and returns `PveError::OperatorActionRequired` (node, VMID, pool) when the guest is outside the pool. The catalog-copy worker treats it like `OperatorLockRequired`: `require_operator` settles the build `failed`, keeps `template_vmid`, its `vmids` row and the attempt, logs node/VMID/why, and a second run issues no further call. No behaviour change for pool-member deletes or locked guests (still `OperatorLockRequired`).
- **Fake Proxmox models pool-scoped delete permission.** A guest `DELETE` for a destination that is not a pool member returns 403; a pool-member `DELETE` still succeeds. Covered by `crashed_clone_out_of_pool_settles_without_retry`, which asserts the build settles, no destroy is attempted, and no retry loop occurs.

## 2026-12-15 — Publish 1:1 NAT for attached addresses (#734)

- **Probe before publish (IP-06).** An attached pseudo-public address is never published on creation. The first config after attach carries one `arp_probes` entry (`interval_seconds` 30, the pool's uplink `vmbr0.<vlan>`); the node probes until it reports. `pseudo_public_ips.arp_checked_at` marks "probed at least once" and `conflict` stores "something answered". A report result only writes those two columns (`where id = $1 and vm_id is not null`, so unknown or detached ids are ignored); a result never publishes anything by itself — only the next config does. A conflict keeps the address attached but unpublished, and the address is never probed again (no infinite retry loop): the admin resolves the conflict and the row is re-probed only if `arp_checked_at` is cleared.
- **Publish state machine.** Attached + never probed → probe only. Probed + `conflict = false` → one `OneToOneNat` pair (with `routing`: pool subnet/gateway and every owning VPC subnet as /24 network addresses) plus the pool's keepalived VIP, and no further probe. Probed + `conflict = true` → nothing. Detached (`vm_id` null) or deleted → probe, pair and VIP all gone on the next config; the VIP leaves the instance's `virtual_addresses` with it. Both exit nodes receive identical `nat_rules`, `arp_probes` and instances; a host with `exit_priority` null receives none, and its report never populates `pseudo_public_ips`.
- **The provider owns the policy.** `nephos-prov-ip` is pure builders over rows (no SQL): `probes()`, `pairs()` and `instances()` filter and validate, and the API loader (`agents/nat.rs`) fills the three sections inside the existing read-only repeatable-read transaction. A row that cannot be published — pool without VLAN, attached row without a Virtual Machine address or owning VPC, missing or overlapping VPC subnets, gateway outside the pool subnet — fails the config request (`500`) instead of being silently dropped, so the agent keeps its last good config. The builders also exclude detached rows even though the loader could filter them; both layers fail closed.
- **Priority and VRRP id derivation.** The VRRP priority is `255 - hosts.exit_priority`, valid for exit priorities 0..=254 (lower exit priority, higher VRRP priority, injective, so two nodes with different exit priorities never elect with the same value); anything else fails the config closed. The instance name and `virtual_router_id` are derived from the **random tail of the pool id**, never from its leading timestamp bytes: the name is `nat-` plus bytes 12..16 of the id as eight hex digits (`u32` big-endian), and the `virtual_router_id` is `1 + u16::from_be_bytes(bytes 8..10) % 255`, in 1..=255. RFC 9562 puts a v7 id's 48-bit millisecond timestamp in bytes 0..6 and its randomness in bytes 8..16, so ids created close together look alike exactly where a derivation must not read: the top timestamp byte is `1` for every pool until 2039, and the first eight hex digits are identical for pools created in the same 65.5 s — deriving from them gave every pool the same VRID and name, and the fail-closed check then answered `500` for the whole host config, so firewalls, gateways and probes stopped updating on both exit nodes. The random tail is independent per id, so both exit nodes still derive identical instances; a name or per-interface VRRP id collision between two pools still fails closed instead of reusing an id — that check is the safety net for the residual 16-bit (VRID) or 32-bit (name) coincidence, not the derivation itself. `exit_priority = 0` yields priority 255, keepalived's address-owner value, and nothing in the database enforces distinct `exit_priority` values between the two exit nodes (the column is a nullable `smallint` with no range or uniqueness constraint), so two exits at 0 would both claim to own the addresses on the VLAN; the two exits need distinct values, which the install docs should state. The pool uplink is the pool VLAN on the exit-node bridge, `vmbr0.<vlan>` (`docs/egress-reference.md`); no such helper existed on main, so `nephos-prov-ip::pool_interface` defines it.
- **Pairs always carry `routing`.** The node's pair policy refuses a pair without its routing inputs, so the panel never emits one; `DesiredHostConfig::validate` already requires protocol 1.2+ for routing, so an exit node whose agent has not reported 1.2+ yet fails its config while any address is publishable, instead of receiving a dead pair. Current agents report 1.3.
- **Scope.** The provider's `instances()` takes the rows (each carries its pool) and the host's `exit_priority` — no separate pool list, the issue's sketch had one. No migration (the columns exist), no OpenAPI change, no node-side change.

## 2026-12-15 — Hairpin routing rules (#934)

- **Rule shape.** Every managed 1:1 pair installs one more `ip rule` beside the existing three: `pref 840 fwmark 0x40000000/0x40000000 to <guest>/32 lookup <vrf_table> suppress_prefixlength 0 realms <vni>`, with the same `protocol 242` identity as the other pair rules so apply, remove and recovery stay exact and idempotent. `840` is free — 800/801 pair ingress, 850 egress gateway exemption, 860 return, 900 subnet egress, 1000 l3mdev — and must stay strictly below 860: a paired guest's hairpin packet also carries the `0x80000000` return mark, so the 860 rule would otherwise swallow it into the pool table with the wrong realm. A test pins `840 < 860`, the exact fwmark/fwmask and the rendered args. The identity key carries `dst` without `dstlen`: `ip -j rule show` prints `dstlen` only when the prefix length differs from the family's host length (32 for IPv4), so a `/32` destination never has one — exactly like the pref-800 rule.
- **One rule covers both directions.** Router selectors see the post-DNAT tuple. Forward: the destination is the target pair's own guest, so the target's rule resolves the flow in the target's `vrf_table` with the target's VNI as realm — the #730 `guard` accept (`rt classid & 0x0000ffff == vrf_id`) matches. Reply: after conntrack reverses the translation the destination is the source pair's guest, so the source's rule resolves it in the source's `vrf_table`. `suppress_prefixlength 0` keeps a default route in that table from swallowing a missing guest route, so the packet falls through and stays fail-closed in the guard.
- **Lifecycle.** The rule is appended to `PairPolicy::rules()` — the existing three keep their positions — so a second apply is a no-op, a detach removes it (an entry path that cannot be withdrawn keeps the pair's remaining dependencies, like ingress), and recovery parses it and retires it with the other unclaimed entry rules before any return path. No pair, no rule: a pair-less config's rendered policy is unchanged.
- **Only the lab can prove the rest.** #934 makes the marked path routable. Whether the guard's forward and reply accepts complete the flow end to end — including the reply re-entering the source VRF — is what #735's nested-lab proof decides; nothing here was run against real hosts.

## 2026-12-15 — ARP probes in the node cycle (#731)

- The cycle probes every `arp_probes` target once per cycle, in the config's order (`interval_seconds` is the server's pacing, not an agent timer), and reports only completed outcomes: a reply is `conflict: true` (with the answering MAC as `answered_by` when it parses), a quiet address is `conflict: false`. A probe that errored is logged with its `ip_id`, address and interface and stays out of the report — an error is never a "free" result; repeated failures surface through the logs and the missing result, so the server never sees a conflict-free answer and keeps the address withheld. The refusal path never probes: nothing was applied. The wire type is unchanged (no error field).

## 2026-12-15 — Hairpin rules for pseudo-public addresses (#730)

- **Derived, not configured.** `nephos-node` renders hairpin rules for every 1:1 pair and every VPC that a `nat_rules` entry names (a pair or a subnet SNAT). The VPC's bridges come from the same `ip -j -d link show` snapshot the pair resolver already takes, so no new host call. A VPC the rules do not name, or whose bridges are unknown, gets no rule: nothing matches it, so it stays closed. This is the fail-closed reading of "every VPC" (IP-07); an unrelated Proxmox SDN zone is never opened.
- **Packet path (nft only).** First prerouting pass (input is the VPC bridge): mark the flow `0x40000000` and set the target's conntrack zone (`zone`), then DNAT the public address to the guest (`pre`). The `zone` chain's drop of the public address on a foreign interface now excepts the hairpin bridges. The input guard drops a public-address packet from any VPC that DNAT did not take. In `guard`, ahead of all pair rules, hairpin traffic is accepted only with the pair's zone, `ct status dnat`, the target's bridges as output and the target's route realm (`rt classid`, the VNI); other DNAT'd traffic to the guest from a VPC is dropped, and marked traffic never leaves through the pool interface. `post` source-translates marked flows to the public address.
- **Source address.** The target sees the pseudo-public address as the source, for every VPC. This is the one rule that also works for the VM's own VPC and own address (the guest answers through the exit node instead of directly), and it needs no per-VPC address data on the wire. The cost: inside the guest the source looks like the pseudo-public address, so guest-side security groups cannot tell hairpin sources apart. The node-side firewall still sees the real source: its `vpc_firewall` forward chains run at priority -10/-9, before `post` source-translates. Keeping the caller's address across VPCs is a later change that needs the reverse routing below.
- **Not done here: the routing policy.** The rules fix the translation and the guard. The `ip rule`s that carry a marked packet into the target VRF (and the reply back into the source VRF) belong to the keepalived pair policy (#894 area), which this issue does not touch. Until they exist the forward guard finds no managed realm on the route and drops hairpin traffic; nothing leaks to the LAN. The mark `0x40000000` is the hook for those rules. The lab proof is #732.
- **Plane check.** `zone_bridge_matches` now also reads the hairpin zone lines (keyed by the public address) and accepts nft's bare single-name form, so a bridge joining any VPC makes the stored snapshot re-render.

## 2026-12-15 — Update run start, pre-flight and backup (#696)

- `update_run::start` creates a run in state `preflight` with `steps` as an object of `hosts`, `disk`, `protocol` and `backup`, each `{state, detail, ...}` (`pending`, `passed`, `failed`). Any failure ends the run as `failed` with `finished_at` set and `steps.error` naming the step; later steps stay `pending`, so nothing is backed up or changed. Success leaves the run in `preflight` with every step `passed` and the archive path in `steps.backup.path`; the agents step (#697) moves it on. One unfinished run at a time (advisory lock); an unverified or unknown target is refused before a run exists.
- Fail-closed choices: a host counts as reporting when `agent_seen_at` is within the gateway heartbeat window (300 s), enrolled or not; no hosts at all fails. Free disk is `statvfs` on `NEPHOS_DATA_DIR` against a 2 GiB minimum. Releases carry no protocol field, so compatibility is SemVer: the target must be newer than the running panel and share its major (a major bump needs both ends at once, so it is a manual update).
- The backup runs `pg_dump -Fc` (the format of `deploy/backup.sh`) into `NEPHOS_BACKUP_DIR` (default `/backups`) as `nephos-preupdate-<run id>.dump`, mode 0600, renamed into place only after the `PGDMP` header check. The name is outside `backup.sh`'s retention pattern, so it is never pruned. The connection URL is split into `PG*` variables because `pg_dump` does not read a URL from `PGDATABASE`; this keeps the password out of the arguments. Gap for the panel step (#698/#699): the panel image must ship `pg_dump` (`NEPHOS_PG_DUMP`, default `/usr/bin/pg_dump`) matching the server's major and mount the backup directory; until then the backup step fails closed.

## 2026-12-15 — Reconcile create-time add-on rows (#926)

- **Origin marker.** Migration `0041_vm_addon_delivery.sql` (0041 was free on main at push time; the parked #907/#910 drafts must renumber) adds `vm_addons.delivery` (`cloud_init` default, or `agent`). Every existing row and every row `record_pending` writes is `cloud_init`: cloud-init ran its scripts at first boot but left the row `pending`.
- **Verify-only.** `install_on_running_vm` never runs the install script of a `cloud_init` row. It runs the verify script only: pass marks the row `installed` (so dependents unblock and later runs skip it), fail marks it `failed` and the next run verifies again, still without installing. The verify scripts are read checks, so repeating them is safe. Fail-closed: a `cloud_init` row with no verify script cannot be confirmed and is marked `failed` ("no verify script"). To really reinstall such a row, an operator or a future reset action sets `delivery = 'agent'` explicitly. A future "add on a running VM" path inserts rows with `delivery = 'agent'`.
- **Resume by PID.** Migration 0041 also adds `agent_pid` and `agent_stage` (`install` or `verify`), set together or both null. A `Timeout`, `NeverExits` or `Unavailable` that carries the guest PID stores them on the failed row. The next run waits on that PID with `agent_wait` (`Guest::run` takes `resume: Option<u64>`) instead of starting the script again; a stored `verify` stage also skips the install stage, which had already exited 0. Starting or finishing a stage clears both. If Proxmox no longer knows the PID (guest rebooted, agent restarted), the wait fails as a plain error, the PID is dropped and the next retry starts the stage again, since the process is gone.

## 2026-12-14 — Create-time add-on integration (#777)

- The add-on provider validates exact version and tag selections against the enabled catalog and records them as pending within the VM create transaction. Validation refuses missing requirements and cycles. Replaying a selection preserves its observed status.
- The VM cloud-init renderer can extend vendor data with the ordered manifest scripts. It takes an explicit execution account for each add-on since the manifest has no account field and the bundled scripts have different privilege requirements.
- Project VM create accepts an optional list of add-on IDs and exact versions. The admission transaction pins the cached default when omitted, snapshots the validated scripts in dependency order, and inserts pending rows. A cache refresh or manifest edit cannot change the scripts for an accepted create.
- The VM provider renders the snapshot before boot. Node.js, Python and Rust run as the login user. Other scripts run as root. Tailscale opt-in uses the same vendor data when add-ons are selected. The VM provider waits for a staged snippet named with the VM UUID and a hash of its contents. Host-side staging and first-boot results are handled separately.

## 2026-12-14 — Shared catalog copies (#787)

- Administrators choose a unique shared catalog name and an exact tested project build. Repeating that request returns the destination build and its current status.
- The destination build stores the copy identity and pending Proxmox submission checkpoints in the additive `catalog_copy` column. The existing image-import queue and lease resume work and retain the reservation until guarded cleanup finishes. The source identifiers are provenance without foreign keys, and the completed build uses the destination template and its own disks. Templates with external media or snippets fail before reservation because a full clone would retain those references. If template conversion started and its task result cannot be confirmed, the worker waits for Proxmox to settle and then cleans up the copy.
- Standalone shared families omit `source_id` in the API. They appear once the destination template is ready, with no upstream source or update rule.
- A catalog copy's Proxmox failures reach the worker through the merged `From<PveError>` mapping: the task results it acts on (`TaskFailed`, `TaskMissing`) arrive as `Download(Pve(..))`, while guard refusals, API refusals and recovery conditions arrive as `Save(Pve(..))`. The worker matches the wrapper each error is actually produced in, and the catalog-copy tests assert those exact shapes instead of a second mapping. The global mapping stays as the save path has it, and no test drives catalog cleanup through a connection without the recovery credential the worker's real connection carries.
- A crash between Proxmox creating the destination config and finishing the clone leaves that guest outside the pool with `lock: clone` on it. Setting the pool on the clone request is already done (`prepare_vm_clone` sends `pool`), but Proxmox applies pool membership only as the clone finishes, so it cannot close that window. Cleanup therefore never uses `skiplock`: Proxmox accepts it only from the literal `root@pam` identity, and the pool-scoped token has no permission on a guest outside its pool. A remaining clone lock is an operator condition (`OperatorLockRequired` names the node, VMID and lock): the build settles as failed, the attempt and the VMID reservation stay so nothing is reused, and nothing retries on its own. The fake Proxmox rejects `skiplock` from a token with 403, so the regression fails the test instead of passing it. The operator runs `qm unlock <vmid>`/removes the guest as `root@pam` and releases the retained reservation by hand; automatically reaping it needs a `root@pam` recovery credential, which this PR does not add.

## 2026-12-13 — Agent self-update (#695)

- After validating a fresh config for this host, the live cycle accepts only a release with higher SemVer precedence. The download must confirm the config digest in `X-Agent-SHA256`, match it byte for byte under SHA-256, and pass minisign verification with the built-in key and the workflow's signed release tag. An update failure is logged and reported through the existing config rejection report before any data-plane work. A same or older release is ignored and normal reconciliation proceeds.
- The replacement is staged beside the running executable with its ordinary permission bits and synced before rename. The running inode is locked and checked against the installed path to prevent a second process on the old inode from overwriting a newer install. After rename the agent exits successfully. The systemd unit restarts it after two seconds, and the next cycle reports the new agent version.

## 2026-12-13 — Agent release delivery (#694)

- `GET /api/agent/v1/releases/{version}` uses the same enrolled-client certificate check as `/config`. The agent listener requires a client certificate during the TLS handshake. A request that reaches the router without a verified enrolled identity gets 401. Malformed, unknown or unverified versions get 404. Successful downloads return the binary and the stored hex digest in `X-Agent-SHA256` after recomputing SHA-256 over the exact response bytes. The router holds one binary buffer of at most 128 MiB until its last response bytes are released. Additional downloads receive 503 while that buffer is in use. A missing or altered cache file returns an error.
- The rolling agents step (#697) sets `update_runs.state` to `agents` and writes the current host UUID as a string in `update_runs.steps.agent_host_id` while the run is unfinished. `/config` advertises that run's verified release to the named host when it is the only unfinished run and its target has higher SemVer precedence than the reported agent version. Missing targets and unknown agent versions also leave `agent_release` absent.

## 2026-12-13 — Node ARP probe outcomes (#875, #731)

Tae chose a standalone probe runner before wiring it into the node cycle.
The runner uses Debian's `iputils-arping` in duplicate address detection mode.
It requires a completed send and a zero-response summary before reporting no
conflict, since the tool can exit successfully when it sends no packets.
Execution errors and inconclusive output stay typed as errors. The existing
wire result represents completed probes and carries the optional MAC as
`answered_by`.

## 2026-12-13 — Built-in add-on catalog (#774)

- The server seeds the catalog after database migrations. It uses the JSON manifest format from #773 in the existing `addons.manifest` column. The existing `default_tag` column holds preferred tags for upstream sources.
- Seeds preserve custom rows with the same name. New built-ins start disabled. A changed built-in manifest clears its test status and disables the entry until it is verified again. An unchanged manifest keeps its test and enablement state.
- Guest scripts require an exact `NEPHOS_ADDON_VERSION` and currently target Ubuntu 24.04 on x86-64. Node, Python and Rust require a non-root guest user. The NVIDIA entry pins the selected CUDA toolkit and installs the repository's open GPU driver, which must be loaded before verification succeeds.

## 2026-12-13 — Signed agent release cache (#693)

- Check GitHub's latest stable Nephos release and treat an empty feed as a no-op. Store its version without the workflow's `v` prefix so it matches versions reported by agents. Verify the SHA-256 and built-in minisign key, including the signed release tag in the workflow's trusted comment. Log failed checks and return the error to the on-demand caller. Only verified releases enter the store.
- Cache the binary, checksum and signature under `NEPHOS_DATA_DIR/releases/<tag>` using an absolute data directory (`/var/lib/nephos` by default). Compose mounts a persistent volume there. Split API and worker deployments must share the data directory at the same path. A Postgres session lock serializes checks through cleanup. Failed recording and invalid recovery discard the cache. After a process crash, recovery requires all three assets in the feed and verifies the cached files again before recording the release. A stored release with an unavailable agent file returns an error.

## 2026-12-12 — Block volume growth (#665)

- A size PATCH can only maintain or increase the locked desired size. The provider uses the exact backing disk size for the increment and checks that storage's CAP-07 threshold and CAP-09 limit. Pending growth counts against room until Proxmox confirms the size. The realized increment remains reserved until a newer inventory sample.
- The provider uses the same-host QEMU slot, absolute GiB size and config digest. It checkpoints the resize task and uses the observed storage size to recover after a lost reply. Attachment changes reconcile before a new resize starts.
- Proxmox VE's storage-content API has no detached resize endpoint. A detached volume can reconcile an already satisfied size and can grow at initial allocation if room allows. An existing detached disk requiring a physical resize fails closed until attached. [Proxmox storage-content API source](https://github.com/proxmox/pve-storage/blob/master/src/PVE/API2/Storage/Content.pm)

## 2026-12-12 — Same-host block volume attachment (#664)

- `spec.vm_id` is PATCH-only and nullable. `volumes.desired_vm_id` is separate from observed `vm_id` and `scsi_slot`. Both resources must be placed and in the same project. A different host returns a move-required conflict. The provider rechecks placement under lock before using the Proxmox guard.
- Checkpoint the intended slot and detach intent before writing Proxmox config. Only advance observed state after confirming the current disk config. If Proxmox leaves an unused reference, remove it only for the exact, independently owned disk and verify the backing disk is still present. Conflicting disk config or unverifiable ownership stops reconciliation. VM deletion includes in-flight attachments in its preservation checks.
- A short SCSI serial identifies the disk in a supported Linux guest. The guarded QEMU guest agent installs a persistent udev rule and verifies `/dev/disk/by-id/nephos-vol-<id>`. The token needs `VM.GuestAgent.Unrestricted` scoped to the Nephos pool. Stopped guests can attach and detach disks. Alias installation waits for the guest to boot. Nested Proxmox verification is tracked in #666.

## 2026-12-11 — Real-host spikes R-01, R-02 and R-04 (issues #1, #2, #3)

Tae ran these on the two real hosts (called `node-1` and `node-2` here) with a hand-made EVPN test zone (MTU 1450), one VNet, and one test Virtual Machine on each host. Claude guided each step and recorded the results.

- **R-04 / AD-12, MTU 1450 confirmed (#3)**: a 1500-byte host-to-host ping passes. Guests get MTU 1450. A 1422-byte ping with "don't fragment" passes between hosts and to the internet. A 1423-byte ping is refused locally.
- **VXLAN offload must be off on the underlay interface (#3)**: with `tx-udp_tnl-segmentation` on, guest TCP from one host fell to about 6 Mbit/s with constant retransmits. The reverse direction ran at about 900 Mbit/s. Turning off `tx-udp_tnl-segmentation` and `tx-udp_tnl-csum-segmentation` on the underlay interface restored about 900 Mbit/s in both directions, with guest offloads on. Only one host showed the fault, but both hosts get the setting so they behave the same. The install guide now has this as a prerequisite.
- **R-02 / AD-05, SDN apply on real hosts (#2)**: a cluster-wide `PUT /cluster/sdn` took about 7 s across both hosts. Over 5 applies (adding and removing a VNet, and one with no change), a 0.2 s ping between the guests showed no loss, apart from one 5.0 s gap on the very first VNet add. Two later adds showed no gap, so that gap is a watch item, not a design change. The 3 s debounce stays.
- **R-01, egress and failover (#1)**: not hand-built on the real hosts (Tae's call). SNAT egress and keepalived failover are proven on the nested lab (#31, #270). The first real install checks failover in the install guide's Verify steps. The 1:1 NAT part moves to the lab test #732 (after v0.1.0).

## 2026-12-11 — Independent block disk ownership and reference checks (#659)

- The provider builds `VolumeOwner` from a verified nephos-ipam row with purpose `volume` and the same volume's reserved node and storage. It holds the reservation through task completion. The client rejects an owner VMID held by any guest, even outside the Nephos pool.
- **Read-only ISO-01/02 exception for freeing a block disk**: the client checks current and pending QEMU and LXC disk configuration on the storage node, including stopped guests and guests outside the Nephos pool. The scan stays private to the client and aborts deletion on an unreadable guest or a disk reference. Proxmox filters guest inventory by ACL, so freeing requires propagated `VM.Audit` on `/vms` for the token without per-guest ACL exclusions. Guest write permissions remain pool-scoped.
- The Nephos Proxmox token **must** have `VM.Audit` on `/vms` with propagation enabled and no `NoAccess` ACL on individual guests, because hidden guests cannot be scanned before disk deletion.

## 2026-12-10 — boot-storage room uses the last sample (issue #525, decided by Tae: option 1)

- **Best-effort storage check**: CAP-04 requires placement to check vCPUs and memory; the boot-storage check is an extra guard against the selected storage's last `used_bytes` sample, read under the storage row lock by `nephos-store` `hosts.rs` (#510). Disks cloned since that sample are not counted, so two placements between samples can overbook storage. This is accepted because storage is LVM-thin (STO-01), a new disk does not use its full size at once, and Proxmox warns when a thin pool fills. Rejected: provisioned-size accounting with an overcommit ratio, and per-disk reservations settled by later samples (see #525 and PR #512 reviews).

## 2026-12-10 — SDN apply impact on running traffic: measured, AD-05 confirmed (issue #356)

- **AD-05 (one batched SDN applier, 3 s debounce) — confirmed by measurement**: a cluster-wide `PUT /cluster/sdn` is the only way Proxmox makes staged SDN changes live, so the applier must batch — parallel applies would race (AD-05) — and what R-02 asked was what an apply costs traffic that is already running. Measured with `ci/lab/sdn-apply.sh` on the nested lab (run 48544717598, head `d090172`, 2026-12-10): three rounds of create-apply-delete-apply with a throwaway VNet, six applies in all — each 7 s after the create and 8 s after the delete, identical across the three rounds. Single-digit seconds, in line with the ~8 s the lab's full-setup applies took (runs 48527751760, 48529614629); the 3 s debounce neither adds to nor removes that cost, it only limits how often an apply happens.
- **A running container does not notice an apply**: 0.2 s pings from CT 10100 ran through all six applies. The cross-host leg (172.16.4.11) lost nothing — 580/580 received — and its longest gap between replies was 1.08 s; the egress leg (203.0.113.1) received 576 of 589, the 13 lost observed distributed 4+5+4 across the three rounds with no gap over 1.06 s (the pass criterion is gap-based; the inner leg had zero loss), longest gap 1.06 s. Worst gap over both legs 1.08 s against the 5 s limit (total run 126 s): the apply reloads the SDN configuration on both nodes while the established VXLAN/VRF forwarding of the existing VNet keeps flowing. Nested timing is not real-host timing (the issue's out-of-scope note): one short re-run during a real install stays the follow-up, not a blocker.
- **Measurement integrity (fix in #521 after review)**: a failed SDN apply now aborts the run instead of being recorded as a 0 s row — the function's exit used to die inside the command substitution, so a failed apply could pass falsely; run 48544717598 above is unaffected (no 0 s rows — all six applies succeeded).

## 2026-12-10 — A4 bulk-transfer limit raised to 120 s (issue #532, Tae: via orchestrator)

- **The lab's 50 MiB bulk assertion (`ci/lab/check-mtu.sh` assertion 4) gets a 120 s limit, up from 60 s, and the receiver's hard kill 150 s, up from 90 s**: on 2026-12-10 the same code path ran on six lab runs and produced 34 s, 46 s and 50 s passes interleaved with 73 s, 83 s and an 88 s+ receiver timeout — one head (48538674413) failed then passed on rerun — so the 60 s limit (set from #355's perf estimate) sits inside the runner-variance distribution and fails roughly half of runs, blocking PRs at the MTU step and keeping the nightly red. The 120 s limit keeps ≥38 % headroom over the worst observed 88 s; the receiver's hard kill must outlast the limit (150 > 120) or a slow-but-healthy path dies before the verdict. A blackholed or degraded path still fails at 150 s. What the assertion proves (50 MiB, byte count, cross-host) is unchanged.

## 2026-12-10 — VPC firewall defaults: VNet forward DROP + guest policy_in DROP (issue #373)

- **FW-01 defaults, the two-layer configuration (#373)**: every VPC gets its safe defaults (allow inside and outbound, deny inbound) from two Proxmox firewall layers, and nothing else: (1) the **VNet firewall** — `enable=1, policy_forward=DROP` plus forward rules accepting the VNet's own VPC range (an inside rule, source = dest = subnet, and an outbound rule, source = subnet) — this is the VPC firewall `pve-client`'s `set_vnet_firewall_options`/`ensure_vnet_firewall_rule` target; (2) the **guest firewall** — `enable=1, policy_in=DROP` plus one in rule accepting the guest's own VPC range — the same options `set_vm_firewall_options` sets on the qemu path. Established/related traffic and guest outbound need **no calls**: PVE firewalls are stateful (established-accept before policy) and `policy_out` defaults to ACCEPT. Between VPCs there is no rule at all — isolation is structural (separate zones/VRFs, no route; NET-05's first layer) with the firewalls as the second layer. Rule changes apply themselves (`pve-firewall` reload, FW-03; measured ≤ 10 s on the lab). The cluster firewall stays the installer's one-time decision (2026-12-05 above). The exact calls in order, per VNet/VM, and what is the same for every VPC are in [docs/firewall-reference.md](firewall-reference.md), proven by the six assertions of `ci/lab/check-firewall.sh` on the nested lab; this entry is updated with the observed behaviour as the lab runs land.

## 2026-12-09 — Adoption starts with an opt-in pool move (issue #67, decided by Tae: option 1)

- The admin moves the source VM into the Nephos pool in Proxmox. That move is the explicit opt-in required by ISO-03. Candidates are QEMU pool members without the Nephos management tag, including source VMIDs outside the Nephos allocation range. The existing pool-scoped token is sufficient (ISO-02).
- The adoption flow alone has an ISO-01 exception to read, copy and ultimately delete the opted-in source. Issue #637 implements candidate discovery through `PveClient::list_adoption_candidates`. It reads config and status only. Copy and confirmed deletion belong to later adoption work. The adopted copy gets a fresh Nephos-range VMID.

## 2026-12-09 — Egress design proven on the nested lab (issues #31, #270)

- **Egress design proven on the nested lab (#31, #270)**: VPC internet access works end to end on the nested two-node PVE cluster — a VRF default route behind a keepalived-managed shared egress address (VIP `198.51.100.10`, VRID 98, preemption), nftables SNAT to that address behind a guard blocking private ranges, and measured failover/failback of 2 s / 5 s (target ≤ 30 s). Two findings shaped the design: the guard must except the VPC's own subnet (the private-range block otherwise eats the SNAT replies coming back into the VPC — 172.16.4.0/24 ⊂ 172.16.0.0/12), and the SDN's exit-node steering follows the *SDN primary*, not the VRRP master, so the agent makes egress follow the VIP with a policy route installed on the master only (`ip rule pref 900 from <vpc-subnet> lookup <egress-table>` via keepalived `notify` scripts) and never touches PVE's BGP routes (`ip route replace` was observed to displace them). The exact commands per node in order, one why-line each, what Proxmox already does that the agent must not redo, and the failed-run lessons are in [docs/egress-reference.md](egress-reference.md). Proven by the four assertions of issue #270 twice in a row on the `pve-lab` workflow (runs 48335770740 and 48336788578).

## 2026-12-09 — nephos-node runs as root with pct-safe sandboxing (issue #237)

- **nephos-node runs as root (#200)**: `pct exec` for VPC gateways needs root; the unit keeps only sandbox options that `pct`/LXC tolerate (checked on the nested PVE). `User=root` stays; `AmbientCapabilities`, `CapabilityBoundingSet`, `RestrictNamespaces`, `PrivateDevices`, `ProtectSystem=strict` and `MemoryDenyWriteExecute` were removed. `RestrictAddressFamilies` and `NoNewPrivileges` are kept pending the nested-PVE smoke check (`ci/pve/check-node-unit.sh`); if either breaks a smoke command it is dropped and noted in the PR body.

## 2026-12-09 — VPC gateway keeps `.2`, VMs start at `.3` (issue #246)

- **VPC gateway (#35, decided by Tae)**: the gateway LXC has `.2` in every subnet of its VPC (VMs start at `.3`); it runs Proxmox's stock Debian 13 standard template (the host agent installs dnsmasq); it is placed on a host whose agent was seen in the last 5 minutes, not in maintenance, with the fewest gateways, and rebuilt elsewhere when that host goes away; size 1 vCPU and 2 GiB rootfs on the default storage class; memory is the admin setting `network.gateway_memory_mib` (default 128 MiB), stored per gateway and counted against host memory only, not vCPU and not project quota (Tae, 2026-12-09).

## 2026-12-09 — CA stored encrypted in `secrets` (issue #235)

- **Agent mTLS (#198)**: `nephos` terminates agent mutual TLS on its own listener; the panel CA key lives in the encrypted `secrets` table (`agent_ca` row); agent client certs last 1 year, renewal = admin reset + re-enrol.

## 2026-12-09 — deleting a kind with no provider removes the row (issue #240)

- **Delete without a provider removes the row**: an unregistered kind has no external state the engine knows about, so a delete commits the row removal and finishes the operation as `succeeded` with the step message `no provider for kind <kind>: nothing to clean up`, in the same transaction as the normal delete `Done` path. Reconcile (not delete) of an unregistered kind keeps failing with `ProviderNotRegistered`.

## 2026-12-09 — no empty-config guard on the agent (issue #199)

- **No empty-config guard**: an empty config is valid (the last VPC removed is an empty config); the panel is the source of truth, and the agent keeps its last config on any fetch error. It never treats an empty config as "delete everything".

## 2026-12-08 — VPC and subnet spec stores (issue #188, decided by Tae: option A)

- **The API allocates, the provider realizes**: on create, the spec store allocates inside the create transaction through `nephos-ipam` and writes the full row. A VPC gets a derived `sdn_zone` and a `vrf_vni` from the window 1000..5095 (excluding VNIs held by subnets). A subnet gets its `cidr`, `vni` and `vnet_id` (`cidr` and `vni` may be chosen, else picked). A rolled-back create frees everything with it. The providers adopt the row and only touch Proxmox; only the project's default VPC still allocates in the provider.
- **Changes after create**: `cidr` and `vni` are immutable; only `snat` (internet access) can be patched on a subnet.
- **Races**: two creates racing for the same VNI, zone, CIDR or VNet id are stopped by the unique/exclude constraints; the loser answers 422 with a "try again" hint.

## 2026-12-08 — console URLs follow the service (issue #178, decided by Tae)

- **Rule**: a service page lives at `/<service>/<page>` (`/networking/vpc`, `/storage/block-volumes`, `/compute/virtual-machines`), matching the sidebar groups. Project-level pages (`/members`, `/settings`, `/admin`) stay flat.
- **Old URLs**: the flat paths (`/vpc-networks`, `/images`, ...) redirect permanently to the new ones in `web/next.config.ts`.

## 2026-12-08 — reconciler adopts the API operation (issue #164)

- **Adopt, don't create**: a reconcile job's `operation_id` is the operation the reconciler runs, records steps on and finishes. Without one it reuses the resource's open `reconcile` operation or creates one. A job carries only the newest operation, so older open operations of the resource whose generation the run applied finish with the same status; a delete cancels the rest.
- **Retry safety**: each step commits in one transaction with the resource's conditions, so a re-run resumes at `max(seq)+1` and never repeats a step. `Wait` queues a job (`reconcile:wait:{resource}:{operation}:{seq}`) that carries the operation.
- **No lost write**: the worker ends a job with `Queue::settle`, which keeps it (due now, fresh retry budget) when its `operation_id` changed or the resource's generation moved past the applied one while it ran. A write on a queued job also resets `run_after` and `attempts`. The SQL lives in `nephos_engine::reconcile::request_reconcile`, which the API calls.

## 2026-12-08 — creating a VM: untagged first, then tagged (issue #160, decided by Tae)

- **Decision**: `PveClient::create_vm` creates the VM in the Nephos pool **without tags**, with a create token in its description; then `finish_untagged_create` adds the Nephos tag. Why: setting `tags` at create needs `VM.Config.Options` on `/vms/<id>`, which a pool-scoped ACL cannot grant before the VM is in the pool (proved on the nested Proxmox: the create task fails with 403 only because of `tags`). Widening the ACL would weaken ISO-02.
- **Intent first**: the caller records the VMID and a random create token in its database *before* asking Proxmox (for image templates: `image_builds.template_vmid` and `template_create_token`; `template_created_at` stays null until the VM is tagged).
- **Narrow recovery, separate from `find_vm`** (which still refuses every untagged VM): `finish_untagged_create(vmid, token)` tags only if all five hold: VMID in the Nephos range; the VM is a member of the Nephos pool; it has no tags at all (or already the Nephos tag: then it is a no-op); the database says the create is open for that VMID (the caller only passes the token while it is); the description token equals the database token. The token must be a canonical UUID and the description exactly one `nephos-create-token=<uuid>` line. A VM with a Proxmox `lock` (create task still running) is not tagged (retryable `Error::Locked`). Any other mismatch is a guard error and nothing is changed. Nothing is ever deleted automatically. This is the only exception to the ISO-01 rule that a mutation needs the tag.
- **Older rows**: an image build whose template VM already exists tagged (no token recorded) is marked done without a token check.
- **Who is affected**: every future caller of `create_vm` (the image template flow today) follows the same sequence: record token, create, wait, finish, mark done.

## 2026-12-08 — where a kind's spec is written (issue #21, decided by Tae)

- **Option 1**: the API crate defines the object-safe `KindSpecStore` trait (validate, insert, update, read of the kind's subtype row) and registers one per kind on `AppState`. The generic routes own the `resources` row, generation bump, operation and reconcile job. Each provider crate adds one implementation; a kind without one answers 501 on create and spec change.
- **Follow-ups**: Quota checks in `validate` run before the transaction, so providers re-check hard limits in `insert`.

## 2026-12-07 — default shape invariants (issue #43, PR #151)

- **Exactly one default shape**: the store now enforces the invariant the API already advertised — a second default cannot be created or set (409 `DefaultShapeAlreadySet`), and the last default cannot be cleared or deleted (400 `DefaultShapeRequired`). VM-02 says admins "choose the default shape" (singular); the database enforces at most one, the store now enforces at least one.
- **Flex is never the default**: `n1.flex` has no preset vCPU/memory, so it cannot fill the size fields on Create VM. Creating or patching it with `is_default: true`, or `POST /api/admin/shapes/default` on it, is rejected with 400 (`FlexCannotBeDefault`).
- Both guards live in one place, `nephos-store::shapes`; change them there if the behaviour is revisited.

## 2026-12-06 — crates grouped into folders (issue #103, decided by Tae)

- **Layout**: `crates/` is grouped by role — `core/` (nephos-core, nephos-proto), `platform/` (nephos-store, nephos-api, nephos-engine, nephos-ipam, nephos-sched), `providers/` (nephos-prov-*), `clients/` (pve-client, cf-client, ts-client), `bin/` (nephos, nephos-node). Crate names and all contracts stay the same; only paths move.
- **Timing**: done in one PR, after the in-flight PRs merge, so no open branch has to rebase over the renames.

## 2026-12-06 — Proxmox token: read-only Sys.Audit on / (issue #11, decided by Tae)

- **Exception to ISO-02**: the Nephos API token may hold read-only `Sys.Audit` on `/`. It is needed because PVE 9.3 answers `GET /version` only with it. The token has no write privilege outside pool `nephos`; every change still goes through the `pve-client` guards.

## 2026-12-06 — SDN and firewall ownership (issue #24, decided by Tae)

- **Ownership rule**: `pve-client` touches only SDN zones and VNets whose ID starts with `nx` (6 free characters of Proxmox's 8), security groups starting with `ng` (architecture), IP sets starting with `nx`, and firewall rules whose comment is `nephos:<id>`. Checked before any request, listings drop everything else, and existing objects are re-read before a change (zone must be `evpn`, VNet must sit in an owned zone, also for subnet calls). The prefixes are fixed constants, not configuration.
- **Cluster firewall**: "as needed". `pve-client` can read the cluster firewall options and only switch the firewall **on** (`enable_cluster_firewall`); there is no way to switch it off, and policies and other cluster options are not exposed. Widen it later only when a feature needs it. The engine/installer decides when to call it, because it also turns on every node's host firewall.

## 2026-12-06 — colours

- **Palette**: follow the hi-fi design (Foundations and Dark theme pages). Interactive accent is `#3D4FE0` (dark `#8C9BFF`), not `#3b82f6`; neutrals, surfaces, borders and status colours are the hi-fi values. Only the light warning foreground is darkened (`#7A5A00`, the drawing's `#F1C21B` fails AA). The logo gradient stays out of the interface.

## 2026-12-06 — default CPU type is admin-settable

- **Default VM CPU type**: `x86-64-v3` remains the fallback, but the admin can change the default via the `compute.default_cpu_type` setting (`settings` table, key → JSON). VM creation reads the setting and falls back to `x86-64-v3` when unset (VM-11). The per-VM `host` CPU override is unchanged: `host` passes the real CPU through and pins the VM to matching hosts.

## 2026-12-06 — development setup

- **Positioning**: Nephos is an *on-premise cloud* on Proxmox (was "private cloud"), built primarily for home labs.
- **Commits**: Conventional Commits 1.0.0, enforced on PR titles by the required `pr-title` check; squash commits take the PR title and description.
- **Why Rust**: resource efficiency; every megabyte must justify its existence on home-lab hosts.

- **Repository**: one public monorepo `suppakorn-tae/nephos`, public from day 1. Home-lab deployment values stay out of it (later a private deploy repo).
- **Licence**: PolyForm Shield 1.0.0 (source-available, not OSI open source).
- **Docs in repo**: Markdown generated from the LaTeX; LaTeX on Tae's Mac stays the formal copy. Home-lab specifics stay out of this public repo (no network proposal, no PDFs); docs use example values (`node-1`, `example.com`).
- **Scope**: phases 1–4 of the requirements. Golden images (ADD-07), object storage and functions are out.
- **Coordination**: GitHub Project "Nephos" (board), one issue = one PR = one agent, milestones = phases.
- **Branch rules**: `main` accepts changes only through PRs with green `ci-ok` and `hotspot-gate`; no bypass, no force pushes, no required up-to-date branch (agents rebase when they conflict).
- **Hotspot reviewer**: may be a reviewer agent spawned by the author, if it starts without the author's context.
- **Merging**: normal PRs squash-merge on green CI (auto-merge). Hotspot PRs (contracts: schema, OpenAPI, agent protocol, core types/Provider trait, engine, IPAM, Proxmox guards, host agent, auth/secrets, build/CI) also need a review by a different agent (`review:passed`), enforced by `hotspot-gate`.
- **Phase order**: later-phase work may start when it is independent; each issue lists its blockers.
- **Proxmox tests**: nested Proxmox VE 9 inside GitHub-hosted runners (KVM), no self-hosted runner (public repo: fork PRs must never reach the lab). Real-cluster checks by hand before releases.
- **Spikes R-01 / R-02** on node-1/node-2: run by Claude with Tae's OK at each step, not by coding agents.
- **UI base**: React Aria Components + Tailwind; pnpm.
- **Agent protocol crate**: `nephos-proto` added to the architecture's crate list.
- **Database**: design v0.1 accepted as the baseline; `0001_init.sql` generated from it and checked by loading it into PostgreSQL.
- **Address map visibility (lead decision, Tae can override)**: `GET /api/address-map` shows project and subnet names of a used /24 only to members of that project and to admins; other signed-in users see the /24 as "used" without names. The range must equal the configured `network.vpc_range`.
- **Engine: a run that already ended in an error is not run again.** When the job's operation (or, for a job without one, the resource's latest `reconcile` operation) has `failed` at the resource's current generation and the resource is in `error`, the engine answers `Errored` without calling the provider (#171, review agreed this is not too strict). It is what makes a crash between the error commit and `settle` safe (ARC-03). Recovery needs a new write (new operation or generation) or a future retry endpoint.
- **Engine: a delete job that dead-letters leaves the resource in `deleting`.** When a delete job runs out of retries or is dead-lettered by the reaper, its operation fails but `deleting_at` stays set and no job remains. A retry needs a new delete request.
- **VM spec store (#177)**: the `nephos` binary registers `VmSpecStore` (in `nephos-api`, `resources/vm.rs`). Create takes a full spec (defaults for cpu_type, password_login, package_upgrade, serial_console, desired_power); PATCH merges the sent fields over the stored spec, so `{"spec":{"desired_power":"stopped"}}` is enough. Validation is `VmProvider::validate_spec` (no Proxmox client needed); a power-only change skips the world checks so a later-removed image cannot block stop/start. Image, subnet, storage class and pinned host cannot change after create; the boot disk cannot shrink. The API allocates the VMID and derives the MAC on create. `vpc` and `subnet` got their stores later (#188, see above).
- **Create VM form APIs (#191)**: the VM spec gets create-only login fields: `ssh_key_ids` (the caller's saved keys), `ssh_public_keys` (pasted or generated public keys), `member_key_user_ids` (project members whose profile keys are added, KEY-01/03) and `password` (needs `password_login: true`, 8-128 characters). The API copies the keys into `vm_ssh_keys` and keeps only a SHA-512 crypt hash of the password in `virtual_machines.password_hash` (migration 0007), so the cloud-init step can be retried; the provider sends it as `cipassword` and the key list as `sshkeys` (one per line, URL-encoded, as Proxmox expects). The password is never stored, logged or returned. A generated password is made by the client and sent as `password` (shown once, KEY-04). A VM with no key and no password is still accepted. `pinned_host_id` is admin-only (403 otherwise) until #190 decides which role may pin; `GET /api/hosts` is admin-only to match. New read routes: `GET /api/shapes`, `GET /api/storage-classes` (default marked), `GET /api/projects/{id}/subnets` (with VPC name and CIDR; the generic `GET /api/projects/{id}/subnet` lists names only). Image families carry `logo` (the distro key) and builds carry `limitations` (notes for basic builds, IMG-09).
- **Gateway move takes a new VMID (#423, Tae: option A)**: when placement moves a gateway to another host, it gets a fresh VMID; the old VMID and node are kept in vpc_gateways.stale_ct_vmid / stale_node until the old container is removed (once its host is healthy again) and the VMID released. A gateway delete waits while the old host is unhealthy, so a VMID is never reused while a dead node may still hold it.
- **Capacity limits (Tae, 2026-12-09)**: per host a Nephos CPU thread limit (default all threads, placement only; pinning cores to Nephos VMs is later because of live migration and NUMA risks), a Nephos memory limit replacing the memory reserve (default memory − 4 GiB; a host too small for that is "micro scale" and must be set by hand), a disk limit per storage (a host can have several), and optional cluster totals for threads, memory and disk. Everything Nephos creates counts inside them (CAP-11), with a per-VM memory overhead setting (default 64 MiB).
- **Updates wizard (Tae, 2026-12-09)**: the panel updates itself through an updater service in the Compose stack (option A; it holds the Docker socket, the panel does not); agents get the new binary from the panel over mTLS (option A, hosts need no internet); releases are signed with minisign; gateway rebuild is a wizard step that can be skipped. Order: agents before the panel (protocol rule: an agent refuses a config from a newer minor).
- **Gateway last subnet and host-config bump (#427, Tae: option 1)**: a gateway records `vpc_gateways.config_bump_pending` before it asks Proxmox to change the container's legs, and clears it in the transaction that bumps the host config, so a worker that dies after Proxmox accepts the change still bumps on the next run. When the last subnet is removed, Proxmox can leave the removal of live interfaces pending, so the owned gateway container is stopped on its assigned node (the removals then apply) and stays stopped until a subnet is available again, when the start step brings it back.

### Adoption copy provenance (2026-12-11)

A full clone carries `nephos-adoption:<adoption id>` in its description. Immediately after the matching clone task succeeds, the provider observes the destination's SMBIOS UUID and `vmgenid` using `current=1` and persists both on the adoption row before finalization. A clone of that copy can inherit its description, but Proxmox regenerates both identifiers. Finalization checks the task, VMID range and pool, exact marker, and both recorded identifiers on a fresh current config read. It merges the management tag and removes the marker in one digest-guarded update. Missing proof or any mismatch fails closed, including a missing marker on a retry after a completed update.

### Adoption source retirement (2026-12-11)

Confirmed adoption retires only the recorded source. Before each shutdown, stop, or delete, the client reads fresh Nephos pool membership and current guest configs. It checks the untagged source's recorded SMBIOS UUID and digest, both identity fields on the managed copy, and refuses ambiguous or locked guests. Delete also requires the source to be stopped. Proxmox scopes unreferenced image cleanup to the source VMID.

The orchestrator accepted the remaining race between these reads and the write. The Proxmox power and delete calls do not accept the recorded source identity as a condition, so these checks cannot prevent a concurrent out-of-band replacement, move, or change in that interval. The caller checkpoints each task and verifies successful deletion before publishing the copy. Absence from the pool alone is insufficient.

### Adoption copy preparation (#650)

- Admission records the source identity as `<SMBIOS UUID>:<current config digest>`. Missing or malformed identities block preparation.
- If clone delivery is uncertain and no UPID was recorded, preparation stops at the submission checkpoint. It cannot prove task provenance from a VMID, name or marker alone.
- Preparation refuses host-bound devices and storage volumes whose full clones cannot be verified. It leaves the primary NIC on the destination VNet with the link down and clears inherited cloud-init IP overrides. The administrator must verify guest DHCP before connecting it, since a stopped copy does not expose its in-guest settings.

### Adoption confirm and rollback (#651)

- Prepare keeps the adoption marker until a committed confirm decision. Confirm finalizes the copy, stops the verified source, and waits for its verified deletion before publishing. The cloned disks retain the guest's Tailscale identity and existing database links stay in place. The finish step has no verified Tailscale device ID for creating a new link, so it performs no enrollment or name-based linking.
- A committed submission checkpoint precedes each finalize, stop, or delete call. The provider resumes a recorded task and skips completed finalization. If delivery is uncertain and no result was recorded, it leaves the adoption fenced for inspection. A definitive local guard refusal leaves the step available for retry.
- Rollback waits for an in-flight clone. A cloned destination requires its recorded SMBIOS UUID and VM generation ID, the adoption marker, and a stopped, unlocked guest. Missing identity or failed clone tasks leave the reservations fenced for inspection. After successful copy cleanup and a cluster-wide vacancy check, one transaction removes the pending VM and address, releases the VMID, refreshes the gateway DHCP config, and keeps a terminal `rolled_back` row as a retry receipt.

## 2026-12-11 — Data disks on Virtual Machine deletion (#663)

Independent block disks use their own reserved volume VMID. Proxmox QEMU destroy and `try_deallocate_drive` only free disks owned by the guest VMID. The guarded detach may leave one `unusedN` reference on the guest being destroyed. Nephos leaves that entry for Proxmox and checks the exact backing disk in storage after the destroy task. #666 must prove the owner rule on nested Proxmox VE.

The volume provider clears the attachment and keeps the disk, resource and volume VMID by default. An explicit `delete_with_vm` queues a normal volume delete after verification. A missing disk sets the volume to Error, retains its reservation and emits an error log.

### Leased adoption dispatch (#652)

- Admission queues `adoption_prepare`, `adoption_confirm` or `adoption_rollback` on the pending VM's reconcile job. Only a leased job whose operation matches the committed decision and stage can call the adoption provider. The cluster read-only gate pauses every provider step. Other VM jobs cannot reconcile or delete a copy while the adoption is unresolved, and project teardown waits to preserve its destination network. A legacy rolled-back row still linked to a VM stays fenced because successful cleanup removes that link.
- A failed preparation keeps the reservations fenced and records the failure on the operation. A failed confirm or rollback keeps its decision and checkpoints for inspection. Publication or release commits with operation success because rollback removes the pending VM and its leased job.

### Admin adoption admission (#654)

- Admission requires an administrator's browser session. Writes also check browser origins with the existing console origin rule, including the empty-body decision routes. It accepts only a fresh pool candidate with a verifiable identity, configured CPU and memory, and an inventoried storage class shared by its data disks. The pending row conservatively charges the rounded sum of those disks against quota because discovery supplies no boot order. The worker still verifies devices and reserves the DHCP address with the gateway update before cloning.
- The sole decision operation uses the adoption UUID as its ID. A same-decision retry reads that receipt even during a Proxmox outage and after rollback clears the VM reference. A conflicting decision or a legacy decision without a receipt is refused.
- Ordinary image-based reconciliation cannot safely apply spec writes to an image-less copy. The API refuses those writes after confirmation and the provider bypasses image provisioning and create-failure cleanup until an adopted VM lifecycle is implemented.

- **VPC tunnel zone selection (#710):** the schema has no per-project default zone. Until one exists, use the global default only when the project has no zone limits or explicitly allows it; otherwise select no connection. Incomplete tunnel state fails closed, and replacing a different tunnel requires an explicit clear to avoid losing its remote identity.

### Gateway cloudflared package (#714)

Gateway reconciliation installs Cloudflare's pinned 2025.11.1 amd64 Debian package from the host, after verifying its built-in SHA-256. This follows the x86_64 node deployment; unsupported guest architectures, download failures, and checksum mismatches fail reconciliation rather than accepting another package. A gateway already reporting the exact installed package version needs no download. Installation does not configure or start a tunnel; #715 owns that lifecycle.

- Tailscale node specs use `node_type` with exactly one matching `vm_id` or `vpc_id`; targets are immutable. The project connection takes precedence over the global connection; absent connections and unavailable or deleting targets are refused. Provisioning remains a separate provider issue (#737).

### One-time Tailscale enrollment for Virtual Machines (#738, #739)

- `POST /api/projects/{id}/vm` accepts an opt-in `spec.tailscale: true`. This atomically queues a machine `tsnode` child using the existing spec store and its project/global connection selection. An omitted or false value leaves Tailscale off. For an existing Virtual Machine, submit a machine `tsnode` directly.
- Stage the repository's [tailscale-vendor.yaml](../crates/providers/nephos-prov-vm/src/tailscale-vendor.yaml) as `snippets/tailscale-vendor.yaml` on PVE storage named `nephos-snippets`, available on every eligible VM host. The Proxmox API does not support uploading snippets. Nephos checks that the snippet is visible and preserves generated user, network and metadata. A missing snippet or conflicting custom cloud-init stops opt-in VM provisioning. The Proxmox token needs VM guest-agent audit and exec permissions on the Nephos pool and read access to the snippets storage. Supported Linux guests need outbound HTTPS for installation and Tailscale.
- Cloud-init only installs the package. After guest-agent ping and installation, Nephos sends a preauthorized, tagged, single-use key (one hour maximum) as exec stdin. Tailscale SSH and DNS takeover stay disabled. A guest that never answers remains pending with the reason in resource status and uses no key.
- The connection's tag and a hostname derived from the node UUID identify the device. The `ts_hostname` column first checkpoints a unique key attempt description. If creation is uncertain, the provider keeps the checkpoint, finds the key by description, and checkpoints its ID before revoking it. The provider can mint a replacement after revocation is confirmed. An empty key list leaves the attempt pending. The column holds the device hostname once dispatch can proceed. If exec may have reached the guest, retries only look for the device. An unconfirmed dispatch remains pending, and an exec failure with a known exit code surfaces an error. A conflicting hostname or existing guest identity stops enrollment. Removal of a potentially enrolled node requires the TS-04 follow-up.

- **Gateway tunnel config (#713):** a missing secret store, incomplete tunnel state, decryption failure, empty token, or non-UTF-8 token fails the config request closed; no token or underlying secret error is logged. A VPC without a tunnel omits the optional field.

- **VPC tunnel reconciliation (#711):** use the existing #710 global-default allowed-zone selection; there is no project default in the current schema. Serialize provisioning per VPC with a transaction advisory lock, adopt the stable name on retry, and fail closed if stored tunnel ownership conflicts with the selected connection or credentials are unavailable. A missing connection is recorded as skipped and checked again on a later reconcile.

- **Route reconciliation safety (#744)**: serialize ingress replacement per VPC. A route waits for a complete tunnel and all active Virtual Machine addresses; incomplete tunnel state, a zone on another Cloudflare connection, or a publish attempt with a conflicting CNAME fails closed. Publication adopts only a proxied CNAME pointing to this tunnel with the exact `nephos-route:<route id>` comment. Unpublish always removes the ingress entry and deletes DNS only when the comment matches the route.

### VPC tunnel deletion: DNS ownership and incomplete information

Delete only CNAMEs marked `nephos` whose target matches the stored tunnel, in the project’s currently allowed zones on its stored connection. Missing pagination, credentials, or incomplete tunnel state fails closed and leaves the stored tunnel intact for retry. Zone permissions must retain access to previously created records until cleanup.

### Pseudo-public IP resources (#733)

- Tae approved option 2. The IPAM allocator shares its picker between the pool and caller-owned connection entry points, so the API reserves an address in the same transaction as the new resource.
- Create requires an explicit enabled pool. The project quota counts detached addresses and addresses pending deletion until the worker removes their records. The project owns the IP directly. PATCH accepts only a same-project Virtual Machine ID or null, and refuses unavailable targets. DELETE uses the generic worker path and the subtype's foreign key cascade to release the address.
- Create and PATCH persist desired database state through the generic resource API. Until the follow-up provider registers kind `ip`, the worker reports that it cannot reconcile those operations. ARP checks and NAT publication belong to that provider.
- **Project Public IPs console (#736):** Pool discovery remains admin-only. Project members without discovery access must supply the UUID of an enabled pool from an administrator. The console never chooses a pool automatically. It shows desired attachment and the resource phase, queues releases only for detached IPs, and leaves attachment controls unavailable when the API omits attachment data.

- #760: Project loading fails closed to an empty project list if the API is unavailable or the session has expired; an unavailable saved project falls back to the first visible project. Volume attachment displays the desired Virtual Machine from the API, and conflicting actions are disabled while the volume is not ready. The volume API does not expose observed attachment separately.

### Project usage versus quota (#769)

The Projects page shows quota for the selected project. A capped metric is near
its limit at 85% or higher, at its limit when usage equals the cap (including
zero), and over its limit when usage exceeds the cap. Only a successful usage
response with an absent quota or a null cap shows Unlimited. The project usage
read follows existing project access: non-members, missing projects and deleting
projects return 404. Pseudo-public IPs count toward usage until their allocation
is released, matching admission.

### Gateway tunnel service (#715)

The gateway stops cloudflared before replacing its token, then starts it after the
0600 file and unit are installed. A failed update leaves the service stopped and
is retried on the next config cycle. Service command failures are reported without
container stderr so credentials cannot enter agent logs.

### Route ingress repair safety (#745)

Rebuild replaces the complete ingress of the VPC's Cloudflare tunnel, including foreign rules, only after the stored tunnel ID matches its VPC ownership name. Missing or inconsistent identity, unreadable configuration, or an unavailable route address prevents a write. A per-VPC advisory lock serializes Nephos route snapshots and writes; external Cloudflare edits do not take this lock.

### Node state permissions (#854)

Startup fails if the state directory or private files cannot be secured, or if a private file is not a regular file. Private files include the saved desired config, client identity, and rendered gateway snapshot, which serializes the tunnel token. Startup restricts their existing temporary copies, and writes replace those copies before storing secret bytes. The remaining rendered sections and keepalived configuration carry no credentials and keep their existing modes.

### Public Endpoints UI (#747)

Leave the optional hostname blank to let the route API choose the default `<app>-<project>.<apps-domain>` hostname and zone. The API checks zone eligibility and hostname conflicts on create. The dialog displays any refusal inline and preserves the user's input. A project zone picker and preflight are deferred by the issue decision.

## 2026-12-12 — Tailscale subnet router enrollment (#740)

The assigned gateway’s mTLS config pull checks the tailnet for the resource-derived hostname and configured tag before creating a one-time, pre-authorized key with a one-hour maximum lifetime. PostgreSQL stores the node-scoped attempt marker. The worker confirms revocation before allowing a retry after an ambiguous create. The API holds the credential in memory for repeat pulls on the same process and placement until the device is recorded or the key expires. The agent passes it to Tailscale in a 0600 file and removes the file after joining. If an API restart loses a dispatched key before the gateway receives it, or if the handoff expires, operator recovery is required before issuing a replacement. The agent updates the verified device's advertised routes from the current VPC subnet list. Route approval follows the tailnet policy.

The stock Debian gateway currently provisions dnsmasq and cloudflared. Enable Tailscale for gateways with a running `tailscaled` and access to `/dev/net/tun` in the container. Gateway reconciliation fails with a prerequisite error when either is absent. The agent enables IPv4 forwarding in that container. Device and route teardown is tracked by #741.

### Tailscale node key tracking on removal (#741)

Machine and network enrollment use the same per-attempt key marker. Recovery compares the checkpoint and marker before updating a reservation. The marker survives handoff so removal can find and revoke a dispatched but unused key. Removal also recognizes the earlier node-scoped description when `node_scoped_key` is set. For older checkpoints with neither form of ownership evidence, an operator must resolve the key before removal.

### Existing Tailscale identities (#742)

- A machine spec may supply exactly one existing device ID or hostname. Exact, unambiguous tailnet discovery, the connection tag, and an address are required; the existing unique device constraint prevents concurrent links. Missing or ambiguous evidence fails closed. Linked devices are never deleted or re-enrolled by Nephos, and their selector remains in the immutable spec.

## Snapshot restore (#754)

The restore endpoint queues a new Virtual Machine in the source project. Admission reserves quota using the source's current VM spec, a new VMID, and a DHCP address in the source subnet in one transaction. The worker full-clones the named snapshot on the source host, configures the copy's Nephos identity and DHCP settings, and leaves it stopped. Guest disk contents, including guest-side credentials and any manually configured network settings, are copied from the snapshot.

Restore requires an image-backed source with a managed boot disk and standard cloud-init, and checks the historical configuration against the reservation. It refuses snapshots with extra disks, NICs, host devices, custom cloud-init, automatic boot, or a boot-disk size different from the reservation. These copies would need additional storage accounting, device ownership, or guest configuration rules. The reservation is released after a definitive failure if Proxmox confirms the VMID is free. A clone that may still be running or whose ownership cannot be confirmed keeps the VMID reserved.

A snapshot queued for restore cannot be deleted through Nephos until the clone finishes. The worker looks up the destination by VMID before sending a clone and accepts an existing VM only with its own resource marker, Nephos pool, and tag. Proxmox adds the clone to the pool after copying the disks, so the worker checks cluster-wide occupancy while the clone is outside the pool. [Proxmox QEMU clone implementation](https://git.proxmox.com/?p=qemu-server.git;a=blob;f=src/PVE/API2/Qemu.pm)

The worker records submission before calling Proxmox and never submits that restore again. It searches two minutes of tasks from its token and matches the destination in the clone log because Proxmox indexes clone tasks by source VMID. If no task appears in that window and no source task is active, it fails the restore. The worker releases the reservation only after checking VMID vacancy and finishing guarded cleanup of stray clone disks on the reserved storage. Cleanup uses the existing disk reference checks across all nodes because the restore storage can be shared. [Proxmox node task API](https://git.proxmox.com/?p=pve-manager.git;a=blob;f=PVE/API2/Tasks.pm)

### Per-Virtual Machine backup schedules (#758)

The VM spec accepts `backup_schedule` as `null` (off, the default) or an object
with `time` (HH:MM in the Proxmox nodes' time zone), optional `weekday`
(`mon` through `sun`, otherwise daily), and a positive `keep` count. The worker
checks schedules each minute. Adopted VMs remain subject to the existing VM spec
edit restriction. The Nephos pool job must name a backup storage.
The per-VM job inherits that destination. If it changes, archives left on the
previous storage are retained for the operator.

The per-VM job uses `keep-all=1` to preserve manual backups. Nephos counts only
archives for that VMID whose complete notes are exactly `nephos-vm-<resource UUID>`
when deleting, and preserves protected archives. The pool job applies its own
retention independently. The Proxmox token needs cluster `Sys.Audit` and
`Sys.Modify`, `Datastore.Allocate` on the backup storage for job writes, and
`VM.Backup` and `Datastore.AllocateSpace` for archive deletion.

Clearing the schedule or deleting the VM removes the marked job and preserves
its existing archives. VM deletion omits Proxmox's broad purge option because
that option also edits hand-made backup jobs. Proxmox requires manually configured
HA or replication references to be removed before the VM can be deleted.

## Snapshot section (#761)

The snapshot list exposes recorded snapshots without a task status. The section polls it while a write is pending and follows the returned operation ID for restore. A timeout, a lost write response, or a restore without an operation ID keeps the list polling and leaves snapshot actions disabled for that visit because the list cannot establish the write's outcome.

## Security groups console (#727)

The console uses the generic project resource routes and submits ordered rules
from the security group spec. Main contains the spec store and generic routes.
Proxmox firewall programming belongs to #724. Until that
lands, the console surfaces API write errors and blocks edits and deletion
when the detail response lacks a readable rule set. A 202 response confirms
that a change was requested. The resource phase shows reconciliation progress.

### Security group peer reconciliation (#877)

The prerequisite registered a no-op `secgroup` provider. It deferred API
intake to #724, which implements firewall reconciliation.

For #724, resolve group peers from a complete snapshot of live groups in the
rule owner's project and the current IPv4 addresses of their attached member
VMs. Each reference uses the same IP set keyed by the peer group ID. Replace
the set contents with the deduplicated snapshot so adds, removals, and address
changes converge on retry. A live group with no addresses keeps its references
and matches no addresses. Membership changes leave CIDR peers and rules with
both peer columns null alone.

An unavailable peer group, including one marked for deletion, removes its
referencing firewall rules before its IP set is removed. This matches the
`peer_group_id` foreign key's `ON DELETE CASCADE` and prevents a stale rule from
becoming unrestricted. Reconcile affected rule owners before finalizing deletion
while reverse references are still available. Retry a failed snapshot read and
reserve removal for absence confirmed by a successful read.

### Security group firewall implementation (#724)

The provider uses the stored `ng` identity and reads the subtype rule rows
directly so a peer deletion's foreign-key cascade is authoritative. Rule
markers use direction and position because the spec store replaces rule row
IDs on edit. New Proxmox rules go at the front, so the provider keeps an
ordered suffix and prepends any missing prefix in reverse order.

A peer set uses `nxsg` and the same 16 hex digits as the peer's group name.
It contains only IPv4 private addresses of live member VMs in the same
project. The worker refreshes referenced sets every five seconds, subject
to cluster quorum, so membership changes can take effect independently of
rule edits. Firewall writes for security groups share a PostgreSQL advisory
lock. Group deletion checks the current firewall rules of other groups in
the project before removing the peer set. This also covers a reverse
reference already removed from the desired rules by a concurrent edit.
An unreadable snapshot defers firewall writes. A rule without a Nephos
marker blocks rule reconciliation or peer cleanup that would require
modifying it.

## 2026-12-13 — Panel delivery of the agent-managed VPC firewall (#722)

Tae selected stock Proxmox support on #722. The panel delivers the ordered stored rules through the #886 protocol 1.1 snapshot. The node's existing renderer applies the VPC defaults and atomically replaces its table as specified in [the firewall reference](firewall-reference.md#agent-managed-vpc-enforcement-876).

The VPC provider currently creates unrestricted EVPN zones. Every enrolled cluster host can forward VPC traffic, so both exits and the other hosts receive all allocated subnets and each zone's VRF and VNet names. Allocations enter the snapshot before SDN apply and remain through SDN teardown until released. The last subnet removal sends an explicit empty snapshot. Rule and placement changes advance receiving hosts' desired revisions in the same database transaction. Identical lists and comment-only changes keep the existing enforcement revision.

A host receives protocol 1.0 until its authenticated report advertises protocol 1.1. The first 1.1 snapshot has a fresh revision, and a host has converged when it supports 1.1 and reports that revision as applied. Upgrade every forwarding host before relying on VPC policy across the cluster. Legacy configurations leave the agent-managed table in place. An invalid snapshot is withheld so the agent retains the last applied table.

## 2026-12-13 — Security build evidence feed (#879)

On the worker, set `NEPHOS_IMAGE_NODE` to a Proxmox node and `NEPHOS_IMAGE_STORAGE` to shared storage with `import` and `images` content. For example, use `node-1` and `example-image-store`. Set `image.security_evidence_url` through `PUT /api/admin/settings/image.security_evidence_url` with a JSON body of `{"value":"https://example.com/security-builds.json"}`. A null value disables the pulls. The worker reads the setting on each daily pass and logs the reason when it cannot obtain evidence.

Publish a version 1 JSON snapshot from a trusted HTTPS endpoint. Each release record matches the configured image source's name, distro, and release. Include the distro's recorded advisory JSON and candidate builds with their upstream serials, HTTPS image URLs, formats, SHA-256 digests and inline package manifests. The publisher must pair each manifest and checksum with the exact image, including its architecture. An Ubuntu example follows.

```json
{
  "version": 1,
  "releases": [{
    "source": "example-ubuntu",
    "distro": "ubuntu",
    "release": "24.04",
    "advisories": [],
    "builds": [{
      "serial": "20261210",
      "url": "https://example.com/ubuntu-20261210.qcow2",
      "format": "qcow2",
      "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
      "manifest": "openssl\t3.0.13-0ubuntu3.16\n"
    }]
  }]
}
```

Ubuntu uses an array of OSV records and a tab-separated cloud-image manifest. Debian uses the Security Tracker object keyed by package and CVE, filtered by the release's stored codename, and the cloud-image metadata JSON encoded as a string. Both compare package versions in Debian order. Rocky Linux uses RPM order for advisories. Its candidate builds are skipped because the current manifest reader cannot verify a Rocky package list. The check evaluates the newest build by `YYYYMMDD` and optional numeric revision after `.` or `-`. Supported image formats are `qcow2`, `raw`, `vmdk` and `ova`.

The feed must return HTTP 200 within 60 seconds and fit in 64 MiB. Redirects are rejected. Feed and candidate URLs require an HTTPS host. User information, query strings, and fragments are rejected. A missing feed or invalid snapshot aborts the pass before any releases download. An offered release omitted from a valid snapshot is skipped. Empty advisory and build lists are valid and produce no pull. A security build records its image identity and proven fixes when it starts. Keep that serial in the feed while its download and test boot are pending. After testing, the worker can publish all fix rows together even if the next snapshot has dropped that serial.

## 2026-12-13 — 1:1 NAT pair rendering (#729)

Use the detailed link dump as one snapshot of VXLAN IDs and VRF bridge
membership. Confirm the target's table with `ip vrf show`. An unresolved
pool interface, ambiguous mapping or invalid topology rejects the whole
NAT batch before any host changes. Reject repeated private addresses even
across different VRFs because the marked return lookup selects by guest
source address and NET-02 requires non-overlapping VPC subnets.

The node wire snapshot carries the VIP and pool interface. The routing
renderer takes the pool prefix and gateway, all owning VPC subnets, and an
agent-owned return table as explicit inputs from the policy owner (#894).
The nft rules require local VIP ownership and the managed route realm at
packet time. The pair policy's installation and lifecycle belong to #894.

## Project image URLs (#783)

Set `NEPHOS_IMAGE_IMPORT_ORIGIN` to a trusted HTTPS image origin on the API and
worker. Leave it unset to disable URL imports. The worker fetches the file
directly over HTTPS with redirects disabled. Use `NEPHOS_IMAGE_IMPORT_STORAGE` to select shared
file storage with `import` and `images` content, defaulting to `backup-nfs`.
Mount the same storage's `import` directory read-only on the worker to verify
the final size and SHA-256 after Proxmox copies the upload. The worker reads
`/mnt/pve/<storage>/import` by default. Set `NEPHOS_IMAGE_IMPORT_DIR` when the
worker's mount uses a different path.
When enabled in `NEPHOS_ROLE=all`, the process starts the worker alongside the
API. A split deployment runs the API and worker roles separately.

Imports require the published SHA-256 checksum. The worker stages the source
in an anonymous local temporary file, validates the image and SHA-256, and
sends the same bytes to the Proxmox storage upload API with the digest. The
worker and Proxmox API node both need temporary disk space for the image.
The worker accepts at most 32 GiB per source and leaves a 512 MiB reserve on
its temporary filesystem.
Raw and img both land as raw disks and
require a partition table. The URL endpoint accepts qcow2, raw, img and OVA.

OVA imports implement the DSP8023 OVF 1.x structure used by Proxmox for a
single BIOS Virtual Machine with one disk. The worker parses the complete
UTF-8 descriptor, capped at 1 MiB, from the first USTAR member. It checks
required sections and references, accepts regular hardware items with an
omitted or explicit `normal` bound, and checks the disk's declared capacity
and format against its streamed payload. Supported disk formats are
partitioned raw, qcow2 and self-contained stream-optimized VMDK. An optional
manifest must match both the descriptor and disk using SHA-1 or SHA-256.
Standalone descriptors, certificates, UEFI appliances, hardware ranges and
chunked or tar-level compressed members fail validation. [DMTF OVF specification](https://www.dmtf.org/sites/default/files/standards/documents/DSP0243_1.1.0.pdf)

The worker pins the transfer node and storage after validation. A replacement
lease waits for active copy tasks from its API token before using the reserved
volume. An ambiguous transfer keeps the build pending. A guest agent reply
or a login prompt on the serial console or Linux graphical virtual terminal
provides boot evidence. A booting guest with a working console earns Basic
when the agent or cloud-init is unavailable. The project image
name identifies a submission.
An identical retry returns the existing build, and a different source or
checksum for that name conflicts. The worker reserves the test VMID before
issuing the clone request. It verifies the clone's build-specific identity
before configuring it or cleaning it up. A replacement lease also checks for
in-flight tasks before cleaning up, marking the interrupted build failed and
releasing the VMID.

## Project image uploads (#784)

The upload route takes the project image name and format in the query and streams
the binary body into an anonymous temporary file. It shares the URL import's
32 GiB ceiling, format checks and test-boot job. The project and image
name identify the submission. A retry with the same format and digest returns
the existing build. QCOW2 validation caps its cluster-reference maps, including
for QCOW2 disks inside OVAs. Images that exceed the budget fail format validation.
The API rechecks the credential and effective project role
in the build transaction after streaming and before admitting the build.

The build stores the format and a private PostgreSQL large object reference while
pending. The bytes, build and existing import job commit together, so separate
API and worker processes can use the same database and a replacement worker can
resume. PostgreSQL unlinks the upload in the transaction that settles or deletes
the build. The API and worker use the same database role to access the private
large objects. In a split deployment, upgrade workers before enabling the new
API so every worker recognizes upload jobs. After a successful test boot the
image lives on the configured shared image storage.

Set `NEPHOS_IMAGE_UPLOAD_STAGING_BYTES` to the logical byte budget reserved for
pending upload objects. Allow separate PostgreSQL disk space for large-object
overhead and WAL. Use the same budget on every API instance. An absent or
invalid budget disables uploads. Each API instance stages one request at a time
and rejects competing requests before reading their bodies. Receipt and
database admission each have a ten-minute deadline. Upload staging preserves
temporary space for one image at the configured ceiling in addition to the
worker's normal 512 MiB reserve.
A database transaction lock serializes budget reservations across instances.
A full budget or a concurrent reservation returns `409` and can be retried.
Project locks are acquired after copying bytes so membership changes and
deletion can proceed during the copy.

The API state loads the upload budget alongside the existing URL origin.
Project authorization accepts a transaction executor so admission can recheck
effective membership on the same connection that holds the project lock.

## SDN zone drift (#880)

Compare the ownership-filtered running Proxmox zone configuration against the VPC allocation and the provider's zone specification. Compare node membership as sets and check optional EVPN settings against the provider's defaults. Proxmox generates the anycast MAC and Nephos has no stored baseline for it. Compare VPC state before and after the Proxmox reads to suppress findings during lifecycle transitions. A ready zone becomes eligible again when a delete operation fails. Missing findings require visibility at the exact zone ACL path, and partial rows establish presence only. A failed listing yields no zone findings, and zone findings never enter repair. #811 already checks Virtual Machine membership in the Nephos pool through its ownership filter.

## Add-on version cache (#775)

The existing `addon_versions` key is one row per add-on and tag. Exact
version strings serve as keys for the list. The `latest` alias selects the
highest installable release, Node's `LTS` selects the highest release marked
LTS upstream, and the Rust and Docker `stable` defaults resolve to their latest
stable releases. GitHub-backed lists use the upstream first release page.

The `all` and `worker` roles check on startup and hourly, refreshing caches at least 24 hours
old. Only bundled upstream manifests with a known parser are fetched.
User-configured upstream URLs need a defined feed format and trust policy.
Transport errors, invalid feeds, and feeds missing the default tag leave all
existing rows and timestamps intact. A successful refresh replaces rows for
one add-on in a transaction.

Withdrawal — deleting a cached exact row or moving an alias backward because
a version is missing from a feed — is only honoured where the source publishes
a verifiable complete index: the checksum-verified Docker/CUDA package index
and the uv catalog, which are read as an authoritative offered set. Node.js,
Go, and the paginated Rust feed publish no such completeness evidence, so a
truncated or partial response can omit releases upstream still offers;
absence from those feeds never deletes a cached row or rolls `latest`,
`stable`, or `LTS` backward. Their refreshes merge the offered rows with the
cached ones and take the newer alias. Treating absence as withdrawal whenever
nothing newer appeared in the feed was unsound in both directions: an index
truncated to 22.9.0 deleted the cached 22.10.0 and 23.0.0 rows and rolled the
aliases back, while a genuinely complete index that withdrew 22.10.0 but still
offered 23.0.0 failed every refresh with AliasRollback.

## Add-on newer-version notes (#779)

`nephos_prov_addon::newer_version(db, addon_id, &installed)` is a pure comparison
over the cached `addon_versions` rows, with no HTTP. The target is the `latest`
alias, else the highest exact cached version. Prereleases and rows that are not
semver are ignored. The note is set only when the target is strictly greater than
the installed version, so an installed version equal to or newer than the cache,
an unknown add-on and an empty cache all give `None`, not an error.

main had no read of a VM's add-ons, so the smallest additive read was added:
`GET /api/projects/{id}/vm/{vm}/addons` (new `resources::vm_addons` module, documented in
`openapi/addons.rs`, route in `resources`) lists id, name, pinned version, status and `newer_version`
(always present, `null` when there is no note). It is a separate route and does
not change the generic resource detail or any write path. Access matches the other
VM sub-reads: a non-member or a VM outside the project is `404`. A pinned version
that is not valid semver is never flagged (fail closed).

## 1:1 NAT runtime routing (#894)

Each `OneToOneNat` snapshot supplies `routing.pool_subnet` and
`routing.pool_gateway` from the configured IP pool and `routing.vpc_subnets`
from the owning VPC, including its private subnets. The addresses in
`vpc_subnets` are /24 network addresses. Issue #894 requires these inputs
for activation, so the protocol crate carries the optional handoff in this
PR. Snapshots with `routing` require protocol 1.2. Producers must verify
agent support before sending them. The panel currently emits empty NAT and
keepalived sections at its existing per-host protocol versions. Legacy pair
entries still decode and stay closed without the routing inputs.

Keepalived hooks and normal apply share a locked runtime journal. The journal
records exact route and rule identities before installation and survives an
agent restart. Identical pool routes share a return table while a pair still
references it. Allocation starts at table 10400 and skips live VRF tables
and tables with foreign routes or policy lookups. Protocol 242 identifies
Nephos pair entries. Hooks and normal reconciliation use the live VIP on
its configured interface as the ownership check, so delayed hooks cannot
withdraw an active pair. Activation also requires a unique VNI binding.
Hooks use the service's installed agent at `/usr/local/bin/nephos-node`,
including when generated by `apply-file`. Subnet lookups and table 98
routes use protocol 243 and follow the live egress VIP under the same
lock. The agent migrates legacy entries whose full identity matches the
configured egress topology. It preserves foreign entries and stops a legacy
rule deletion if the kernel would match a foreign rule first. A hook with a
missing or unreadable journal uses a separate copy of the last accepted
topology and the live VIPs to withdraw policy for the affected instance.
When a route dump fails, the rule and address inventories still allow lookup
withdrawal. NAT replacement holds the hook lock and withdraws retired
ingress before replacing its guard. VIP loss still triggers withdrawal if
the NAT batch fails. New pair ingress requires a successful NAT batch.

## Virtual Machine security group attachments (#725)

The VM spec accepts an ordered `security_group_ids` UUID array. Omission leaves
existing associations alone on PATCH, and an empty array detaches all groups.
Only existing, non-deleting security groups in the VM's project can be attached.
The write transaction locks the target groups and stores the array order in
`vm_security_groups.position`.

The VM provider waits for each stored `pve_group` to appear in Proxmox before
attaching it, and waits for the group's stored rules to be published before the
first attachment can rely on them. The security group provider publishes the
exact `nephos-uid-<group UUID>` comment only after the group and its rules are
installed, so a first attachment never observes a marker on a half-built group.
On reconcile or first attachment, a legacy group receives the marker through a
digest-guarded update only with independent evidence of ownership: the exact
name allocated from the ID, no comment, and rules in the provider's shape that
carry no foreign marker. A comment or content that does not match fails the
ownership check and the group is left untouched. An empty legacy group carries
no rule evidence, so it is adopted only when the caller positively establishes
the live `security_groups` row whose UUID derives the group name (the client
has no store access, so the provider supplies that evidence); without it the
group is left untouched.

Proxmox prepends creates. The VM provider creates rules disabled, moves them
behind operator rules with the ruleset digest, then enables them in place.
Security group references follow the requested order and precede an inbound
accept rule scoped to the VPC's subnet CIDRs. The step installs the baseline
before enabling the guest firewall. Detaching the last group retains the
baseline and keeps the guest and NIC firewalls enabled.
[Proxmox firewall rule API](https://github.com/proxmox/pve-firewall/blob/master/src/PVE/API2/Firewall/Rules.pm)

Before a rule POST, the provider checkpoints the marker in
`resource_conditions`. The guarded client checks VM ownership again when
it sends the POST. A retry re-reads the rules and gives an unobserved write
two minutes from its checkpoint to appear. After that, a fresh read taken
immediately before the replacement lets the current attachment list drive
recovery; a create that lands late is observed or collapsed by the next
reconciliation, which removes duplicates before enabling rules. Removing a
reference checkpoints it too, so the delete route can see a live reference
while its VM rule is still being removed.

The attachment API returns 403 for unavailable IDs. The delete route returns
409 with "detach the security group from all Virtual Machines first" while a
Virtual Machine still requests the group, is removing a live reference, or
has a live reference found by the scan. It also returns 409 with "the security
group reference scan is unavailable" when the scanner is unavailable, the
group's Proxmox name is missing, or the scan fails. The route records deletion
only after a clean scan. The security group provider also waits for pending
creates and tracked reference removals, and for live references on managed
Virtual Machines in every project, to clear before deleting the Proxmox group,
and it refuses a same-name group whose marker belongs to another resource.
This covers the interval between committing a detach in the database and
applying it to a VM's firewall.

### Managed rule order (#725)

Managed security-group rules follow operator rules, and the same-VPC baseline
follows the group rules. Proxmox evaluates firewall rules top-down and the
first match wins, so an operator DROP must precede group allows: operator
denials stay in force regardless of which groups a VM requests. A round 4
review proposed placing the group rules ahead of operator rules so a group
DROP could take effect before an operator ACCEPT. That would invert the round
1 guarantee that operator decisions outrank group rules, so the order is
unchanged and a layout test enforces it: operator rules first, group rules in
the requested order, then the baseline.

## Add-on install on a running Virtual Machine (#778)

`pve-client` gains `agent_run` and `agent_wait` on top of the guarded
`agent_exec` and `agent_exec_status`. A non-zero exit is an outcome, not an
error. Three failures stay distinct (`AgentRunError`): the guest agent is not
configured, not running or silent (`Unavailable`); the command was still running
when the deadline passed (`Timeout`); the poll budget ran out first
(`NeverExits`). `Timeout` and `NeverExits` carry the agent PID, so a caller waits
again with `agent_wait` instead of starting the command twice. `agent_run` is
still not retry-safe, like `agent_exec`.

`nephos-prov-addon::agent_install::install_on_running_vm` runs the planned
add-ons of one VM:

- **Status names.** The issue says `pending -> running -> installed | failed`.
  The existing `addon_status` enum already has `installing` for the running
  state, so the stored value is `installing`; no enum change.
- **Exit code.** Migration `0040_vm_addon_exit_code.sql` adds `vm_addons.exit_code`.
  A failed row also stores `error` as `<stage> exited with code N: <stderr tail>`
  (last 2000 bytes of stderr). Stage is `install` or `verify`. A failed verify
  marks the add-on failed even when install exited 0.
- **One lease per VM.** A session advisory lock on a dedicated connection. A run
  that finds it taken returns `Busy` and changes nothing. A row left `installing`
  by a crashed run is stale (the lease proves nobody is running) and starts again.
- **Failure scope.** A failed script does not roll back installed add-ons. The
  failed add-on's dependents are not started (reported `Blocked`, status left as
  is); independent add-ons still run. When a command did not finish (agent
  unavailable, timeout, never exits) the add-on is marked failed and the whole
  run stops, because the script may still be running in the guest and a second
  command would overlap it. The remaining add-ons keep their status and are
  reported `NotRun`. Fail-closed: a stopped run is a failed run, and a retry
  resumes from the first add-on that is not `installed`.
- **Invocation.** The same shape as the create-time snippet: `runuser --user
  <account> -- env NEPHOS_ADDON_VERSION=<pinned> bash -ec <script>`, sent as
  separate argv items to the guest agent, so no shell parses the version. The
  account rule (login user for the `nodejs`, `python` and `rust` built-ins,
  root otherwise) is repeated in SQL next to the create-time rule.
- **Refusals.** The VM must exist and be `running` in the database; the guest
  agent call is guarded by `pve-client` (ISO-01/02).
- **Done.** The panel route and engine job exist: issue #931 adds
  `POST /api/projects/{id}/vm/{vm}/addons` with `delivery = 'agent'` rows and
  a `vm_addon_install` job kind. The per-VM lease serializes runs: `Busy` is
  "retry later", answered with 202 and the existing/queued job id.

## Install add-ons on a running Virtual Machine (#931)

- **Route.** `POST /api/projects/{id}/vm/{vm}/addons` body `[{id, version?}]`.
  Member-only; non-member or unknown VM → 404; VM not running → 409.
  Planner validation reuses the create-time rules (unknown add-on, disabled,
  version not available, dependency cycle, already installed) → 422 with the
  same reasons as create. On success it inserts `delivery = 'agent'` rows with
  `status = 'pending'`, enqueues one `vm_addon_install` job (dedupe key per VM)
  and answers `202` with the job id.
- **Engine job.** `nephos-prov_addon::agent_install::InstallWorker` resolves
  the VM's vmid and calls `install_on_running_vm` through `pve-client` (ARC-01).
  `Busy` from the per-VM lease puts the job back with `run_after` — retry later,
  not a failure. Every step is idempotent: `installed` add-ons are skipped,
  failed/stale `installing` ones run again, and a command that did not finish is
  resumed by PID.
- **Busy / duplicate requests.** A repeated request while a job for the VM is
  running reuses the per-VM lease: the job is already queued (one job per
  dedupe key), so the answer is `202` with that job's id, not an error. Rows
  are never duplicated: if agent-delivery rows already exist for the VM they are
  reused; otherwise the planner inserts them once under the VM row lock.
- **`delivery = 'agent'` choice.** Rows planned at VM create carry `delivery =
  'cloud_init'` and are verified, never installed, by `install_on_running_vm`.
  Only `delivery = 'agent'` rows are installed through the guest agent. This
  keeps the create-time and panel paths independent and avoids repeating
  cloud-init side effects.

## Admin add-on catalog UI (#782)

- **Test state is not in the API.** `AddonView` has no `tested_at`, so the UI cannot read whether a manifest passed its scratch test. The UI marks an add-on **Untested** (and disables Enable) from the moment this session creates it or replaces its manifest. For an add-on loaded from the API it cannot know, so Enable stays pressable and the API remains the authority: its 400 (no passed scratch test) is shown inline. The Untested mark is lost on reload.
- **Admin list.** There is no `GET /api/admin/addons`; the table reads `GET /api/addons`, which returns disabled entries and full manifests to administrators. Category and source come from the manifest, so built-ins without a manifest show "Not shown" and "Built-in".
- **Manifest edits.** The manifest is sent only when changed; a title or description edit never clears the tested state. The name (id) is fixed after creation and the icon is carried over unchanged.

## Add-on picker on Create Virtual Machine (#780)

- **Version values.** Tag buttons (any cached row whose tag differs from its version, such as `latest`, `LTS`, `stable`) and the exact-version list both send the exact cached version, since `spec.addons[].version` takes an exact version only. No pick omits `version`, so the catalog default applies; the summary shows that default as the resolved version.
- **Requires.** `Require.addon` is an add-on `name`. A requirement is missing until an add-on with that name is picked. "Add all required" adds only the missing ones the catalog offers, in requirement order, and only when pressed. A requirement the catalog does not offer is named as unavailable; the API stays the authority (create is not blocked client-side).
- **Order.** Picks are sent in the order chosen; the server resolves the dependency order.
- **422.** A 422 while add-ons are picked renders on the add-on step (`role="alert"`) instead of a toast, because the response names no field. With no add-on picked, a 422 stays a toast. The error clears when the selection changes.
- **Categories.** The group comes from `manifest.category`; entries without a manifest fall under "Other". If `GET /api/addons` fails, the step is hidden and create still works.

## Recovery credential for stranded Proxmox clones (#911)

Create a dedicated API token under Datacenter → Permissions → API Tokens with
privilege separation enabled. Assign the service user and its token a role with
`VM.Allocate` and `VM.Config.Disk` on the VM paths eligible for recovery, and
`Datastore.AllocateSpace` plus `Datastore.Allocate` on the destination storage
paths. `Datastore.Allocate` is what Proxmox checks on the storage content
DELETE that removes an orphan image. Grant `Datastore.Audit` on those storage
paths, `Sys.Audit` on `/` for quorum checks and on the participating nodes for
active-task checks, propagated `VM.Audit` on `/vms` for the disk reference
scan, and propagated `Pool.Audit` on `/pool`. The reference scan requires
visibility of all VM and container configs, including guests outside the Nephos
pool, with no per-guest audit exclusions. Proxmox omits a guest's pool from the
cluster inventory when the token lacks `Pool.Audit` on it, so recovery reads
the token's own permissions first and refuses to treat a missing pool as
"unpooled" unless `Pool.Audit` is granted and propagated on `/pool`. The
primary token needs its existing task-audit permissions to poll snapshot disk
cleanup tasks. Set `NEPHOS_PVE_RECOVERY_TOKEN_ID` and
`NEPHOS_PVE_RECOVERY_TOKEN_SECRET` in the worker's secret environment and
restart the worker. Only the worker reads them (`VmCtx::connect` uses
`connect_pve_with_recovery`). The API-side readers (`connect_pve`: metrics,
guest, adoption, snapshots, backups) ignore the variables, so an incomplete
pair cannot break read-only calls; in the worker it fails client initialization,
as does an invalid authorization header. Normal CRUD still uses the pool-scoped
credential.

Recovery requires the allocated VMID and destination node, a quiescent clone,
the Nephos management tag, the exact build-specific name, and the inherited
source ownership marker. The source must pass the normal pool guard. A clone
interrupted before PVE assigned its pool may be reclaimed once pool visibility
is verified. A guest in a different pool is refused. Snapshot guest recovery
checks the stored restore identity in the clone description. Disk cleanup
requires an empty guest VMID, matching storage and disk identity, and a
cluster-wide current and pending disk reference scan.

Proxmox indexes a disk delete task as `imgdel` under `<vmid>@<storage>`, so the
`vmid` task filter never lists it. Before submitting a delete, recovery lists
active `imgdel` tasks and adopts the one with the exact `<vmid>@<storage>` and
the recovery token as its user. A lost DELETE reply therefore waits for the
running task instead of starting a second one. An active task for the same disk
under another user is reported as locked and retried later.

A project image build never releases its test VMID while the guest or a disk
is left. Whether the guest was reclaimed, was already absent on a retry, or
never came into being, the worker verifies the reserved VMID on the build's
checkpointed `import_download_node` and `import_download_storage`, reaps what
it finds through the recovery token, waits for each task, and only then
releases the VMID. A build with no checkpointed placement keeps its
reservation.

The scoped token cannot clear a stale `clone` or snapshot lock. Proxmox accepts
`skiplock` on QEMU destroy only for the literal `root@pam` identity, and even a
token issued to that account is a distinct identity. A lock is therefore an
operator condition, not a retry loop: `OperatorLockRequired` carries the node,
the VMID and the lock. A project import settles as failed and logs it with the
build ID, node and VMID; the failed build is what the panel shows. A snapshot
restore fails with the same text as its failure reason in the panel. In both
cases the VMID reservation stays. The operator confirms the clone task has
stopped, runs `qm unlock <vmid>` on the node as `root@pam`, removes the guest
and its disks, and releases the retained reservation: for an import, clear
`import_test_vmid` on the failed build and delete its `vmids` row in one
transaction. Nothing re-checks a lock on its own. If the owner later grants a
`root@pam` recovery credential, the condition becomes automatic without
changing this contract.

If recovery is unavailable, a project import settles as failed and the worker
logs `RecoveryUnavailable` with the build ID, node, and VMID. The checkpoint
and VMID stay reserved for an operator, who verifies the guest and disks are
gone before releasing them as above. `RecoveryBlocked` is kept for a guest or
disk that does not match the build's reservation.

Scope of #911. This change ships the credential, the guarded guest and disk
recovery API, and its use by the project image import test clone and the
snapshot-restore worker. The save-as-image and catalog-copy workers are not on
`main`: they are in parked PRs #907 and #910. Their cleanup paths must call
`reclaim_clone` and `free_snapshot_clone_disk` (and settle into the operator
conditions above) before those PRs merge; this PR does not claim them. The
change also touches the stored-connection constructor, the client transport and
error definitions, and the import test-boot and snapshot-restore workers, so
its Touches list is wider than the issue's.

### Saving a stopped Virtual Machine as an image (#785)

The provider admits a source and destination in the same project and uses the
existing image import job. The existing `from_vm_id` column records the source.
The provider entry point takes an authorized project, an existing custom image
release, and a stable build ID. A caller can map a missing or unowned source
to the standard 404 error body and a source that needs to stop to the standard
409 error body. Exposing the operation over HTTP is outside this issue's touches.

A full clone holds the copy at its reserved template VMID. The worker clears
its network and cloud-init configuration before allowing it to boot, runs
`cloud-init clean --logs --machine-id --seed` in the isolated guest, and uses a
separate disposable test clone after template conversion. Admission refuses
additional disks and host devices because the save operation captures a single
managed boot disk. A failed save destroys its verified clone and releases its
reservation after deletion. The source disk is read for the clone and remains
attached to the original Virtual Machine.

The save clones from a build-owned snapshot taken while the source was stopped,
so a source started in Proxmox afterwards is never cloned live. Cleanup of a
failed save uses the scoped recovery credential from #911: `reclaim_image_clone`
(the build's exact `nephos-saved-<build>` name and `nephos-create-token`
description) destroys the clone, then `free_snapshot_clone_disk` reaps owned
disks, and only then is the VMID released. The reserved node and storage are
the checkpointed ones. A source that no longer exists cannot verify the clone,
so the build keeps the reservation as a `RecoveryBlocked` condition. A disk
whose name is a template base disk is refused as ambiguous ownership for the
same reason. These two cases are fail-closed.

Deleting the build-owned snapshot can fail in storage after Proxmox sets the
`snapshot-delete` lock on the source; every later delete is then rejected at
that lock, and only `root@pam` can clear it. Retrying cannot help, so the build
settles instead. `delete_image_source_snapshot` returns
`OperatorLockRequired { node, vmid, lock }` for a `snapshot-delete` lock found
with no active task, and `Locked` (retried) for any other lock. The worker logs
the build ID, node and VMID, leaves the build `failed` (what the panel shows),
and keeps the VMID reservation and the snapshot. Nothing retries on its own.
The operator runs `qm unlock <vmid>` on the node as `root@pam`. The next run of
the same build then deletes the snapshot, reaps the disks and releases the
VMID once. The same settling applies to `RecoveryUnavailable`: set the recovery
token in the worker's environment, then rerun the build. Deployment note: the
worker needs `NEPHOS_PVE_RECOVERY_TOKEN_ID` and `NEPHOS_PVE_RECOVERY_TOKEN_SECRET`
for save cleanup to run at all.

## Updater service (#698, UPD-06, AD-15)

The updater is a stdlib Python script in its own container (`deploy/updater/`), not a role
of the Rust binary. It is the only container with the Docker socket and runs only fixed
argv lists (`docker pull` of `ghcr.io/suppakorn-tae/nephos[-web]:<semver>` and
`docker compose ... up -d nephos nephos-web`). Choices the issue left open, all fail-closed:

- The version is checked with a full match (no trailing newline) and at most 128 characters.
  Any body other than exactly `{"version": "<semver>"}` is a 400, and a missing token file
  or an empty one stops the updater from starting.
- A status file that cannot be read starts as `idle`. `updating` found at start-up becomes
  `failed` (`updater restarted during the update`) and is never resumed.
- A failed `up -d` after the version was written to `.env` takes the rollback path, like a
  `/readyz` timeout. A failed `.env` write does too.
- The updater runs Compose inside its container with `./` mounted at `/deploy`, but the
  daemon is on the host. So that relative binds (`./master.key`, `./updater.token`) resolve
  to the real host directory, the updater runs `docker inspect --format '{{json .Mounts}}'
  <own container id>` (id from `$HOSTNAME`, override `NEPHOS_UPDATER_SELF`) at start-up and
  before each update, takes the `Source` of the one mount whose `Destination` is `/deploy`
  and passes it as `--project-directory` on every compose call (the compose file and `.env`
  are still read through `/deploy`). A missing, ambiguous or relative mount refuses to start;
  if it disappears before an update, that update ends `failed` and nothing changes. The
  stack can live in any host directory.
- `deploy/updater.token` is git-ignored like `deploy/master.key`. The test is not in CI yet
  (follow-up).

## Panel step of an update run (#699)

The panel step (`update_run/panel.rs`) hands the panel update to the updater and resumes when
the panel comes back as a new process of the target version. Choices the issue left open, all
fail-closed:

- One loop drives both steps: `update_run::run(pool, database_url)` (15 s) calls
  `agents::tick`, then `panel::tick`. If `Config::from_env` fails (a relative path), the
  panel step stays off and the error is logged at start-up; the agents step still runs.
- The updater URL and token file are read on every tick. A missing URL, or a missing or empty
  token file, fails the step with `panel: updater not configured`, both at hand-off and while
  waiting. The token is trimmed, never logged (`Updater` has a redacted `Debug`) and never put
  in `steps`.
- Both calls (`POST /v1/update`, `GET /v1/status`) send the bearer token and time out after
  10 s. While waiting, a status that cannot be read (transport error, non-2xx, bad JSON) is the
  same as an unreachable updater: wait.
- `rolled_back`/`failed` only counts when the status `version` equals the run's target, so
  the result of an older update is ignored.
- A crash after `handed_off` was written but before the request leaves the step waiting; it
  ends as `no result within 15 minutes`, and `retry_panel` sends the request again.
- A `passed` or `failed` panel step in any state other than the one it was written for is
  never driven again.

## Admin updates API (#701)

- Routes live under `/api/admin/updates`, not `/api/v1/admin/updates` as the issue text says:
  every other route in the contract is `/api/...` and there is no `/api/v1` prefix. #702 reads
  the generated client, so it follows whichever paths the contract has.
- The overview's `panel_version` is `env!("CARGO_PKG_VERSION")` of `nephos-api`. Every crate
  shares the workspace version, so it equals `update_run::Config::current_version`.
- `POST .../runs` builds `update_run::Config::from_env` with `NEPHOS_DATABASE_URL` (empty when
  unset: the backup step then fails closed and the run ends `failed`, still `201`). A bad
  `NEPHOS_*_DIR` is a `500`, logged.
- `stop` ends the run in state `stopped` with `finished_at` set. A stopped run cannot be
  retried or skipped (`409`), and a new run may start.
- A failed audit write is logged and does not fail a change that already happened.
- Errors from the release feed are `502` with a fixed message; the detail is in the panel log.

## Gateways step of the update run (#700)

- A rebuild is a counter: `GatewaySpec.rebuild` goes up by one per request (the generation
  bumps, the phase becomes `updating`, an `update` operation is recorded and the reconcile is
  queued, in one transaction: `nephos_store::gateway_rebuild::request_rebuild` plus
  `update_run::gateways::request_gateway_rebuild`). `GatewayStatus.rebuilt` answers it, and only
  `follow::watching` writes it, so it means the container runs and is configured.
- The provider reuses the host-move path for the destroy: `follow::clear_leftover` marks the
  VMID as a fallback and `teardown::remove` stops and deletes the container, then proves the
  VMID free (stored `vzdestroy` OK, `vmid_occupancy` free, `find_lxc` empty) before the normal
  create path builds it again on the same host and VMID. No proof is bypassed. The appliance is
  looked up first: while the newest one is still downloading, nothing is destroyed. If its
  volume ID equals `status.template`, only `rebuilt` is set.
- `status.template` and `status.created` are forgotten only once a destroy is recorded in
  `status.removals`, and again on every resume while one exists. A crash before that leaves a
  gateway that starts the rebuild again; a crash after resumes it from the checkpoint.
- A gateway whose container exists but has no `status.template` (unknown build) is rebuilt.
- The issue's phase `failed` is the resource phase `error` (there is no `failed` phase). The
  step fails on `error` with the gateway's `error_reason`, and a rebuilding gateway is `passed`
  when `rebuilt >= requested` and the phase is `ready`. There is no `observed_generation`
  check, and `follow::watching` does not mark the generation observed: the reconciler skips a
  current resource, which would stop the 300 s re-check and the subnet leg updates (their
  jobs are queued without a generation bump). The phase is enough: the request sets it to
  `updating` and bumps the generation, `update_resource` keeps the phase when the loaded
  generation is older, and `rebuilt` reaches `requested` only from a reconcile that loaded
  the request.
- `rebuilt` is written only by `follow::watching`, also when the gateway already runs the
  newest template, so it always means the container runs and is configured.
- A gateway that is deleted, or starts deleting, while the step runs is left out of the list
  or marked `skipped`; nothing is requested for it.
- Retry requests the failed gateway again at once (it does not wait for the next tick). The
  request and the `rebuilding` entry share one transaction. If the run was finished meanwhile
  (stopped by an administrator), the transaction rolls back and nothing is requested.
- Skip marks pending and failed or timed-out entries `skipped`; a gateway already rebuilding is
  left alone and keeps rebuilding. Skip and retry on a run that is finished (including
  `stopped` by an administrator) are `409`.
- The step ends the run in the new state `done` with `finished_at` set; a run with no
  gateways ends `done` in the same tick that enters the step.

## VM rebuild request API (#964, IMG-12)

`POST /api/projects/{id}/vm/{vm}/rebuild` records a rebuild of a Virtual Machine's OS disk from
the newest build of its image; the provider work is #786. Gaps in the issue and how they were
closed (fail-closed):

- **"Passed" is `full` or `basic`.** The `test_result` enum has no `passed`; `full` and `basic`
  are the two passing results, the same set as the index behind "latest build of a release". A
  `pending` or `failed` build is never a rebuild source. A trimmed build (`removed_at` set) is
  excluded too, because its template is gone. Ties on `pulled_at` break on the larger `id`,
  as the image provider does.
- **A non-member gets `404`, a viewer `403`.** The route uses the check of every other
  project write (`project_member` then `require_write`). A stranger must not learn that the
  project or VM exists (ACC-01), so the "non-member" `403` of the issue is the viewer case.
- **The restore guard** is the one the snapshot delete route uses: a restore is in flight while
  its `Cloned` condition is not yet `true` and its phase is not `error`. Rebuild is refused with
  `409` when this VM is such a restore, or when a restore of one of its snapshots is. Taking a
  snapshot has no marker in the database (the route is synchronous), so a snapshot taken at
  the same moment is held off by the Proxmox lock inside the provider step, not by the API.
- **The operation action is `rebuild`**, with `image_build_id` set to the new build and
  `target_generation` the bumped generation. The audit entry `vm.rebuild` has target kind
  `virtual_machine` and the detail `from_build_id`, `to_build_id` and `serial`; it is written
  in the same transaction as the request.
- **Check order:** member and role, VM in the project (`404`), name (`422`), no image build
  (`422`), VM deleting (`409`), pending rebuild (`409`), restore in flight (`409`), no
  qualifying build (`409`). Nothing is written before the last check passes.
- **Detail view:** `rebuild` and `rebuild_pending` are fields of `ResourceDetail`, filled for
  kind `vm` only (`null` and `false` for other kinds, and `rebuild` is `null` for an adopted VM).
  `rebuild` is the newest qualifying build even when it is the build the VM already runs.
- **The provider clears both `rebuild_build_id` and `rebuild_requested_at`** when the rebuild is
  done (the check `vm_rebuild_request_together` allows no other state). `rebuild_old_volid` and
  `rebuild_step` are the provider's checkpoints; the API never writes them.

## VM rebuild in the VM provider (#786, IMG-12)

The provider swaps the OS disk of an existing VM in place (`provider/rebuild.rs`). Gaps in the
issue and how they were closed (fail-closed):

- **Order and checkpoints.** `stopping`, `swapping`, `resizing`, `cleanup`, `cloud-init`,
  `starting`. `rebuild_step` holds the step that is due. It is written before the Proxmox call
  the step guards, and moves to the next step only after the step finished. Each step reads the
  live config first, so a repeat finds its work done and moves on. One step runs per reconcile.
- **Nothing changes before the VM and its template are checked.** The first call (no `rebuild_step`) fails if the VM has snapshots (they keep the old disk alive, so the cleanup could not free it; the API refuses the request too, with `409`), then checks the
  template (host cache, else NAS, and the VM must exist in Proxmox) and that its boot disk is not
  larger than `boot_disk_gib`. If not, the VM fails with a reason and the guest is still running
  and unchanged. The same helper as the create clone picks the template
  (`provider/template.rs`), with the rebuild's build in place of the spec's.
- **The old disk is recorded once.** `rebuild_old_volid` is written with `coalesce`, so a retry
  never overwrites it. The import is sent only while the live boot disk is still that volume
  (`PveClient::replace_boot_disk`). Proxmox keeps the old disk as an `unusedN` entry.
- **The import task is checkpointed** in `pve_task_upid` (kind `qmconfig`), like the clone, and
  the config `digest` makes Proxmox refuse a stale second write.
- **Only the recorded volume is freed.** `PveClient::delete_unused_volume` removes the one
  `unusedN` key whose volume equals `rebuild_old_volid` (Proxmox then frees the volume). It
  refuses when the volume is also used by another key (boot disk, data volume), when it is not a
  disk of this VMID (`<storage>:vm-<vmid>-disk-<n>`), when the VM is locked, or when a task runs.
  No `unusedN` entry for the volume means done. Data volumes (other VMIDs) and other `unusedN`
  entries are never touched.
- **A rebuild step never goes through the create cleanup.** An error in a rebuild step returns
  `Failed` (phase `error`, reason, hint) straight from the gate: the create failure cleanup would
  release the address of a live VM. A lock (snapshot, backup, clone) or a 5xx waits instead of
  failing. The columns stay, and the next reconcile resumes at `rebuild_step`.
- **A VM that was never created.** If `Cloned` is not true and no clone is in flight (no
  `pve_task_upid`, not visible in Proxmox) the four columns are cleared at once; the create uses
  `image_build_id`, which the API set to the new build. While a clone is in flight the request
  waits until it is done.
- **Start only what was running.** `starting` starts the VM only when it is `Ready` and its
  `desired_power` is not `stopped`; a stopped VM stays stopped. A VM that never became ready is
  left for the create flow, which starts it after its own configure and cloud-init steps.
- **Cloud-init instance-id.** Proxmox builds the instance-id of the cloud-init drive from the
  user and network data and has no setting for it, so Nephos cannot choose a new one. The step
  re-applies the current cloud-init keys (never `cicustom`) and writes the drive again
  (`PveClient::regenerate_cloudinit`, `PUT .../cloudinit`). The fresh disk holds no first-boot
  record of this VM, so cloud-init runs its per-instance setup again. The tests assert the
  drive is rewritten after the swap; they cannot assert the hash, which only Proxmox computes.
- **The done event** is one transaction: the four columns cleared (only while the request is
  still for this build), an `audit_log` row `vm.rebuilt` (actor `system`) with the detail
  `message` "rebuilt from build <serial>", and a `resource` event on the stream.
- **Proxmox contract, proven on the nested Proxmox.** The contract test
  `rebuild_swaps_the_boot_disk_and_frees_only_the_old_one` (`pve-client/tests/contract/rebuild_cases.rs`,
  VMID 19025) runs the calls with the pool-scoped CI token: clone the template, add a cloud-init
  drive and one unused disk, `replace_boot_disk` (`scsi0=local-lvm:0,import-from=<template base
  volume>`), grow, `regenerate_cloudinit`, `delete_unused_volume`, and always destroy the VM.
  Proxmox accepts `import-from` the template's base volume with that token, so no fallback to the
  build's `nas_volid` was needed.
- **The grow uses Proxmox's resize call, not a config write.** The nested Proxmox refuses the
  create path's `scsi0=<volid>,size=+NG` config value ("value does not look like a valid disk
  size"). The rebuild therefore calls `PUT .../resize` with the absolute size
  (`PveClient::resize_boot_disk`, boot disk only), so a retry ends at the same size. The create
  path's `configure` step used the config value until #968.
- **The create path grows the boot disk with the resize call too (#968).** `configure_diff` no
  longer carries a `scsi0` key; `grow_to_gib` gives the absolute size and `step_configure` sends
  `resize_boot_disk` after the config write, then waits for its task (a timeout or a still-running
  task of an earlier pass answers `wait`, never an error). The plan is empty once the disk has the
  size, so a retry sends nothing. The contract test `create_grows_the_boot_disk_with_the_resize_call`
  (`pve-client/tests/contract/create_cases.rs`, VMID 19026) logs what Proxmox answers to the old
  `scsi0=<volid>,size=+1G` write, then proves the resize call on the same clone.
- **VMs with snapshots are refused.** A snapshot keeps the old disk alive, so the cleanup could not
  free it. The API answers `409` "delete the VM's snapshots before a rebuild" when the VM has
  `snapshots` rows, and the provider's first call fails the same way, before any change, when the
  Proxmox snapshot list holds anything besides `current`.

## Project teardown reclaims image imports (#897)

- **The finalize job waits for the project's `image_builds` before the cascade.** Once no
  `resources` row is left, `finalize` queues the existing image job (`image_import:<build>`, the
  dedupe key the API used at admission) for every project-owned build that is pending or still names
  a template VMID, a source volume or a reserved test-clone VMID, and returns `Waiting`. The image
  worker's guarded cleanup (`import::reclaim::reclaim_project_build`) deletes the template VM, then
  the source volume (both through the guarded client, `None` when already gone), then clears the
  build row and releases the template VMID in one transaction. A failed or unknown Proxmox outcome
  is an error, leaves the row unchanged, and the job retries after 60 seconds; the finalize job asks
  again every 15 seconds. The engine never calls Proxmox itself.
- **Fail closed when the outcome is unknown.** These keep the project waiting until they settle or
  an operator acts: a pending build, a build with a reserved test-clone VMID (`import_test_vmid`),
  a pending shared catalog copy sourced from the project's build (`catalog_copy.project`), a failed
  saved-VM image (reaped by its own path), and a build with a source volume but no pinned node (the
  volume cannot be deleted safely).
- **Shared catalog images are never touched.** The reclaim and the wait both start from
  `image_releases.project_id`, so a shared release (`project_id is null`) and a finished full copy
  of a project image are left alone. Host cache templates (`host_image_cache`) are not reclaimed:
  project releases are never offered, so no cache is built from them.

## Project teardown deletes the project row (#1001)

- **`finalize` deletes the `projects` row in the cascade's transaction.** After the resource cascade
  it runs `delete from projects where id = $1 and deleting_at is not null`, so a deleted project's
  name (`projects.name` is unique) can be used again and its memberships, grants, quotas, adoptions,
  alerts, outbox events and image rows go with it (their foreign keys cascade). A second run finds no
  project and is `Done`.
- **A blocking foreign key keeps the project (fail closed).** A `restrict` or `no action` key that
  still points at the project (SQLSTATE 23001 or 23503) rolls the whole transaction back, including
  the cascade, and `finalize` answers `Waiting` with a WARN log naming the table and constraint. The
  job asks again every 15 seconds, so a stuck delete is visible in the log, never silent.
- **Operations keep their history.** Every key to `projects(id)` cascades except `resources`, which
  the cascade empties first. `operations.project_id` also cascaded, which would have erased the
  delete trail and the provisioning times of a deleted project, so migration 0046 drops that key and
  leaves the id as plain data, like `audit_log.project_id` (DB-08). `operations.project_id` null still
  means an admin action. `audit_log` already had no key.

## Gateway power actions are pinned to the selected node (#994)

- **Every gateway start and stop names its node.** `GatewayPve` now has `prepare_lxc_start_on` and
  `prepare_lxc_stop_on` (pve-client: same names) in place of the unpinned `prepare_lxc_start` and
  `prepare_lxc_stop`. The client looks the VMID up once, refuses with `Error::WrongNode` when the
  guest is elsewhere, and the prepared POST goes to the expected node, never to a node found by a
  second lookup. The prepare/send split stays, so the provider's last checks (still wanted, still on
  the selected node) run between the lookup and the POST as before.
- **A refusal is a wait.** `WrongNode` from a start, a stop without subnets, or a teardown stop
  becomes a 5 s `Wait` that re-checks placement on the next pass; never `Failed`, never a POST. Other
  failed power preflights keep their existing retry wait. A guest that moves after the lookup makes
  Proxmox refuse the POST on the old node, which is the existing submission wait.
- **Out of scope.** The delete path still uses `prepare_lxc_delete`; the gateway never shuts a guest
  down, so no `shutdown` variant was added to the provider trait.
- **A provider's wait reason shows on the operation (#996).** `Step::Wait(Duration, Option<String>)`
  carries the reason from the adapter's `Outcome::Wait`. The engine records it as the `wait` step's
  `detail.reason` (the run, delete and adoption paths), cut to 200 characters. A missing or blank
  reason falls back to `PROVIDER_WAIT_REASON`; `READ_ONLY_REASON`, `CHILDREN_WAIT_REASON` and the
  adoption fence text are unchanged. Two waits with the same reason still collapse into one step,
  so a provider whose reason text changes on every try adds one step per change: keep reasons
  stable. `GET /api/operations/{id}` returns it as `steps[].reason` (`null` on other steps).

## Image-import failures have a retry budget and leave a trail (#987)

A permanently failing import used to retry every 60 s forever: `put_back` cleared
`jobs.last_error` and `attempts`, and nothing logged the cause. ANT FORGE decided (delegated by
Tae, 2026-12-17):

- **Every failed attempt logs the cause at WARN.** `settle_error` (`nephos-prov-image`) logs the
  whole error chain with `build_id`; the engine logs it again with `job_id`, `attempt` and the
  budget. The worker logs the chain (`{:#}`), not only "run one reconcile job".
- **A failure requeue keeps its trail.** `Reconciler::requeue_failed` increments `jobs.attempts`,
  stores `jobs.last_error` (first 1000 characters) and sets `run_after`. `put_back` still clears
  both, and only for non-failure requeues (a read-only cluster, finalize waits). Removing the job
  on success removes the error with it.
- **Backoff doubles from 60 s and is capped at 30 min.** It uses the queue's `RetryPolicy` (so a
  deterministic jitter below 60 s is added, never past the cap): about 1-2 min, 2-3 min, 4-5 min,
  ... then 30 min.
- **The tenth consecutive failed attempt settles the import as failed.** In one transaction the
  existing guarded `mark_failed` sets the build `failed` (which releases the test VMID and clone
  reservations the same way the unreachable-build path does), every active operation of the job
  or of the build (`operations.image_build_id`) becomes `failed` with the last error as
  `error_message`, and the job is deleted. No more retries.
- **The guard is not bypassed.** If `mark_failed` refuses (a test clone, or a pinned transfer
  with no volume yet, still needs cleanup), the budget is spent but nothing is dropped: the job
  keeps retrying at the 30 min backoff, `attempts` keeps counting, and the next pass settles it
  once the cleanup finishes. Fail closed: never orphan a Proxmox VM or volume.
- **Where the error is queryable.** `image_builds` has no error column and this fix adds no
  migration: while retrying, read `jobs.last_error` and `attempts`; after the budget, read the
  failed operation's `error_message`. Both also appear in the WARN log lines.
- **What counts as a failure.** Only real errors count toward the budget. A wait is only a copy
  or a cleanup that has not finished, or a transfer whose Proxmox task is locked or still running
  (`CopyPending`, `CleanupPending`, `TransferPending(Locked | TaskTimeout)`). These come back from
  `ImportWorker::run_or_wait` as `Outcome::Waiting`: the job is put back to poll again in 60 s with
  `attempts` and `last_error` cleared, nothing is logged as a failed attempt, and a long wait is
  noted at INFO about once per ten minutes. Every other error counts, including a transfer
  refusal (Proxmox 401/403/4xx), a transport or decode failure, a size or checksum mismatch and a
  failed reclaim of a deleting project's build. A read-only cluster is the engine's own
  non-counting recheck. Ten attempts with the backoff above span about two and a half hours
  before the import is settled. The failure is logged once by the engine (with `attempt`);
  `settle_error` logs only when it settles the build itself.
- **No worker, cleanup pending.** A server without an import worker cannot finish the cleanup of a
  test clone or a pinned transfer. The job logs a WARN with the build id and rechecks at the
  30 min cap, without counting attempts, until an operator or a worker clears it.

## Image imports that wait for more than six hours are flagged (#1006)

Follow-up to the import retry budget above: waits are outside the 10-failure budget, so a Proxmox
task or copy that never ends, or a cleanup that never finishes, used to poll forever with only a
rate-limited INFO line.

- **An age cap that only flags.** When an import job has waited continuously for more than
  **6 hours**, `jobs.last_error` becomes `waiting for <reason> since <UTC time>` and the engine logs
  a WARN with `build_id`, `job_id` and the reason, about once an hour. The job is never settled as
  failed by this: a long copy may be real, and the 10-failure budget still decides real failures.
- **Reasons.** `copy`: "the image copy to finish"; `cleanup`: "the test clone cleanup to finish";
  a locked VM: "a locked Proxmox VM to be released"; a running task: "the Proxmox download task to
  finish"; no import worker installed: "cleanup of a test clone or transfer (no import worker)".
  `Outcome::Waiting` in `nephos-prov-image` now carries this text (a small change outside the
  engine, the reason lived only in a debug log).
- **Streak tracking needs a column.** Migration `0047_jobs_wait_streak.sql` adds nullable
  `jobs.wait_since` (when the current streak began) and `jobs.wait_warned_at` (the last long-wait
  WARN). No existing column can hold it: `created_at` cannot restart after a failure, and
  `last_error` is cleared on every wait. A wait keeps `wait_since` (a changed reason does not reset
  it); a failed attempt clears both columns; a success deletes the job. Only image-import jobs use
  them.
- **Read-only recheck keeps the streak.** A read-only cluster still uses the plain `put_back`
  (the same recheck as before): it clears `last_error` for that cycle and leaves `wait_since`, so
  the flag returns on the next wait. An expired lease reaped after a crash is not counted as a
  failure for the streak either.
- **Where to look.** `select last_error, wait_since from jobs where job_type = 'image_import' and
  last_error like 'waiting for%'`. An operator who sees a stuck import should check the Proxmox
  task or the test clone named in the reason; clearing it lets the next poll finish.

## Project teardown reclaims backup archives and connection secrets (#1004)

- **`finalize` waits for backup rows.** The `backups` rows of a deleting project are the only record of
  archives on Proxmox backup storage; rows of deleted Virtual Machines (`vm_id` null) are kept on
  purpose. After the resources are gone `finalize` queues one `backup_reclaim:<backup id>` job per
  row (an existing job is left alone) and answers `Waiting` while any row remains, like the image
  builds before it. The row cascade runs only when no row is left, so no archive loses its record.
- **The engine does not call Proxmox.** The reconciler hands the job to a `BackupArchives` object
  (`nephos-engine::backup_reclaim`), which the binary fills with `PveBackups` from `nephos-prov-vm`.
  It deletes the archive through the new guarded `PveClient::delete_backup`, waits for the task, and
  only then the engine deletes the row. A failed delete leaves the row, so the job retries after 60
  seconds and the project keeps waiting. Without a provider, or while Proxmox is read-only, the job
  is put back and the project waits (fail closed).
- **`delete_backup` is guarded by the archive's own name.** There is no VM to check once it is deleted,
  so it refuses anything but `<storage>:backup/vzdump-<qemu|lxc>-<vmid>-...` in that storage's
  `backup/` directory, with the VMID equal to the recorded one and in the Nephos range (ISO-01). It
  needs no row lookup of its own: the volume ID comes from the `backups` row Nephos wrote when it
  created the archive. `delete_volume` still refuses backups (it only deletes what Nephos downloads).
- **Where the archive lives.** The content call needs a node and the row has none, so the archive is
  looked up on every online node. It counts as gone only when every node is online and answered; an
  offline node, or a node where the storage is not enabled, makes the call fail and the project waits
  (fail closed). A protected archive is refused by Proxmox and also keeps the project waiting until
  an operator unprotects or removes it.
- **Connection secrets go with the project row.** `finalize` reads the `oauth_secret_id` of the
  project's own `tailscale_connections` before the cascade, and deletes those `secrets` rows right after
  the project row (the connection cascades away with it, which frees the `restrict` key), in the same
  transaction. A secret that something else still references rolls everything back and keeps the
  project, with a WARN log. Global connections and other projects' secrets are never touched.

## Admin list and guarded clear for quarantined gateway VMIDs (#995)

- **Two admin routes, no force flag, no sweep.** `GET /api/admin/quarantined-vmids` lists the
  `quarantined_vmids` rows (oldest first). `POST /api/admin/quarantined-vmids/{vmid}/clear` proves
  absence itself and only then deletes the quarantine row and its `vmids` reservation in one
  transaction, with an `ok` audit entry (`gateway.vmid.quarantine_clear`, target = the gateway ID).
  Nothing clears quarantines in the background: a wrong clear can hand a live VMID to a new guest.
- **The proof is `PveClient::prove_vmid_absent` (pve-client).** It builds on the cluster-wide
  `vmid_occupancy` check the gateway provider already uses, run before and after the node reads, and
  adds: quorate cluster, every node online in `/cluster/status` and `/nodes` (the two lists must
  name the same nodes), no node lists the VMID in `GET /nodes/{node}/qemu` or `/lxc`, and no node
  reports an active task for it. Any failed read, offline or unknown node, or list entry without a
  readable VMID is an error, never absence.
- **Every unknown is a `409`.** A found guest, an active task, a Proxmox error, no stored Proxmox
  connection and a `vmids` row that another record still references all answer `409` naming the
  reason; both rows stay. A refusal writes a `denied` audit entry (best effort). A VMID that is not
  quarantined is `404` and Proxmox is not read.
- **The quarantine row is locked while Proxmox is read** (`FOR UPDATE`), so two clears of one VMID
  serialize and the second finds nothing. The window between the proof and the commit is closed by
  that lock and by the reservation itself: Nephos cannot allocate the VMID while its `vmids` row
  exists. A person creating a guest by hand on that ID in that window is covered only by the
  runbook's "prevent new operations on the ID" step.
- **Token privileges are checked, not assumed.** The node guest and task lists show only what the
  token may audit, so before reading them the proof requires propagated `VM.Audit` on `/vms` and
  `Sys.Audit` on every node (`GET /access/permissions?path=...`, same pattern as the volume and
  recovery checks). A missing key, any other value or a failed read refuses the clear, so an
  unaudited node can never look empty. The cluster-wide `nextid` check does not depend on these
  privileges and stays in the proof.

## Configurable test-boot deadlines (#1010)

- **Why.** The nested-PVE lab runs guests under TCG (no usable KVM). A Debian guest cannot reach a
  console login or the guest agent within the fixed 60 s, so the build was labelled Failed and the lab
  could never offer a bootable image. Decided by the ANT FORGE orchestrator for Tae (2026-12-18): make the
  deadlines configurable, keep the defaults, let the lab raise them.
- **Three variables, defaults unchanged.** `NEPHOS_TESTBOOT_BOOT_DEADLINE_SECS` (default 60),
  `NEPHOS_TESTBOOT_AGENT_DEADLINE_SECS` (60) and `NEPHOS_TESTBOOT_CLOUDINIT_DEADLINE_SECS` (90).
  Unset means the default, so production KVM hosts behave exactly as before. The `e2e-lab` workflow sets
  all three to 300 on the `nephos` process. They are listed in the Configuration table of
  `docs/architecture.md`.
- **Read in the binary, checked at start-up for every role.** `serve()` calls
  `worker::testboot_deadlines()` (`TestBootDeadlines::from_env()`) right after the configuration is
  read and before any connection, so `NEPHOS_ROLE=all`, `api` and `worker` all refuse to start on a bad
  value, even a role that runs no import worker. `build_engine` reads the values again and passes them
  to `ImportWorker::with_deadlines`; the provider does not read these variables itself. Both import
  paths, project imports (`run_pending`) and saved Virtual Machines (`save_pending`), build their
  `TestBootConfig` through `ImportWorker::test_boot_config`, so the deadlines apply to both. The task
  timeout, the package-list wait and the poll intervals stay fixed.
- **Fail closed (gap picked by the builder).** A variable that is set but is not a whole number of
  seconds from 1 to 3600 stops start-up with an error that names the variable. That covers an empty
  value, `0`, a sign, a decimal, a unit suffix (`5s`), whitespace and a non-UTF-8 value. An empty value is
  an error, not "unset", so a mistyped compose line cannot silently fall back to 60 s. The 3600 s ceiling
  is not in the issue: it keeps a typo from parking a build for days and keeps the deadline arithmetic
  clear of `Instant` overflow.
- **VMID reaper.** `testboot::TestBootConfig` documents that a run stays inside the VMID reaper's 10
  minute grace. With three 300 s waits a run can last longer. For project imports that is safe: the
  reaper skips a VMID that `image_builds.import_test_vmid` references, and the import records it before
  the first Proxmox call. Operators who raise the deadlines should keep this in mind for any other
  caller of `TestBootConfig`.
- **Scope.** Only the image import worker (project imports and saved Virtual Machines) uses the variables. The daily security-build pull
  keeps `TestBootConfig::default()`; it can take the same `TestBootDeadlines` later if a TCG host needs it.
  The lab's `nephos serve` runs with `NEPHOS_ROLE=api`, which has no worker: the variables are still
  validated there, but they take effect only where a worker runs imports (`all` with an import origin,
  or `worker`).

## EVPN exit nodes come from the host inventory (#1022)

- **Why.** `nephos-prov-vpc` created every EVPN zone with the fixed exit nodes `node-1,node-2` and the fixed
  controller `evpn-controller-1`. A cluster whose Proxmox nodes have other names (the nested lab's
  `pve-contract`, any real install) got a zone Proxmox rejects or that has no egress. Decided by the ANT
  FORGE orchestrator for Tae (2026-12-18): exit nodes come from Nephos's own host inventory, the controller
  becomes a setting, and no node name stays in product code.
- **Which hosts.** The zone's exit nodes are `hosts.pve_node` (the Proxmox node name, not `hosts.name`).
  `hosts.exit_priority` (not null) already marks an exit node for the NAT and keepalived config, so the
  provider uses it as the exit flag. A host is *healthy* when it is enrolled
  (`agent_cert_fingerprint` set) and its heartbeat is newer than `nephos_store::gateways::HEALTHY_WITHIN`
  (300 s), the same test gateway placement uses. Maintenance does not exclude a host: it means "no new
  Virtual Machines", not "not an exit"; an exit host that is really down stops sending heartbeats.
  - If at least one host has `exit_priority` set (healthy or not), the exit nodes are the healthy marked hosts.
  - **Gap picked by the builder.** Nothing in the product can set `exit_priority` yet (no API, no admin
    screen; only SQL), and a single-node lab never has it. If *no* host is marked at all, every healthy
    host is an exit node. That is the issue's "all registered hosts if no such flag exists" read as "no host
    carries the flag". Once any host is marked, only marked hosts count, so a down marked host never makes
    an unmarked one (with no NAT config) an exit node.
- **Stable result.** The list is sorted by node name. The primary is the host with the lowest
  `exit_priority` (the VRRP master at steady state, priority `255 - exit_priority`), ties and unmarked hosts
  by node name, so the same inventory always gives the same zone. A cluster of `node-1` and `node-2`
  with `node-1` at the lower `exit_priority` gets exactly the zone it got before (`node-1,node-2`, primary
  `node-1`). If `node-2` has the lower priority the primary is now `node-2`; the old fixed primary ignored
  the priorities and could disagree with the VIP owner (`docs/egress-reference.md`).
- **When it is read.** Only when the zone does not exist yet (create step, after the VRF VNI is allocated).
  An existing zone is adopted exactly as before (`ensure_zone` still checks type and VRF) and never needs
  a healthy host, so a ready VPC keeps reconciling its gateway child during a host outage. No healthy exit
  host means `Wait` with the reason `no healthy exit node: ...` and a 10 s retry, not `Failed`: nothing is
  staged, so the retry is safe (ARC-03), and the VPC proceeds when an agent heartbeats. A database error
  while reading the hosts also waits. No pool configured is `Failed`, as for the SDN apply.
- **Controller setting.** `NEPHOS_EVPN_CONTROLLER`, default `evpn-controller-1`, read once by
  `nephos serve` in `build_engine` (worker roles) through `nephos_prov_vpc::evpn_controller_from_env()` and
  passed in `VpcCtx::evpn_controller`; the provider never reads the environment. Fail closed: a set but
  empty, blank, longer than 64 characters or otherwise invalid value (anything outside letters, digits,
  `-`, `_`, `.`) stops start-up with an error that names the variable; it never falls back to the
  default. Listed in the Configuration table of `docs/architecture.md`.
- **Drift detector.** `run_drift_detector` took `fn(String, u32) -> ZoneSpec`, which cannot carry a
  configured controller, so it now takes any `Fn(String, u32) -> ZoneSpec + Send + Sync`. The provider's
  `drift_zone_spec(controller)` returns specs with **no** exit nodes; for such a spec the detector checks
  the zone against the inventory instead of a fixed list: every exit node must be a registered exit host
  (marked hosts, or all hosts when none is marked, healthy or not, so a flapping heartbeat is not drift) and
  the primary must be one of the zone's exit nodes. A spec that does list exit nodes is compared as before.
  Drift findings only report; nothing is repaired.
- **Follow-up (not done).** The provider does not update the exit nodes of an existing zone: a zone keeps
  the exit nodes it was created with when hosts are added, marked or removed later, and `pve-client` has no
  zone update call (hotspot, outside this issue). The drift detector reports a zone whose exit nodes are no
  longer exit hosts. A zone update on change, and an admin setting for `exit_priority`, are separate issues.

## EVPN exit nodes follow host changes, and admins set the exit priority (#1025)

This closes the follow-up of #1022 above. Decided by the ANT FORGE orchestrator's brief for Tae
(2026-12-18); the gaps below were picked fail-closed by the builder.

- **Zone update.** `PveClient::update_zone(&ZoneSpec)` (`pve-client`, hotspot) does `PUT
  /cluster/sdn/zones/{zone}` with only `exitnodes` and `exitnodes-primary` (`delete=exitnodes-primary`
  when the spec has no primary). It re-reads the zone first: a foreign ID or a non-`evpn` zone is refused
  before any request (ISO-01), a zone with another VRF VXLAN ID or controller is a `Config` error, and an
  empty exit-node list is refused (a zone never loses all egress). It returns `ZoneUpdate::Changed`,
  `Unchanged` (same set, same primary; nothing is sent, so it is safe to repeat) or `Missing`. Like every
  other `pve-client` edit it only **stages**: the issue's "then apply" is the batched SDN applier (AD-05),
  which the provider asks with an apply ticket. A contract test (`zone_cases.rs`) runs on the nested PVE.
- **When the provider updates.** In `finish_ready`, for a VPC that already has its gateway (`status.
  gateway_id`), before the tunnel step. The initial create path is untouched: the zone is still created
  with the exit nodes derived at that moment. The step (`exit_sync.rs`) first waits for a ticket it took
  earlier (`status.apply_ticket`, reused: the field now means "the latest SDN apply ticket this VPC took"),
  then compares the zone with the inventory. If they differ it calls `update_zone`, takes one apply ticket
  and waits for it (`sdn apply: exit nodes updated`, 5 s). Once applied, the zone equals the inventory, so
  every further reconcile sends nothing and takes no second ticket (ARC-03). If the ticket request itself
  fails after the edit was staged, the next run sees an up-to-date zone and takes no ticket; the drift
  detector, which reads the *running* zones, reports it until some later apply lands.
- **What the zone should have** (`ExitNodes::update_for`). The candidates are those of #1022 (the marked
  hosts, or all hosts when none is marked). The zone is **left alone when no candidate is healthy** (the
  issue's "only when at least one healthy exit host exists"; also on a database error reading the hosts).
  Otherwise the exit nodes are the healthy candidates **plus the candidates the zone already has**, even
  when their agent is silent right now. **Gap picked by the builder (fail closed):** a missed heartbeat
  (> 300 s) must not remove an exit node from a live zone, because every change is an SDN apply and a
  network reload on the hosts (R-02) and the node may only be restarting. A node leaves when its host is
  deleted from the inventory or is no longer marked while another host is. A node that is not healthy yet is
  not added (a freshly registered host without an agent has no NAT or keepalived config). The primary is the
  lowest `exit_priority` among those nodes, ties by node name, so it follows the priority the admin sets.
  A two-node cluster `node-1`/`node-2` whose zone has `node-1,node-2` with primary `node-1` is not changed
  while both hosts are healthy and `node-1` has the lower priority or no priority is set (tested).
  A zone that has no primary, or one outside its list, gets the derived primary at the next reconcile.
- **What triggers a reconcile.** A ready VPC is only reconciled when asked, so two events ask every ready,
  not-deleting VPC (`request_exit_sync`: generation + 1, an `update` operation, `request_reconcile`, in the
  caller's transaction): an administrator changing an exit priority (only when the value really changed),
  and an agent enrolling (a host becoming healthy for the first time). The reconcile is a no-op for zones
  that already match. A host that is added in the inventory but not enrolled changes nothing. Removing a
  host has no API yet; the next reconcile of the VPC drops its node.
- **Admin API.** `PUT /api/admin/hosts/{id}/exit-priority` with `{"exit_priority": 0..=254}` and `DELETE`
  on the same path (a separate resource, so `PATCH /api/admin/hosts/{id}` keeps "null = keep"). Admin only
  (403 otherwise, 401 signed out, 404 unknown host, 400 for a missing or out-of-range value: the VRRP
  priority is `255 - exit_priority`, and the keepalived builder already refuses values outside 0..=254).
  Each call writes an `audit_log` row in the same transaction (`host.exit_priority.set` / `.clear`, target
  `host`, detail `{previous, exit_priority}`, written even when the value did not change). The overview's
  host entry (`HostCapacityView`) now carries `exit_priority` (absent when not marked).
- **Admin screen.** The host edit panel has an "Exit node" switch and an "Exit priority" field (0 to 254,
  lowest is primary); the table shows the priority. Saving sends the existing `PATCH` first (when a limit
  changed), then `PUT`/`DELETE` for the exit setting.
- **Marking the first host changes the exit set.** While no host is marked, every healthy host is an exit
  node. Marking one host makes it the only exit node, and its zones lose the others at the next reconcile.
  That is the existing rule of #1022 (a marked host is the only one with NAT config), now reachable. Mark
  all intended exit hosts, not just one, in a multi-host cluster.

## The API stores the Virtual Machine and volume spec at create time (#1027)

The engine rehydrates a resource from `resources.spec` and `resources.status` before every reconcile and
every delete (`engine_to_resource`). A Virtual Machine created through the API only had its
`virtual_machines` row, so both columns kept the default `{}` and the reconcile failed with
`stored spec is not valid JSON for kind "vm": missing field project_id`. Same class as #988/#990 (VPC and
subnet).

- **Spec follows the row.** `VmSpecStore` now rewrites `resources.spec` from the `virtual_machines` row
  (`row::load`, serialized as the typed `VmSpec`) at the end of `insert` and `update`, in the API's
  transaction. The row stays the source of truth; the provider already re-reads it on every call. Every
  spec-changing edit (resize, power, schedule, security groups) goes through `update`, so no edit leaves the
  column stale. Add-on selections and the SSH keys are not part of `VmSpec`.
- **Status is filled once.** `VmStatus` has required fields (`vmid`, `mac_address`, `power_state`), so the
  default `{}` status fails the same load right after the spec is fixed. The same statement therefore sets
  `resources.status` from the row, but only while it is still `{}`: the reconciler owns the column after its
  first run, and an edit must not race its writes. A VM created before this fix is repaired by its next edit.
- **Other creation paths of kind `vm`.** Restoring a snapshot as a new VM (`snapshot/restore.rs`) and
  starting an adoption (`adoptions/admission.rs`) insert their own `virtual_machines` row and now call the
  same helper after the address is reserved. Without it the restored copy could not provision and an adopted
  VM could not be deleted by the engine.
- **Audit of the other kinds** the engine rehydrates (the registered `TypedProvider`s):

  | Kind | Result |
  |---|---|
  | `vpc`, `subnet` | already write the spec (#990) |
  | `volume` | same bug: `VolumeSpec.size_gib` is required, `{}` fails. Fixed here: `VolumeSpecStore` writes the row's spec on `insert` and `update` |
  | `gateway` | fine: `GatewaySpec` and `GatewayStatus` have only defaulted fields, `{}` parses |
  | `route`, `tsnode` | fine: empty spec structs, status all defaulted |
  | `secgroup` | fine: `Value` spec and status |
  | `ip` (no provider), `lxc`, `image_import` (not engine kinds) | not rehydrated by the engine adapter |
- **Not changed.** No migration and no backfill of existing rows: a VM that was created before the fix and
  never edited keeps `{}` until its next edit. Such a VM never provisioned (the reconcile failed at once), so
  it has nothing to lose; delete and re-create it.
