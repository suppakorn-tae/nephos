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
5. **`stop.sh`**: kills both QEMU processes and removes the runner-side network.

Out of scope here (next issues): SDN, egress routing and the VPCs that use the lab network.

## Run it locally

Needs Linux with `/dev/kvm`, `qemu-system-x86`, `qemu-utils`, `sshpass`, `iproute2` and sudo —
plus the base image from `ci/pve/install.sh` (see `ci/pve/README.md`).

```sh
sudo ci/lab/net.sh   # bridge, taps, namespaces
ci/lab/boot.sh       # boots node-1 and node-2
ci/lab/cluster.sh    # forms the cluster, waits for quorum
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