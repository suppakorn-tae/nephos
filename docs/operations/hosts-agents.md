<!-- Guide to enrolling, sizing and maintaining Proxmox hosts and their Nephos agents. -->
# Hosts and agents

!!! warning "Test release"
    Nephos is a first test release: use it in a disposable lab. The full
    installation checklist on real hardware has not been verified end to end.

## What the agent does

The panel runs in Docker Compose. On each participating Proxmox host,
`nephos-node` runs separately as a systemd service. It pulls the panel's
desired configuration, applies NAT rules, VRF routes and keepalived settings,
configures VPC gateway containers, and reports what it applied.

![A panel host runs the Compose services. The server exchanges configuration and status with the nephos-node agent on node-1 and node-2. Each agent works against its local Proxmox host, which has SDN and storage.](deployment-overview.drawio.svg)

Nephos places VPC gateways only on hosts with an enrolled agent that has
checked in recently. Keep a host [draining](../user/administration.md#pause-placements)
until its agent has enrolled and reported. Prepare Proxmox SDN and storage as
described in [Install Nephos](../install/README.md).

## Enrol a host

1. In `GET /api/admin/hosts`, find the host and note its `id`, `name` and
   `pve_node`. On that host, install the verified agent binary at
   `/usr/local/bin/nephos-node`, then install the prerequisites and the
   [systemd unit](https://github.com/suppakorn-tae/nephos/blob/main/deploy/nephos-node.service)
   as described in the [deployment guide](https://github.com/suppakorn-tae/nephos/blob/main/deploy/README.md#proxmox-host-agent).
2. As an administrator, call `POST /api/admin/agent-tokens`. The API shows the
   token once. It works for one enrolment and expires after 15 minutes.
3. On the Proxmox host, run the enrolment command as root. Use your panel's
   HTTPS URL and the `name` and `pve_node` from step 1.

    ```sh
    nephos-node enrol --panel-url https://cloud.example.com \
      --hostname node-1 --pve-node node-1 --token-file -
    ```

    Supply the token on standard input and close the input. The panel signs
    the agent's client certificate. On later connections the agent proves its
    identity with that certificate, and the panel matches its fingerprint to
    the host record.
4. Enable and start `nephos-node.service`. The unit waits for the network and
   requires the enrolment record at `/var/lib/nephos-node/enrolled.json`.

    **Expected result.** `GET /api/admin/hosts` shows `enrolled: true` for the
    host. Check that `agent_version` appears and `agent_seen_at` advances as
    the running agent reports.

### Reset an agent identity

Use a reset when a host's identity is compromised or stale, for example after
a rebuild or when its certificate needs replacing. If the agent has simply
stopped reporting, first check the [operator runbook](runbook.md#proxmox-or-host-agent).

1. As an administrator, call `POST /api/admin/hosts/{id}/agent-reset`. This
   clears the stored fingerprint and removes the enrolment token record tied
   to that host. The panel stops accepting the old certificate for that host.
   The reset is idempotent. It returns `204` even if the host was already
   reset, or `404` if the host ID is unknown.
2. If the old enrolment record still exists on the host, stop the service and
   move `enrolled.json` out of the agent state directory. The agent skips
   enrolment while that record is present. Create a fresh token, enrol again,
   and start the service. Successful enrolment writes a new local identity.

## Capacity limits

In **Administration → Hosts**, choose **Edit** on a host. The panel saves the
limits through `PATCH /api/admin/hosts/{id}` and rejects values that would
reduce capacity below what Nephos has already allocated.

- **Thread limit.** **Nephos may use (threads)** defaults to all hardware
  threads. For Virtual Machine placement, the limit sets the largest vCPU
  count per machine. The limit multiplied by the **CPU overcommit ratio**
  sets the host's total vCPU capacity. This setting controls placement only.
- **Memory limit.** **Nephos may use (GiB memory)** defaults to the host's
  memory minus 4 GiB, with a floor of zero. Nephos checks that Virtual Machines
  and gateways fit within that memory budget without overcommit. The API takes
  `memory_limit_mib` in MiB.

The reserve is the memory above the limit. Leave room for Proxmox itself,
the ZFS ARC, Ceph OSDs and any Virtual Machines or containers you run outside
Nephos. Include their memory yourself when sizing the reserve. Nephos scopes
guest management to its own Proxmox pool and checks the guest tag, pool and ID
range. See the [deployment sizing notes](https://github.com/suppakorn-tae/nephos/blob/main/deploy/README.md#system-requirements)
and [Hosts in Administration](../user/administration.md#hosts).

## Updating the agent

Release tags use `vX.Y.Z`. The matching Compose image tag for `NEPHOS_VERSION`
is `X.Y.Z`. For a manual agent update, download `nephos-node-x86_64-linux` and
its `.minisig` file from the target release. Put both files next to a trusted
copy of [`deploy/nephos-release.pub`](https://github.com/suppakorn-tae/nephos/blob/main/deploy/nephos-release.pub)
and verify the binary before installing it.

```sh
minisign -V -p nephos-release.pub -m nephos-node-x86_64-linux
```

After verification, replace the agent binary and follow the
[deployment guide](https://github.com/suppakorn-tae/nephos/blob/main/deploy/README.md#proxmox-host-agent)
to install the release's unit and restart the service. Check the agent's
reported version after restart. See [Upgrade and recovery](upgrade.md) for
the control-plane procedure.

## When the agent is down

The last applied configuration stays in force. A dashboard indicator for a
down agent or stale configuration is **not available yet**. In
`GET /api/admin/hosts`, check `agent_seen_at` for the most recent contact and
compare `applied_version` with `config_version` to see whether the agent has
reported applying the latest configuration. On the affected host, check the
`nephos-node` service and its journal. Follow the
[operator runbook](runbook.md#proxmox-or-host-agent) to diagnose the fault and
verify recovery.
