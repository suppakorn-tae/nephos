<!-- Generated from nephos-database.tex (LaTeX, formal copy on Tae's Mac). Figures are not reproduced here. Edit the LaTeX and regenerate, or change this file in a PR and note it so the LaTeX is updated. -->

# Nephos — Database design (v0.1)

The full table-by-table schema is in [schema.md](schema.md); the SQL is `migrations/0001_init.sql`.

## Scope

This document is the data model of the `nephos` server: what it stores in PostgreSQL, how the tables relate, and which rules the database enforces itself. It covers the first release (Virtual Machines and the components they need: projects, VPCs, access, storage, images, add-ons) and leaves room for later kinds (object storage, serverless functions) without schema redesign.

- **In**: the conceptual and the normalized logical ER model (entities, attributes, relationships, cardinality), the physical schema (tables, columns, types, PK, FK, unique, check and exclusion constraints, indexes), rules enforced by triggers, and the main queries the design is built for.

- **Out**: VM and host metrics (left to a Proxmox metric server, MON-07), the Proxmox, Cloudflare and Tailscale state itself (Nephos stores its desired state and the IDs it needs to find its objects), and migrations tooling (`sqlx migrate`, AD-01).

**Size.** 68 tables in nine domains, 126 foreign-key relationships, 26 enum types, 67 foreign-key indexes and 23 query indexes on top of the primary-key and unique indexes. The schema in this document was generated from one specification and loaded into PostgreSQL to check it: every table, key and constraint below is valid SQL.

## Design decisions

|        |                                                                                            |                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
|:-------|:-------------------------------------------------------------------------------------------|:------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| **ID** | Decision                                                                                   | Why / instead of                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| DB-01  | Supertype `resources` + one subtype table per kind (class-table inheritance)               | Architecture v0.1 kept each kind’s spec and status as JSON in `resources`. Typed columns let the database check sizes, addresses and references (a VM’s subnet, a route’s endpoint) with real foreign keys, and keep every non-key attribute dependent on its own key (3NF). `resources` still gives one ID space, one name rule, the owner tree, generations and one `/projects/{p}/{kind}` shape (ARC-06). A new kind = one subtype table + one provider. |
| DB-02  | Subtype integrity by a composite FK `(id, kind)`                                           | Each subtype has a constant `kind` column (`check (kind = ’vm’)`) and references `resources(id, kind)`. A VM row can only extend a resource of kind `vm`; no trigger needed.                                                                                                                                                                                                                                                                                |
| DB-03  | Allocation is an insert against a unique constraint                                        | VMIDs, /24s, VNIs, VRF VNIs, short SDN IDs, MAC and private addresses, pseudo-public addresses are `UNIQUE` (subnets also `EXCLUDE` overlaps). Two workers racing get a unique violation and try the next value; no lock across network calls (ARC-03).                                                                                                                                                                                                     |
| DB-04  | `uuid` keys from the built-in `uuidv7()`; `bigint` identity for append-only logs           | Time-ordered, index-friendly IDs that the API, Proxmox tags and Cloudflare names share (AD-09). `audit_log` and `event_outbox` only grow, so a sequence is cheaper.                                                                                                                                                                                                                                                                                         |
| DB-05  | All times are `timestamptz` in UTC                                                         | The connection sets `TimeZone=UTC`; the dashboard converts (AD-11). Schedules store a rule plus an IANA zone (`backup_jobs.timezone`).                                                                                                                                                                                                                                                                                                                      |
| DB-06  | Closed value sets are enum types; open sets are `text` with a `check` or a lookup table    | Roles, states and protocols rarely change and read well in SQL. Kinds, shape series, storage classes and alert types grow with features, so they are rows or checks that a migration can change cheaply.                                                                                                                                                                                                                                                    |
| DB-07  | Delete rules follow ownership                                                              | `cascade` only for rows that cannot exist alone (members, rules, steps, subtype rows); `restrict` for resources, so the engine must delete children first (ARC-08) and nothing vanishes by accident; `set null` for references that history must survive (`created_by`, backups of a deleted VM).                                                                                                                                                           |
| DB-08  | History keeps copies, not foreign keys                                                     | `operations` copies the resource’s kind and name; `audit_log` has no FKs on its targets. A deleted VM keeps its timeline and audit trail (NFR-04, MON-10).                                                                                                                                                                                                                                                                                                  |
| DB-09  | One `secrets` table, referenced by FK                                                      | Every token and client secret is a row of ciphertext + nonce + key ID (NFR-02); owners point at it, so rotation and “never shown again” work the same way everywhere.                                                                                                                                                                                                                                                                                       |
| DB-11  | Index every foreign-key column; add query indexes only for named reads                     | PostgreSQL indexes the referenced key but not the referencing column, so without them every `ON DELETE` on a user, project or host scans its child tables, and joins from parent to children scan too. Beyond that, each index names the requirement or query it serves (Section <a href="#sec:index" data-reference-type="ref" data-reference="sec:index">8</a>).                                                                                          |
| DB-12  | No partitioning in v0.1                                                                    | The largest table, `audit_log`, grows by about 110k rows a year here (about 11M on a 100× install); a plain table with a BRIN index handles that. Partitioning would add a composite key, a partition-maintenance job and a default partition to watch, for no gain at this size. Nothing references `audit_log` (DB-08), so it can become a partitioned table later by attaching the existing table as its first partition.                         |
| DB-10  | Typed tables for anything referenced; `settings` (key → JSON) only for scalars | VPC range, reserved /24s, disk thresholds and the project-creation policy have no relationships, so a typed table per value would add nothing. IP pools, connections, hosts and storage classes are referenced, so they are tables.                                                                                                                                                                                                                         |

## Notation

- **Names**: tables are plural `snake_case`; keys are `id`; a foreign key is `<entity>_id`. Sizes carry their unit (`memory_mib`, `size_gib`, binary units as in the dashboard).

- **Role names** (italic, on the line) read from parent to child: *project* `owns` *resources*.

- **Multiplicity** is UML: `1`, `0..1`, `0..*`, `1..*`. The end at the parent says how many parents one child has; the end at the child says how many children one parent has. Tables write it parent : child, e.g. `1 : 0..*`. It is derived from the schema: a nullable FK gives `0..1` at the parent, a unique FK at most `1` at the child. Where the business rule demands at least one child (a project has an owner, a VPC has a subnet and a gateway, an operation has a step) the child end is `1..*` or `1`; the database enforces these by trigger or in the creating transaction.

- **Dashed classes** are tables drawn in full in another domain’s diagram.

## Conceptual model

**How to read it.**

- **Project boundary** (PRJ-01): everything in the blue cluster belongs to exactly one project through `resources.project_id`. Global entities — hosts, storage classes, shapes, image sources, add-ons, IP pools, connections — belong to Nephos and are managed by admins (ACC-02).

- **Owner tree** (ARC-08): `resources.parent_id` links a gateway, subnet or network Tailscale node to its VPC, so “delete children first” is one recursive query.

- **Network chain**: a VM attaches to a subnet, a subnet is in a VPC. The VM’s VPC is therefore never stored on the VM (it would be a transitive dependency); it is a join.

- **Publishing chain** (ARC-09): a resource exposes endpoints; a public route publishes one endpoint through the tunnel of the endpoint’s VPC.

### Entity catalog

|                              |     |                                                                                                                                                                                                                                                                                                                                                                                                                                       |
|:-----------------------------|:----|:--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Domain                       | \#  | Tables                                                                                                                                                                                                                                                                                                                                                                                                                                |
| Identity and access          | 11  | [`users`](#tbl:users), [`password_credentials`](#tbl:password_credentials), [`identity_providers`](#tbl:identity_providers), [`user_identities`](#tbl:user_identities), [`oidc_group_mappings`](#tbl:oidc_group_mappings), [`sessions`](#tbl:sessions), [`api_tokens`](#tbl:api_tokens), [`ssh_keys`](#tbl:ssh_keys), [`projects`](#tbl:projects), [`project_members`](#tbl:project_members), [`project_quotas`](#tbl:project_quotas) |
| Resource core                | 5   | [`resource_kinds`](#tbl:resource_kinds), [`resources`](#tbl:resources), [`resource_conditions`](#tbl:resource_conditions), [`endpoints`](#tbl:endpoints), [`vmids`](#tbl:vmids)                                                                                                                                                                                                                                                       |
| Networking                   | 10  | [`vpcs`](#tbl:vpcs), [`vpc_gateways`](#tbl:vpc_gateways), [`subnets`](#tbl:subnets), [`vpc_firewall_rules`](#tbl:vpc_firewall_rules), [`security_groups`](#tbl:security_groups), [`security_group_rules`](#tbl:security_group_rules), [`vm_security_groups`](#tbl:vm_security_groups), [`ip_pools`](#tbl:ip_pools), [`ip_pool_exclusions`](#tbl:ip_pool_exclusions), [`pseudo_public_ips`](#tbl:pseudo_public_ips)                    |
| Publishing and remote access | 6   | [`cloudflare_connections`](#tbl:cloudflare_connections), [`cloudflare_zones`](#tbl:cloudflare_zones), [`project_cloudflare_zones`](#tbl:project_cloudflare_zones), [`public_routes`](#tbl:public_routes), [`tailscale_connections`](#tbl:tailscale_connections), [`tailscale_nodes`](#tbl:tailscale_nodes)                                                                                                                            |
| Compute                      | 9   | [`hosts`](#tbl:hosts), [`storage_classes`](#tbl:storage_classes), [`host_storages`](#tbl:host_storages), [`shape_series`](#tbl:shape_series), [`shapes`](#tbl:shapes), [`virtual_machines`](#tbl:virtual_machines), [`vm_ssh_keys`](#tbl:vm_ssh_keys), [`devices`](#tbl:devices), [`project_device_access`](#tbl:project_device_access)                                                                                               |
| Storage and data protection  | 5   | [`volumes`](#tbl:volumes), [`snapshots`](#tbl:snapshots), [`backup_jobs`](#tbl:backup_jobs), [`backups`](#tbl:backups), [`adoptions`](#tbl:adoptions)                                                                                                                                                                                                                                                                                 |
| Images and add-ons           | 10  | [`image_sources`](#tbl:image_sources), [`image_releases`](#tbl:image_releases), [`image_builds`](#tbl:image_builds), [`image_build_fixes`](#tbl:image_build_fixes), [`host_image_cache`](#tbl:host_image_cache), [`addons`](#tbl:addons), [`addon_dependencies`](#tbl:addon_dependencies), [`addon_distros`](#tbl:addon_distros), [`addon_versions`](#tbl:addon_versions), [`vm_addons`](#tbl:vm_addons)                              |
| Engine, audit and alerts     | 8   | [`operations`](#tbl:operations), [`operation_steps`](#tbl:operation_steps), [`operation_addons`](#tbl:operation_addons), [`jobs`](#tbl:jobs), [`event_outbox`](#tbl:event_outbox), [`audit_log`](#tbl:audit_log), [`alerts`](#tbl:alerts), [`alert_reads`](#tbl:alert_reads)                                                                                                                                                          |
| Platform configuration       | 4   | [`secrets`](#tbl:secrets), [`proxmox_connections`](#tbl:proxmox_connections), [`agent_enrolment_tokens`](#tbl:agent_enrolment_tokens), [`settings`](#tbl:settings)                                                                                                                                                                                                                                                                    |
| Total                        | 68  |                                                                                                                                                                                                                                                                                                                                                                                                                                       |

## Logical ER model

One diagram per domain (Figures <a href="#fig:er-identity" data-reference-type="ref" data-reference="fig:er-identity">[fig:er-identity]</a>–<a href="#fig:er-platform" data-reference-type="ref" data-reference="fig:er-platform">[fig:er-platform]</a>), with every attribute, its type and its keys. Section <a href="#sec:rels" data-reference-type="ref" data-reference="sec:rels">6</a> lists all relationships with their cardinality, and Section <a href="#sec:schema" data-reference-type="ref" data-reference="sec:schema">[sec:schema]</a> gives each table in full.

|                              |                                                                                                                             |
|:-----------------------------|:----------------------------------------------------------------------------------------------------------------------------|
| Domain                       | What it holds                                                                                                               |
| Identity and access          | users, local passwords, OIDC providers and linked logins, sessions, API tokens, profile SSH keys, projects, members, quotas |
| Resource core                | the `resources` supertype, kinds, conditions, endpoints and the shared Proxmox ID allocator                                 |
| Networking                   | VPCs, gateways, subnets, VPC firewall, security groups, pseudo-public pools and addresses                                   |
| Publishing and remote access | Cloudflare connections, zones, public routes; Tailscale connections and nodes                                               |
| Compute                      | hosts, storages and classes, shapes, Virtual Machines, their keys and devices                                               |
| Storage and data protection  | volumes, snapshots, backup jobs, backups, adoptions                                                                         |
| Images and add-ons           | image sources, releases (families), builds, security fixes, host caches; add-on catalog and installs                        |
| Engine, audit and alerts     | operations and steps, jobs, event outbox, audit log, alerts                                                                 |
| Platform configuration       | secrets, the Proxmox connection, agent enrolment, settings                                                                  |

## Relationships and cardinality

All 126 relationships, grouped by the domain of the child table. *Parent : Child* reads “one parent row relates to this many child rows” on the right and “one child row relates to this many parent rows” on the left.

llllll **Parent & **Relationship & **Child & **Parent : Child & **FK (child) & **On delete  
  
secrets & protects & users & 0..1 : 0..\* & totp_secret_id & set null  
users & signs in with & password_credentials & 1 : 0..1 & user_id & cascade  
secrets & holds secret of & identity_providers & 1 : 0..\* & client_secret_id & restrict  
users & links & user_identities & 1 : 0..\* & user_id & cascade  
identity_providers & issues & user_identities & 1 : 0..\* & provider_id & restrict  
identity_providers & maps groups of & oidc_group_mappings & 1 : 0..\* & provider_id & cascade  
projects & is granted by & oidc_group_mappings & 1 : 0..\* & project_id & cascade  
users & has & sessions & 1 : 0..\* & user_id & cascade  
user_identities & started & sessions & 0..1 : 0..\* & identity_id & cascade  
users & owns & api_tokens & 1 : 0..\* & user_id & cascade  
users & saves & ssh_keys & 1 : 0..\* & user_id & cascade  
users & created & projects & 0..1 : 0..\* & created_by & set null  
projects & has & project_members & 1 : 1..\* & project_id & cascade  
users & belongs via & project_members & 1 : 0..\* & user_id & cascade  
users & added & project_members & 0..1 : 0..\* & added_by & set null  
projects & is capped by & project_quotas & 1 : 0..1 & project_id & cascade  
users & set & project_quotas & 0..1 : 0..\* & updated_by & set null  
  
projects & owns & resources & 1 : 0..\* & project_id & restrict  
resource_kinds & classifies & resources & 1 : 0..\* & kind & restrict  
resources & owns (ARC-08) & resources & 0..1 : 0..\* & parent_id & restrict  
users & created & resources & 0..1 : 0..\* & created_by & set null  
resources & reports & resource_conditions & 1 : 0..\* & resource_id & cascade  
resources & exposes & endpoints & 1 : 0..\* & resource_id & cascade  
  
resources & is a & vpcs & 1 : 0..1 & id, kind & cascade  
secrets & holds token of & vpcs & 0..1 : 0..\* & cf_tunnel_token_id & set null  
cloudflare_connections & hosts tunnel of & vpcs & 0..1 : 0..\* & cf_connection_id & restrict  
resources & is a & vpc_gateways & 1 : 0..1 & id, kind & cascade  
vpcs & is served by & vpc_gateways & 1 : 1 & vpc_id & restrict  
vmids & identifies & vpc_gateways & 0..1 : 0..1 & ct_vmid & restrict  
hosts & runs & vpc_gateways & 0..1 : 0..\* & host_id & restrict  
resources & is a & subnets & 1 : 0..1 & id, kind & cascade  
vpcs & contains & subnets & 1 : 1..\* & vpc_id & restrict  
vpcs & is guarded by & vpc_firewall_rules & 1 : 0..\* & vpc_id & cascade  
resources & is a & security_groups & 1 : 0..1 & id, kind & cascade  
security_groups & contains & security_group_rules & 1 : 0..\* & security_group_id & cascade  
security_groups & is peer in & security_group_rules & 0..1 : 0..\* & peer_group_id & cascade  
virtual_machines & is in & vm_security_groups & 1 : 0..\* & vm_id & cascade  
security_groups & guards & vm_security_groups & 1 : 0..\* & security_group_id & cascade  
ip_pools & excludes & ip_pool_exclusions & 1 : 0..\* & pool_id & cascade  
resources & is a & pseudo_public_ips & 1 : 0..1 & id, kind & cascade  
ip_pools & allocates & pseudo_public_ips & 1 : 0..\* & pool_id & restrict  
virtual_machines & is reachable at & pseudo_public_ips & 0..1 : 0..\* & vm_id & set null  
  
secrets & holds token of & cloudflare_connections & 1 : 0..\* & api_token_id & restrict  
cloudflare_connections & manages & cloudflare_zones & 1 : 0..\* & connection_id & cascade  
projects & may publish in & project_cloudflare_zones & 1 : 0..\* & project_id & cascade  
cloudflare_zones & is open to & project_cloudflare_zones & 1 : 0..\* & zone_id & cascade  
resources & is a & public_routes & 1 : 0..1 & id, kind & cascade  
endpoints & is published by & public_routes & 1 : 0..\* & endpoint_id & restrict  
cloudflare_zones & hosts & public_routes & 1 : 0..\* & zone_id & restrict  
secrets & holds secret of & tailscale_connections & 1 : 0..\* & oauth_secret_id & restrict  
projects & uses own & tailscale_connections & 0..1 : 0..1 & project_id & cascade  
resources & is a & tailscale_nodes & 1 : 0..1 & id, kind & cascade  
tailscale_connections & enrols & tailscale_nodes & 1 : 0..\* & connection_id & restrict  
virtual_machines & joins as & tailscale_nodes & 0..1 : 0..1 & vm_id & cascade  
vpcs & advertises via & tailscale_nodes & 0..1 : 0..1 & vpc_id & cascade  
  
hosts & provides & host_storages & 1 : 0..\* & host_id & cascade  
storage_classes & classifies & host_storages & 0..1 : 0..\* & storage_class_id & restrict  
shape_series & offers & shapes & 1 : 0..\* & series_code & cascade  
resources & is a & virtual_machines & 1 : 0..1 & id, kind & cascade  
vmids & identifies & virtual_machines & 1 : 0..1 & vmid & restrict  
subnets & attaches & virtual_machines & 1 : 0..\* & subnet_id & restrict  
hosts & runs & virtual_machines & 0..1 : 0..\* & host_id & restrict  
hosts & is pinned for & virtual_machines & 0..1 : 0..\* & pinned_host_id & restrict  
image_builds & is cloned into & virtual_machines & 1 : 0..\* & image_build_id & restrict  
shapes & pre-filled & virtual_machines & 0..1 : 0..\* & shape_id & set null  
storage_classes & is asked for by & virtual_machines & 1 : 0..\* & boot_storage_class_id & restrict  
host_storages & stores boot disk of & virtual_machines & 0..1 : 0..\* & boot_storage_id & restrict  
virtual_machines & trusts & vm_ssh_keys & 1 : 0..\* & vm_id & cascade  
ssh_keys & is copied into & vm_ssh_keys & 0..1 : 0..\* & ssh_key_id & set null  
users & gets access via & vm_ssh_keys & 0..1 : 0..\* & for_user_id & set null  
hosts & has & devices & 1 : 0..\* & host_id & cascade  
virtual_machines & holds & devices & 0..1 : 0..1 & vm_id & set null  
devices & is shared with & project_device_access & 1 : 0..\* & device_id & cascade  
projects & may use & project_device_access & 1 : 0..\* & project_id & cascade  
  
resources & is a & volumes & 1 : 0..1 & id, kind & cascade  
storage_classes & is asked for by & volumes & 1 : 0..\* & storage_class_id & restrict  
host_storages & stores & volumes & 0..1 : 0..\* & storage_id & restrict  
virtual_machines & mounts & volumes & 0..1 : 0..\* & vm_id & set null  
virtual_machines & has & snapshots & 0..1 : 0..\* & vm_id & cascade  
volumes & has & snapshots & 0..1 : 0..\* & volume_id & cascade  
users & took & snapshots & 0..1 : 0..\* & created_by & set null  
virtual_machines & has own & backup_jobs & 0..1 : 0..1 & vm_id & cascade  
virtual_machines & is backed up in & backups & 0..1 : 0..\* & vm_id & set null  
projects & keeps & backups & 1 : 0..\* & project_id & cascade  
backup_jobs & produced & backups & 0..1 : 0..\* & backup_job_id & set null  
projects & receives & adoptions & 1 : 0..\* & project_id & cascade  
virtual_machines & results from & adoptions & 0..1 : 0..1 & vm_id & set null  
users & requested & adoptions & 0..1 : 0..\* & requested_by & set null  
  
image_releases & is default of & image_sources & 0..1 : 0..\* & default_release_id & set null  
image_sources & publishes & image_releases & 0..1 : 0..\* & source_id & cascade  
projects & owns custom & image_releases & 0..1 : 0..\* & project_id & cascade  
image_releases & has & image_builds & 1 : 1..\* & release_id & cascade  
vmids & identifies & image_builds & 0..1 : 0..1 & template_vmid & restrict  
virtual_machines & is saved as & image_builds & 0..1 : 0..\* & from_vm_id & set null  
image_builds & fixes & image_build_fixes & 1 : 0..\* & build_id & cascade  
hosts & caches & host_image_cache & 1 : 0..\* & host_id & cascade  
image_builds & is cached as & host_image_cache & 1 : 0..\* & build_id & cascade  
vmids & identifies & host_image_cache & 1 : 0..1 & template_vmid & restrict  
host_storages & holds & host_image_cache & 1 : 0..\* & storage_id & restrict  
addons & needs & addon_dependencies & 1 : 0..\* & addon_id & cascade  
addons & is needed by & addon_dependencies & 1 : 0..\* & depends_on_id & cascade  
addons & supports & addon_distros & 1 : 0..\* & addon_id & cascade  
addons & resolves & addon_versions & 1 : 0..\* & addon_id & cascade  
virtual_machines & installs & vm_addons & 1 : 0..\* & vm_id & cascade  
addons & is installed as & vm_addons & 1 : 0..\* & addon_id & restrict  
  
projects & records & operations & 0..1 : 0..\* & project_id & cascade  
resources & is changed by & operations & 0..1 : 0..\* & resource_id & set null  
users & started & operations & 0..1 : 0..\* & actor_id & set null  
image_builds & is used by & operations & 0..1 : 0..\* & image_build_id & set null  
shapes & is used by & operations & 0..1 : 0..\* & shape_id & set null  
hosts & hosts & operations & 0..1 : 0..\* & host_id & set null  
operations & consists of & operation_steps & 1 : 1..\* & operation_id & cascade  
operations & installs & operation_addons & 1 : 0..\* & operation_id & cascade  
addons & is timed in & operation_addons & 1 : 0..\* & addon_id & restrict  
resources & is worked by & jobs & 0..1 : 0..\* & resource_id & cascade  
operations & is carried out by & jobs & 0..1 : 0..\* & operation_id & set null  
projects & streams & event_outbox & 0..1 : 0..\* & project_id & cascade  
users & did & audit_log & 0..1 : 0..\* & actor_id & set null  
projects & raises & alerts & 1 : 0..\* & project_id & cascade  
resources & is about & alerts & 0..1 : 0..\* & resource_id & cascade  
alerts & is read in & alert_reads & 1 : 0..\* & alert_id & cascade  
users & reads & alert_reads & 1 : 0..\* & user_id & cascade  
  
secrets & holds token of & proxmox_connections & 1 : 0..\* & token_secret_id & restrict  
users & issued & agent_enrolment_tokens & 0..1 : 0..\* & created_by & set null  
hosts & enrolled by & agent_enrolment_tokens & 0..1 : 0..1 & host_id & cascade  
users & changed & settings & 0..1 : 0..\* & updated_by & set null  
************

## Normalization

### Normal forms

- **1NF** — every column holds one value. Lists that architecture v0.1 kept in arrays or JSON are tables: a build’s security fixes (`image_build_fixes`), the add-on set of a create (`operation_addons`), an add-on’s distros and dependencies, a VM’s keys, security groups and add-ons, a pool’s exclusions.

- **2NF** — every table with a composite key was checked for partial dependencies: in `project_members` the role depends on (project, user); in `operation_steps` name and times depend on (operation, seq); in `vm_addons` version and status depend on (VM, add-on); in `host_image_cache` the build depends on (host, distro). Facts about only one part (a user’s name, an add-on’s manifest) live in that part’s table.

- **3NF / BCNF** — no non-key column depends on another non-key column. Derived facts are joins, not columns: a VM’s VPC (via its subnet), a route’s tunnel (via endpoint → resource → subnet → VPC), a host’s vCPU capacity (`cpu_threads `×` cpu_overcommit_ratio`), a shape’s name (`series.size`), a build’s distro (via its release). Every determinant is a key: candidate keys such as `subnets.cidr`, `subnets.vni`, `vpcs.sdn_zone` or `users.username` are declared `UNIQUE`.

- **Subtypes** — splitting kinds into their own tables removes the nulls and the mixed meanings a single wide table would have (a volume has no `vcpu`, a subnet no `mac_address`).

### Deliberate exceptions

|                                                                                                                                 |                                                                                                                                                                            |
|:--------------------------------------------------------------------------------------------------------------------------------|:---------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Where                                                                                                                           | Why it stays                                                                                                                                                               |
| JSON documents: `image_builds.packages`, `operation_steps.detail`, `event_outbox.payload`, `audit_log.detail`, `settings.value` | Stored and read whole, never joined or constrained by column. The package list only feeds the security check, which compares it with the distro feed as a set.             |
| Copies for history: `operations.resource_kind`, `…_name`, `audit_log.actor_name`, `backups.vmid`, `vm_ssh_keys.public_key`      | These record a fact *as it was*. A renamed or deleted resource must not rewrite its past; a key removed from a profile must not change what was placed in a VM.            |
| `addons.manifest` with `addon_distros` and `addon_dependencies`                                                                 | The YAML manifest is the source (ADD-01); the two tables are rewritten from it on every save so the database can filter add-ons per image and check dependencies with FKs. |
| `host_image_cache.distro`                                                                                                       | Also reachable through the build, but it is part of the key that enforces “one cached template per distro” (IMG-21); a trigger keeps it equal to the build’s distro.       |
| Observed values: `host_storages.used_bytes`, `hosts.applied_version`, `resource_conditions`                                     | Status written by the reconciler and agents, not user data; kept to answer placement and “config stale” without calling Proxmox.                                           |
| `settings` (key → JSON)                                                                                             | Single scalars with no relationships (DB-10).                                                                                                                              |

## Indexing and partitioning

### Indexing strategy

- **Keys first.** Every primary key and `UNIQUE` constraint already has a btree index; most lookups (by `id`, by name in a project, by address, by VMID) use those and need nothing else.

- **Every foreign key is indexed** (DB-11): 67 indexes, added unless an existing non-partial btree already starts with the FK columns. Subtype FKs `(id, kind)` use the primary key on `id`.

- **Partial indexes for queues and flags.** Work queues (ready jobs, expired leases, deleting resources, resources behind their spec) and “one default” rules index only the rows that matter, so they stay tiny while the table grows.

- **Covering index for placement.** `virtual_machines (host_id) INCLUDE (vcpu, memory_mib, power_state)` answers the capacity sums from the index alone.

- **BRIN for append-only time columns.** `audit_log.at` and `event_outbox.created_at` grow in insert order, so a BRIN index of a few pages replaces a btree that would be as large as the data.

- **No GIN on JSON.** No query filters inside a `jsonb` column (anything filtered on is a column of its own), so none is indexed.

- **Check on real data.** After the first months, `pg_stat_user_indexes` shows indexes that are never scanned; any that is not backing a constraint or an FK delete path is dropped.

### Query indexes

23 indexes beyond keys and FKs, each with the read it serves.

|                       |                                                                                        |                                                                                  |
|:----------------------|:---------------------------------------------------------------------------------------|:---------------------------------------------------------------------------------|
| **Table**             | **Index**                                                                              | **Serves**                                                                       |
| sessions              | (expires_at)                                                                           | hourly cleanup of expired sessions                                               |
| resources             | (parent_id) where parent_id is not null                                                | children first on delete                                                         |
| resources             | (id) where observed_generation \< generation                                           | work for the drift loop                                                          |
| resources             | (deleting_at) where deleting_at is not null                                            | delete queue: children first                                                     |
| cloudflare_zones      | unique ((true)) where is_default                                                       | one default zone                                                                 |
| tailscale_connections | unique ((true)) where project_id is null                                               | one global connection                                                            |
| storage_classes       | unique ((true)) where is_default                                                       | one default class                                                                |
| shapes                | unique ((true)) where is_default                                                       | one default shape                                                                |
| virtual_machines      | (host_id) include (vcpu, memory_mib, power_state)                                      | placement and resize: vCPU and memory per host from the index alone (CAP-01..04) |
| backup_jobs           | unique ((true)) where scope = pool                                                     | one pool job                                                                     |
| adoptions             | unique (source_node, source_vmid) where status in (copying, awaiting_confirm)          | one open adoption per source VM                                                  |
| image_builds          | (release_id, pulled_at desc) where removed_at is null and test_result in (full, basic) | “latest” build of a release at create time (IMG-01, IMG-17)                      |
| operations            | (resource_id, created_at desc)                                                         | VM page history                                                                  |
| operations            | (project_id, created_at desc)                                                          | project activity                                                                 |
| operations            | (image_build_id, created_at desc) where action = create                                | median of the last 20 creates per image (MON-09)                                 |
| jobs                  | (run_after) where lease_owner is null                                                  | worker poll                                                                      |
| jobs                  | (lease_expires_at) where lease_owner is not null                                       | reclaim jobs whose worker died                                                   |
| event_outbox          | using brin (created_at)                                                                | trim events past the replay window                                               |
| audit_log             | using brin (at)                                                                        | time-range scans; tiny on append-only data                                       |
| audit_log             | (target_id, at desc)                                                                   | history of one resource                                                          |
| alerts                | unique (resource_id, alert_type) where resolved_at is null                             | no duplicates                                                                    |
| alerts                | (project_id, raised_at desc) where resolved_at is null                                 | notification bell (MON-05)                                                       |
| proxmox_connections   | unique ((true))                                                                        | one row                                                                          |

### Foreign-key indexes

|                          |                                                                                             |
|:-------------------------|:--------------------------------------------------------------------------------------------|
| **Table**                | **Indexed FK columns**                                                                      |
| users                    | totp_secret_id                                                                              |
| identity_providers       | client_secret_id                                                                            |
| oidc_group_mappings      | project_id                                                                                  |
| sessions                 | user_id, identity_id                                                                        |
| projects                 | created_by                                                                                  |
| project_members          | user_id, added_by                                                                           |
| project_quotas           | updated_by                                                                                  |
| resources                | kind, parent_id, created_by                                                                 |
| vpcs                     | cf_tunnel_token_id, cf_connection_id                                                        |
| vpc_gateways             | host_id                                                                                     |
| subnets                  | vpc_id                                                                                      |
| security_group_rules     | peer_group_id                                                                               |
| vm_security_groups       | security_group_id                                                                           |
| pseudo_public_ips        | vm_id                                                                                       |
| cloudflare_connections   | api_token_id                                                                                |
| cloudflare_zones         | connection_id                                                                               |
| project_cloudflare_zones | zone_id                                                                                     |
| public_routes            | endpoint_id, zone_id                                                                        |
| tailscale_connections    | oauth_secret_id                                                                             |
| tailscale_nodes          | connection_id                                                                               |
| host_storages            | storage_class_id                                                                            |
| virtual_machines         | subnet_id, pinned_host_id, image_build_id, shape_id, boot_storage_class_id, boot_storage_id |
| vm_ssh_keys              | ssh_key_id, for_user_id                                                                     |
| devices                  | host_id                                                                                     |
| project_device_access    | project_id                                                                                  |
| volumes                  | storage_class_id, storage_id                                                                |
| snapshots                | created_by                                                                                  |
| backups                  | vm_id, project_id, backup_job_id                                                            |
| adoptions                | project_id, requested_by                                                                    |
| image_sources            | default_release_id                                                                          |
| image_releases           | project_id                                                                                  |
| image_builds             | from_vm_id                                                                                  |
| host_image_cache         | build_id, storage_id                                                                        |
| addon_dependencies       | depends_on_id                                                                               |
| vm_addons                | addon_id                                                                                    |
| operations               | actor_id, image_build_id, shape_id, host_id                                                 |
| operation_addons         | addon_id                                                                                    |
| jobs                     | resource_id, operation_id                                                                   |
| event_outbox             | project_id                                                                                  |
| audit_log                | actor_id                                                                                    |
| alerts                   | project_id, resource_id                                                                     |
| alert_reads              | user_id                                                                                     |
| proxmox_connections      | token_secret_id                                                                             |
| agent_enrolment_tokens   | created_by                                                                                  |
| settings                 | updated_by                                                                                  |

### Partitioning

Partitioning pays off when a table is too large to vacuum or index comfortably, or when old data is removed in bulk. The estimates assume the home lab (about 10 users, 50 running VMs, 200 operations a day).

|                        |                                                                                                                                                   |                                          |                                                                                                                                                                                     |
|:-----------------------|:--------------------------------------------------------------------------------------------------------------------------------------------------|:-----------------------------------------|:------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| **Table**              | **Growth (estimate)**                                                                                                                             | **Partitioning**                         | **Why**                                                                                                                                                                             |
| audit_log              | $\sim$<!-- -->300 / day (one per operation, admin change, sign-in); $\sim$<!-- -->110k / year at home-lab size, 10–100× on bigger installs | None (revisit at $\sim$<!-- -->50M rows) | Append-only and read by time range: the BRIN index on `at` covers it. Default keeps everything; a retention setting deletes old rows in batches (one month is about 10k rows here). |
| event_outbox           | $\sim$<!-- -->20 per operation ($\sim$<!-- -->4k / day), kept 1 hour                                                                              | None                                     | A short queue: under 1k live rows. A job deletes rows past the SSE replay window every minute.                                                                                      |
| operation_steps        | $\sim$<!-- -->8 per operation ($\sim$<!-- -->1.6k / day, $\sim$<!-- -->600k / year)                                                               | None (revisit at $\sim$<!-- -->10M rows) | Read by operation (PK) and for the last 30 days through `operations`. If it grows, partition `operations` and `operation_steps` together by month.                                  |
| operations             | $\sim$<!-- -->200 / day, $\sim$<!-- -->70k / year                                                                                                 | None                                     | Indexes on resource, project and timing cover every read.                                                                                                                           |
| jobs                   | live work only                                                                                                                                    | None                                     | Finished jobs are deleted; the table stays small and hot.                                                                                                                           |
| sessions               | a few per user                                                                                                                                    | None                                     | Expired rows deleted hourly (`sessions_expires_idx`).                                                                                                                               |
| resources and subtypes | hundreds to a few thousand                                                                                                                        | None                                     | Bounded by host capacity; fits in memory.                                                                                                                                           |
| backups, image_builds  | tens to hundreds                                                                                                                                  | None                                     | Trimmed by retention (keep 2 / keep $N$).                                                                                                                                           |

**Decision: no partitioning** (DB-12). Every table stays a plain table; the estimates above are far below the size where partitioning helps.

**When to revisit.** If `audit_log` passes about 50 million rows, or deleting old rows by retention starts to hurt vacuum, convert it without rewriting the data:

``` sql
-- 1. new partitioned parent; primary key must include the partition key
create table audit_log_p (like audit_log including defaults, primary key (id, at))
  partition by range (at);
-- 2. the existing table becomes one partition: same key, plus a range check so attach does not scan
alter table audit_log drop constraint audit_log_pkey, add primary key (id, at);  -- index rebuild only
alter table audit_log add constraint audit_log_range check (at < '2031-01-01');
alter table audit_log_p attach partition audit_log for values from (minvalue) to ('2031-01-01');
-- 3. monthly partitions from then on, created ahead by an engine job; then swap names
```

If `operation_steps` grows past about 10 million rows, `operations` and `operation_steps` would be partitioned together by month in the same way.

## Rules outside declarative constraints

What a `CHECK` cannot see (another row or another table) is enforced by a trigger in the same transaction, or by the API and scheduler where it needs live data.

|                   |                                         |                                                                                                                                                                    |
|:------------------|:----------------------------------------|:-------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| **Rule**          | **On**                                  | **Rule and where it is enforced**                                                                                                                                  |
| same_project      | VM, volume, ip, route, tsnode, secgroup | Every resource a row points to (subnet, security group, volume host, endpoint) is in the same project; checked by a `BEFORE INSERT OR UPDATE` trigger per subtype. |
| parent_kind       | resources                               | `parent_id` points to an allowed owner kind (subnet, gateway, tsnode network → vpc).                                                                   |
| vmid_range        | vmids                                   | `vmid `≥` proxmox_connections.vmid_min` (ISO-01).                                                                                                             |
| subnet_in_range   | subnets                                 | `cidr` lies in `settings[’network.vpc_range’]` and not in the reserved /24s (NET-09).                                                                              |
| vm_ip_in_subnet   | virtual_machines                        | `private_ip << subnets.cidr`, not .0, .1 (gateway) or .255.                                                                                                        |
| pool_address      | pseudo_public_ips                       | `address` lies between the pool’s `range_start` and `range_end` and is not in `ip_pool_exclusions`.                                                                |
| last_owner        | project_members                         | Deleting or demoting the last owner of a project is refused (PRJ-06).                                                                                              |
| cache_distro      | host_image_cache                        | `distro` equals the build’s `image_releases.distro`.                                                                                                               |
| device_host       | devices                                 | A device’s holder VM runs on the device’s host (DEV-02).                                                                                                           |
| generation_bump   | subtypes                                | Any update of a subtype’s desired columns increments `resources.generation`.                                                                                       |
| audit_append_only | audit_log                               | `UPDATE` is refused; `DELETE` only for rows older than `audit.retention_months` (retention job, default off).                                                      |
| capacity          | virtual_machines, volumes               | CPU/memory room per host and free space per storage (CAP-01..04, CAP-07); checked by the scheduler with a row lock on `hosts`, not by a trigger.                   |
| quota             | resources                               | Project caps (ACC-04); checked by the API in the create transaction.                                                                                               |

## Queries the design is built for

### Allocate the next free /24 (NET-02, NET-10)

The unique `cidr` and the exclusion constraint make this safe under concurrency: if another worker took the same /24 first, the insert fails and the worker retries.

``` sql
insert into subnets (id, vpc_id, cidr, vni, vnet_id)
select $1, $2, c.cidr, $3, $4
  from (select format('172.16.%s.0/24', n)::cidr as cidr
          from generate_series(4, 254) as n) as c
 where not exists (select 1 from subnets s where s.cidr = c.cidr)
 order by c.cidr
 limit 1;
```

### Claim a job (AD-04)

``` sql
update jobs
   set lease_owner = $1,
       lease_expires_at = now() + interval '60 seconds',
       attempts = attempts + 1
 where id = (select id from jobs
              where run_after <= now()
                and (lease_owner is null or lease_expires_at < now())
              order by run_after
              for update skip locked
              limit 1)
returning id, job_type, resource_id, operation_id;
```

### Address map of the VPC range (NET-10)

``` sql
select n as octet,
       case when n < 4 then 'reserved' when s.id is null then 'free' else 'used' end as state,
       p.name as project, r.name as subnet
  from generate_series(0, 255) as n
  left join subnets s   on s.cidr = format('172.16.%s.0/24', n)::cidr
  left join resources r on r.id = s.id
  left join projects p  on p.id = r.project_id
 order by n;
```

### Host capacity for placement (CAP-01, CAP-02, VM-10)

Placement takes `SELECT … FOR UPDATE` on the chosen `hosts` row for the check-and-reserve, then releases it.

``` sql
select h.name,
       floor(h.cpu_threads * h.cpu_overcommit_ratio)   as vcpu_capacity,
       coalesce(sum(v.vcpu), 0)                        as vcpu_used,
       coalesce(h.memory_limit_mib, greatest(h.memory_mib - 4096, 0)) as memory_capacity_mib,
       coalesce(sum(v.memory_mib), 0)                  as memory_used_mib
  from hosts h
  left join virtual_machines v
         on v.host_id = h.id and v.power_state <> 'stopped'
 where not h.maintenance
 group by h.id
 order by coalesce(h.memory_limit_mib, greatest(h.memory_mib - 4096, 0)) - coalesce(sum(v.memory_mib), 0) desc;
```

### Provisioning times (MON-08..10)

The view of architecture § “Provisioning time is recorded”, now grouping by a normalized add-on set:

``` sql
create view provisioning_times as
select o.id as operation_id, o.image_build_id, o.host_id,
       (select string_agg(a.name || '@' || oa.version, ',' order by a.name)
          from operation_addons oa join addons a on a.id = oa.addon_id
         where oa.operation_id = o.id) as addon_set,
       s.name as step, extract(epoch from s.finished_at - s.started_at) as seconds, o.created_at
  from operations o join operation_steps s on s.operation_id = o.id
 where o.action = 'create' and s.outcome = 'ok';
```

## Changes to architecture v0.1

These replace the table sketches in architecture § “State and the resource model” and § “Image catalog pipeline”; the architecture document should point here once this is accepted.

|                                                          |                                                                                                                            |
|:---------------------------------------------------------|:---------------------------------------------------------------------------------------------------------------------------|
| **Architecture v0.1**                                    | **This design**                                                                                                            |
| `resources.spec`, `resources.status` (`jsonb`)           | typed subtype tables (DB-01); status in subtype columns and `resource_conditions`; generation counters stay in `resources` |
| `vpc_subnets(third_octet, subnet_id)`                    | `subnets.cidr` unique + no-overlap exclusion (a 1:1 table folded in)                                                       |
| `pseudo_public_ips(holder_id `→` resources)` | subtype `pseudo_public_ips` with `vm_id `→` virtual_machines`                                                  |
| `vmids(vmid, resource_id)`                               | `vmids(vmid, purpose)`, referenced by VMs, gateways, NAS templates and host caches (they share Proxmox’s ID space)         |
| `image_builds.fixes text[]`                              | `image_build_fixes`                                                                                                        |
| `operations.addons` (list)                               | `operation_addons`                                                                                                         |
| `users`, `identities`                                    | `users`, `password_credentials`, `user_identities` (+ `identity_providers`)                                                |
| `audit_log.at` (no index)                                | BRIN index on `at`; no partitioning (DB-12)                                                                                |
| indexes not specified                                    | every FK indexed + 23 query indexes (DB-11)                                                                                |

