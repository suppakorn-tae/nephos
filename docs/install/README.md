<!-- Self-hosted installation and first sign-in guide. -->
# Install Nephos

Review the prerequisites and steps for the checked-in Compose example.

!!! warning "Early development"
    See the [v0.2.0 test release notes](../releases/v0.2.0.md) before trying the checked-in [Compose example](https://github.com/suppakorn-tae/nephos/blob/main/deploy/README.md) in a disposable lab. A clean installation and the real-hardware checks below have yet to be verified as a complete release workflow. Automated real-host checks are still pending.

!!! note "Before you begin"
    1. Prepare a panel machine with Docker Compose and Proxmox VE 9 hosts. The [system requirements](https://github.com/suppakorn-tae/nephos/blob/main/deploy/README.md#system-requirements) give starting sizes: 2 vCPU, 2 GiB memory and 20 GB disk for the panel; 4 threads and 16 GiB memory per host. Use two exit nodes for failover. Expected result: the panel and hosts meet these starting sizes.

    2. Create a Proxmox pool named `nephos` and reserve guest IDs 10000 and up for Nephos. Its default guard also requires the `nephos-managed` tag. Scope the API token to the pool and the storage it needs, plus SDN access. The [lab provisioning reference](https://github.com/suppakorn-tae/nephos/blob/main/ci/pve/provision-remote.sh) lists the pool, storage and SDN privileges and applies them to both user and privilege-separated token. It also grants read-only `Sys.Audit` on `/` for Proxmox VE 9.3. Do not copy its fixture-only firewall role or its test token setup. Nephos guards other guests from changes; a narrowly checked recovery for a newly created untagged guest is described in the [architecture](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md). Expected result: the token has no guest write access outside the Nephos pool.

        The Nephos Proxmox token **must** have `VM.Audit` on `/vms` with propagation enabled and no `NoAccess` ACL on individual guests, because hidden guests cannot be scanned before disk deletion.

    3. Prepare Proxmox SDN EVPN, FRR, host bridges, and storage for guest disks, images and backups. The existing bridges and VLAN interfaces must match your own exit-node configuration on each host. Provide storage with enough free space and the appropriate content types on the hosts that use it. See the [architecture](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md) and [lab setup](https://github.com/suppakorn-tae/nephos/blob/main/ci/pve/README.md) for context. Expected result: both hosts can use the intended SDN and storage.

    4. Check your own network. The commands below are **examples**, not a network configuration. Replace every placeholder with your own values. Check each exit node and consult your switch and router configuration; a host command alone cannot prove a trunk or router policy.

        - Trunk a pseudo-public VLAN and an egress VLAN to every exit node, e.g. `<pseudo-public VLAN>` and `<egress VLAN>`. Example check on each host: `ip -d link show`. Expected result: the intended VLAN interfaces are present and the switch trunks carry both VLANs.
        - Carry full-size VXLAN packets on the underlay: guest MTU 1450 plus 50 bytes overhead requires host links with MTU 1500 (AD-12). Example check from `node-1`: `ping -M do -s 1472 <other-host-underlay-ip>`. Expected result: packets reach `node-2` without fragmentation.
        - Turn off VXLAN tunnel offload on each host's underlay interface. Some NICs break guest TCP inside VXLAN with it on (about 6 Mbit/s and constant retransmits in one direction). Example: `ethtool -K <underlay-interface> tx-udp_tnl-segmentation off tx-udp_tnl-csum-segmentation off`, kept across reboots with a `post-up` line of the same command under that interface in `/etc/network/interfaces`. Expected result: `ethtool -k <underlay-interface> | grep udp_tnl` shows both settings off on every host, and an `iperf3` run between guests on different hosts is fast in both directions.
        - Route the pseudo-public range and egress address back to the exit nodes. Example check on the upstream router: `ip route get <pseudo-public-address>` and `ip route get <egress-address>`. Expected result: both routes lead to the intended exit-node network.
        - Allow gratuitous ARP on switches and routers. Some devices cache ARP entries. Example check on a peer during a controlled failover: `ip neigh show`. Expected result: the address moves to the new exit node's link-layer address promptly.

    5. Arrange private DNS and access to the panel. Resolve the panel name, for example `cloud.example.com`, to its private address on the LAN. Provide remote access through your tailnet, using a subnet router or Tailscale on the panel host. Restrict access to trusted networks: the Compose example publishes ports on the host and does not itself enforce private-only access. Expected result: authorized LAN and tailnet clients can reach the panel, while the public internet cannot.

    6. Prepare DNS-01 separately. The checked-in Caddy setup needs a Cloudflare API token with **Zone → DNS → Edit** for the panel domain's zone. DNS-01 proves control of the domain for a certificate; it does not provide private DNS or tailnet routing. Expected result: Caddy can request a certificate without exposing the panel to the internet.

    7. Plan for the host agent. `nephos-node` runs on each participating Proxmox host, outside Compose; it handles host-side networking and gateway operations. Its [service definition](https://github.com/suppakorn-tae/nephos/blob/main/deploy/nephos-node.service) documents enrolment and the service. The [deployment notes](https://github.com/suppakorn-tae/nephos/blob/main/deploy/README.md#update) describe release binary verification. Expected result: hosts intended for Nephos have an enrolled agent; hosts without one are not used for placement.

## Install

Run these steps in the `deploy` directory of a checkout containing the [Compose example](https://github.com/suppakorn-tae/nephos/blob/main/deploy/compose.yaml).

1. Copy and edit the environment file:

    ```sh
    cp .env.example .env
    $EDITOR .env
    ```

    Set `NEPHOS_DOMAIN` to your panel name, `POSTGRES_PASSWORD` to a strong password, `CF_API_TOKEN` to the DNS-01 token, and `NEPHOS_BOOTSTRAP_ADMIN` to the first administrator's username. The example defaults to `admin`. `NEPHOS_VERSION` defaults to `latest`; pin it to a matching available image tag when using a release. Expected result: `.env` contains your settings and secrets.

2. Create the version-1 JSON encryption keyring, as in the environment example:

    ```sh
    printf '{"version":1,"active_key_id":"k1","keys":{"k1":"%s"}}\n' "$(head -c 32 /dev/urandom | base64)" > master.key && chmod 600 master.key
    ```

    Expected result: `master.key` exists with restricted permissions. Back it up securely outside the database and its backups; keep it and `.env` out of version control.

3. Start the stack:

    ```sh
    docker compose up -d
    ```

    Expected result: Compose starts PostgreSQL, the server, dashboard and Caddy. Caddy requests the certificate through DNS-01.

## First sign-in

1. Read the server logs on first start:

    ```sh
    docker compose logs nephos
    ```

    Expected result: the one-time password for `NEPHOS_BOOTSTRAP_ADMIN` appears. Save it securely; an existing administrator skips bootstrap.

2. Open `https://cloud.example.com`, using your own panel name, from an authorized client. Sign in with the bootstrap username and one-time password. Expected result: the dashboard opens over HTTPS. Unset `NEPHOS_BOOTSTRAP_ADMIN` after bootstrap, as instructed by the server log.

## Verify

1. Confirm the dashboard loads over the private LAN and, separately, over your tailnet. Expected result: the browser trusts the certificate and both authorized paths work.

2. **Network checks:** On a suitable test installation, build one test VPC with Virtual Machines on different hosts. These steps check behavior on your hardware. Expected result: the test VPC and its guests are ready.

    !!! warning
        These checks depend on working provisioning and network setup; a complete first-install workflow on real hardware is not verified yet. CI has exercised egress and MTU in nested-lab scenarios #270 and #355. The SDN apply measurement in #356 is not available yet.

3. From a test Virtual Machine, check egress to a reachable external endpoint. Then check a full-size packet to the other host's guest, for example `ping -M do -s 1422 <other-guest-ip>`. Expected result: egress works and the cross-host ping succeeds without fragmentation.

4. During a short continuous ping, stop keepalived on the active exit node in a controlled test, then restore it. Expected result: traffic resumes through the standby and addresses move. Record the interruption and check your router's ARP cache if it persists.

5. Run a short ping while an SDN change is applied. Expected result: record packet loss and the longest interruption; investigate extended loss. Delete the test VPC and its test resources afterward. Expected result: the test resources are removed.

## Next steps

- [Operator incident runbook](../operations/runbook.md)
