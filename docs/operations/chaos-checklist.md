<!-- Step-by-step manual chaos tests: fail the control plane on purpose and verify it recovers. -->

# Manual chaos checklist

Fail the control plane on purpose and verify that Nephos recovers by
itself: jobs resume, nothing is duplicated, and running Virtual Machines
keep working. The architecture lists this as the manual chaos test level:
*kill the panel mid-create, stop node-1, drop quorum*
([architecture](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md#testing)).
Each scenario below says what to do, what to expect, and how to recover.

!!! warning
    These tests are destructive. Run them on a lab or disposable
    installation — a nested Proxmox VE 9 installation is enough — never
    on production, and coordinate every step with the Proxmox
    administrator. A live rehearsal on a disposable installation remains
    to be performed by Tae, as for the [backup and
    restore](backup-restore.md) and [upgrade](upgrade.md) guides.

## Before you begin

1. Choose one resource to change during the test — for example a Virtual
   Machine create — and record the start time.
   **Expected:** a single operation ties every observation together.

2. Open two observers before you break anything:

    - the server log from `deploy/`:

        ```sh
        docker compose logs -f nephos
        ```

    - the operation's progress: the resource detail page in the
      dashboard, or `GET /api/operations/{id}` as a project member. The
      runbook's [operation stuck or
      retrying](runbook.md#operation-stuck-or-retrying) section explains
      where to find the ID.

    **Expected:** both observers show the operation's steps while you
    interrupt the system.

    !!! warning
        Operation IDs in log entries are **not available yet**; a missing
        ID in a log line does not mean no work occurred.

3. Record the baseline: internal `GET /readyz` reports `status: ready`,
   `database: ok`, and the current `cluster_read_only` value; the
   Proxmox administrator lists pool `nephos` and notes the existing
   Virtual Machines and containers.
   **Expected:** a baseline to compare against after each scenario.

    !!! info
        Both health routes are internal and are not exposed by the
        shipped Caddy routing; an administrator with internal network
        access inspects them. See the
        [runbook](runbook.md#dashboard-or-api-unavailable).

## 1. Kill the panel mid-create

The `nephos` service runs the API, the engine, and the workers in one
process. A create is stored first: the API writes the resource, its
operation, and a reconcile job to PostgreSQL before any Proxmox call, so
a killed process cannot lose an accepted request, and a restarted server
cannot queue the same work twice.

1. Start a create from the dashboard — for example a Virtual Machine —
   and watch its progress.
   **Expected:** the operation shows its steps. Pick a moment while the
   create is still running; a clone takes long enough to interrupt.

2. While the operation runs, stop the server from `deploy/`:

    ```sh
    docker compose stop nephos
    ```

    **Expected:** the dashboard and API stop answering and in-flight
    browser requests fail. The resource, its operation, and the job stay
    in PostgreSQL. If the kill landed before the API committed the
    create, nothing was stored and there is no operation to resume; note
    which case you saw — both are acceptable results.

3. Leave it stopped for more than one job lease (60 s by default; a
   worker renews its lease while the job runs), then start it again:

    ```sh
    docker compose start nephos
    ```

    **Expected:** the server starts, applying any pending migrations.
    Its workers reap expired leases before claiming work: the job comes
    back to the queue — its `last_error` records that the lease expired
    without a completion — and is claimed again.

4. Watch the operation finish.
   **Expected:** the new worker reloads the resource and the open
   operation and continues at the next persisted step. If the Proxmox
   clone task ID was already saved, the worker waits on that same task
   instead of starting another clone; if it was not saved, the provider
   looks for the machine it allocated before cloning again. The
   operation completes and the Virtual Machine reaches its intended
   state. The [provisioning guide](../concepts/provisioning.md)
   describes the same interruption and retry pattern.

5. Verify nothing was duplicated: ask the Proxmox administrator to list
   the pool on every node.

    ```sh
    qm list
    ```

    **Expected:** exactly one new Virtual Machine for the create — the
    allocated VMID, tagged `nephos-managed` — and no second clone.

Notes:

- Repeated kills count against the job's retry budget: every expired
  lease adds an attempt, and a job whose lease keeps expiring is
  dead-lettered after ten attempts, which fails its operation and moves
  the resource to *Error*. Under repeated kills that failure is the
  expected outcome, not a bug.
- Stopping only `nephos-web` takes the dashboard down but does not
  interrupt operations; they keep running in the `nephos` service, and
  progress is visible again once you start it (`docker compose start
  nephos-web`).
- While the server is down, the host agents cannot report; their last
  applied configuration stays in force (scenario 2).

## 2. Stop a node

Test both variants: stop only the host agent, or take the whole Proxmox
host down. The `nephos-node` agent runs as a systemd service on each
enrolled host, outside Compose.

### Stop the host agent

1. On one enrolled host (for example `node-2`), stop the agent:

    ```sh
    sudo systemctl stop nephos-node
    ```

    **Expected:** the host keeps running with its last applied
    configuration: NAT, egress routes, keepalived, and any VPC gateway
    container on the host stay in force. The agent's journal shows the
    service stopping, and the panel stops receiving its reports.

    !!! warning
        A dashboard config-stale indicator is **not available yet**; the
        [runbook](runbook.md#proxmox-or-host-agent) covers host-agent
        incidents.

2. While the agent is down, note what the host is doing and start a
   change that needs host configuration — for example a Virtual Machine
   create.
   **Expected:** the change is stored and its panel-side steps proceed;
   the host-side configuration is applied by the agent when it runs
   again. Flows that depend on facts the agent reports back — the
   architecture's attach pseudo-public IP flow reaches *Ready* only when
   the master reports it — cannot complete while the agent is down;
   check the operation's steps to see what it waits for.

3. Restart the agent:

    ```sh
    sudo systemctl start nephos-node
    ```

    **Expected:** the agent reconnects with the identity stored in
    `/var/lib/nephos-node`, pulls the current desired configuration on
    its next cycle (30 s by default), applies what differs, and reports
    the applied version and facts back. The host is current again.

### Take a whole host down

The architecture's [deployment failure
table](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md#deployment)
describes the expected effects.

- **Take `node-2` down** — shut it down, or stop its lab VM — with the
  Proxmox administrator. **Expected:**

    - Virtual Machines on `node-2` stop; nothing else in the data plane
      is affected.
    - A two-node cluster without a QDevice loses quorum (the
      architecture's risk R-03): the engine's cluster gate flips to
      read-only within one poll (5 s) and mutating jobs wait — the same
      behaviour as [scenario 3](#3-drop-quorum).
    - If `node-2` holds the VRRP master role, the other exit node takes
      the pseudo-public addresses within 10–30 s (keepalived).
    - The panel keeps working — it lives on `node-1` — but changes that
      need Proxmox wait until quorum returns.

- **Take `node-1` down** — the host with the panel. **Expected:** the
  whole control plane is unavailable — no dashboard, no API, no changes —
  while running Virtual Machines, NAT, egress, tunnels, and the tailnet
  keep working. The cluster loses quorum as above, and `node-2` takes
  the pseudo-public addresses.

4. Bring the host back and verify recovery.
   **Expected:** the Proxmox host is up; on it the `nephos-node` service
   is running (`systemctl status nephos-node`) and the cluster is quorate
   again — the Proxmox administrator checks, for example with
   `pvecm status`. Waiting operations progress and finish. If the panel
   host was down, its stack starts again and jobs resume from persisted
   state as in scenario 1.

## 3. Drop quorum

In a two-node cluster without a QDevice, losing either node loses
quorum. The engine's cluster gate polls Proxmox for the cluster status
every 5 s; while the cluster is not quorate it pauses every mutating
job, and nothing fails. Reads keep working.

1. With the Proxmox administrator, drop quorum — for example by
   stopping the cluster messaging on one node:

    ```sh
    # On node-2, coordinated with the Proxmox administrator:
    sudo systemctl stop corosync
    ```

    **Expected:** within one poll interval (5 s) the gate marks the
    cluster read-only. The server log shows `cluster lost quorum;
    mutating jobs are paused`. Internal `GET /readyz` still answers
    HTTP 200 with `cluster_read_only: true` — readiness does not turn
    into a 503 because reads still work.

    !!! warning
        A dashboard quorum banner is **not available yet**; the
        [runbook](runbook.md#proxmox-or-host-agent) covers quorum-loss
        incidents.

2. While quorum is down, watch a running operation or start a change —
   for example a create or a delete.
   **Expected:** the operation's step waits with the reason `cluster is
   read-only`, and the job looks at the gate again about every 10 s. A
   long wait updates the same step — its end time and repeat count —
   instead of adding rows, so the operation does not grow while quorum
   is lost. No step fails.

3. Restore quorum:

    ```sh
    # On node-2:
    sudo systemctl start corosync
    ```

    **Expected:** the Proxmox administrator confirms the cluster is
    quorate again; the server log shows `cluster has quorum again; jobs
    resume`; the next successful gate poll clears `cluster_read_only` on
    `/readyz`. The waiting jobs run again, in order.

4. Verify the waiting operations complete and their resources reach the
   intended state. **Expected:** nothing was lost or duplicated while
   the cluster was read-only. If anything does not resume, follow the
   runbook's [operation stuck or
   retrying](runbook.md#operation-stuck-or-retrying) procedure.

!!! warning
    An unreachable Proxmox API is not the same as lost quorum: when the
    gate cannot read the cluster status it keeps the last state and logs
    `cluster gate could not read quorum`, so `cluster_read_only: false`
    alone does not prove Proxmox is reachable. Do not force quorum or
    change production configuration to speed a test up.

## Record the result

For each scenario record what you broke and when, the operation ID, what
the observers showed, how recovery went, and whether the pass checks
held:

- jobs resumed without manual intervention;
- no duplicated or unexpected Proxmox objects;
- no operation failed that should have waited;
- running Virtual Machines were unaffected throughout.

A scenario that needed manual intervention to recover has not passed:
keep the evidence — times, sanitized log lines, operation steps — and
file the difference as an issue.

## Next steps

- [Operator incident runbook](runbook.md)
- [Control-plane backup and restore](backup-restore.md)
- [Upgrade and recovery](upgrade.md)