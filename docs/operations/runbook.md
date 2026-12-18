<!-- First response for operators when Nephos or a dependency is unhealthy. -->
# Operator incident runbook

Identify and respond to common control-plane incidents.

## Symptoms

- Dashboard or API does not answer: [dashboard or API unavailable](#dashboard-or-api-unavailable).
- Database is unavailable: [database unavailable](#database-unavailable).
- A change does not finish: [operation stuck or retrying](#operation-stuck-or-retrying).
- Proxmox is read-only or a host agent is stale: [Proxmox or host agent](#proxmox-or-host-agent).
- A gateway VMID is held in quarantine: [gateway VMID quarantined](#gateway-vmid-quarantined).

!!! note "Before you begin"
    Use the panel host for Compose checks. The shipped services are `postgres`,
    `nephos`, `nephos-web`, and `caddy`. The host agent `nephos-node` runs as a
    systemd service on each enrolled Proxmox host, outside Compose. See the
    [deployment guide](https://github.com/suppakorn-tae/nephos/blob/main/deploy/README.md) and [agent unit](https://github.com/suppakorn-tae/nephos/blob/main/deploy/nephos-node.service).
    A system administrator needs host access for service and log checks. A project
    member can read that project's operations; only an administrator can read an
    operation with no project. Avoid sharing secrets from logs.

!!! info
    The internal `GET /healthz` returns HTTP 200 when the server process answers;
    it does not check dependencies. Internal `GET /readyz` checks PostgreSQL:
    HTTP 200 with `status: ready` and `database: ok` means the query worked;
    HTTP 503 with `status: not ready` indicates a database error. Its
    `cluster_read_only` field reports the last quorum gate state. A direct
    Proxmox reachability check in readiness is **not available yet**. Both routes
    are internal and are not exposed by the shipped Caddy routing. Ask an
    administrator with internal network access to inspect them; a packaged command
    for that access is **not available yet**.

## Dashboard or API unavailable

1. Check the dashboard and API from the normal client, then ask an administrator
    to inspect the Compose service states and logs for `caddy`, `nephos-web`,
    and `nephos`. **Expected:** identify which service is stopped or reports an
    error. A running service alone does not prove the whole path works.
2. From the deployment directory, read the server log:

    ```sh
    docker compose logs nephos
    ```

    **Expected:** server startup or error messages. The log can contain the
    one-time bootstrap password; do not copy it into an incident report.

3. Check the internal health routes as described above. **Expected:** a failed
    liveness check points to the server or its internal path; a live server with
    failed readiness points to the database path. Follow
    [database unavailable](#database-unavailable) for the latter.
4. Escalate the failing service, time and sanitized errors to the system
    administrator. **Expected:** the administrator restores the affected
    service or dependency using the site's procedures.
5. Recheck the dashboard, API and internal health routes. **Expected:** the
    dashboard and API answer, liveness is HTTP 200, and readiness reports
    `ready` and `ok`.

## Database unavailable

1. Inspect the `postgres` service state and logs on the panel host. The Compose
    health check uses `pg_isready -U nephos -d nephos`. **Expected:** a failed
    health check or database error narrows the fault to PostgreSQL or its path.
    A passing health check alone does not prove the server can query it.
2. Inspect internal `GET /readyz` and the server log as above. **Expected:**
    HTTP 503 and a database error mean the server's database query failed;
    liveness can still return HTTP 200. If the server cannot start, readiness
    may be unreachable.
3. Escalate to the database and system administrators. **Expected:** they
    restore database availability and the server's connection. Keep credentials
    out of the report. Backup and restore procedures are outside this guide.
4. Recheck the service health and readiness, then read an affected resource.
    **Expected:** PostgreSQL is healthy, readiness returns HTTP 200 with `ready`
    and `ok`, and the resource can be read.

## Operation stuck or retrying

1. Find the operation ID in the original API response's `operation_id`, or in
    the resource detail API's `current_operation_id`. The Virtual Machine detail
    page shows operation progress when an operation is known. **Expected:** an
    ID identifies the same operation for follow-up.

    !!! warning
        An ID display on that page is **not available yet**.

2. As a project member, read `GET /api/operations/{id}` for that ID; an
    administrator can read an operation without a project. Inspect `status`,
    `steps`, `error_message`, and `error_hint`. **Expected:** the steps show
    progress or a wait; a failed operation may explain the cause. A 404 can mean
    the operation is missing or not visible to the caller.
3. Inspect the server log and the relevant dependency using the incident time
    and operation ID as context. **Expected:** a dependency error or a quorum
    wait can guide escalation.

    !!! warning
        Operation IDs in every log entry are **not available yet**; do not assume a missing ID means no work occurred.

4. Restore the dependency with its administrator, or escalate a failed operation
    with its ID and sanitized error. **Expected:** waits resume when their cause
    clears; retries use persisted state. Exhausted retries fail the operation.
    Do not submit duplicate changes to force progress.
5. Read the same operation again and inspect the resource. **Expected:** the
    operation finishes successfully and the resource reaches its intended state.
    If it failed or remains stuck, escalate rather than assume recovery.

## Proxmox or host agent

1. Inspect `cluster_read_only` on internal `GET /readyz` and the server log.
    **Expected:** `true` means the gate last observed no quorum. If the log says
    `cluster gate could not read quorum`, the last state is retained, so `false`
    alone does not prove Proxmox is reachable.
2. Ask the Proxmox administrator to inspect cluster quorum and host health.
    **Expected:** loss of quorum explains read-only changes. The gate pauses
    mutating jobs with `cluster is read-only` and resumes them after quorum
    returns.

    !!! warning
        A dashboard quorum banner is **not available yet**.

3. For a suspected stale agent, inspect the `nephos-node` systemd service and
    its journal on the affected host. **Expected:** a stopped service or errors
    help identify the fault. The last applied configuration stays in force when
    the agent is down.

    !!! warning
        A dashboard config-stale indicator is **not available yet**.

4. Escalate quorum or agent errors to the Proxmox or system administrator.
    **Expected:** the underlying host, network or service fault is corrected;
    do not force quorum or change production configuration from this guide.
5. Recheck quorum, the agent service and the affected operation. **Expected:**
    the gate reports `cluster_read_only: false` after a successful quorum poll,
    the agent is running and communicating, and waiting work progresses. If any
    evidence is missing, continue escalation.

## Gateway VMID quarantined

Nephos quarantines a gateway VMID when it cannot prove that the ID is free.
The reservation stays in `vmids`, so Nephos cannot reuse it; the durable
`quarantined_vmids` record also protects it from the orphan reaper. The gateway
itself may already have been deleted.

!!! warning
    Do not clear a quarantine unless the VMID is absent from every Proxmox
    node and no task for it is running. Coordinate with the Proxmox administrator
    to prevent new operations on that ID while checking and clearing it. An
    unreachable node, incomplete task visibility, or an error is not proof of
    absence: leave the reservation in place and escalate.

1. List the quarantined VMIDs as an administrator:

    ```sh
    curl -sS -H "Authorization: Bearer $NEPHOS_TOKEN" \
      https://nephos.example.com/api/admin/quarantined-vmids
    ```

    **Expected:** each entry has `vmid`, `gateway_id`, `reason` and
    `quarantined_at`, oldest first. Use the relevant ID for the checks below;
    `9001` is an example.
2. Have the Proxmox administrator inventory all cluster nodes, then on every
    node run these read-only commands:

    ```sh
    qm list
    pct list
    ```

    **Expected:** neither the Virtual Machines nor the containers on any node
    include `9001`. If it appears, investigate and resolve its ownership through
    the site's procedures before considering a clear.
3. Check active tasks on every node, replacing `node-1` with each node name:

    ```sh
    pvesh get /nodes/node-1/tasks --source active --vmid 9001
    ```

    **Expected:** no running task for `9001` on any node. Use an administrator
    account with permission to see all node tasks; a filtered or failed result
    cannot establish that no task is running. Wait for any task to finish, then
    repeat the absence and task checks.
4. Once both checks succeed and new operations on the ID are prevented, clear the
    quarantine as an administrator:

    ```sh
    curl -sS -X POST -H "Authorization: Bearer $NEPHOS_TOKEN" \
      https://nephos.example.com/api/admin/quarantined-vmids/9001/clear
    ```

    Nephos repeats the proof itself and has no force option. The Proxmox API
    token needs `VM.Audit` on `/vms` and `Sys.Audit` on every node (propagated),
    or Nephos cannot trust the guest and task lists and refuses. **Expected:** HTTP
    204; the entry is gone from the list and the ID can be allocated again.
    HTTP 409 means Nephos could not prove the ID is free (the cluster lacks
    quorum, a node did not answer, the token lacks those privileges, a guest
    holds the ID, or a task is running for it); the error names the reason and
    nothing changed. Resolve that and try again; never work around a 409 by hand. HTTP 404 means the ID is not
    quarantined.

    ??? note "Fallback: manual SQL"
        Use this only if the API is unavailable and the checks above succeeded.
        A database administrator runs, in one transaction, a delete of the
        `quarantined_vmids` row for the verified ID, then a delete of its `vmids`
        reservation. Commit only if both deletes succeed; otherwise roll back and
        investigate. **Expected:** both rows are gone. Recheck the list.

## Next steps

- [Backup and restore](backup-restore.md)
