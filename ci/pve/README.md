# Nested Proxmox VE 9 for the contract tests

`pve-client` talks to Proxmox, and Proxmox changes between majors (risk R-06). The
`pve-contract` workflow (`.github/workflows/pve-contract.yml`) boots a real Proxmox VE 9 inside
QEMU on a GitHub-hosted runner and runs `cargo test -p pve-client --features contract` against it.
Only the runner's localhost is involved; no home-lab host is ever contacted, and fork PRs get no
secrets (there are none).

## When it runs

| Trigger | Condition |
|---|---|
| Pull request | has the label `needs-pve`, or touches `crates/clients/pve-client/**`, `ci/pve/**` or the workflow itself |
| Nightly (03:17 UTC) | on `main`; it also keeps the cached disk from expiring (GitHub drops caches unused for 7 days) |
| Manual | `gh workflow run pve-contract.yml` |

It is not part of the required `ci-ok` check. Add the label `needs-pve` to a PR whose change needs it.

## How it works

1. **KVM**: the runner's `/dev/kvm` is opened to all users with a udev rule.
2. **Install (cache miss only)**, `install.sh`: downloads the pinned ISO `proxmox-ve_9.3-1.iso`,
   verifies its SHA-256, embeds `answer.toml` with `proxmox-auto-install-assistant prepare-iso`
   (the `.deb` is pinned and checksummed too), and runs the unattended installer under QEMU until it
   powers off. The result, a 32 GiB sparse qcow2 with ext4 + LVM-thin, is saved with
   `actions/cache` under the key `pve-base-<hash of lib.sh, answer.toml, install.sh>`.
   Changing the ISO version, the answer file or the install script therefore rebuilds the image.
3. **Boot**, `boot.sh`: starts QEMU on a copy-on-write overlay of the base image (the base is never
   written), forwards `127.0.0.1:8006` (API) and `127.0.0.1:2222` (ssh) and waits for the API.
4. **Provision**, `provision.sh` + `provision-remote.sh` (idempotent, runs on every boot): creates
   pool `nephos`, role `Nephos`, user `nephos@pve`, token `nephos@pve!panel` (privilege-separated;
   the secret is new on every run), and the template VM `10000` (tag `nephos-managed`, in the pool,
   guest-agent channel enabled). The role has VM, pool and datastore privileges on `/pool/nephos`,
   `/storage/local-lvm` and `/storage/nephos-fixtures` only (ISO-02), plus `VM.Console` for the
   contract tests (`Datastore.AllocateSpace` covers importing and removing fixture volumes). It writes the `PVE_CONTRACT_*` variables the tests
   read (see `crates/clients/pve-client/tests/contract.rs`) to `$GITHUB_ENV` and
   `~/pve-nested/contract.env`.
   For SDN it also installs FRR if missing, creates the shared EVPN controller `evpn1` (ASN 65000,
   peer = the node itself) and gives the token `SDN.Allocate/Audit/Use` on `/sdn` (role `NephosSdn`).
   The role `NephosClusterFirewallFixture` (`Sys.Modify` on `/`) exists **for the test only**: Proxmox
   refuses to create cluster security groups and IP sets without it, which ISO-02 does not allow the
   product token; see issue #24.
5. **Test**: `cargo test -p pve-client --features contract --test contract` and
   `cargo test -p nephos-prov-image --features contract --test contract` (the image
   test-boot lifecycle; its VMID fixture is `PVE_CONTRACT_TESTBOOT_VMID`).

The nested guests cannot use KVM (the runner is itself a VM), so the template sets `kvm=0`; it has
an empty 1 GiB disk, which is all clone/start/stop/delete need. No OS image is downloaded.

On failure the job uploads the artifact `pve-diagnostics` (installer screenshot and serial logs, PVE
service logs).

## Run it locally

Needs Linux with `/dev/kvm`, `qemu-system-x86`, `qemu-utils`, `xorriso`, `sshpass`, `netcat-openbsd`,
`curl`, `openssl`, ~6 GiB RAM, and sudo (to `dpkg -i` the assistant if it is not installed).

```sh
ci/pve/install.sh      # once: ~2 GB download, unattended install into ~/pve-nested/pve-base.qcow2
ci/pve/boot.sh         # boots a throw-away overlay
ci/pve/provision.sh    # pool, token, template -> ~/pve-nested/contract.env
set -a; . ~/pve-nested/contract.env; set +a
cargo test -p pve-client --features contract --test contract
ci/pve/stop.sh
```

Browse the nested Proxmox at `https://127.0.0.1:8006` (user `root@pam`, password in `lib.sh`; the
VM exists only on your machine). Variables: `PVE_WORK` (default `~/pve-nested`), `PVE_HTTPS_PORT`,
`PVE_SSH_PORT`, `PVE_MEM`, `PVE_CPUS`; `PVE_ALLOW_TCG=1` runs without KVM (hours, not for CI).

## Changing things

- New Proxmox minor: bump `PVE_ISO_VERSION` and `PVE_ISO_SHA256` in `lib.sh` (checksums are in
  `https://download.proxmox.com/iso/SHA256SUMS`); the cache key changes by itself.
- More contract tests need more fixtures: extend `provision-remote.sh` (not the install), so the
  cached disk stays valid.
- Privileges: if a new `pve-client` call needs a privilege, add it to `PRIVS` in
  `provision-remote.sh` and say so in the PR; ISO-02 forbids granting anything at `/`,
  except the read-only `Sys.Audit` decided on #11.

## Timings

Measured on `ubuntu-latest` (4 vCPU, 16 GB, KVM), first runs of PR #116:

| Run | Whole job | Of which |
|---|---|---|
| Cold (no cached disk) | about 6 min | QEMU/apt 0.5, tests build 1, ISO download + checksum + prepare + unattended install **3.7**, cache save 0.3, boot + provision 0.6, tests 0.1 |
| Warm (disk from cache) | 2 to 2.7 min | cache restore 0.6, boot + provision 0.5, tests built from rust-cache 0.6, tests 0.1 |

Targets from the issue: cold < 25 min, warm < 10 min. A pull request can only read caches of its
own branch and of `main`, so the first run after a change to `lib.sh`, `answer.toml` or `install.sh`
is cold until the nightly (or a merge) has saved the new image on `main`.

## Findings that shaped the setup

- Proxmox 9.3 answers `GET /version` only with `Sys.Audit` on `/`, so the token gets that one
  read-only privilege in role `NephosNodeAudit`, on top of the pool-and-storage role. Decision #11:
  `Sys.Audit` on `/` is the accepted exception to ISO-02's pool-only rule.
