<!-- Explains provisioning, retries, and isolation for Virtual Machines. -->
# Provisioning and reconciliation

Follow the provisioning and reconciliation flow for a Virtual Machine.

Nephos is a first test release: use it in a disposable lab. The full installation checklist on real hardware has not been verified end to end. The flow below describes implemented building blocks and identifies the wider design where it is still planned. PostgreSQL holds desired state; a worker reconciles that state with Proxmox ([ARC-01, ARC-02, ARC-03, ARC-07](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#architecture)). See the [architecture](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md) for the provider contract and retry rules.

![Sequence from dashboard request through stored state, a clone task, checkpoint, and retry](provisioning.drawio.svg)

## Create a Virtual Machine

1. The dashboard sends a create request to the public API. The API checks access and validates the requested specification. **Expected result:** Invalid requests are refused before provisioning.
2. The API allocates the Proxmox numeric ID and writes the resource, its specification, an operation, and a reconcile job in PostgreSQL. **Expected result:** The request and its identity survive a restart; acceptance does not mean the machine is running.
3. A worker leases the job. The reconciler loads the resource and calls its registered provider. **Expected result:** One leased job at a time acts on a resource.
4. The provider selects a host and storage, records placement, and reserves a private address. These are separate writes; a retry can fill in a missing reservation. **Expected result:** The provider reuses the stored placement and address.
5. The provider looks for the allocated machine through the guarded Proxmox client. If absent, it asks the client to clone an available template. The client checks the relevant isolation rules before the Proxmox call. **Expected result:** Proxmox returns a task ID when a clone starts.
6. The provider saves the task ID, waits for the task, then checks that the machine is visible. It configures the machine, applies cloud-init, starts it, and checks readiness. The reconciler records steps, conditions, and operation progress. **Expected result:** Status reports the observed result; failures can leave an error instead of a ready machine.

## Interruption and retry

1. Suppose a worker stops after saving the clone task ID. Its lease expires; the queue reclaims the job. Active workers renew their leases, and expired leases count against a retry budget. **Expected result:** Another worker can resume the job; repeated failures can exhaust the budget and mark the operation and resource as failed.
2. The new worker reloads the resource and saved task ID. It waits for that same task instead of starting another clone. If the task is still running, it schedules another wait. **Expected result:** The clone can finish across worker interruptions.
3. If the task ID was not saved, the provider checks for the allocated machine before attempting a clone. **Expected result:** A visible existing machine is used rather than deliberately cloned again. A failure between the external call and checkpoint is a separate recovery window; the code also checks for visibility after a clone error.

The architecture describes the same checkpoint pattern for long downloads as well as clones. Individual download implementations and complete end-to-end recovery are not promised by this example; consult the relevant provider before relying on them.

## Ownership, deletion, and isolation

Resources can own children ([ARC-08](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#built-to-grow-resource-kinds-and-providers)). When deleting an owner, the reconciler waits for its children to be deleted before calling the owner's provider. A child failure can fail the parent deletion. The [architecture's delete order](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md) describes the intended wider lifecycle; not every resource kind in that design is available yet.

The Proxmox client enforces the isolation boundary ([ISO-01 and ISO-02](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#staying-away-from-existing-workloads)). For existing machines, it checks the numeric ID range, pool, and management tag before guarded changes. A pool-scoped Proxmox token is a separate permission boundary and must be configured accordingly. The client has a narrow exception for finishing an untagged create: it checks the range, pool, absence of tags, and matching create token before adding the management tag. A mismatch is refused. See the [architecture's guard layer](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md) for the design and exception.

## Next steps

- [Install Nephos](../install/README.md)
