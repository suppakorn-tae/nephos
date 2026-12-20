<!-- Guide to project members and roles, and to project usage versus quota. -->
# Members, roles and quotas

The **Members & Roles** page manages who can access a project and what they
can do. The **Quotas** page shows the selected project's usage against its
quota; an administrator sets the quota from **Administration** → **Overview**.

!!! warning "Early development"
    Nephos is in early development. This page describes the members and quota
    pages as shipped. Anything the console does not offer is marked **not
    available yet**.

## Roles

Every project member has one role in that project:

| Role | Can do |
| --- | --- |
| **Owner** | Read and change every resource in the project, manage its members, and delete the project. |
| **Member** | Read and change the project's resources. Cannot manage members or delete the project. |
| **Viewer** | Read the project's resources. Cannot change them or open a Virtual Machine console. |

A signed-in user who is neither a member nor an administrator cannot see the
project or its resources; the API answers `404`. An administrator reaches
every project as an Owner. The permissions note in
[Your first Virtual Machine](quickstart.md) gives the short version.

Roles are granted in these ways:

- The user who creates a project becomes its Owner. Any signed-in user can
  create a project unless an administrator has limited creation to
  administrators in **Administration** → **Settings**.
- An Owner adds and changes members on **Identity & Access** → **Members &
  Roles**.
- An administrator maps an OIDC group to a project role on **Administration**
  → **Sign-in providers**.

The members list shows the effective role: the highest role from a manual
grant (a role set on this page) or an OIDC group mapping.

## Members page

Open **Identity & Access** → **Members & Roles** (`/members`). The table lists
the selected project's members with **Username** and **Role**, sorted by
username. The role badge reads **Owner**, **Member** or **Viewer**.

Every project member can open the page. Only an Owner can add, change or
remove members; the API answers `403` to a Member or Viewer.

### Add a member

The Add Member dialog reads the account list from the administrator-only
`/api/admin/users` endpoint. Only an administrator can choose from it; a
non-administrator Owner sees **No matching users.**

1. Choose **Add Member**.
2. Search by username or name and choose the account.
3. Under **Role**, choose **Member** or **Viewer**, then choose **Add**.

Expected result: The dialog closes and the request completes. Reload the page
to see the new member in the list. The dialog does not offer Owner; add the
user as a Member or Viewer, then change their role to Owner.

### Change a role

1. Choose the edit control on a Member or Viewer row.
2. Choose **Owner**, **Member** or **Viewer**, then choose **Save**.

Expected result: The dialog closes and the request completes. Reload the page
to see the new badge. A change updates the manual grant; when an OIDC group
mapping gives a higher role, the list keeps showing that higher role.

Owner rows have no role or remove controls. The API refuses to demote or
remove the last manual Owner.

### Remove a member

1. Choose the remove control on a Member or Viewer row.
2. Type the member's username in the confirmation field, then choose
   **Remove**.

Expected result: The dialog closes and the request completes. Reload the page
to see the member gone.

Change and remove act on the manual grant. A member who appears only through
an OIDC group mapping has no manual grant to change or remove, and an OIDC
mapping that remains in effect keeps the user's access after a manual grant is
removed. An open Virtual Machine console session ends within 30 seconds after
the user loses write access.

## Usage and quota

### The usage view

Open **Project** → **Quotas** (`/projects`). The **Usage versus quota** section
shows the selected project. Every project member can open it. The numbers
cover:

| Metric | What counts |
| --- | --- |
| **vCPU** | vCPUs allocated to live Virtual Machines. |
| **Memory** | Memory allocated to live Virtual Machines, in MiB. |
| **Disk** | Boot disks of live Virtual Machines and block volumes, in GiB. |
| **Pseudo-public IPs** | Allocated addresses, including those pending release. |

For Virtual Machines and block volumes, "live" means not marked for deletion.
Pseudo-public IPs count until their allocation is released, including while
pending release. The view does not show VPC or subnet counts.

A metric without a cap shows `<used> used · Unlimited` and no bar. A capped
metric shows `<used> / <cap>` with a progress bar. **Near limit** appears when
usage is below the cap but at least 85% of it, **At limit** when usage equals
the cap (including a cap of zero), and **Over limit** when usage is above it.
The bar stops at full when usage exceeds the cap.

If the usage request fails, the section shows **Project usage is unavailable.**

### The quota editor

Administrators set caps on **Administration** → **Overview**, in the
**Projects** table. The table shows each project's Virtual Machine count and
**vCPU**, **Memory**, **Disk** and **VPCs** usage; a capped metric shows
`used / cap`. **Edit quota** opens the editor.

The editor has fields for **vCPU**, **Memory (GiB)**, **Disk (GiB)**,
**VPCs** and **Subnets per VPC**. Leave a field empty for Unlimited. Each
field shows current use; **Subnets per VPC** shows the project's total subnets
and says that per-VPC use is unavailable. The editor has no pseudo-public IP
field and keeps the project's existing pseudo-public IP cap. **Save** replaces
the quota through `PUT /api/admin/projects/{id}/quota`; **Remove quota** clears
every cap.

The API accepts caps lower than current usage. When a field is below the
project's current use, the editor adds **blocks new resources; nothing
running stops**. Saving such a cap does not stop running resources. The
project usage view marks vCPU, Memory, Disk and Pseudo-public IPs as **Over
limit** when usage exceeds their caps.

Caps are checked when a Virtual Machine is created or grows its vCPU, memory
or boot disk, when a VPC or subnet is created, and when a pseudo-public IP is
allocated. A shrinking or power-only Virtual Machine edit is not blocked. The
disk cap is checked for Virtual Machine boot disks; a block volume counts in
the usage figure but is not checked against the cap.

## Related guides

- [Your first Virtual Machine](quickstart.md) — the permissions note.
- [The dashboard](dashboard.md) — the console shell and the Administration
  entry.
- The Administration guide is **not available yet**; it will cover the
  Administration pages.
