<!-- Explains how projects group resources and how Nephos tracks changes to them. -->
# Projects and resources

!!! warning "Test release"
    Nephos is a first test release: use it in a disposable lab. The full installation checklist on real hardware has not been verified end to end.

## Projects

A project groups resources such as VPCs, subnets, Virtual Machines, block
volumes, and public endpoints. Each resource belongs to one project. When you
create a project, Nephos creates a default VPC and its first subnet and queues
them for provisioning.

The creator becomes the project's **Owner**. Owners can manage membership and
delete the project. **Members** can change resources, and **Viewers** have
read-only access. Administrators can access every project as an Owner. See
[Members, roles and quotas](../user/members.md).

## Resources and kinds

Nephos records resources in one shared table and uses a **kind** to distinguish
types such as a Virtual Machine, a subnet, or a volume. The core registry
defines the kinds. `GET /api/kinds` lists enabled, user-facing kinds, and
`GET /api/projects/{id}/{kind}` lists a project's resources of one kind.

The dashboard groups its local copy of the kind registry by service to build
the sidebar. A new visible kind can add a sidebar entry without a navigation
redesign. Loading the registry from the API is **not available yet**. Owned-only
kinds such as gateways are omitted from normal resource lists and have no page
of their own ([ARC-08 and ARC-11](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#built-to-grow-resource-kinds-and-providers)).

![A project contains VPCs, Virtual Machines and block volumes. A VPC owns its subnets and gateway, and a Virtual Machine owns its public endpoints. The kind registry feeds the dashboard sidebar.](resource-ownership.drawio.svg)

## Spec, status, operation

- **Spec** records the desired state, such as how much memory a Virtual Machine should have.
- **Status** reports the observed state, including whether the resource is ready or has failed.
- **Operation** tracks the work and its steps. Creating a resource, changing its spec, or requesting its deletion creates an operation. A name-only edit takes effect immediately.

When the API accepts a provisioning request, Nephos has recorded and queued
the work. Follow **Progress** to see when it finishes. See
[Virtual Machines](../user/virtual-machines.md#progress).

## Ownership and deletion

Ownership also applies within a project. For example, a VPC owns its gateway
and subnets. When you delete an owner, Nephos waits for its children to be
deleted before removing the owner. A failed child deletion can block the
owner's deletion. When you delete a project, Nephos removes its resources
before removing the project itself. See
[Provisioning and reconciliation](provisioning.md#ownership-deletion-and-isolation).
