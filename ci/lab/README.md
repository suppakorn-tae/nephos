# Two-node nested Proxmox VE lab

The `pve-lab` workflow (`.github/workflows/pve-lab.yml`) boots a **two-node** nested Proxmox VE
cluster — `node-1` and `node-2` — with a shared lab network, on a GitHub runner, from the same
cached base image as the contract tests (`ci/pve/`). The egress work (#31 chain) is proven on it
before it ever touches a real host. Only the runner's localhost is involved; no real host is ever
contacted.

## When it runs

| Trigger | Condition |
|---|---|
| Pull request | has the label `needs-lab` |
| Nightly (04:17 UTC) | on `main`; it also keeps the cached disk from expiring |
| Manual | `gh workflow run pve-lab.yml` |

It is not part of the required `ci-ok` check. Add the label `needs-lab` to a PR whose change needs it.

## Layout

| Piece | Address | Notes |
|---|---|---|
| node-1 ssh / web | `127.0.0.1:2221` / `127.0.0.1:8011` | runner-side forwards of NIC 1 (user-net) |
| node-2 ssh / web | `127.0.0.1:2222` / `127.0.0.1:8012` | runner-side forwards of NIC 1 (user-net) |
| cluster underlay | `10.99.0.11/24` (node-1), `10.99.0.12/24` (node-2) | untagged on `vmbr1`, the corosync link |
| lab network (VLAN 98) | `198.51.100.11/24` (node-1), `198.51.100.12/24` (node-2) | on `vmbr1.98`, tagged through `labbr0` |
| router (namespace) | `198.51.100.1/24` on VLAN 98, `203.0.113.1/32` on `lo` | the uplink; `203.0.113.1` stands for "the internet" |
| homelan (namespace) | `192.168.10.5/24` on VLAN 10 | stands for the home LAN the VPCs must not reach |
| EVPN VPC (`vpc.sh`) | subnet `172.16.4.0/24`, gateway `172.16.4.1`, on vnet `labv` | both nodes are exit nodes; VRF `vrf_labz`; see *The EVPN VPC* |

Both nodes' NIC 2 is a tap (`lab1`/`lab2`) on the bridge `labbr0`; NIC 1 is QEMU user-net with the
forwards above. The bridge itself is plain: 802.1Q tags pass through untouched, and the VLAN work
happens inside the nodes (`vmbr1`, `vmbr1.98`).

## How it works

1. **KVM** and the **base image**: as in `ci/pve/` — the installed disk `~/pve-nested/pve-base.qcow2`
   is shared (same cache key) and never written.
2. **`net.sh`** (sudo): bridge `labbr0`, taps `lab1`/`lab2` owned by the invoking user (so QEMU can
   open them without root), and the namespaces `router` and `homelan` as in the table.
3. **`boot.sh`**: two copy-on-write overlays of the base image, one QEMU per node, waits for ssh and
   the PVE API of both.
4. **`cluster.sh`** (idempotent): hostnames `node-1`/`node-2` + `/etc/hosts` + fresh certificates,
   `vmbr1` with the underlay and the VLAN-98 subinterface, root ssh keys between the nodes, then
   `pvecm create nephos-lab --link0 10.99.0.11` on node-1 and
   `pvecm add 10.99.0.11 --link0 10.99.0.12 --use_ssh` on node-2; waits until `pvecm status` shows
   `Quorate: Yes` with 2 nodes.
5. **`vpc.sh`** (idempotent): installs FRR on both nodes, creates the EVPN controller `evpn1`, the
   zone `labz` (both nodes as exit nodes) and the vnet `labv` with subnet `172.16.4.0/24`, applies
   the SDN and waits for the task, then creates unprivileged container `10100` on node-2 inside the
   vnet and checks that `vrf_labz` exists on both nodes and that the container pings the gateway.
   See *The EVPN VPC* below.
6. **`stop.sh`**: kills both QEMU processes and removes the runner-side network.

Out of scope here (next issues): egress routing on top of the VPC — NAT and keepalived.

## The EVPN VPC

`vpc.sh` builds the VPC the way Nephos builds it — the same API calls `pve-client` makes — and
proves it with a container inside:

| Piece | Value | Notes |
|---|---|---|
| EVPN controller | `evpn1`, ASN 65000 | peers are the two nodes' underlay addresses |
| EVPN zone | `labz` | VRF VXLAN 4000, MTU 1450; exit nodes `node-1` + `node-2`, primary `node-1` |
| VRF | `vrf_labz` | one per node; the routing table is **auto-assigned** (below) |
| VNet | `labv` | VNI 5000; PVE names the bridge after the vnet, so containers attach with `bridge=labv` |
| Subnet | `172.16.4.0/24`, gateway `172.16.4.1` | no SNAT (egress is out of scope); PVE puts the gateway in the zone VRF of **both** nodes (anycast) |
| Test container | `10100` on node-2 | unprivileged Debian 13 at `172.16.4.10/24`; checked by pinging the gateway |

The VRF's routing table is not fixed: PVE creates the VRF with `vrf-table auto`, so ifupdown2
picks the id at apply time. On the last green lab run both nodes reported table **1001**
— re-check any time with:

```sh
. ci/lab/lib.sh
lab_ssh 1 ip vrf show           # lists vrf_labz and its table
lab_ssh 1 ip vrf show vrf_labz  # "<name> <table>"
```

## MTU

The zone runs MTU 1450 (AD-12): 50 bytes of room for VXLAN's overhead on the
1500-byte underlay, with no change to switches or host MTU (R-04, spike #3).
`ci/lab/mtu.sh` (idempotent) adds a second unprivileged container `10101`
(`172.16.4.11/24`, MTU 1450) on **node-1**, next to `10100` on node-2, and
`ci/lab/check-mtu.sh` proves the path end to end with five numbered assertions:

1. the host-side veth of `10100` (`veth10100i0` on node-2) reports `mtu 1450`
   — PVE's `net0 mtu=` sets the veth; the container's `eth0` keeps the distro
   default 1500;
2. `ping -M do -s 1422` (1422 + 28 = 1450) passes between `10100` and `10101`
   across the two nodes — no fragmentation;
3. one byte more (`-s 1423`) is refused with "Frag needed and DF set
   (mtu = 1450)" — the 1450 limit is really applied;
4. 50 MiB of bulk TCP (`nc`) from `10101` to `10100` completes within 120 s with
   the right byte count;
5. `ping -M do -s 1422 203.0.113.1` passes through the egress from #270.

Run them after `vpc.sh` and the egress step: `ci/lab/mtu.sh && ci/lab/check-mtu.sh`.

Result on the last green lab run: run 48527751760 (head `3aca9ec`, 2026-12-10) —
all five assertions passed in 74 s: `veth10100i0` reports `mtu 1450`; 1450-byte
packets cross between the nodes unfragmented; the 1451-byte packet is refused
with "Frag needed and DF set (mtu = 1450)"; 50 MiB of bulk TCP moved in 50 s
(limit 60 s); and a full-size packet reached "the internet" through the egress.

## The VPC firewall

`ci/lab/firewall.sh` (#373, #726) builds a second VPC (zone `labz2`, vnet `labv2`,
`172.16.5.0/24`, container `10102` on node-1), enables the Proxmox guest firewalls
(`policy_in=DROP`, the per-interface `firewall=1` flag) and applies the **real VPC
firewall provider**: it builds `nephos-node --release` and applies
`ci/lab/fixtures/firewall-node-<n>.json` (the egress sections plus `vpc_firewalls`
for both VPCs with the FW-01 defaults — no inbound rules, outbound allow) twice per
node; the second run must print exactly "nothing to change". The agent renders the
`ip nephos_vpc` nft table; no hand-written VNet rules remain. `check-firewall.sh`
judges seven numbered assertions: intra-VPC ping, outbound, no traffic between the
VPCs (both directions), no inbound from outside, an explicit tcp/22 accept (agent
apply of a variant fixture) that lets only that through, the FW-03 rule-change
timing, and the `nft list table ip nephos_vpc` proof on both nodes. The later
`nat-node-<n>.json` fixtures carry the same `vpc_firewalls` (plus the tcp/8080
inbound accepts the NAT probes need) so the NAT step keeps the table.

## SDN apply

Spike #2 (R-02, AD-05): what does a cluster-wide SDN apply — the
`PUT /cluster/sdn` the engine's batched applier calls — do to traffic that is
already running? `ci/lab/sdn-apply.sh` measures it on this lab, after the MTU
step:

- it starts the issue's traffic from container `10100`: a ping every 0.2 s to
  `172.16.4.11` (the other container, across the hosts) and to `203.0.113.1`
  ("the internet"), each for 120 s in the background;
- then three rounds; each round creates the throwaway VNet `labtmp` (VNI 5099)
  in zone `labz`, applies the SDN and waits for the task, deletes `labtmp` and
  applies again — six timed applies in all, each timed from the apply call to
  its task finishing;
- after the rounds it reads the ping files and prints **one table**: one row
  per round and target with the round's two apply seconds (`create+delete`),
  the pings lost while that round's applies ran, and the longest gap between
  consecutive ping replies. Losses and gaps are attributed to the round whose
  window contains the reply that ended them. Shape of the table:

  ```
  round  target         apply_s  lost  longest_gap_s
  1      172.16.4.11    7+8      0     0.42
  1      203.0.113.1    7+8      1     0.42
  ...
  ```

- the run **fails only if any longest gap exceeds 5 s** — a running VM should
  not notice an apply. Small packet loss passes: the numbers are the point
  (they decide whether AD-05's 3 s debounce stands; see
  [docs/dev-decisions.md](../../docs/dev-decisions.md)). Two more assertions
  guard the measurement itself: both ping files must be complete (ping's own
  statistics parsed), and the loss must stay small (a path down for most of
  the run would hide gaps behind its own silence).

The throwaway VNet is deleted and applied again at the end, and the script
starts by cleaning up a leftover `labtmp`, so re-running it (or a workflow
re-run) gives the same result.

Result on the last green lab run: run 48544717598 (head `d090172`, 2026-12-10) —
passed: six applies (3 rounds × create+delete), each 7 s after the create and
8 s after the delete; the cross-host leg lost nothing (580/580 received,
longest gap 1.08 s) and the egress leg received 576/589 — 13 lost, distributed
4+5+4 across the rounds with no gap over 1.06 s; worst gap 1.08 s against the
5 s limit (total 126 s).

## The pseudo-public NAT lab

Issue #735 (IP-03, IP-07, R-01): a pseudo-public address reachable from the
LAN and from another VPC (hairpin). `ci/lab/nat.sh` (setup, after the egress
step) and `ci/lab/check-nat.sh` (assertions) use the real agent via
`apply-file` — nothing in the scripts hand-writes nft/ip/keepalived rules.

| Piece | Address | Notes |
|---|---|---|
| Pseudo-public pool (VLAN 40) | `10.10.40.0/24`, gateway `10.10.40.1` | the nodes' `vmbr1.40` (the lab-facing bridge, node-1 `10.10.40.11`, node-2 `10.10.40.12`); the gateway lives in the runner `router` netns (`rtr0.40`) |
| LAN client | `10.10.40.50` on `home0.40` (VLAN 40) in the `homelan` netns | reaches `10.10.40.101` on-link, as a normal LAN address |
| Public address (VIP) | `10.10.40.101` on `vmbr1.40` | 1:1 pair to VM-A; keepalived instance `nat-735b0001` (VRID 40, priority 150/100) holds it on the master |
| Pair target | VM-A = container `10100` (`172.16.4.10`, VPC 1, node-2) | a tiny HTTP responder on port 8080 answers the probes |
| Hairpin source | VM-B = container `10103` (`172.16.6.20`, VPC 2, node-1) | VPC 2 is zone `laby` / vnet `layv` (VNI 5002, VRF VXLAN 4002) |
| Pair | `10.10.40.101` ⇄ `172.16.4.10`, `vrf_id 4000`, `vmbr1.40`, routing `10.10.40.0/24` via `10.10.40.1` | plus both VPCs' subnet SNAT (VPC 1 on `vmbr1.98`, VPC 2 on `vmbr1.98`) and one `arp_probes` entry |

`nat.sh` creates the pool interface and VPC 2 (create-only-when-missing, one
SDN apply), builds `nephos-node --release` and applies
`ci/lab/fixtures/nat-node-<n>.json` twice per node (the second run must print
exactly "nothing to change", the same idempotency proof as the egress step),
pushes `netcat-openbsd` into both containers (the `mtu.sh` pattern) and starts
the responder. CT 10100's guest firewall (set to `policy_in=DROP` by the
firewall step, #373/#566) would drop the pair's inbound probes, so `nat.sh`
adds one explicit inbound accept for tcp/8080 from the pool subnet
(`nephos-lab:nat-735b-http`). `check-nat.sh` then judges:

1. the LAN client `10.10.40.50` reaches `10.10.40.101:8080` (SNAT/DNAT through
   the VRF plus the VRRP VIP on the master);
2. VM-B (`172.16.6.20`) reaches the same address — hairpin: the `0x40000000`
   mark, realm-4000 routing and guard accept, source-translated to
   `10.10.40.101`;
3. with keepalived stopped on **both** nodes (the VIP gone everywhere) the
   same probes **fail** — the test cannot pass on a stale table;
4. on the master, the `inet nephos` table carries the hairpin
   `zone`/`pre`/`guard`/`post` lines and `ip rule show` carries the pref-840
   hairpin rule (plus pref-800/860), with keepalived holding the VIP.

Run them after the egress step: `ci/lab/agent-egress.sh && ci/lab/check-egress.sh && ci/lab/nat.sh && ci/lab/check-nat.sh`. The workflow chains them the same way.

### Failover of the public address

Issue #732 (IP-03, R-01): the pseudo-public address keeps working when the
MASTER exit node fails over. `ci/lab/check-nat-failover.sh` runs after
`check-nat.sh` (its own workflow step) and shares the probe helpers
(`nat_vip_on`, `rule_840_on`, `lan_probe`, `hairpin_probe`) with it through
`ci/lab/lib.sh`. It stops keepalived on the MASTER **only** and judges:

1. before the failover exactly one node holds `10.10.40.101` and the LAN probe
   works through it;
2. within 90 s of the stop the VIP is on the other node;
3. that node carries the pref-840 hairpin rule (fwmark `0x40000000` to
   `172.16.4.10`);
4. the LAN probe works again within the same 90 s;
5. so does the hairpin probe from VM-B (`172.16.6.20`), but only when the new
   MASTER is VM-B's node (node-1). The hairpin forward rule (pref 840) is
   owner-only, so a hairpin from a VM on a node that does not own the VIP is
   not carried (`docs/dev-decisions.md`, #947). In the normal run node-2 takes
   over, so the lab reports this as a **known gap** (assertion 5 SKIPPED)
   instead of claiming it;
6. after keepalived is started again on the old MASTER exactly one node holds
   the VIP and the LAN probe still works; when that node is VM-B's node the
   pref-840 rule is back and the hairpin probe works too (this is where the
   hairpin is proved after a failover and failback).

All waits are bounded, and an `EXIT` trap starts keepalived on both nodes
whether the script passes or fails. Run it after the NAT step:
`ci/lab/check-nat.sh && ci/lab/check-nat-failover.sh`.

## Run it locally

Needs Linux with `/dev/kvm`, `qemu-system-x86`, `qemu-utils`, `sshpass`, `iproute2` and sudo —
plus the base image from `ci/pve/install.sh` (see `ci/pve/README.md`).

```sh
sudo ci/lab/net.sh   # bridge, taps, namespaces
ci/lab/boot.sh       # boots node-1 and node-2
ci/lab/cluster.sh    # forms the cluster, waits for quorum
ci/lab/vpc.sh        # EVPN VPC + test container, waits for the SDN apply
. ci/lab/lib.sh && lab_ssh 1 pvecm status && lab_ssh 2 pvecm status
ci/lab/stop.sh
```

Browse the nodes at `https://127.0.0.1:8011` (node-1) and `https://127.0.0.1:8012` (node-2), user
`root@pam`, password in `ci/pve/lib.sh`. Note the port overlap with `ci/pve/` (node-2 ssh uses
2222): do not run the single-node contract VM and the lab at the same time, or override the ports
(`LAB_SSH_PORT_2`, `LAB_HTTPS_PORT_2`, …). Each node gets `LAB_MEM` (default 5120 MiB) and
`LAB_CPUS` (default 2).

## Timings

Measured on `ubuntu-latest` (4 vCPU, 16 GB, KVM):

| Run | Whole job | Of which |
|---|---|---|
| Warm (disk from cache) | ~2 min | boot ~32 s, cluster ~50 s |

A cold run (cache miss) also runs `ci/pve/install.sh` once, which adds roughly 20 min; the nightly
schedule keeps the cached disk warm so this is rare.