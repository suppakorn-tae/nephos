# Database schema (v0.1)

Generated from the database design document (LaTeX on Tae's Mac, `homelab/nephos/database/`). The SQL in `migrations/0001_init.sql` is generated from the same source. Design rationale (DB-01..12, ER diagrams, normalization) lives in [design.md](design.md).

## Enum types

| Type | Values |
|---|---|
| `project_role` | `owner`, `member`, `viewer` |
| `theme_mode` | `system`, `light`, `dark` |
| `login_method` | `password`, `oidc`, `api_token` |
| `resource_phase` | `pending`, `provisioning`, `ready`, `updating`, `error`, `deleting` |
| `condition_status` | `true`, `false`, `unknown` |
| `vmid_purpose` | `vm`, `gateway`, `template`, `cache`, `volume` |
| `fw_direction` | `in`, `out` |
| `fw_action` | `accept`, `drop`, `reject` |
| `ip_protocol` | `any`, `tcp`, `udp`, `icmp` |
| `route_scheme` | `http`, `https`, `tcp` |
| `ts_node_type` | `machine`, `network` |
| `vm_power_state` | `provisioning`, `booting`, `running`, `stopped`, `resizing`, `error` |
| `cpu_type` | `x86-64-v3`, `host` |
| `key_source` | `generated`, `saved`, `uploaded`, `member` |
| `device_kind` | `gpu`, `pci`, `usb` |
| `backup_scope` | `pool`, `vm` |
| `adoption_status` | `copying`, `awaiting_confirm`, `confirmed`, `rolled_back`, `failed` |
| `image_source_kind` | `ubuntu`, `debian`, `rocky`, `url` |
| `image_track` | `lts`, `stable`, `all` |
| `update_rule` | `releases_security`, `manual` |
| `build_reason` | `new_release`, `security`, `manual`, `upload`, `saved_vm`, `golden` |
| `test_result` | `pending`, `full`, `basic`, `failed` |
| `addon_status` | `pending`, `installing`, `installed`, `failed` |
| `op_status` | `queued`, `running`, `waiting`, `succeeded`, `failed`, `cancelled` |
| `step_outcome` | `ok`, `failed`, `skipped` |
| `actor_kind` | `user`, `system`, `agent` |

## Identity and access

### `users`

One row per person. Username is unique and renameable; the UUID never changes (AUTH-07).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `username` | `text` |  | U |  | lower-case, renameable |
| `first_name` | `text` |  |  |  |  |
| `last_name` | `text` |  |  |  |  |
| `email` | `text` | yes |  |  | contact only; never used to link logins |
| `is_admin` | `boolean` |  |  | `false` |  |
| `timezone` | `text` | yes |  |  | IANA name; NULL = NEPHOS_DEFAULT_TZ (UX-09) |
| `theme` | `theme_mode` |  |  | `'system'` | UX-07 |
| `totp_secret_id` | `uuid` | yes | FK |  | active TOTP secret; AUTH-05 |
| `totp_last_used_step` | `bigint` | yes |  |  | last accepted TOTP step; NULL until the first TOTP sign-in (AUTH-05) |
| `disabled_at` | `timestamptz` | yes |  |  |  |
| `last_login_at` | `timestamptz` | yes |  |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |
| `updated_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(id)`
- **Unique** `(username)`
- **FK** `(totp_secret_id) -> secrets(id)` — on delete restrict: the secret of an account with TOTP on must not disappear (no accidental password-only fallback)
- **Check** `username ~ '^[a-z][a-z0-9._-]{1,31}$'`
- **Check** `totp_last_used_step >= 0`
- **Check** `(totp_secret_id is null) = (totp_last_used_step is null)` — a secret without a step, or a step without a secret, is inconsistent
- **Index** `(totp_secret_id)` — — FK: joins, and delete checks on secrets

### `password_credentials`

Local password login, kept apart from users so OIDC-only users have no row (AUTH-01).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `user_id` | `uuid` |  | PK FK |  |  |
| `password_hash` | `text` |  |  |  | argon2id PHC string |
| `must_change` | `boolean` |  |  | `false` | after an admin reset |
| `changed_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(user_id)`
- **FK** `(user_id) -> users(id)` — on delete cascade
- **Check** `password_hash like '$argon2id$%'`

### `identity_providers`

OpenID Connect providers; any number, each switchable (AUTH-02, AUTH-04).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `name` | `text` |  | U |  |  |
| `issuer_url` | `text` |  | U |  |  |
| `client_id` | `text` |  |  |  |  |
| `client_secret_id` | `uuid` |  | FK |  |  |
| `scopes` | `text` |  |  | `'openid profile email'` |  |
| `groups_claim` | `text` | yes |  |  | claim read for ACC-03 |
| `auto_create_users` | `boolean` |  |  | `false` | AUTH-03 |
| `enabled` | `boolean` |  |  | `true` |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(id)`
- **Unique** `(name)`
- **Unique** `(issuer_url)`
- **FK** `(client_secret_id) -> secrets(id)` — on delete restrict
- **Index** `(client_secret_id)` — — FK: joins, and delete checks on secrets
- **Trigger** `reset_oidc_project_grants` (`AFTER UPDATE`, row level) — removes grants from that provider's linked identities when the provider is disabled or its groups claim, issuer URL, or client ID changes. If any grants were removed, records one `oidc.group_grants.reset` system audit event with `removed_grants` in the same transaction.

### `user_identities`

An OIDC login linked to a user, keyed by (provider, subject), never by e-mail (AUTH-07).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `user_id` | `uuid` |  | FK |  |  |
| `provider_id` | `uuid` |  | FK |  |  |
| `subject` | `text` |  |  |  | OIDC sub |
| `linked_at` | `timestamptz` |  |  | `now()` |  |
| `last_login_at` | `timestamptz` | yes |  |  |  |

- **PK** `(id)`
- **Unique** `(provider_id, subject)`
- **Unique** `(user_id, provider_id)`
- **FK** `(user_id) -> users(id)` — on delete cascade
- **FK** `(provider_id) -> identity_providers(id)` — on delete restrict

### `oidc_group_mappings`

OIDC group claim to project role (ACC-03).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `provider_id` | `uuid` |  | PK FK |  |  |
| `group_name` | `text` |  | PK |  |  |
| `project_id` | `uuid` |  | PK FK |  |  |
| `role` | `project_role` |  |  |  |  |

- **PK** `(provider_id, group_name, project_id)`
- **FK** `(provider_id) -> identity_providers(id)` — on delete cascade
- **FK** `(project_id) -> projects(id)` — on delete cascade
- **Index** `(project_id)` — — FK: joins, and delete checks on projects

### `sessions`

Browser sessions. Only a SHA-256 of the random 256-bit ID is stored.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `token_hash` | `bytea` |  | PK |  | SHA-256 of cookie value |
| `user_id` | `uuid` |  | FK |  |  |
| `method` | `login_method` |  |  |  |  |
| `identity_id` | `uuid` | yes | FK |  |  |
| `source_ip` | `inet` | yes |  |  |  |
| `user_agent` | `text` | yes |  |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |
| `last_seen_at` | `timestamptz` |  |  | `now()` |  |
| `expires_at` | `timestamptz` |  |  |  |  |
| `totp_verified_at` | `timestamptz` | yes |  |  | when TOTP was verified in this session; only for password logins (AUTH-05) |

- **PK** `(token_hash)`
- **FK** `(user_id) -> users(id)` — on delete cascade
- **FK** `(identity_id) -> user_identities(id)` — on delete cascade
- **Check** `length(token_hash) = 32`
- **Check** `expires_at > created_at` — (sessions_expiry)
- **Check** `(method = 'oidc') = (identity_id is not null)` — (sessions_oidc_identity)
- **Check** `totp_verified_at is null or method = 'password'` — OIDC sign-ins carry the factor at the IdP
- **Index** `(expires_at)` — — hourly cleanup of expired sessions
- **Index** `(user_id)` — — FK: joins, and delete checks on users
- **Index** `(identity_id)` — — FK: joins, and delete checks on user_identities

### `api_tokens`

Personal API tokens with expiry; shown once (AUTH-06).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `user_id` | `uuid` |  | FK |  |  |
| `name` | `text` |  |  |  |  |
| `token_hash` | `bytea` |  | U |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |
| `expires_at` | `timestamptz` |  |  |  |  |
| `last_used_at` | `timestamptz` | yes |  |  |  |
| `revoked_at` | `timestamptz` | yes |  |  |  |

- **PK** `(id)`
- **Unique** `(token_hash)`
- **Unique** `(user_id, name)`
- **FK** `(user_id) -> users(id)` — on delete cascade
- **Check** `length(token_hash) = 32`

### `ssh_keys`

Public keys saved on a user's profile (KEY-03).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `user_id` | `uuid` |  | FK |  |  |
| `name` | `text` |  |  |  |  |
| `public_key` | `text` |  |  |  |  |
| `fingerprint` | `text` |  |  |  | SHA256:... |
| `created_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(id)`
- **Unique** `(user_id, name)`
- **Unique** `(user_id, fingerprint)`
- **FK** `(user_id) -> users(id)` — on delete cascade
- **Check** `public_key ~ '^(ssh-|ecdsa-|sk-)'`

### `totp_enrolments`

A half-finished TOTP enrolment (AUTH-05, #586): the secret is generated but not active until the user proves it. One row per user; the secret stays `restrict`-linked so it cannot be dropped mid-enrolment.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `user_id` | `uuid` |  | PK, FK |  |  |
| `session_hash` | `bytea` |  |  |  | SHA-256 of the enrolment session cookie |
| `secret_id` | `uuid` |  | U, FK |  | the pending secret |
| `expires_at` | `timestamptz` |  |  |  |  |
| `failures` | `smallint` |  |  | `0` | wrong-code attempts so far |

- **PK** `(user_id)`
- **Unique** `(secret_id)`
- **FK** `(user_id) -> users(id)` — on delete cascade
- **FK** `(secret_id) -> secrets(id)` — on delete restrict
- **Check** `length(session_hash) = 32`
- **Check** `failures between 0 and 5`

### `totp_login_challenges`

A sign-in that passed the password and waits for the TOTP code (AUTH-05, #586). One row per user; short-lived.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `user_id` | `uuid` |  | PK, FK |  |  |
| `token_hash` | `bytea` |  | U |  | SHA-256 of the challenge token |
| `expires_at` | `timestamptz` |  |  |  |  |
| `failures` | `smallint` |  |  | `0` | wrong-code attempts so far |

- **PK** `(user_id)`
- **Unique** `(token_hash)`
- **FK** `(user_id) -> users(id)` — on delete cascade
- **Check** `length(token_hash) = 32`
- **Check** `failures between 0 and 5`

### `totp_recovery_codes`

Hashed one-time recovery codes for a TOTP account (AUTH-05, #586); no secret row is involved.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `user_id` | `uuid` |  | PK, FK |  |  |
| `code_hash` | `bytea` |  | PK |  | SHA-256 of the recovery code |

- **PK** `(user_id, code_hash)`
- **FK** `(user_id) -> users(id)` — on delete cascade
- **Check** `length(code_hash) = 32`

### `projects`

Tenant boundary: owns every resource (PRJ-01). Name is used in hostnames (EP-07).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `name` | `text` |  | U |  |  |
| `description` | `text` | yes |  |  |  |
| `created_by` | `uuid` | yes | FK |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |
| `deleting_at` | `timestamptz` | yes |  |  | delete requested; children first |

- **PK** `(id)`
- **Unique** `(name)`
- **FK** `(created_by) -> users(id)` — on delete set null
- **Check** `name ~ '^[a-z0-9]([a-z0-9-]{0,28}[a-z0-9])?$'`
- **Index** `(created_by)` — — FK: joins, and delete checks on users

### `project_members`

Manual membership with a fixed role (ACC-01). Every project keeps at least one manual owner. A NULL `added_by` does not change a membership's provenance.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `project_id` | `uuid` |  | PK FK |  |  |
| `user_id` | `uuid` |  | PK FK |  |  |
| `role` | `project_role` |  |  |  |  |
| `added_by` | `uuid` | yes | FK |  |  |
| `added_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(project_id, user_id)`
- **FK** `(project_id) -> projects(id)` — on delete cascade
- **FK** `(user_id) -> users(id)` — on delete cascade
- **FK** `(added_by) -> users(id)` — on delete set null
- **Index** `(user_id)` — — FK: joins, and delete checks on users
- **Index** `(added_by)` — — FK: joins, and delete checks on users

### `oidc_project_grants`

OIDC-derived project roles for linked identities (ACC-03). Existing manual memberships are preserved and no grants are backfilled.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `identity_id` | `uuid` |  | PK FK |  | linked OIDC identity |
| `project_id` | `uuid` |  | PK FK |  |  |
| `role` | `project_role` |  |  |  |  |

- **PK** `(identity_id, project_id)`
- **FK** `(identity_id) -> user_identities(id)` — on delete cascade
- **FK** `(project_id) -> projects(id)` — on delete cascade
- **Index** `(project_id)` — FK joins and delete checks on projects

### `project_effective_members` (view)

Returns `project_id`, `user_id`, and `role` from manual memberships and OIDC grants, resolving each linked identity to its user. Returns one row per project and user with the strongest role in enum order: Owner, Member, Viewer.

### `project_quotas`

Admin caps (ACC-04). No row, or NULL in a column, means unlimited.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `project_id` | `uuid` |  | PK FK |  |  |
| `max_vcpu` | `integer` | yes |  |  |  |
| `max_memory_mib` | `bigint` | yes |  |  |  |
| `max_disk_gib` | `integer` | yes |  |  |  |
| `max_pseudo_public_ips` | `integer` | yes |  |  |  |
| `max_vpcs` | `integer` | yes |  |  |  |
| `max_subnets_per_vpc` | `integer` | yes |  |  |  |
| `updated_by` | `uuid` | yes | FK |  |  |
| `updated_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(project_id)`
- **FK** `(project_id) -> projects(id)` — on delete cascade
- **FK** `(updated_by) -> users(id)` — on delete set null
- **Check** `max_vcpu >= 0`
- **Check** `max_memory_mib >= 0`
- **Check** `max_disk_gib >= 0`
- **Check** `max_pseudo_public_ips >= 0`
- **Check** `max_vpcs >= 0`
- **Check** `max_subnets_per_vpc >= 0`
- **Index** `(updated_by)` — — FK: joins, and delete checks on users


## Resource core

### `resource_kinds`

Registered kinds (ARC-06/11). Drives API routes and the service-first navigation.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `kind` | `text` |  | PK |  | vm, vpc, subnet, ... |
| `service` | `text` |  |  |  | Compute, Networking, Storage, ... |
| `display_name` | `text` |  |  |  | e.g. Virtual Machines |
| `owned_only` | `boolean` |  |  | `false` | hidden from lists (gateway) |
| `enabled` | `boolean` |  |  | `true` | Cargo feature present |

- **PK** `(kind)`
- **Check** `kind ~ '^[a-z][a-z0-9]{1,15}$'`

### `resources`

Supertype of every project resource: identity, name, owner tree, lifecycle and generation counters. Kind-specific columns live in one subtype table per kind.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7; Proxmox nephos-uid |
| `project_id` | `uuid` |  | FK |  |  |
| `kind` | `text` |  | FK |  |  |
| `name` | `text` |  |  |  | generated if empty |
| `parent_id` | `uuid` | yes | FK |  | owner; NULL = top level |
| `phase` | `resource_phase` |  |  | `'pending'` |  |
| `generation` | `bigint` |  |  | `1` | +1 per spec change |
| `observed_generation` | `bigint` |  |  | `0` | set by reconciler |
| `error_reason` | `text` | yes |  |  | what failed |
| `error_hint` | `text` | yes |  |  | what to do next (UX-03) |
| `spec` | `jsonb` |  |  | `'{}'` | the kind's typed spec, as JSON; the default VPC and subnet of a project are inserted with theirs, migration `0045` backfilled older `'{}'` rows (#978) |
| `status` | `jsonb` |  |  | `'{}'` | the kind's typed status, as JSON |
| `created_by` | `uuid` | yes | FK |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |
| `updated_at` | `timestamptz` |  |  | `now()` |  |
| `deleting_at` | `timestamptz` | yes |  |  |  |

- **PK** `(id)`
- **Unique** `(project_id, kind, name)`
- **Unique** `(id, kind)`
- **FK** `(project_id) -> projects(id)` — on delete restrict
- **FK** `(kind) -> resource_kinds(kind)` — on delete restrict
- **FK** `(parent_id) -> resources(id)` — on delete restrict
- **FK** `(created_by) -> users(id)` — on delete set null
- **Check** `name ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'`
- **Check** `generation >= 1`
- **Check** `observed_generation <= generation` — (resources_generation)
- **Check** `parent_id <> id` — (resources_not_own_parent)
- **Index** `(parent_id) where parent_id is not null` — — children first on delete
- **Index** `(id) where observed_generation < generation` — — work for the drift loop
- **Index** `(deleting_at) where deleting_at is not null` — — delete queue: children first
- **Index** `(kind)` — — FK: joins, and delete checks on resource_kinds
- **Index** `(parent_id)` — — FK: joins, and delete checks on resources
- **Index** `(created_by)` — — FK: joins, and delete checks on users

### `resource_conditions`

Observed conditions per resource (Placed, Cloned, Booted, Ready, SdnApplied, ...).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `resource_id` | `uuid` |  | PK FK |  |  |
| `type` | `text` |  | PK |  |  |
| `status` | `condition_status` |  |  |  |  |
| `reason` | `text` | yes |  |  |  |
| `message` | `text` | yes |  |  |  |
| `observed_generation` | `bigint` |  |  |  |  |
| `last_transition_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(resource_id, type)`
- **FK** `(resource_id) -> resources(id)` — on delete cascade
- **Check** `type ~ '^[A-Z][A-Za-z]+$'`

### `endpoints`

Named ports a resource exposes (ARC-09): internal DNS name, publishable to tailnet or tunnel.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `resource_id` | `uuid` |  | FK |  |  |
| `name` | `text` |  |  |  |  |
| `port` | `integer` |  |  |  |  |
| `protocol` | `text` |  |  | `'tcp'` |  |

- **PK** `(id)`
- **Unique** `(resource_id, name)`
- **Unique** `(resource_id, port, protocol)`
- **FK** `(resource_id) -> resources(id)` — on delete cascade
- **Check** `name ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'`
- **Check** `port between 1 and 65535`
- **Check** `protocol in ('tcp', 'udp')`

### `vmids`

Proxmox ID allocator: VMs, gateway containers and templates share one ID space (ISO-01). Allocation is an insert.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `vmid` | `integer` |  | PK |  | $\geq$ proxmox_connections.vmid_min |
| `purpose` | `vmid_purpose` |  |  |  |  |
| `allocated_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(vmid)`
- **Check** `vmid between 100 and 999999999`

### `quarantined_vmids`

Retains gateway reservations whose create outcome cannot be proven. The gateway can be deleted while the quarantine record persists.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `vmid` | `integer` |  | PK FK |  | reserved until an administrator clears it |
| `gateway_id` | `uuid` |  |  |  | original gateway ID |
| `reason` | `text` |  |  |  | cause of quarantine |
| `quarantined_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(vmid)`
- **FK** `(vmid) -> vmids(vmid)` — on delete restrict

## Networking

### `vpcs`

Subtype vpc: one EVPN zone with its own VRF, gateway, tunnel and firewall (NET-01, NET-14).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK FK |  | same value as resources.id |
| `kind` | `text` |  | FK | `'vpc'` | pins the subtype |
| `vrf_vni` | `integer` |  | U |  | VRF VXLAN ID |
| `sdn_zone` | `text` |  | U |  | short Proxmox ID (NET-08) |
| `inbound_policy` | `fw_action` |  |  | `'drop'` | FW-01 |
| `outbound_policy` | `fw_action` |  |  | `'accept'` |  |
| `cf_tunnel_id` | `text` | yes | U |  | remote-managed tunnel (CF-02) |
| `cf_tunnel_token_id` | `uuid` | yes | FK |  |  |
| `cf_connection_id` | `uuid` | yes | FK |  |  |

- **PK** `(id)`
- **Unique** `(vrf_vni)`
- **Unique** `(sdn_zone)`
- **Unique** `(cf_tunnel_id)`
- **FK** `(id, kind) -> resources(id, kind)` — on delete cascade
- **FK** `(cf_tunnel_token_id) -> secrets(id)` — on delete set null
- **FK** `(cf_connection_id) -> cloudflare_connections(id)` — on delete restrict
- **Check** `kind = 'vpc'`
- **Check** `vrf_vni between 1 and 16777215`
- **Check** `sdn_zone ~ '^[a-z][a-z0-9]{0,7}$'`
- **Index** `(cf_tunnel_token_id)` — — FK: joins, and delete checks on secrets
- **Index** `(cf_connection_id)` — — FK: joins, and delete checks on cloudflare_connections

### `vpc_gateways`

Subtype gateway: the VPC's LXC (dnsmasq, cloudflared, tailscaled). Owned by its VPC (NET-11).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK FK |  | same value as resources.id |
| `kind` | `text` |  | FK | `'gateway'` | pins the subtype |
| `vpc_id` | `uuid` |  | FK U |  |  |
| `ct_vmid` | `integer` | yes | FK U |  | NULL until allocated |
| `host_id` | `uuid` | yes | FK |  | NULL until placed |
| `config_version` | `bigint` |  |  | `0` | in host NodeConfig |
| `memory_mib` | `integer` | yes |  |  | Memory allocated to the gateway container in MiB (NET-11, CAP-02) |
| `stale_ct_vmid` | `integer` | yes | FK |  | VMID of a container left behind on another host after a move; NULL once removed and released (NET-11) |
| `stale_node` | `text` | yes |  |  | Node that still holds the stale container; set together with `stale_ct_vmid` |
| `config_bump_pending` | `boolean` |  |  | `false` | set before the container's legs are changed, cleared with the host config bump, so a crash in between does not lose the bump (NET-11) |

- **PK** `(id)`
- **Unique** `(vpc_id)`
- **Unique** `(ct_vmid)`
- **FK** `(id, kind) -> resources(id, kind)` — on delete cascade
- **FK** `(vpc_id) -> vpcs(id)` — on delete restrict
- **FK** `(ct_vmid) -> vmids(vmid)` — on delete restrict
- **FK** `(stale_ct_vmid) -> vmids(vmid)` — on delete restrict
- **FK** `(host_id) -> hosts(id)` — on delete restrict
- **Check** `kind = 'gateway'`
- **Check** `memory_mib is null or memory_mib between 64 and 65536`
- **Check** `(stale_ct_vmid is null) = (stale_node is null)`
- **Index** `(host_id)` — — FK: joins, and delete checks on hosts

### `subnets`

Subtype subnet: one /24 from the VPC range, one VNet (NET-02, NET-06).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK FK |  | same value as resources.id |
| `kind` | `text` |  | FK | `'subnet'` | pins the subtype |
| `vpc_id` | `uuid` |  | FK |  |  |
| `cidr` | `cidr` |  | U |  | 172.16.n.0/24 |
| `vni` | `integer` |  | U |  |  |
| `vnet_id` | `text` |  | U |  | $\leq$ 8 chars (NET-08) |
| `internet_access` | `boolean` |  |  | `true` | SNAT on (NET-07) |

- **PK** `(id)`
- **Unique** `(cidr)`
- **Unique** `(vni)`
- **Unique** `(vnet_id)`
- **FK** `(id, kind) -> resources(id, kind)` — on delete cascade
- **FK** `(vpc_id) -> vpcs(id)` — on delete restrict
- **Check** `kind = 'subnet'`
- **Check** `family(cidr) = 4 and masklen(cidr) = 24`
- **Check** `vni between 1 and 16777215`
- **Check** `vnet_id ~ '^[a-z][a-z0-9]{0,7}$'`
- **Exclude** `using gist (cidr inet_ops with &&)` — (subnets_no_overlap)
- **Index** `(vpc_id)` — — FK: joins, and delete checks on vpcs

### `vpc_firewall_rules`

Ordered VPC firewall rules on top of the VPC policies (FW-01, UC-11).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `vpc_id` | `uuid` |  | FK |  |  |
| `direction` | `fw_direction` |  |  |  |  |
| `position` | `smallint` |  |  |  |  |
| `action` | `fw_action` |  |  |  |  |
| `protocol` | `ip_protocol` |  |  | `'any'` |  |
| `peer_cidr` | `cidr` | yes |  |  | NULL = any |
| `port_range` | `int4range` | yes |  |  | NULL = all ports |
| `comment` | `text` | yes |  |  |  |

- **PK** `(id)`
- **Unique** `(vpc_id, direction, position)`
- **FK** `(vpc_id) -> vpcs(id)` — on delete cascade
- **Check** `position >= 0`
- **Check** `port_range is null or protocol in ('tcp', 'udp')` — (vpc_fw_ports_need_l4)

### `security_groups`

Subtype secgroup: reusable rule set, a Proxmox cluster security group (FW-02).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK FK |  | same value as resources.id |
| `kind` | `text` |  | FK | `'secgroup'` | pins the subtype |
| `pve_group` | `text` |  | U |  | ng<short-id> |
| `description` | `text` | yes |  |  |  |

- **PK** `(id)`
- **Unique** `(pve_group)`
- **FK** `(id, kind) -> resources(id, kind)` — on delete cascade
- **Check** `kind = 'secgroup'`
- **Check** `pve_group ~ '^ng[a-z0-9]{1,16}$'`

### `security_group_rules`

Rules of a security group; peer is a CIDR or another group.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `security_group_id` | `uuid` |  | FK |  |  |
| `direction` | `fw_direction` |  |  |  |  |
| `position` | `smallint` |  |  |  |  |
| `action` | `fw_action` |  |  | `'accept'` |  |
| `protocol` | `ip_protocol` |  |  | `'tcp'` |  |
| `peer_cidr` | `cidr` | yes |  |  |  |
| `peer_group_id` | `uuid` | yes | FK |  |  |
| `port_range` | `int4range` | yes |  |  |  |
| `comment` | `text` | yes |  |  |  |

- **PK** `(id)`
- **Unique** `(security_group_id, direction, position)`
- **FK** `(security_group_id) -> security_groups(id)` — on delete cascade
- **FK** `(peer_group_id) -> security_groups(id)` — on delete cascade
- **Check** `position >= 0`
- **Check** `num_nonnulls(peer_cidr, peer_group_id) <= 1` — (sg_rule_one_peer)
- **Check** `port_range is null or protocol in ('tcp', 'udp')` — (sg_rule_ports_need_l4)
- **Index** `(peer_group_id)` — — FK: joins, and delete checks on security_groups

### `vm_security_groups`

Associative: a VM has several groups, a group guards several VMs.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `vm_id` | `uuid` |  | PK FK |  |  |
| `security_group_id` | `uuid` |  | PK FK |  |  |
| `position` | `smallint` |  |  | `0` | order in the VM firewall |

- **PK** `(vm_id, security_group_id)`
- **FK** `(vm_id) -> virtual_machines(id)` — on delete cascade
- **FK** `(security_group_id) -> security_groups(id)` — on delete cascade
- **Index** `(security_group_id)` — — FK: joins, and delete checks on security_groups

### `ip_pools`

Pseudo-public pools: subnet, allocatable range, gateway (IP-01, IP-05).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `name` | `text` |  | U |  |  |
| `subnet` | `cidr` |  | U |  | 10.10.40.0/24 |
| `range_start` | `inet` |  |  |  | .100 |
| `range_end` | `inet` |  |  |  | .254 |
| `gateway` | `inet` |  |  |  | .1 |
| `vlan_id` | `smallint` | yes |  |  | 40 |
| `enabled` | `boolean` |  |  | `true` |  |

- **PK** `(id)`
- **Unique** `(name)`
- **Unique** `(subnet)`
- **Check** `vlan_id between 1 and 4094`
- **Check** `range_start << subnet and range_end << subnet and range_start <= range_end` — (ip_pools_range_in_subnet)
- **Check** `gateway << subnet` — (ip_pools_gateway_in_subnet)

### `ip_pool_exclusions`

Addresses inside a pool's range that are never handed out.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `pool_id` | `uuid` |  | PK FK |  |  |
| `address` | `inet` |  | PK |  |  |
| `reason` | `text` | yes |  |  |  |

- **PK** `(pool_id, address)`
- **FK** `(pool_id) -> ip_pools(id)` — on delete cascade
- **Check** `masklen(address) = 32`

### `pseudo_public_ips`

Subtype ip: a sticky home-LAN address, 1:1 NAT to a VM (IP-03, IP-04).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK FK |  | same value as resources.id |
| `kind` | `text` |  | FK | `'ip'` | pins the subtype |
| `pool_id` | `uuid` |  | FK |  |  |
| `address` | `inet` |  | U |  |  |
| `vm_id` | `uuid` | yes | FK |  | NULL = detached, kept |
| `arp_checked_at` | `timestamptz` | yes |  |  | IP-06 |
| `conflict` | `boolean` |  |  | `false` |  |

- **PK** `(id)`
- **Unique** `(address)`
- **Unique** `(pool_id, address)`
- **FK** `(id, kind) -> resources(id, kind)` — on delete cascade
- **FK** `(pool_id) -> ip_pools(id)` — on delete restrict
- **FK** `(vm_id) -> virtual_machines(id)` — on delete set null
- **Check** `kind = 'ip'`
- **Check** `masklen(address) = 32`
- **Index** `(vm_id)` — — FK: joins, and delete checks on virtual_machines


## Publishing and remote access

### `cloudflare_connections`

Cloudflare account + token scoped to tunnels and DNS (CF-01).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `name` | `text` |  | U |  |  |
| `account_id` | `text` |  |  |  |  |
| `api_token_id` | `uuid` |  | FK |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(id)`
- **Unique** `(name)`
- **FK** `(api_token_id) -> secrets(id)` — on delete restrict
- **Index** `(api_token_id)` — — FK: joins, and delete checks on secrets

### `cloudflare_zones`

Zones reachable through a connection; one may be the apps domain (EP-06).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `connection_id` | `uuid` |  | FK |  |  |
| `cf_zone_id` | `text` |  | U |  |  |
| `name` | `text` |  | U |  | apps domain |
| `is_default` | `boolean` |  |  | `false` |  |

- **PK** `(id)`
- **Unique** `(cf_zone_id)`
- **Unique** `(name)`
- **FK** `(connection_id) -> cloudflare_connections(id)` — on delete cascade
- **Unique index** `((true)) where is_default` — — one default zone
- **Index** `(connection_id)` — — FK: joins, and delete checks on cloudflare_connections

### `project_cloudflare_zones`

Limits a project to some zones (CF-01). No rows = default zone only.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `project_id` | `uuid` |  | PK FK |  |  |
| `zone_id` | `uuid` |  | PK FK |  |  |

- **PK** `(project_id, zone_id)`
- **FK** `(project_id) -> projects(id)` — on delete cascade
- **FK** `(zone_id) -> cloudflare_zones(id)` — on delete cascade
- **Index** `(zone_id)` — — FK: joins, and delete checks on cloudflare_zones

### `public_routes`

Subtype route: endpoint published via the VPC's tunnel + proxied CNAME (CF-03, CF-04).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK FK |  | same value as resources.id |
| `kind` | `text` |  | FK | `'route'` | pins the subtype |
| `endpoint_id` | `uuid` |  | FK |  |  |
| `zone_id` | `uuid` |  | FK |  |  |
| `hostname` | `text` |  | U |  | <app>-<project>.<zone> |
| `scheme` | `route_scheme` |  |  | `'http'` | origin protocol |
| `dns_record_id` | `text` | yes | U |  | NULL until created |

- **PK** `(id)`
- **Unique** `(hostname)`
- **Unique** `(dns_record_id)`
- **FK** `(id, kind) -> resources(id, kind)` — on delete cascade
- **FK** `(endpoint_id) -> endpoints(id)` — on delete restrict
- **FK** `(zone_id) -> cloudflare_zones(id)` — on delete restrict
- **Check** `kind = 'route'`
- **Check** `hostname = lower(hostname)`
- **Index** `(endpoint_id)` — — FK: joins, and delete checks on endpoints
- **Index** `(zone_id)` — — FK: joins, and delete checks on cloudflare_zones

### `tailscale_connections`

Tailscale OAuth client; global, or a project's own tailnet (TS-01).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `name` | `text` |  | U |  |  |
| `tailnet` | `text` |  |  |  |  |
| `oauth_client_id` | `text` |  |  |  |  |
| `oauth_secret_id` | `uuid` |  | FK |  |  |
| `device_tag` | `text` |  |  | `'tag:nephos'` |  |
| `project_id` | `uuid` | yes | FK U |  | NULL = global |
| `created_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(id)`
- **Unique** `(name)`
- **Unique** `(project_id)`
- **FK** `(oauth_secret_id) -> secrets(id)` — on delete restrict
- **FK** `(project_id) -> projects(id)` — on delete cascade
- **Unique index** `((true)) where project_id is null` — — one global connection
- **Index** `(oauth_secret_id)` — — FK: joins, and delete checks on secrets

### `tailscale_nodes`

Subtype tsnode: a VM (add this machine) or a VPC's gateway (add this network) on a tailnet (TS-02/03).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK FK |  | same value as resources.id |
| `kind` | `text` |  | FK | `'tsnode'` | pins the subtype |
| `connection_id` | `uuid` |  | FK |  |  |
| `node_type` | `ts_node_type` |  |  |  |  |
| `vm_id` | `uuid` | yes | FK U |  |  |
| `vpc_id` | `uuid` | yes | FK U |  |  |
| `ts_device_id` | `text` | yes | U |  | NULL until joined |
| `ts_hostname` | `text` | yes |  |  |  |
| `node_scoped_key` | `boolean` | no | `false` |  | Whether enrollment keys use the node-scoped description. |
| `key_reserved_at` | `timestamptz` | yes |  |  | Start of an outstanding key creation attempt. |
| `key_attempt_marker` | `text` | yes |  |  | Unique enrollment key description, retained through handoff for removal. |
| `tailnet_ip` | `inet` | yes |  |  |  |
| `adopted` | `boolean` |  |  | `false` | kept identity (ADP-05) |
| `adopt_device_id` | `text` | yes | | | Existing device ID supplied for linking. |
| `adopt_hostname` | `text` | yes | | | Existing device hostname supplied for linking. |

- **PK** `(id)`
- **Unique** `(vm_id)`
- **Unique** `(vpc_id)`
- **Unique** `(ts_device_id)`
- **FK** `(id, kind) -> resources(id, kind)` — on delete cascade
- **FK** `(connection_id) -> tailscale_connections(id)` — on delete restrict
- **FK** `(vm_id) -> virtual_machines(id)` — on delete cascade
- **FK** `(vpc_id) -> vpcs(id)` — on delete cascade
- **Check** `kind = 'tsnode'`
- **Check** `(node_type = 'machine' and vm_id is not null and vpc_id is null) or (node_type = 'network' and vpc_id is not null and vm_id is null)` — (tsnode_target)
- **Index** `(connection_id)` — — FK: joins, and delete checks on tailscale_connections


## Compute

### `hosts`

Proxmox nodes with capacity settings and agent state (CAP-01/02, AD-03).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `name` | `text` |  | U |  | node-1 |
| `pve_node` | `text` |  | U |  |  |
| `cpu_threads` | `smallint` |  |  |  |  |
| `memory_mib` | `bigint` |  |  |  |  |
| `cpu_overcommit_ratio` | `numeric(4,2)` |  |  | `1.50` |  |
| `maintenance` | `boolean` |  |  | `false` |  |
| `exit_priority` | `smallint` | yes |  |  | VRRP priority; NULL = not an exit node |
| `agent_cert_fingerprint` | `text` | yes | U |  |  |
| `config_version` | `bigint` |  |  | `0` | desired NodeConfig |
| `applied_version` | `bigint` |  |  | `0` | reported by agent |
| `vrrp_state` | `text` | yes |  |  |  |
| `agent_seen_at` | `timestamptz` | yes |  |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |
| `cpu_thread_limit` | `integer` | yes |  |  | Nephos CPU thread limit; NULL = all threads (CAP-08) |
| `memory_limit_mib` | `integer` | yes |  |  | Nephos memory limit in MiB; NULL = host memory minus 4 GiB (CAP-02) |
| `agent_version` | `text` | yes |  |  | Last reported agent version; NULL until the agent reports (UPD-01) |
| `agent_vpc_firewall` | `boolean` | no | `false` | The enrolled agent reports support for protocol 1.1 VPC firewall snapshots (#722) |
| `agent_addon_snippets` | `boolean` | no | `false` | The enrolled agent reports support for protocol 1.3 snippet staging (#777) |

- **PK** `(id)`
- **Unique** `(name)`
- **Unique** `(pve_node)`
- **Unique** `(agent_cert_fingerprint)`
- **Check** `cpu_threads > 0`
- **Check** `memory_mib > 0`
- **Check** `cpu_overcommit_ratio >= 1`
- **Check** `vrrp_state in ('MASTER', 'BACKUP', 'FAULT')`
- **Check** `applied_version <= config_version` — (hosts_applied_le_desired)
- **Check** `cpu_thread_limit is null or cpu_thread_limit between 1 and cpu_threads`
- **Check** `memory_limit_mib is null or memory_limit_mib between 0 and memory_mib`
- **Check** `agent_version is null or length(agent_version) between 1 and 64`

### `storage_classes`

Admin-defined classes such as fast / bulk (STO-09, AD-13).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `name` | `text` |  | U |  |  |
| `description` | `text` | yes |  |  |  |
| `is_default` | `boolean` |  |  | `false` |  |

- **PK** `(id)`
- **Unique** `(name)`
- **Check** `name ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'`
- **Unique index** `((true)) where is_default` — — one default class

### `host_storages`

A Proxmox storage on a host with its class and observed use (CAP-07).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `host_id` | `uuid` |  | FK |  |  |
| `pve_storage` | `text` |  |  |  | local-lvm |
| `storage_class_id` | `uuid` | yes | FK |  | NULL = not used by Nephos |
| `total_bytes` | `bigint` | yes |  |  |  |
| `used_bytes` | `bigint` | yes |  |  |  |
| `observed_at` | `timestamptz` | yes |  |  |  |
| `disk_limit_gib` | `integer` | yes |  |  | Optional Nephos disk limit in GiB; NULL = no limit (CAP-09) |

- **PK** `(id)`
- **Unique** `(host_id, pve_storage)`
- **FK** `(host_id) -> hosts(id)` — on delete cascade
- **FK** `(storage_class_id) -> storage_classes(id)` — on delete restrict
- **Check** `total_bytes >= 0`
- **Check** `used_bytes >= 0`
- **Check** `disk_limit_gib is null or disk_limit_gib >= 0`
- **Index** `(storage_class_id)` — — FK: joins, and delete checks on storage_classes

### `shape_series`

Shape families such as n1 (VM-02).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `code` | `text` |  | PK |  |  |
| `description` | `text` |  |  |  | general purpose, gen 1 |
| `sort_order` | `smallint` |  |  | `0` |  |

- **PK** `(code)`
- **Check** `code ~ '^[a-z][0-9]+$'`

### `shapes`

Presets that fill the size fields; flex = custom (VM-02). Editing never changes VMs.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `series_code` | `text` |  | FK |  |  |
| `size` | `text` |  |  |  | micro ... large, flex |
| `vcpu` | `smallint` | yes |  |  |  |
| `memory_mib` | `integer` | yes |  |  |  |
| `is_default` | `boolean` |  |  | `false` | n1.medium |
| `sort_order` | `smallint` |  |  | `0` |  |

- **PK** `(id)`
- **Unique** `(series_code, size)`
- **FK** `(series_code) -> shape_series(code)` — on delete cascade
- **Check** `size ~ '^[a-z0-9]+$'`
- **Check** `vcpu > 0`
- **Check** `memory_mib > 0`
- **Check** `(size = 'flex') = (vcpu is null and memory_mib is null)` — (shapes_flex_has_no_size)
- **Unique index** `((true)) where is_default` — — one default shape

### `virtual_machines`

Subtype vm: sizes, placement, image build, login and power state (VM-01..11).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK FK |  | same value as resources.id |
| `kind` | `text` |  | FK | `'vm'` | pins the subtype |
| `vmid` | `integer` |  | FK U |  |  |
| `subnet_id` | `uuid` |  | FK |  |  |
| `host_id` | `uuid` | yes | FK |  | NULL until placed |
| `pinned_host_id` | `uuid` | yes | FK |  | Advanced override (VM-10) |
| `image_build_id` | `uuid` | yes | FK |  | exact build for image-based creates; NULL for adopted VMs (IMG-01) |
| `shape_id` | `uuid` | yes | FK |  | note only |
| `vcpu` | `smallint` |  |  |  |  |
| `memory_mib` | `integer` |  |  |  |  |
| `boot_disk_gib` | `integer` |  |  |  |  |
| `boot_storage_class_id` | `uuid` |  | FK |  |  |
| `boot_storage_id` | `uuid` | yes | FK |  | NULL until placed |
| `cpu_type` | `cpu_type` |  |  | `'x86-64-v3'` | VM-11 |
| `cpu_limit` | `numeric(5,2)` | yes |  |  | CAP-06 |
| `cpu_units` | `integer` | yes |  |  |  |
| `mac_address` | `macaddr` |  | U |  | chosen before create |
| `private_ip` | `inet` | yes | U |  | DHCP reservation (AD-06) |
| `login_user` | `text` |  |  |  | image default (KEY-01) |
| `addon_install_tailscale` | `boolean` |  |  | `false` | Tailscale opt-in pinned with the create-time add-on plan |
| `addon_install_login_user` | `text` | yes |  |  | Login user pinned for per-user add-on scripts at create |
| `password_login` | `boolean` |  |  | `false` | KEY-04; the password is never stored, its hash is (`password_hash`) |
| `password_hash` | `text` | yes |  |  | SHA-512 crypt hash for cloud-init `cipassword` (KEY-04); the password is never stored; its hash is. Cleared when `password_login` is turned off |
| `package_upgrade` | `boolean` |  |  | `true` | IMG-13 |
| `serial_console` | `boolean` |  |  | `true` | VM-09 |
| `power_state` | `vm_power_state` |  |  | `'provisioning'` |  |
| `desired_power` | `text` |  |  | `'running'` | `running`, `stopped`, `restarting`; reconcile target for start/stop/restart (VM-07) |
| `backup_schedule` | `jsonb` | yes |  |  | Desired daily or weekly backup schedule (STO-07). NULL turns it off |
| `backup_schedule_managed` | `boolean` |  |  | `false` | Tracks schedules and pending job cleanup after clearing |
| `needs_restart` | `boolean` |  |  | `false` | shrink, serial port |
| `pve_task_upid` | `text` | yes |  |  | checkpoint of a running task |
| `restore_snapshot_id` | `uuid` | yes |  |  | snapshot selected at restore admission, retained after source removal |
| `restore_clone_submitted_at` | `timestamptz` | yes |  |  | recorded before submitting a snapshot clone |
| `restore_clone_source_vmid` | `integer` | yes |  |  | Proxmox source VMID used to recover the clone task |
| `rebuild_build_id` | `uuid` | yes | FK |  | the image build a requested rebuild reinstalls the OS disk from (IMG-12); set by the API, cleared with `rebuild_requested_at` by the provider when the rebuild is done |
| `rebuild_requested_at` | `timestamptz` | yes |  |  | when the rebuild was requested; set and cleared together with `rebuild_build_id` |
| `rebuild_old_volid` | `text` | yes |  |  | provider checkpoint: the OS-disk volume ID before the swap |
| `rebuild_step` | `text` | yes |  |  | provider checkpoint: the last rebuild step done |

- **PK** `(id)`
- **Unique** `(vmid)`
- **Unique** `(mac_address)`
- **Unique** `(private_ip)`
- **FK** `(id, kind) -> resources(id, kind)` — on delete cascade
- **FK** `(vmid) -> vmids(vmid)` — on delete restrict
- **FK** `(subnet_id) -> subnets(id)` — on delete restrict
- **FK** `(host_id) -> hosts(id)` — on delete restrict
- **FK** `(pinned_host_id) -> hosts(id)` — on delete restrict
- **FK** `(image_build_id) -> image_builds(id)` — on delete restrict
- **FK** `(rebuild_build_id) -> image_builds(id)` — on delete restrict
- **FK** `(shape_id) -> shapes(id)` — on delete set null
- **FK** `(boot_storage_class_id) -> storage_classes(id)` — on delete restrict
- **FK** `(boot_storage_id) -> host_storages(id)` — on delete restrict
- **Check** `kind = 'vm'`
- **Check** `vcpu > 0`
- **Check** `memory_mib >= 256`
- **Check** `boot_disk_gib > 0`
- **Check** `cpu_limit > 0`
- **Check** `cpu_units between 1 and 10000`
- **Check** The clone submission timestamp and positive source VMID must be present together and refer to a restore row (`vm_restore_clone_submission`).
- **Check** `rebuild_requested_at` and `rebuild_build_id` are both null or both set (`vm_rebuild_request_together`).
- **Check** `desired_power in ('running', 'stopped', 'restarting')`
- **Check** `password_hash like '$6$%'`
- **Check** `masklen(private_ip) = 32`
- **Check** `login_user ~ '^[a-z_][a-z0-9_-]{0,31}$'`
- **Index** `(restore_snapshot_id)` — where `restore_snapshot_id is not null`
- **Index** `(rebuild_build_id)` — where `rebuild_build_id is not null` — FK: delete checks on image_builds
- **Index** `(host_id) include (vcpu, memory_mib, power_state)` — — placement and resize: vCPU and memory per host from the index alone (CAP-01..04)
- **Index** `(subnet_id)` — — FK: joins, and delete checks on subnets
- **Index** `(pinned_host_id)` — — FK: joins, and delete checks on hosts
- **Index** `(image_build_id)` — — FK: joins, and delete checks on image_builds
- **Index** `(shape_id)` — — FK: joins, and delete checks on shapes
- **Index** `(boot_storage_class_id)` — — FK: joins, and delete checks on storage_classes
- **Index** `(boot_storage_id)` — — FK: joins, and delete checks on host_storages

### `vm_ssh_keys`

Keys placed in a VM at creation or later (KEY-01, KEY-05). The key text is copied so removing a profile key does not change the VM record.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `vm_id` | `uuid` |  | PK FK |  |  |
| `fingerprint` | `text` |  | PK |  |  |
| `public_key` | `text` |  |  |  |  |
| `source` | `key_source` |  |  |  |  |
| `ssh_key_id` | `uuid` | yes | FK |  |  |
| `for_user_id` | `uuid` | yes | FK |  | member key |
| `added_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(vm_id, fingerprint)`
- **FK** `(vm_id) -> virtual_machines(id)` — on delete cascade
- **FK** `(ssh_key_id) -> ssh_keys(id)` — on delete set null
- **FK** `(for_user_id) -> users(id)` — on delete set null
- **Check** `(source in ('saved', 'member')) = (ssh_key_id is not null)` — (vm_ssh_keys_saved_ref)
- **Index** `(ssh_key_id)` — — FK: joins, and delete checks on ssh_keys
- **Index** `(for_user_id)` — — FK: joins, and delete checks on users

### `devices`

Proxmox-mapped PCIe/USB devices; at most one holder (DEV-01/02).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `host_id` | `uuid` |  | FK |  |  |
| `pve_mapping` | `text` |  | U |  | cluster resource mapping |
| `kind` | `device_kind` |  |  |  |  |
| `name` | `text` |  |  |  |  |
| `vm_id` | `uuid` | yes | FK U |  |  |

- **PK** `(id)`
- **Unique** `(pve_mapping)`
- **Unique** `(vm_id)`
- **FK** `(host_id) -> hosts(id)` — on delete cascade
- **FK** `(vm_id) -> virtual_machines(id)` — on delete set null
- **Index** `(host_id)` — — FK: joins, and delete checks on hosts

### `project_device_access`

Which projects may use a device (DEV-03).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `device_id` | `uuid` |  | PK FK |  |  |
| `project_id` | `uuid` |  | PK FK |  |  |

- **PK** `(device_id, project_id)`
- **FK** `(device_id) -> devices(id)` — on delete cascade
- **FK** `(project_id) -> projects(id)` — on delete cascade
- **Index** `(project_id)` — — FK: joins, and delete checks on projects


## Storage and data protection

### `volumes`

Subtype volume: block disk on a host's local storage, independent of any VM (STO-01..04).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK FK |  | same value as resources.id |
| `kind` | `text` |  | FK | `'volume'` | pins the subtype |
| `size_gib` | `integer` |  |  |  | grows, never shrinks |
| `storage_class_id` | `uuid` |  | FK |  |  |
| `storage_id` | `uuid` | yes | FK |  | NULL until placed |
| `desired_vm_id` | `uuid` | yes | FK |  | requested attachment |
| `vm_id` | `uuid` | yes | FK |  | observed attachment |
| `scsi_slot` | `smallint` | yes |  |  | scsiN |
| `serial` | `text` |  | U |  | nephos-vol-<id> (by-id) |
| `delete_with_vm` | `boolean` |  |  | `false` | STO-04 |

- **PK** `(id)`
- **Unique** `(serial)`
- **Unique** `(vm_id, scsi_slot)`
- **FK** `(id, kind) -> resources(id, kind)` — on delete cascade
- **FK** `(storage_class_id) -> storage_classes(id)` — on delete restrict
- **FK** `(storage_id) -> host_storages(id)` — on delete restrict
- **FK** `(vm_id) -> virtual_machines(id)` — on delete set null
- **FK** `(desired_vm_id) -> virtual_machines(id)` — on delete set null
- **Check** `kind = 'volume'`
- **Check** `size_gib > 0`
- **Check** `scsi_slot between 1 and 30`
- **Check** `(vm_id is null) = (scsi_slot is null)` — (volumes_slot_iff_attached)
- **Index** `(desired_vm_id)` — FK: clear desired attachments on VM deletion
- **Index** `(storage_class_id)` — — FK: joins, and delete checks on storage_classes
- **Index** `(storage_id)` — — FK: joins, and delete checks on host_storages

### `snapshots`

Proxmox snapshots of a VM or a volume (STO-05).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `vm_id` | `uuid` | yes | FK |  |  |
| `volume_id` | `uuid` | yes | FK |  |  |
| `pve_name` | `text` |  |  |  |  |
| `description` | `text` | yes |  |  |  |
| `created_by` | `uuid` | yes | FK |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(id)`
- **Unique** `(vm_id, pve_name)`
- **Unique** `(volume_id, pve_name)`
- **FK** `(vm_id) -> virtual_machines(id)` — on delete cascade
- **FK** `(volume_id) -> volumes(id)` — on delete cascade
- **FK** `(created_by) -> users(id)` — on delete set null
- **Check** `pve_name ~ '^[A-Za-z][A-Za-z0-9_-]{1,39}$'`
- **Check** `num_nonnulls(vm_id, volume_id) = 1` — (snapshots_one_target)
- **Index** `(created_by)` — — FK: joins, and delete checks on users

### `backup_jobs`

Proxmox backup jobs Nephos manages: the pool job (weekly, keep 2) and per-VM schedules (STO-06/07).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `scope` | `backup_scope` |  |  |  |  |
| `vm_id` | `uuid` | yes | FK U |  |  |
| `schedule` | `text` |  |  |  | sun 03:00 |
| `timezone` | `text` |  |  | `'Asia/Bangkok'` | UX-10 |
| `keep_last` | `smallint` |  |  | `2` |  |
| `target_storage` | `text` |  |  | `'backup-nfs'` |  |
| `pve_job_id` | `text` | yes | U |  |  |
| `enabled` | `boolean` |  |  | `true` |  |

- **PK** `(id)`
- **Unique** `(vm_id)`
- **Unique** `(pve_job_id)`
- **FK** `(vm_id) -> virtual_machines(id)` — on delete cascade
- **Check** `keep_last > 0`
- **Check** `(scope = 'pool') = (vm_id is null)` — (backup_jobs_scope)
- **Unique index** `((true)) where scope = 'pool'` — — one pool job

### `backups`

Backup archives seen in backup storage. Survive deletion of their VM (restore as new VM).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `vm_id` | `uuid` | yes | FK |  |  |
| `project_id` | `uuid` |  | FK |  |  |
| `vmid` | `integer` |  |  |  | ID at backup time |
| `backup_job_id` | `uuid` | yes | FK |  | NULL = Back up now |
| `volid` | `text` |  | U |  | backup-nfs:backup/vzdump-... |
| `size_bytes` | `bigint` | yes |  |  |  |
| `started_at` | `timestamptz` |  |  |  |  |
| `finished_at` | `timestamptz` | yes |  |  |  |

- **PK** `(id)`
- **Unique** `(volid)`
- **FK** `(vm_id) -> virtual_machines(id)` — on delete set null
- **FK** `(project_id) -> projects(id)` — on delete cascade
- **FK** `(backup_job_id) -> backup_jobs(id)` — on delete set null
- **Check** `size_bytes >= 0`
- **Check** `finished_at is null or finished_at >= started_at` — (backups_times)
- **Index** `(vm_id)` — — FK: joins, and delete checks on virtual_machines
- **Index** `(project_id)` — — FK: joins, and delete checks on projects
- **Index** `(backup_job_id)` — — FK: joins, and delete checks on backup_jobs

### `adoptions`

Moving an outside VM into a project; original stays until confirmed (UC-19, ADP-01..05).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `project_id` | `uuid` |  | FK |  |  |
| `source_vmid` | `integer` |  |  |  |  |
| `source_node` | `text` |  |  |  |  |
| `source_identity` | `text` | yes |  |  | validated source identity; NULL for legacy rows |
| `source_task_upid` | `text` | yes |  |  | source task identifier |
| `copy_smbios_uuid` | `text` | yes |  |  | recorded destination SMBIOS UUID |
| `copy_vmgenid` | `text` | yes |  |  | recorded destination generation ID |
| `decision` | `text` | yes |  |  | confirm or rollback decision |
| `finalize_state` | `text` | yes |  |  | copy finalization checkpoint: `submitting` or `done` |
| `source_stop_task_upid` | `text` | yes |  |  | source stop UPID, `submitting`, or `already-stopped` |
| `source_delete_task_upid` | `text` | yes |  |  | source deletion UPID or `submitting` |
| `copy_delete_task_upid` | `text` | yes |  |  | copy deletion UPID or `submitting` |
| `method` | `text` |  |  |  |  |
| `vm_id` | `uuid` | yes | FK U |  |  |
| `status` | `adoption_status` |  |  | `'copying'` |  |
| `requested_by` | `uuid` | yes | FK |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |
| `confirmed_at` | `timestamptz` | yes |  |  |  |

- **PK** `(id)`
- **Unique** `(vm_id)`
- **FK** `(project_id) -> projects(id)` — on delete cascade
- **FK** `(vm_id) -> virtual_machines(id)` — on delete set null
- **FK** `(requested_by) -> users(id)` — on delete set null
- **Check** `source_vmid >= 100`
- **Check** `method in ('backup_restore', 'full_clone')`
- **Check** `decision in ('confirm', 'rollback')`
- **Check** `finalize_state in ('submitting', 'done')`
- **Unique index** `(source_vmid) where status in ('copying', 'awaiting_confirm', 'failed')` — — one live or unresolved adoption per cluster-wide source VMID
- **Index** `(project_id)` — — FK: joins, and delete checks on projects
- **Index** `(requested_by)` — — FK: joins, and delete checks on users

Migration 0020 keeps the newest live adoption for each source VMID, or the newest failed adoption if none is live. Ties use the higher row ID. Other conflicting rows are retained as `rolled_back`.


## Images and add-ons

### `image_sources`

Upstream sources with their release track and update rule (IMG-02/03, AD-10).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `name` | `text` |  | U |  |  |
| `source_kind` | `image_source_kind` |  |  |  |  |
| `distro` | `text` |  |  |  | ubuntu, debian, rocky |
| `index_url` | `text` | yes |  |  |  |
| `track` | `image_track` |  |  | `'lts'` |  |
| `offered` | `smallint` |  |  | `3` | R newest releases |
| `update_rule` | `update_rule` |  |  | `'releases_security'` |  |
| `default_release_id` | `uuid` | yes | FK |  | IMG-19 |
| `keep_builds` | `smallint` |  |  | `3` | N (IMG-10) |
| `default_login_user` | `text` |  |  |  | ubuntu, debian (IMG-15) |
| `enabled` | `boolean` |  |  | `true` |  |

- **PK** `(id)`
- **Unique** `(name)`
- **FK** `(default_release_id) -> image_releases(id)` — on delete set null
- **Check** `distro ~ '^[a-z]+$'`
- **Check** `offered > 0`
- **Check** `keep_builds > 0`
- **Index** `(default_release_id)` — — FK: joins, and delete checks on image_releases

### `image_releases`

Image families (IMG-01): a release of a source, or a project's custom image (IMG-16).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `source_id` | `uuid` | yes | FK |  |  |
| `project_id` | `uuid` | yes | FK |  |  |
| `distro` | `text` |  |  |  |  |
| `release` | `text` |  |  |  | 26.04, 13 |
| `codename` | `text` | yes |  |  |  |
| `display_name` | `text` |  |  |  | Ubuntu 26.04 LTS |
| `eol_standard` | `date` | yes |  |  | IMG-14 |
| `offered` | `boolean` |  |  | `false` | shown on Create |
| `login_user` | `text` | yes |  |  | NULL = source default |
| `keep_builds` | `smallint` | yes |  |  | NULL = source / global N |

- **PK** `(id)`
- **Unique** `nulls not distinct (source_id, project_id, release)`
- **FK** `(source_id) -> image_sources(id)` — on delete cascade
- **FK** `(project_id) -> projects(id)` — on delete cascade
- **Check** `distro ~ '^[a-z]+$'`
- **Check** `keep_builds > 0`
- **Check** `source_id is null or project_id is null` — (image_releases_owner)
- **Index** `(project_id)` — — FK: joins, and delete checks on projects

### `image_builds`

Tested template versions; a VM pins one (IMG-09/10/20).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `release_id` | `uuid` |  | FK |  |  |
| `serial` | `text` |  |  |  | 20261203 |
| `reason` | `build_reason` |  |  |  | why it was pulled |
| `test_result` | `test_result` |  |  | `'pending'` |  |
| `packages` | `jsonb` | yes |  |  | package list from test boot |
| `catalog_copy` | `jsonb` | yes |  |  | copy provenance and pending clone checkpoint, with no foreign key to the source |
| `security_pull_plan` | `jsonb` | yes |  |  | image filename and proven fixes until the fix rows commit |
| `checksum` | `text` | yes |  |  |  |
| `import_url` | `text` | yes |  |  | trusted HTTPS URL for a project import |
| `import_upload_format` | `text` | yes |  |  | normalized format of a project upload |
| `import_upload_oid` | `oid` | yes | U |  | private large object holding the pending upload |
| `import_download_node` | `text` | yes |  |  | Proxmox download node pinned after image validation |
| `import_download_storage` | `text` | yes |  |  | shared storage pinned with the download node |
| `import_test_started_at` | `timestamptz` | yes |  |  | durable checkpoint before a project image test boot |
| `import_test_vmid` | `integer` | yes | FK U |  | test clone VMID reserved until guarded cleanup finishes |
| `save_clone_upid` | `text` | yes |  |  | Proxmox task for the saved image clone, recorded before waiting |
| `size_bytes` | `bigint` | yes |  |  |  |
| `nas_volid` | `text` | yes | U |  | template on backup-nfs |
| `template_vmid` | `integer` | yes | FK U |  |  |
| `template_create_token` | `uuid` | yes |  |  | random token written to the template VM description; set before Proxmox is asked (issue #160) |
| `template_created_at` | `timestamptz` | yes |  |  | null while the template VM is being created; set once it exists and carries the Nephos tag |
| `from_vm_id` | `uuid` | yes | FK |  | IMG-08 |
| `pulled_at` | `timestamptz` |  |  | `now()` |  |
| `tested_at` | `timestamptz` | yes |  |  |  |
| `removed_at` | `timestamptz` | yes |  |  | trimmed beyond N |

- **PK** `(id)`
- **Unique** `(nas_volid)`
- **Unique** `(template_vmid)`
- **Unique** `(import_test_vmid)`
- **Unique** `(import_upload_oid)`
- **Unique** `(release_id, serial)`
- **FK** `(release_id) -> image_releases(id)` — on delete cascade
- **FK** `(template_vmid) -> vmids(vmid)` — on delete restrict
- **FK** `(import_test_vmid) -> vmids(vmid)` — on delete restrict
- **FK** `(from_vm_id) -> virtual_machines(id)` — on delete set null
- **Check** `size_bytes >= 0`
- **Check** `import_download_node` and `import_download_storage` are either both set or both null.
- **Check** A non-null `import_test_vmid` requires both `import_test_started_at` and `template_vmid`.
- **Check** A project upload has a supported format and recorded size, with an upload object only while pending.
- **Trigger** Unlinks the upload object when its build is settled or deleted.
- **Index** `(release_id, pulled_at desc) where removed_at is null and test_result in ('full', 'basic')` — — ``latest'' build of a release at create time (IMG-01, IMG-17)
- **Index** `(from_vm_id)` — — FK: joins, and delete checks on virtual_machines

### `image_build_fixes`

Security issues a build was pulled for (IMG-04, IMG-20).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `build_id` | `uuid` |  | PK FK |  |  |
| `issue_id` | `text` |  | PK |  | USN-7xxx-1, CVE-... |
| `severity` | `text` |  |  |  |  |

- **PK** `(build_id, issue_id)`
- **FK** `(build_id) -> image_builds(id)` — on delete cascade
- **Check** `severity in ('high', 'critical')`

### `host_image_cache`

The one cached template per distro on each host (IMG-21).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `host_id` | `uuid` |  | PK FK |  |  |
| `distro` | `text` |  | PK |  |  |
| `build_id` | `uuid` |  | FK |  |  |
| `template_vmid` | `integer` |  | FK U |  |  |
| `storage_id` | `uuid` |  | FK |  |  |
| `cached_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(host_id, distro)`
- **Unique** `(template_vmid)`
- **FK** `(host_id) -> hosts(id)` — on delete cascade
- **FK** `(build_id) -> image_builds(id)` — on delete cascade
- **FK** `(template_vmid) -> vmids(vmid)` — on delete restrict
- **FK** `(storage_id) -> host_storages(id)` — on delete restrict
- **Index** `(build_id)` — — FK: joins, and delete checks on image_builds
- **Index** `(storage_id)` — — FK: joins, and delete checks on host_storages

### `addons`

Toolchain catalog; behaviour is in the YAML manifest, not in code (ADD-01..05).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `name` | `text` |  | U |  | go, node, rust |
| `display_name` | `text` |  |  |  |  |
| `description` | `text` |  |  | `''` | Catalog description |
| `title_override` | `text` | yes |  |  | Administrator title for a built-in add-on, preserved when reseeding |
| `manifest` | `text` |  |  |  | YAML source |
| `builtin` | `boolean` |  |  | `false` |  |
| `enabled` | `boolean` |  |  | `false` | after test install (ADD-03) |
| `default_tag` | `text` |  |  | `'latest'` | LTS, stable, latest |
| `requires_device` | `device_kind` | yes |  |  | DEV-04 |
| `source_repo` | `text` | yes |  |  | Git catalog (ADD-09) |
| `tested_at` | `timestamptz` | yes |  |  |  |

- **PK** `(id)`
- **Unique** `(name)`
- **Check** `name ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'`

### `addon_dependencies`

Install order between add-ons (ADD-05).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `addon_id` | `uuid` |  | PK FK |  |  |
| `depends_on_id` | `uuid` |  | PK FK |  |  |

- **PK** `(addon_id, depends_on_id)`
- **FK** `(addon_id) -> addons(id)` — on delete cascade
- **FK** `(depends_on_id) -> addons(id)` — on delete cascade
- **Check** `addon_id <> depends_on_id` — (addon_dep_not_self)
- **Index** `(depends_on_id)` — — FK: joins, and delete checks on addons

### `addon_distros`

Distros an add-on supports; hides it for other images (ADD-05).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `addon_id` | `uuid` |  | PK FK |  |  |
| `distro` | `text` |  | PK |  |  |

- **PK** `(addon_id, distro)`
- **FK** `(addon_id) -> addons(id)` — on delete cascade
- **Check** `distro ~ '^[a-z]+$'`

### `addon_versions`

Resolved version per tag, e.g. LTS -> 24.11.1 (ADD-04).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `addon_id` | `uuid` |  | PK FK |  |  |
| `tag` | `text` |  | PK |  |  |
| `version` | `text` |  |  |  |  |
| `resolved_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(addon_id, tag)`
- **FK** `(addon_id) -> addons(id)` — on delete cascade

### `vm_addons`

Add-ons installed on a VM with the exact version (ADD-04, ADD-06, ADD-10).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `vm_id` | `uuid` |  | PK FK |  |  |
| `addon_id` | `uuid` |  | PK FK |  |  |
| `version` | `text` |  |  |  |  |
| `tag` | `text` |  |  |  |  |
| `install_option` | `text` | yes |  |  | node: nvm \| system |
| `status` | `addon_status` |  |  | `'pending'` |  |
| `started_at` | `timestamptz` | yes |  |  |  |
| `finished_at` | `timestamptz` | yes |  |  |  |
| `error` | `text` | yes |  |  |  |
| `install_order` | `integer` | yes | UQ |  | Dependency order within the VM, starting at 1 |
| `install_scripts` | `jsonb` | yes |  |  | Install and verify scripts pinned at create for the image distro |
| `exit_code` | `integer` | yes |  |  | Exit code of the install or verify script that failed on a running VM |
| `delivery` | `text` |  |  | `'cloud_init'` | `cloud_init` (planned at create, verify-only on a running VM) \| `agent` |
| `agent_pid` | `bigint` | yes |  |  | Guest-agent PID of a command that did not finish; the retry waits on it |
| `agent_stage` | `text` | yes |  |  | `install` \| `verify`; set together with `agent_pid` |

- **PK** `(vm_id, addon_id)`
- **Unique** `(vm_id, install_order)`
- **Check** `install_order > 0` with order and scripts both present or both absent
- **FK** `(vm_id) -> virtual_machines(id)` — on delete cascade
- **FK** `(addon_id) -> addons(id)` — on delete restrict
- **Index** `(addon_id)` — — FK: joins, and delete checks on addons


## Engine, audit and alerts

### `vm_addon_snippets`

Pending cloud-init vendor snippets for VM creates. Staging changes bump the
host config revision. The provider removes the request after attaching the
snippet through Proxmox.

| Column | Type | Null | Key | Notes |
|---|---|---|---|---|
| `vm_id` | `uuid` | no | PK → virtual_machines | Cascades on delete |
| `host_id` | `uuid` | no | FK → hosts | Cascades on delete |
| `volid` | `text` | no | | Flat agent volume ID |
| `content` | `text` | no | | Up to 128 KiB of vendor data |
| `checksum` | `text` | no | | Hexadecimal SHA-256 |

- **Index** `(host_id, vm_id)` — bounded delivery per host

### `operations`

One user or system action with its steps (UX-02). Kept after the resource is gone, so name and kind are copied.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `project_id` | `uuid` | yes |  |  | NULL = admin action; no FK, so history outlives the project |
| `resource_id` | `uuid` | yes | FK |  |  |
| `resource_kind` | `text` |  |  |  | copy for history |
| `resource_name` | `text` |  |  |  | copy for history |
| `action` | `text` |  |  |  | create, resize, publish |
| `actor_id` | `uuid` | yes | FK |  |  |
| `status` | `op_status` |  |  | `'queued'` |  |
| `target_generation` | `bigint` | yes |  |  | done when observed $\geq$ this |
| `image_build_id` | `uuid` | yes | FK |  | MON-08 |
| `shape_id` | `uuid` | yes | FK |  |  |
| `host_id` | `uuid` | yes | FK |  |  |
| `golden` | `boolean` | yes |  |  |  |
| `error_message` | `text` | yes |  |  |  |
| `error_hint` | `text` | yes |  |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |
| `finished_at` | `timestamptz` | yes |  |  |  |

- **PK** `(id)`
- **FK** `(resource_id) -> resources(id)` — on delete set null
- **FK** `(actor_id) -> users(id)` — on delete set null
- **FK** `(image_build_id) -> image_builds(id)` — on delete set null
- **FK** `(shape_id) -> shapes(id)` — on delete set null
- **FK** `(host_id) -> hosts(id)` — on delete set null
- **Check** `action ~ '^[a-z_]+$'`
- **Index** `(resource_id, created_at desc)` — — VM page history
- **Index** `(project_id, created_at desc)` — — project activity
- **Index** `(image_build_id, created_at desc) where action = 'create'` — — median of the last 20 creates per image (MON-09)
- **Index** `(actor_id)` — — FK: joins, and delete checks on users
- **Index** `(image_build_id)` — — FK: joins, and delete checks on image_builds
- **Index** `(shape_id)` — — FK: joins, and delete checks on shapes
- **Index** `(host_id)` — — FK: joins, and delete checks on hosts

### `operation_steps`

Ordered steps with UTC start/end (MON-08). Feeds the provisioning_times view.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `operation_id` | `uuid` |  | PK FK |  |  |
| `seq` | `smallint` |  | PK |  |  |
| `name` | `text` |  |  |  | clone, boot, addons |
| `started_at` | `timestamptz` |  |  |  |  |
| `finished_at` | `timestamptz` | yes |  |  |  |
| `outcome` | `step_outcome` | yes |  |  |  |
| `detail` | `jsonb` | yes |  |  |  |

- **PK** `(operation_id, seq)`
- **FK** `(operation_id) -> operations(id)` — on delete cascade
- **Check** `seq >= 0`
- **Check** `finished_at is null or finished_at >= started_at` — (steps_times)
- **Check** `(finished_at is null) = (outcome is null)` — (steps_outcome_when_done)

### `operation_addons`

Add-on set of a create, for timing groups (MON-08/09).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `operation_id` | `uuid` |  | PK FK |  |  |
| `addon_id` | `uuid` |  | PK FK |  |  |
| `version` | `text` |  |  |  |  |

- **PK** `(operation_id, addon_id)`
- **FK** `(operation_id) -> operations(id)` — on delete cascade
- **FK** `(addon_id) -> addons(id)` — on delete restrict
- **Index** `(addon_id)` — — FK: joins, and delete checks on addons

### `jobs`

Work queue (AD-04): SKIP LOCKED, lease per resource, backoff.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `job_type` | `text` |  |  |  | reconcile, sdn_apply, image_track |
| `dedupe_key` | `text` |  | U |  | one live job per key |
| `resource_id` | `uuid` | yes | FK |  |  |
| `operation_id` | `uuid` | yes | FK |  |  |
| `run_after` | `timestamptz` |  |  | `now()` |  |
| `attempts` | `integer` |  |  | `0` |  |
| `lease_owner` | `text` | yes |  |  |  |
| `lease_expires_at` | `timestamptz` | yes |  |  |  |
| `last_error` | `text` | yes |  |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |
| `wait_since` | `timestamptz` | yes |  |  | image imports: when the current streak of in-progress waits began; cleared by a failed attempt |
| `wait_warned_at` | `timestamptz` | yes |  |  | image imports: when a wait over 6 hours was last logged (about hourly) |

- **PK** `(id)`
- **Unique** `(dedupe_key)`
- **FK** `(resource_id) -> resources(id)` — on delete cascade
- **FK** `(operation_id) -> operations(id)` — on delete set null
- **Check** `attempts >= 0`
- **Check** `(lease_owner is null) = (lease_expires_at is null)` — (jobs_lease_pair)
- **Index** `(run_after) where lease_owner is null` — — worker poll
- **Index** `(lease_expires_at) where lease_owner is not null` — — reclaim jobs whose worker died
- **Index** `(resource_id)` — — FK: joins, and delete checks on resources
- **Index** `(operation_id)` — — FK: joins, and delete checks on operations

### `event_outbox`

Events written in the same transaction, sent with NOTIFY to SSE streams (UX-06).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `bigint identity` |  | PK |  |  |
| `project_id` | `uuid` | yes | FK |  |  |
| `topic` | `text` |  |  |  | resource, operation, step |
| `payload` | `jsonb` |  |  |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(id)`
- **FK** `(project_id) -> projects(id)` — on delete cascade
- **BRIN index** `using brin (created_at)` — — trim events past the replay window
- **Index** `(project_id)` — — FK: joins, and delete checks on projects

### `audit_log`

Append-only record of every operation and admin change (NFR-04). No FKs on targets, so history outlives them.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `bigint identity` |  | PK |  |  |
| `at` | `timestamptz` |  |  | `now()` |  |
| `actor_kind` | `actor_kind` |  |  |  |  |
| `actor_id` | `uuid` | yes | FK |  |  |
| `actor_name` | `text` |  |  |  | copy for history |
| `project_id` | `uuid` | yes |  |  | no FK (history) |
| `action` | `text` |  |  |  |  |
| `target_kind` | `text` | yes |  |  |  |
| `target_id` | `uuid` | yes |  |  |  |
| `operation_id` | `uuid` | yes |  |  | no FK (history) |
| `outcome` | `text` |  |  |  |  |
| `source_ip` | `inet` | yes |  |  |  |
| `detail` | `jsonb` | yes |  |  |  |

- **PK** `(id)`
- **FK** `(actor_id) -> users(id)` — on delete set null
- **Check** `outcome in ('ok', 'failed', 'denied')`
- **Trigger** `audit_append_only` (`BEFORE UPDATE OR DELETE`) — — UPDATE allowed only for the FK `actor_id -> users(id) ON DELETE SET NULL` bookkeeping (only `actor_id` set to null); DELETE only through the retention job, for rows older than `settings['audit.retention_months']` — while the setting is absent, JSON null, below one month, or not a whole number of months, every DELETE is refused (NFR-04)
- **Trigger** `audit_append_only_truncate` (`BEFORE TRUNCATE`, statement level) — TRUNCATE refused (NFR-04): row triggers do not fire on TRUNCATE
- **BRIN index** `using brin (at)` — — time-range scans; tiny on append-only data
- **Index** `(target_id, at desc)` — — history of one resource
- **Index** `(actor_id)` — — FK: joins, and delete checks on users

### `alerts`

Notification bell alerts (MON-05). One open alert per resource and type.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `project_id` | `uuid` |  | FK |  |  |
| `resource_id` | `uuid` | yes | FK |  |  |
| `alert_type` | `text` |  |  |  |  |
| `message` | `text` |  |  |  |  |
| `raised_at` | `timestamptz` |  |  | `now()` |  |
| `resolved_at` | `timestamptz` | yes |  |  |  |

- **PK** `(id)`
- **FK** `(project_id) -> projects(id)` — on delete cascade
- **FK** `(resource_id) -> resources(id)` — on delete cascade
- **Check** `alert_type in ('vm_stopped', 'fs_full', 'cpu_high', 'cluster_readonly', 'storage_full')`
- **Unique index** `(resource_id, alert_type) where resolved_at is null` — — no duplicates
- **Index** `(project_id, raised_at desc) where resolved_at is null` — — notification bell (MON-05)
- **Index** `(project_id)` — — FK: joins, and delete checks on projects
- **Index** `(resource_id)` — — FK: joins, and delete checks on resources

### `alert_reads`

Per-user read marks for alerts.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `alert_id` | `uuid` |  | PK FK |  |  |
| `user_id` | `uuid` |  | PK FK |  |  |
| `read_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(alert_id, user_id)`
- **FK** `(alert_id) -> alerts(id)` — on delete cascade
- **FK** `(user_id) -> users(id)` — on delete cascade
- **Index** `(user_id)` — — FK: joins, and delete checks on users


## Platform configuration

### `secrets`

Encrypted values (NFR-02): XChaCha20-Poly1305 with a data key; master key is a file.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `purpose` | `text` |  |  |  | pve_token, cf_token, oidc, totp |
| `key_id` | `text` |  |  |  | which data key |
| `nonce` | `bytea` |  |  |  |  |
| `ciphertext` | `bytea` |  |  |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |
| `rotated_at` | `timestamptz` | yes |  |  |  |

- **PK** `(id)`
- **Check** `length(nonce) = 24`

### `proxmox_connections`

The cluster connection and the isolation guards (ISO-01/02). One row.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `api_url` | `text` |  |  |  |  |
| `token_id` | `text` |  |  |  | nephos@pve!panel |
| `token_secret_id` | `uuid` |  | FK |  |  |
| `tls_fingerprint` | `text` | yes |  |  |  |
| `pool` | `text` |  |  | `'nephos'` |  |
| `managed_tag` | `text` |  |  | `'nephos-managed'` |  |
| `vmid_min` | `integer` |  |  | `10000` |  |
| `updated_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(id)`
- **FK** `(token_secret_id) -> secrets(id)` — on delete restrict
- **Check** `vmid_min >= 100`
- **Unique index** `((true))` — — one row
- **Index** `(token_secret_id)` — — FK: joins, and delete checks on secrets

### `sdn_apply`

The batched SDN applier's state (AD-05): one row. Providers stage zone/VNet/
subnet edits in Proxmox, then take a ticket with `request`; the applier runs
`PUT /cluster/sdn` for everything requested so far and records how far it got.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `smallint` |  | PK | `1` | always 1 |
| `requested_seq` | `bigint` |  |  | `0` | last ticket handed out |
| `applied_seq` | `bigint` |  |  | `0` | every ticket <= this is live |
| `first_pending_at` | `timestamptz` | yes |  |  | oldest request not yet applied |
| `last_requested_at` | `timestamptz` | yes |  |  | newest request (debounce) |
| `running_seq` | `bigint` | yes |  |  | requested_seq when the running apply started |
| `running_upid` | `text` | yes |  |  | its Proxmox task |
| `last_error` | `text` | yes |  |  | last failed apply, cleared on success |
| `retry_after` | `timestamptz` | yes |  |  | no new apply before this after a failure |
| `updated_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(id)`
- **Check** `id = 1` — one row only
- **Check** `(running_seq is null) = (running_upid is null)` — running fields are a pair

### `agent_ca`

The panel CA that signs agent client certificates (AD-03). One row; the
private key lives encrypted in `secrets` (NFR-02) and this row references it.

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `smallint` |  | PK | `1` | always 1 |
| `cert_pem` | `text` |  |  |  | the CA certificate, PEM |
| `key_secret_id` | `uuid` |  | FK |  | the encrypted CA private key in `secrets` |
| `created_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(id)`
- **FK** `(key_secret_id) -> secrets(id)` — on delete restrict
- **Check** `id = 1` — one row only

### `agent_enrolment_tokens`

Single-use 15-minute tokens for nephos-node join (AD-03).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` |  | PK | `uuidv7()` | UUIDv7 |
| `token_hash` | `bytea` |  | U |  |  |
| `created_by` | `uuid` | yes | FK |  |  |
| `created_at` | `timestamptz` |  |  | `now()` |  |
| `expires_at` | `timestamptz` |  |  |  |  |
| `used_at` | `timestamptz` | yes |  |  |  |
| `host_id` | `uuid` | yes | FK U |  | set on use |

- **PK** `(id)`
- **Unique** `(token_hash)`
- **Unique** `(host_id)`
- **FK** `(created_by) -> users(id)` — on delete set null
- **FK** `(host_id) -> hosts(id)` — on delete cascade
- **Check** `length(token_hash) = 32`
- **Check** `(used_at is null) = (host_id is null)` — (enrol_used_has_host)
- **Index** `(created_by)` — — FK: joins, and delete checks on users

### `settings`

Admin settings without their own table: VPC range, reserved /24s, disk thresholds, project-creation policy (ARC-05), default VM CPU type (VM-11).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `key` | `text` |  | PK |  | `compute.default_cpu_type`, `network.vpc_range`, `network.gateway_memory_mib`, `network.gateway_cpuunits`, `network.gateway_swap_mib` |
| `value` | `jsonb` |  |  |  |  |
| `updated_by` | `uuid` | yes | FK |  |  |
| `updated_at` | `timestamptz` |  |  | `now()` |  |

- **PK** `(key)`
- **FK** `(updated_by) -> users(id)` — on delete set null
- **Check** `key ~ '^[a-z][a-z0-9_.]+$'`
- **Index** `(updated_by)` — — FK: joins, and delete checks on users

## Updates

### `releases`

Release metadata and the locally verified agent artifact (UPD-01, UPD-02).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `version` | `text` | | PK | | Release version |
| `notes` | `text` | | | | Release notes |
| `published_at` | `timestamptz` | | | | Publication time |
| `agent_sha256` | `text` | | | | Agent checksum |
| `agent_minisig` | `text` | | | | Agent signature |
| `agent_path` | `text` | | | | Local artifact path |
| `verified_at` | `timestamptz` | yes | | | Null until verified |

### `update_runs`

Administrator-initiated update progress (UPD-04).

| Column | Type | Null | Key | Default | Notes |
|---|---|---|---|---|---|
| `id` | `uuid` | | PK | `uuidv7()` | |
| `target_version` | `text` | | FK | | References `releases(version)`, delete restrict |
| `state` | `text` | | | | Run state |
| `steps` | `jsonb` | | | | Step progress |
| `started_by` | `uuid` | | FK | | References `users(id)`, delete restrict |
| `started_at` | `timestamptz` | | | `now()` | |
| `updated_at` | `timestamptz` | | | `now()` | |
| `finished_at` | `timestamptz` | yes | | | |
