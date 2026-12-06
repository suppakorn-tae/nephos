-- Nephos initial schema, generated from docs/database (v0.1, DB-01..12).
-- PostgreSQL 19. Do not edit by hand once applied; add a new migration instead.

create type project_role as enum ('owner', 'member', 'viewer');
create type theme_mode as enum ('system', 'light', 'dark');
create type login_method as enum ('password', 'oidc', 'api_token');
create type resource_phase as enum ('pending', 'provisioning', 'ready', 'updating', 'error', 'deleting');
create type condition_status as enum ('true', 'false', 'unknown');
create type vmid_purpose as enum ('vm', 'gateway', 'template', 'cache');
create type fw_direction as enum ('in', 'out');
create type fw_action as enum ('accept', 'drop', 'reject');
create type ip_protocol as enum ('any', 'tcp', 'udp', 'icmp');
create type route_scheme as enum ('http', 'https', 'tcp');
create type ts_node_type as enum ('machine', 'network');
create type vm_power_state as enum ('provisioning', 'booting', 'running', 'stopped', 'resizing', 'error');
create type cpu_type as enum ('x86-64-v3', 'host');
create type key_source as enum ('generated', 'saved', 'uploaded', 'member');
create type device_kind as enum ('gpu', 'pci', 'usb');
create type backup_scope as enum ('pool', 'vm');
create type adoption_status as enum ('copying', 'awaiting_confirm', 'confirmed', 'rolled_back', 'failed');
create type image_source_kind as enum ('ubuntu', 'debian', 'rocky', 'url');
create type image_track as enum ('lts', 'stable', 'all');
create type update_rule as enum ('releases_security', 'manual');
create type build_reason as enum ('new_release', 'security', 'manual', 'upload', 'saved_vm', 'golden');
create type test_result as enum ('pending', 'full', 'basic', 'failed');
create type addon_status as enum ('pending', 'installing', 'installed', 'failed');
create type op_status as enum ('queued', 'running', 'waiting', 'succeeded', 'failed', 'cancelled');
create type step_outcome as enum ('ok', 'failed', 'skipped');
create type actor_kind as enum ('user', 'system', 'agent');

-- Identity and access: One row per person. Username is unique and renameable; the UUID never changes (AUTH-07).
create table users (
  id uuid not null default uuidv7(),
  username text not null,
  first_name text not null,
  last_name text not null,
  email text,
  is_admin boolean not null default false,
  timezone text,
  theme theme_mode not null default 'system',
  totp_secret_id uuid,
  disabled_at timestamptz,
  last_login_at timestamptz,
  created_at timestamptz not null default now(),
  updated_at timestamptz not null default now(),
  primary key (id),
  unique (username),
  check (username ~ '^[a-z][a-z0-9._-]{1,31}$')
);

-- Identity and access: Local password login, kept apart from users so OIDC-only users have no row (AUTH-01).
create table password_credentials (
  user_id uuid not null,
  password_hash text not null,
  must_change boolean not null default false,
  changed_at timestamptz not null default now(),
  primary key (user_id),
  check (password_hash like '$argon2id$%')
);

-- Identity and access: OpenID Connect providers; any number, each switchable (AUTH-02, AUTH-04).
create table identity_providers (
  id uuid not null default uuidv7(),
  name text not null,
  issuer_url text not null,
  client_id text not null,
  client_secret_id uuid not null,
  scopes text not null default 'openid profile email',
  groups_claim text,
  auto_create_users boolean not null default false,
  enabled boolean not null default true,
  created_at timestamptz not null default now(),
  primary key (id),
  unique (name),
  unique (issuer_url)
);

-- Identity and access: An OIDC login linked to a user, keyed by (provider, subject), never by e-mail (AUTH-07).
create table user_identities (
  id uuid not null default uuidv7(),
  user_id uuid not null,
  provider_id uuid not null,
  subject text not null,
  linked_at timestamptz not null default now(),
  last_login_at timestamptz,
  primary key (id),
  unique (provider_id, subject),
  unique (user_id, provider_id)
);

-- Identity and access: OIDC group claim to project role (ACC-03).
create table oidc_group_mappings (
  provider_id uuid not null,
  group_name text not null,
  project_id uuid not null,
  role project_role not null,
  primary key (provider_id, group_name, project_id)
);

-- Identity and access: Browser sessions. Only a SHA-256 of the random 256-bit ID is stored.
create table sessions (
  token_hash bytea not null,
  user_id uuid not null,
  method login_method not null,
  identity_id uuid,
  source_ip inet,
  user_agent text,
  created_at timestamptz not null default now(),
  last_seen_at timestamptz not null default now(),
  expires_at timestamptz not null,
  primary key (token_hash),
  check (length(token_hash) = 32),
  check (expires_at > created_at),
  check ((method = 'oidc') = (identity_id is not null))
);

-- Identity and access: Personal API tokens with expiry; shown once (AUTH-06).
create table api_tokens (
  id uuid not null default uuidv7(),
  user_id uuid not null,
  name text not null,
  token_hash bytea not null,
  created_at timestamptz not null default now(),
  expires_at timestamptz not null,
  last_used_at timestamptz,
  revoked_at timestamptz,
  primary key (id),
  unique (token_hash),
  unique (user_id, name),
  check (length(token_hash) = 32)
);

-- Identity and access: Public keys saved on a user's profile (KEY-03).
create table ssh_keys (
  id uuid not null default uuidv7(),
  user_id uuid not null,
  name text not null,
  public_key text not null,
  fingerprint text not null,
  created_at timestamptz not null default now(),
  primary key (id),
  unique (user_id, name),
  unique (user_id, fingerprint),
  check (public_key ~ '^(ssh-|ecdsa-|sk-)')
);

-- Identity and access: Tenant boundary: owns every resource (PRJ-01). Name is used in hostnames (EP-07).
create table projects (
  id uuid not null default uuidv7(),
  name text not null,
  description text,
  created_by uuid,
  created_at timestamptz not null default now(),
  deleting_at timestamptz,
  primary key (id),
  unique (name),
  check (name ~ '^[a-z0-9]([a-z0-9-]{0,28}[a-z0-9])?$')
);

-- Identity and access: Membership with a fixed role (ACC-01). Every project keeps at least one owner.
create table project_members (
  project_id uuid not null,
  user_id uuid not null,
  role project_role not null,
  added_by uuid,
  added_at timestamptz not null default now(),
  primary key (project_id, user_id)
);

-- Identity and access: Admin caps (ACC-04). No row, or NULL in a column, means unlimited.
create table project_quotas (
  project_id uuid not null,
  max_vcpu integer,
  max_memory_mib bigint,
  max_disk_gib integer,
  max_pseudo_public_ips integer,
  max_vpcs integer,
  max_subnets_per_vpc integer,
  updated_by uuid,
  updated_at timestamptz not null default now(),
  primary key (project_id),
  check (max_vcpu >= 0),
  check (max_memory_mib >= 0),
  check (max_disk_gib >= 0),
  check (max_pseudo_public_ips >= 0),
  check (max_vpcs >= 0),
  check (max_subnets_per_vpc >= 0)
);

-- Resource core: Registered kinds (ARC-06/11). Drives API routes and the service-first navigation.
create table resource_kinds (
  kind text not null,
  service text not null,
  display_name text not null,
  owned_only boolean not null default false,
  enabled boolean not null default true,
  primary key (kind),
  check (kind ~ '^[a-z][a-z0-9]{1,15}$')
);

-- Resource core: Supertype of every project resource: identity, name, owner tree, lifecycle and generation counters. Kind-specific columns live in one subtype table per kind.
create table resources (
  id uuid not null default uuidv7(),
  project_id uuid not null,
  kind text not null,
  name text not null,
  parent_id uuid,
  phase resource_phase not null default 'pending',
  generation bigint not null default 1,
  observed_generation bigint not null default 0,
  error_reason text,
  error_hint text,
  created_by uuid,
  created_at timestamptz not null default now(),
  updated_at timestamptz not null default now(),
  deleting_at timestamptz,
  primary key (id),
  unique (project_id, kind, name),
  unique (id, kind),
  check (name ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'),
  check (generation >= 1),
  check (observed_generation <= generation),
  check (parent_id <> id)
);

-- Resource core: Observed conditions per resource (Placed, Cloned, Booted, Ready, SdnApplied, ...).
create table resource_conditions (
  resource_id uuid not null,
  type text not null,
  status condition_status not null,
  reason text,
  message text,
  observed_generation bigint not null,
  last_transition_at timestamptz not null default now(),
  primary key (resource_id, type),
  check (type ~ '^[A-Z][A-Za-z]+$')
);

-- Resource core: Named ports a resource exposes (ARC-09): internal DNS name, publishable to tailnet or tunnel.
create table endpoints (
  id uuid not null default uuidv7(),
  resource_id uuid not null,
  name text not null,
  port integer not null,
  protocol text not null default 'tcp',
  primary key (id),
  unique (resource_id, name),
  unique (resource_id, port, protocol),
  check (name ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'),
  check (port between 1 and 65535),
  check (protocol in ('tcp', 'udp'))
);

-- Resource core: Proxmox ID allocator: VMs, gateway containers and templates share one ID space (ISO-01). Allocation is an insert.
create table vmids (
  vmid integer not null,
  purpose vmid_purpose not null,
  allocated_at timestamptz not null default now(),
  primary key (vmid),
  check (vmid between 100 and 999999999)
);

-- Networking: Subtype vpc: one EVPN zone with its own VRF, gateway, tunnel and firewall (NET-01, NET-14).
create table vpcs (
  id uuid not null,
  kind text not null default 'vpc',
  vrf_vni integer not null,
  sdn_zone text not null,
  inbound_policy fw_action not null default 'drop',
  outbound_policy fw_action not null default 'accept',
  cf_tunnel_id text,
  cf_tunnel_token_id uuid,
  cf_connection_id uuid,
  primary key (id),
  unique (vrf_vni),
  unique (sdn_zone),
  unique (cf_tunnel_id),
  check (kind = 'vpc'),
  check (vrf_vni between 1 and 16777215),
  check (sdn_zone ~ '^[a-z][a-z0-9]{0,7}$')
);

-- Networking: Subtype gateway: the VPC's LXC (dnsmasq, cloudflared, tailscaled). Owned by its VPC (NET-11).
create table vpc_gateways (
  id uuid not null,
  kind text not null default 'gateway',
  vpc_id uuid not null,
  ct_vmid integer,
  host_id uuid,
  config_version bigint not null default 0,
  primary key (id),
  unique (vpc_id),
  unique (ct_vmid),
  check (kind = 'gateway')
);

-- Networking: Subtype subnet: one /24 from the VPC range, one VNet (NET-02, NET-06).
create table subnets (
  id uuid not null,
  kind text not null default 'subnet',
  vpc_id uuid not null,
  cidr cidr not null,
  vni integer not null,
  vnet_id text not null,
  internet_access boolean not null default true,
  primary key (id),
  unique (cidr),
  unique (vni),
  unique (vnet_id),
  check (kind = 'subnet'),
  check (family(cidr) = 4 and masklen(cidr) = 24),
  check (vni between 1 and 16777215),
  check (vnet_id ~ '^[a-z][a-z0-9]{0,7}$'),
  exclude using gist (cidr inet_ops with &&)
);

-- Networking: Ordered VPC firewall rules on top of the VPC policies (FW-01, UC-11).
create table vpc_firewall_rules (
  id uuid not null default uuidv7(),
  vpc_id uuid not null,
  direction fw_direction not null,
  position smallint not null,
  action fw_action not null,
  protocol ip_protocol not null default 'any',
  peer_cidr cidr,
  port_range int4range,
  comment text,
  primary key (id),
  unique (vpc_id, direction, position),
  check (position >= 0),
  check (port_range is null or protocol in ('tcp', 'udp'))
);

-- Networking: Subtype secgroup: reusable rule set, a Proxmox cluster security group (FW-02).
create table security_groups (
  id uuid not null,
  kind text not null default 'secgroup',
  pve_group text not null,
  description text,
  primary key (id),
  unique (pve_group),
  check (kind = 'secgroup'),
  check (pve_group ~ '^ng[a-z0-9]{1,16}$')
);

-- Networking: Rules of a security group; peer is a CIDR or another group.
create table security_group_rules (
  id uuid not null default uuidv7(),
  security_group_id uuid not null,
  direction fw_direction not null,
  position smallint not null,
  action fw_action not null default 'accept',
  protocol ip_protocol not null default 'tcp',
  peer_cidr cidr,
  peer_group_id uuid,
  port_range int4range,
  comment text,
  primary key (id),
  unique (security_group_id, direction, position),
  check (position >= 0),
  check (num_nonnulls(peer_cidr, peer_group_id) <= 1),
  check (port_range is null or protocol in ('tcp', 'udp'))
);

-- Networking: Associative: a VM has several groups, a group guards several VMs.
create table vm_security_groups (
  vm_id uuid not null,
  security_group_id uuid not null,
  position smallint not null default 0,
  primary key (vm_id, security_group_id)
);

-- Networking: Pseudo-public pools: subnet, allocatable range, gateway (IP-01, IP-05).
create table ip_pools (
  id uuid not null default uuidv7(),
  name text not null,
  subnet cidr not null,
  range_start inet not null,
  range_end inet not null,
  gateway inet not null,
  vlan_id smallint,
  enabled boolean not null default true,
  primary key (id),
  unique (name),
  unique (subnet),
  check (vlan_id between 1 and 4094),
  check (range_start << subnet and range_end << subnet and range_start <= range_end),
  check (gateway << subnet)
);

-- Networking: Addresses inside a pool's range that are never handed out.
create table ip_pool_exclusions (
  pool_id uuid not null,
  address inet not null,
  reason text,
  primary key (pool_id, address),
  check (masklen(address) = 32)
);

-- Networking: Subtype ip: a sticky home-LAN address, 1:1 NAT to a VM (IP-03, IP-04).
create table pseudo_public_ips (
  id uuid not null,
  kind text not null default 'ip',
  pool_id uuid not null,
  address inet not null,
  vm_id uuid,
  arp_checked_at timestamptz,
  conflict boolean not null default false,
  primary key (id),
  unique (address),
  unique (pool_id, address),
  check (kind = 'ip'),
  check (masklen(address) = 32)
);

-- Publishing and remote access: Cloudflare account + token scoped to tunnels and DNS (CF-01).
create table cloudflare_connections (
  id uuid not null default uuidv7(),
  name text not null,
  account_id text not null,
  api_token_id uuid not null,
  created_at timestamptz not null default now(),
  primary key (id),
  unique (name)
);

-- Publishing and remote access: Zones reachable through a connection; one may be the apps domain (EP-06).
create table cloudflare_zones (
  id uuid not null default uuidv7(),
  connection_id uuid not null,
  cf_zone_id text not null,
  name text not null,
  is_default boolean not null default false,
  primary key (id),
  unique (cf_zone_id),
  unique (name)
);

-- Publishing and remote access: Limits a project to some zones (CF-01). No rows = default zone only.
create table project_cloudflare_zones (
  project_id uuid not null,
  zone_id uuid not null,
  primary key (project_id, zone_id)
);

-- Publishing and remote access: Subtype route: endpoint published via the VPC's tunnel + proxied CNAME (CF-03, CF-04).
create table public_routes (
  id uuid not null,
  kind text not null default 'route',
  endpoint_id uuid not null,
  zone_id uuid not null,
  hostname text not null,
  scheme route_scheme not null default 'http',
  dns_record_id text,
  primary key (id),
  unique (hostname),
  unique (dns_record_id),
  check (kind = 'route'),
  check (hostname = lower(hostname))
);

-- Publishing and remote access: Tailscale OAuth client; global, or a project's own tailnet (TS-01).
create table tailscale_connections (
  id uuid not null default uuidv7(),
  name text not null,
  tailnet text not null,
  oauth_client_id text not null,
  oauth_secret_id uuid not null,
  device_tag text not null default 'tag:nephos',
  project_id uuid,
  created_at timestamptz not null default now(),
  primary key (id),
  unique (name),
  unique (project_id)
);

-- Publishing and remote access: Subtype tsnode: a VM (add this machine) or a VPC's gateway (add this network) on a tailnet (TS-02/03).
create table tailscale_nodes (
  id uuid not null,
  kind text not null default 'tsnode',
  connection_id uuid not null,
  node_type ts_node_type not null,
  vm_id uuid,
  vpc_id uuid,
  ts_device_id text,
  ts_hostname text,
  tailnet_ip inet,
  adopted boolean not null default false,
  primary key (id),
  unique (vm_id),
  unique (vpc_id),
  unique (ts_device_id),
  check (kind = 'tsnode'),
  check ((node_type = 'machine' and vm_id is not null and vpc_id is null) or (node_type = 'network' and vpc_id is not null and vm_id is null))
);

-- Compute: Proxmox nodes with capacity settings and agent state (CAP-01/02, AD-03).
create table hosts (
  id uuid not null default uuidv7(),
  name text not null,
  pve_node text not null,
  cpu_threads smallint not null,
  memory_mib bigint not null,
  cpu_overcommit_ratio numeric(4,2) not null default 1.50,
  memory_reserve_mib integer not null default 4096,
  maintenance boolean not null default false,
  exit_priority smallint,
  agent_cert_fingerprint text,
  config_version bigint not null default 0,
  applied_version bigint not null default 0,
  vrrp_state text,
  agent_seen_at timestamptz,
  created_at timestamptz not null default now(),
  primary key (id),
  unique (name),
  unique (pve_node),
  unique (agent_cert_fingerprint),
  check (cpu_threads > 0),
  check (memory_mib > 0),
  check (cpu_overcommit_ratio >= 1),
  check (memory_reserve_mib >= 0),
  check (vrrp_state in ('MASTER', 'BACKUP', 'FAULT')),
  check (applied_version <= config_version),
  check (memory_reserve_mib < memory_mib)
);

-- Compute: Admin-defined classes such as fast / bulk (STO-09, AD-13).
create table storage_classes (
  id uuid not null default uuidv7(),
  name text not null,
  description text,
  is_default boolean not null default false,
  primary key (id),
  unique (name),
  check (name ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$')
);

-- Compute: A Proxmox storage on a host with its class and observed use (CAP-07).
create table host_storages (
  id uuid not null default uuidv7(),
  host_id uuid not null,
  pve_storage text not null,
  storage_class_id uuid,
  total_bytes bigint,
  used_bytes bigint,
  observed_at timestamptz,
  primary key (id),
  unique (host_id, pve_storage),
  check (total_bytes >= 0),
  check (used_bytes >= 0)
);

-- Compute: Shape families such as n1 (VM-02).
create table shape_series (
  code text not null,
  description text not null,
  sort_order smallint not null default 0,
  primary key (code),
  check (code ~ '^[a-z][0-9]+$')
);

-- Compute: Presets that fill the size fields; flex = custom (VM-02). Editing never changes VMs.
create table shapes (
  id uuid not null default uuidv7(),
  series_code text not null,
  size text not null,
  vcpu smallint,
  memory_mib integer,
  is_default boolean not null default false,
  sort_order smallint not null default 0,
  primary key (id),
  unique (series_code, size),
  check (size ~ '^[a-z0-9]+$'),
  check (vcpu > 0),
  check (memory_mib > 0),
  check ((size = 'flex') = (vcpu is null and memory_mib is null))
);

-- Compute: Subtype vm: sizes, placement, image build, login and power state (VM-01..11).
create table virtual_machines (
  id uuid not null,
  kind text not null default 'vm',
  vmid integer not null,
  subnet_id uuid not null,
  host_id uuid,
  pinned_host_id uuid,
  image_build_id uuid not null,
  shape_id uuid,
  vcpu smallint not null,
  memory_mib integer not null,
  boot_disk_gib integer not null,
  boot_storage_class_id uuid not null,
  boot_storage_id uuid,
  cpu_type cpu_type not null default 'x86-64-v3',
  cpu_limit numeric(5,2),
  cpu_units integer,
  mac_address macaddr not null,
  private_ip inet,
  login_user text not null,
  password_login boolean not null default false,
  package_upgrade boolean not null default true,
  serial_console boolean not null default true,
  power_state vm_power_state not null default 'provisioning',
  needs_restart boolean not null default false,
  pve_task_upid text,
  primary key (id),
  unique (vmid),
  unique (mac_address),
  unique (private_ip),
  check (kind = 'vm'),
  check (vcpu > 0),
  check (memory_mib >= 256),
  check (boot_disk_gib > 0),
  check (cpu_limit > 0),
  check (cpu_units between 1 and 10000),
  check (masklen(private_ip) = 32),
  check (login_user ~ '^[a-z_][a-z0-9_-]{0,31}$')
);

-- Compute: Keys placed in a VM at creation or later (KEY-01, KEY-05). The key text is copied so removing a profile key does not change the VM record.
create table vm_ssh_keys (
  vm_id uuid not null,
  fingerprint text not null,
  public_key text not null,
  source key_source not null,
  ssh_key_id uuid,
  for_user_id uuid,
  added_at timestamptz not null default now(),
  primary key (vm_id, fingerprint),
  check ((source in ('saved', 'member')) = (ssh_key_id is not null))
);

-- Compute: Proxmox-mapped PCIe/USB devices; at most one holder (DEV-01/02).
create table devices (
  id uuid not null default uuidv7(),
  host_id uuid not null,
  pve_mapping text not null,
  kind device_kind not null,
  name text not null,
  vm_id uuid,
  primary key (id),
  unique (pve_mapping),
  unique (vm_id)
);

-- Compute: Which projects may use a device (DEV-03).
create table project_device_access (
  device_id uuid not null,
  project_id uuid not null,
  primary key (device_id, project_id)
);

-- Storage and data protection: Subtype volume: block disk on a host's local storage, independent of any VM (STO-01..04).
create table volumes (
  id uuid not null,
  kind text not null default 'volume',
  size_gib integer not null,
  storage_class_id uuid not null,
  storage_id uuid,
  vm_id uuid,
  scsi_slot smallint,
  serial text not null,
  delete_with_vm boolean not null default false,
  primary key (id),
  unique (serial),
  unique (vm_id, scsi_slot),
  check (kind = 'volume'),
  check (size_gib > 0),
  check (scsi_slot between 1 and 30),
  check ((vm_id is null) = (scsi_slot is null))
);

-- Storage and data protection: Proxmox snapshots of a VM or a volume (STO-05).
create table snapshots (
  id uuid not null default uuidv7(),
  vm_id uuid,
  volume_id uuid,
  pve_name text not null,
  description text,
  created_by uuid,
  created_at timestamptz not null default now(),
  primary key (id),
  unique (vm_id, pve_name),
  unique (volume_id, pve_name),
  check (pve_name ~ '^[A-Za-z][A-Za-z0-9_-]{1,39}$'),
  check (num_nonnulls(vm_id, volume_id) = 1)
);

-- Storage and data protection: Proxmox backup jobs Nephos manages: the pool job (weekly, keep 2) and per-VM schedules (STO-06/07).
create table backup_jobs (
  id uuid not null default uuidv7(),
  scope backup_scope not null,
  vm_id uuid,
  schedule text not null,
  timezone text not null default 'Asia/Bangkok',
  keep_last smallint not null default 2,
  target_storage text not null default 'nas-backup',
  pve_job_id text,
  enabled boolean not null default true,
  primary key (id),
  unique (vm_id),
  unique (pve_job_id),
  check (keep_last > 0),
  check ((scope = 'pool') = (vm_id is null))
);

-- Storage and data protection: Backup archives seen in backup storage. Survive deletion of their VM (restore as new VM).
create table backups (
  id uuid not null default uuidv7(),
  vm_id uuid,
  project_id uuid not null,
  vmid integer not null,
  backup_job_id uuid,
  volid text not null,
  size_bytes bigint,
  started_at timestamptz not null,
  finished_at timestamptz,
  primary key (id),
  unique (volid),
  check (size_bytes >= 0),
  check (finished_at is null or finished_at >= started_at)
);

-- Storage and data protection: Moving an outside VM into a project; original stays until confirmed (UC-19, ADP-01..05).
create table adoptions (
  id uuid not null default uuidv7(),
  project_id uuid not null,
  source_vmid integer not null,
  source_node text not null,
  method text not null,
  vm_id uuid,
  status adoption_status not null default 'copying',
  requested_by uuid,
  created_at timestamptz not null default now(),
  confirmed_at timestamptz,
  primary key (id),
  unique (vm_id),
  check (source_vmid >= 100),
  check (method in ('backup_restore', 'full_clone'))
);

-- Images and add-ons: Upstream sources with their release track and update rule (IMG-02/03, AD-10).
create table image_sources (
  id uuid not null default uuidv7(),
  name text not null,
  source_kind image_source_kind not null,
  distro text not null,
  index_url text,
  track image_track not null default 'lts',
  offered smallint not null default 3,
  update_rule update_rule not null default 'releases_security',
  default_release_id uuid,
  keep_builds smallint not null default 3,
  default_login_user text not null,
  enabled boolean not null default true,
  primary key (id),
  unique (name),
  check (distro ~ '^[a-z]+$'),
  check (offered > 0),
  check (keep_builds > 0)
);

-- Images and add-ons: Image families (IMG-01): a release of a source, or a project's custom image (IMG-16).
create table image_releases (
  id uuid not null default uuidv7(),
  source_id uuid,
  project_id uuid,
  distro text not null,
  release text not null,
  codename text,
  display_name text not null,
  eol_standard date,
  offered boolean not null default false,
  login_user text,
  keep_builds smallint,
  primary key (id),
  unique nulls not distinct (source_id, project_id, release),
  check (distro ~ '^[a-z]+$'),
  check (keep_builds > 0),
  check (source_id is null or project_id is null)
);

-- Images and add-ons: Tested template versions; a VM pins one (IMG-09/10/20).
create table image_builds (
  id uuid not null default uuidv7(),
  release_id uuid not null,
  serial text not null,
  reason build_reason not null,
  test_result test_result not null default 'pending',
  packages jsonb,
  checksum text,
  size_bytes bigint,
  nas_volid text,
  template_vmid integer,
  from_vm_id uuid,
  pulled_at timestamptz not null default now(),
  tested_at timestamptz,
  removed_at timestamptz,
  primary key (id),
  unique (nas_volid),
  unique (template_vmid),
  unique (release_id, serial),
  check (size_bytes >= 0)
);

-- Images and add-ons: Security issues a build was pulled for (IMG-04, IMG-20).
create table image_build_fixes (
  build_id uuid not null,
  issue_id text not null,
  severity text not null,
  primary key (build_id, issue_id),
  check (severity in ('high', 'critical'))
);

-- Images and add-ons: The one cached template per distro on each host (IMG-21).
create table host_image_cache (
  host_id uuid not null,
  distro text not null,
  build_id uuid not null,
  template_vmid integer not null,
  storage_id uuid not null,
  cached_at timestamptz not null default now(),
  primary key (host_id, distro),
  unique (template_vmid)
);

-- Images and add-ons: Toolchain catalog; behaviour is in the YAML manifest, not in code (ADD-01..05).
create table addons (
  id uuid not null default uuidv7(),
  name text not null,
  display_name text not null,
  manifest text not null,
  builtin boolean not null default false,
  enabled boolean not null default false,
  default_tag text not null default 'latest',
  requires_device device_kind,
  source_repo text,
  tested_at timestamptz,
  primary key (id),
  unique (name),
  check (name ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$')
);

-- Images and add-ons: Install order between add-ons (ADD-05).
create table addon_dependencies (
  addon_id uuid not null,
  depends_on_id uuid not null,
  primary key (addon_id, depends_on_id),
  check (addon_id <> depends_on_id)
);

-- Images and add-ons: Distros an add-on supports; hides it for other images (ADD-05).
create table addon_distros (
  addon_id uuid not null,
  distro text not null,
  primary key (addon_id, distro),
  check (distro ~ '^[a-z]+$')
);

-- Images and add-ons: Resolved version per tag, e.g. LTS -> 24.11.1 (ADD-04).
create table addon_versions (
  addon_id uuid not null,
  tag text not null,
  version text not null,
  resolved_at timestamptz not null default now(),
  primary key (addon_id, tag)
);

-- Images and add-ons: Add-ons installed on a VM with the exact version (ADD-04, ADD-06, ADD-10).
create table vm_addons (
  vm_id uuid not null,
  addon_id uuid not null,
  version text not null,
  tag text not null,
  install_option text,
  status addon_status not null default 'pending',
  started_at timestamptz,
  finished_at timestamptz,
  error text,
  primary key (vm_id, addon_id)
);

-- Engine, audit and alerts: One user or system action with its steps (UX-02). Kept after the resource is gone, so name and kind are copied.
create table operations (
  id uuid not null default uuidv7(),
  project_id uuid,
  resource_id uuid,
  resource_kind text not null,
  resource_name text not null,
  action text not null,
  actor_id uuid,
  status op_status not null default 'queued',
  target_generation bigint,
  image_build_id uuid,
  shape_id uuid,
  host_id uuid,
  golden boolean,
  error_message text,
  error_hint text,
  created_at timestamptz not null default now(),
  finished_at timestamptz,
  primary key (id),
  check (action ~ '^[a-z_]+$')
);

-- Engine, audit and alerts: Ordered steps with UTC start/end (MON-08). Feeds the provisioning_times view.
create table operation_steps (
  operation_id uuid not null,
  seq smallint not null,
  name text not null,
  started_at timestamptz not null,
  finished_at timestamptz,
  outcome step_outcome,
  detail jsonb,
  primary key (operation_id, seq),
  check (seq >= 0),
  check (finished_at is null or finished_at >= started_at),
  check ((finished_at is null) = (outcome is null))
);

-- Engine, audit and alerts: Add-on set of a create, for timing groups (MON-08/09).
create table operation_addons (
  operation_id uuid not null,
  addon_id uuid not null,
  version text not null,
  primary key (operation_id, addon_id)
);

-- Engine, audit and alerts: Work queue (AD-04): SKIP LOCKED, lease per resource, backoff.
create table jobs (
  id uuid not null default uuidv7(),
  job_type text not null,
  dedupe_key text not null,
  resource_id uuid,
  operation_id uuid,
  run_after timestamptz not null default now(),
  attempts integer not null default 0,
  lease_owner text,
  lease_expires_at timestamptz,
  last_error text,
  created_at timestamptz not null default now(),
  primary key (id),
  unique (dedupe_key),
  check (attempts >= 0),
  check ((lease_owner is null) = (lease_expires_at is null))
);

-- Engine, audit and alerts: Events written in the same transaction, sent with NOTIFY to SSE streams (UX-06).
create table event_outbox (
  id bigint generated always as identity not null,
  project_id uuid,
  topic text not null,
  payload jsonb not null,
  created_at timestamptz not null default now(),
  primary key (id)
);

-- Engine, audit and alerts: Append-only record of every operation and admin change (NFR-04). No FKs on targets, so history outlives them.
create table audit_log (
  id bigint generated always as identity not null,
  at timestamptz not null default now(),
  actor_kind actor_kind not null,
  actor_id uuid,
  actor_name text not null,
  project_id uuid,
  action text not null,
  target_kind text,
  target_id uuid,
  operation_id uuid,
  outcome text not null,
  source_ip inet,
  detail jsonb,
  primary key (id),
  check (outcome in ('ok', 'failed', 'denied'))
);

-- Engine, audit and alerts: Notification bell alerts (MON-05). One open alert per resource and type.
create table alerts (
  id uuid not null default uuidv7(),
  project_id uuid not null,
  resource_id uuid,
  alert_type text not null,
  message text not null,
  raised_at timestamptz not null default now(),
  resolved_at timestamptz,
  primary key (id),
  check (alert_type in ('vm_stopped', 'fs_full', 'cpu_high', 'cluster_readonly', 'storage_full'))
);

-- Engine, audit and alerts: Per-user read marks for alerts.
create table alert_reads (
  alert_id uuid not null,
  user_id uuid not null,
  read_at timestamptz not null default now(),
  primary key (alert_id, user_id)
);

-- Platform configuration: Encrypted values (NFR-02): XChaCha20-Poly1305 with a data key; master key is a file.
create table secrets (
  id uuid not null default uuidv7(),
  purpose text not null,
  key_id text not null,
  nonce bytea not null,
  ciphertext bytea not null,
  created_at timestamptz not null default now(),
  rotated_at timestamptz,
  primary key (id),
  check (length(nonce) = 24)
);

-- Platform configuration: The cluster connection and the isolation guards (ISO-01/02). One row.
create table proxmox_connections (
  id uuid not null default uuidv7(),
  api_url text not null,
  token_id text not null,
  token_secret_id uuid not null,
  tls_fingerprint text,
  pool text not null default 'nephos',
  managed_tag text not null default 'nephos-managed',
  vmid_min integer not null default 10000,
  updated_at timestamptz not null default now(),
  primary key (id),
  check (vmid_min >= 100)
);

-- Platform configuration: Single-use 15-minute tokens for nephos-node join (AD-03).
create table agent_enrolment_tokens (
  id uuid not null default uuidv7(),
  token_hash bytea not null,
  created_by uuid,
  created_at timestamptz not null default now(),
  expires_at timestamptz not null,
  used_at timestamptz,
  host_id uuid,
  primary key (id),
  unique (token_hash),
  unique (host_id),
  check (length(token_hash) = 32),
  check ((used_at is null) = (host_id is null))
);

-- Platform configuration: Admin settings without their own table: VPC range, reserved /24s, disk thresholds, project-creation policy (ARC-05).
create table settings (
  key text not null,
  value jsonb not null,
  updated_by uuid,
  updated_at timestamptz not null default now(),
  primary key (key),
  check (key ~ '^[a-z][a-z0-9_.]+$')
);

-- foreign keys
alter table users add foreign key (totp_secret_id) references secrets(id) on delete set null;
alter table password_credentials add foreign key (user_id) references users(id) on delete cascade;
alter table identity_providers add foreign key (client_secret_id) references secrets(id) on delete restrict;
alter table user_identities add foreign key (user_id) references users(id) on delete cascade;
alter table user_identities add foreign key (provider_id) references identity_providers(id) on delete restrict;
alter table oidc_group_mappings add foreign key (provider_id) references identity_providers(id) on delete cascade;
alter table oidc_group_mappings add foreign key (project_id) references projects(id) on delete cascade;
alter table sessions add foreign key (user_id) references users(id) on delete cascade;
alter table sessions add foreign key (identity_id) references user_identities(id) on delete cascade;
alter table api_tokens add foreign key (user_id) references users(id) on delete cascade;
alter table ssh_keys add foreign key (user_id) references users(id) on delete cascade;
alter table projects add foreign key (created_by) references users(id) on delete set null;
alter table project_members add foreign key (project_id) references projects(id) on delete cascade;
alter table project_members add foreign key (user_id) references users(id) on delete cascade;
alter table project_members add foreign key (added_by) references users(id) on delete set null;
alter table project_quotas add foreign key (project_id) references projects(id) on delete cascade;
alter table project_quotas add foreign key (updated_by) references users(id) on delete set null;
alter table resources add foreign key (project_id) references projects(id) on delete restrict;
alter table resources add foreign key (kind) references resource_kinds(kind) on delete restrict;
alter table resources add foreign key (parent_id) references resources(id) on delete restrict;
alter table resources add foreign key (created_by) references users(id) on delete set null;
alter table resource_conditions add foreign key (resource_id) references resources(id) on delete cascade;
alter table endpoints add foreign key (resource_id) references resources(id) on delete cascade;
alter table vpcs add foreign key (id, kind) references resources(id, kind) on delete cascade;
alter table vpcs add foreign key (cf_tunnel_token_id) references secrets(id) on delete set null;
alter table vpcs add foreign key (cf_connection_id) references cloudflare_connections(id) on delete restrict;
alter table vpc_gateways add foreign key (id, kind) references resources(id, kind) on delete cascade;
alter table vpc_gateways add foreign key (vpc_id) references vpcs(id) on delete restrict;
alter table vpc_gateways add foreign key (ct_vmid) references vmids(vmid) on delete restrict;
alter table vpc_gateways add foreign key (host_id) references hosts(id) on delete restrict;
alter table subnets add foreign key (id, kind) references resources(id, kind) on delete cascade;
alter table subnets add foreign key (vpc_id) references vpcs(id) on delete restrict;
alter table vpc_firewall_rules add foreign key (vpc_id) references vpcs(id) on delete cascade;
alter table security_groups add foreign key (id, kind) references resources(id, kind) on delete cascade;
alter table security_group_rules add foreign key (security_group_id) references security_groups(id) on delete cascade;
alter table security_group_rules add foreign key (peer_group_id) references security_groups(id) on delete cascade;
alter table vm_security_groups add foreign key (vm_id) references virtual_machines(id) on delete cascade;
alter table vm_security_groups add foreign key (security_group_id) references security_groups(id) on delete cascade;
alter table ip_pool_exclusions add foreign key (pool_id) references ip_pools(id) on delete cascade;
alter table pseudo_public_ips add foreign key (id, kind) references resources(id, kind) on delete cascade;
alter table pseudo_public_ips add foreign key (pool_id) references ip_pools(id) on delete restrict;
alter table pseudo_public_ips add foreign key (vm_id) references virtual_machines(id) on delete set null;
alter table cloudflare_connections add foreign key (api_token_id) references secrets(id) on delete restrict;
alter table cloudflare_zones add foreign key (connection_id) references cloudflare_connections(id) on delete cascade;
alter table project_cloudflare_zones add foreign key (project_id) references projects(id) on delete cascade;
alter table project_cloudflare_zones add foreign key (zone_id) references cloudflare_zones(id) on delete cascade;
alter table public_routes add foreign key (id, kind) references resources(id, kind) on delete cascade;
alter table public_routes add foreign key (endpoint_id) references endpoints(id) on delete restrict;
alter table public_routes add foreign key (zone_id) references cloudflare_zones(id) on delete restrict;
alter table tailscale_connections add foreign key (oauth_secret_id) references secrets(id) on delete restrict;
alter table tailscale_connections add foreign key (project_id) references projects(id) on delete cascade;
alter table tailscale_nodes add foreign key (id, kind) references resources(id, kind) on delete cascade;
alter table tailscale_nodes add foreign key (connection_id) references tailscale_connections(id) on delete restrict;
alter table tailscale_nodes add foreign key (vm_id) references virtual_machines(id) on delete cascade;
alter table tailscale_nodes add foreign key (vpc_id) references vpcs(id) on delete cascade;
alter table host_storages add foreign key (host_id) references hosts(id) on delete cascade;
alter table host_storages add foreign key (storage_class_id) references storage_classes(id) on delete restrict;
alter table shapes add foreign key (series_code) references shape_series(code) on delete cascade;
alter table virtual_machines add foreign key (id, kind) references resources(id, kind) on delete cascade;
alter table virtual_machines add foreign key (vmid) references vmids(vmid) on delete restrict;
alter table virtual_machines add foreign key (subnet_id) references subnets(id) on delete restrict;
alter table virtual_machines add foreign key (host_id) references hosts(id) on delete restrict;
alter table virtual_machines add foreign key (pinned_host_id) references hosts(id) on delete restrict;
alter table virtual_machines add foreign key (image_build_id) references image_builds(id) on delete restrict;
alter table virtual_machines add foreign key (shape_id) references shapes(id) on delete set null;
alter table virtual_machines add foreign key (boot_storage_class_id) references storage_classes(id) on delete restrict;
alter table virtual_machines add foreign key (boot_storage_id) references host_storages(id) on delete restrict;
alter table vm_ssh_keys add foreign key (vm_id) references virtual_machines(id) on delete cascade;
alter table vm_ssh_keys add foreign key (ssh_key_id) references ssh_keys(id) on delete set null;
alter table vm_ssh_keys add foreign key (for_user_id) references users(id) on delete set null;
alter table devices add foreign key (host_id) references hosts(id) on delete cascade;
alter table devices add foreign key (vm_id) references virtual_machines(id) on delete set null;
alter table project_device_access add foreign key (device_id) references devices(id) on delete cascade;
alter table project_device_access add foreign key (project_id) references projects(id) on delete cascade;
alter table volumes add foreign key (id, kind) references resources(id, kind) on delete cascade;
alter table volumes add foreign key (storage_class_id) references storage_classes(id) on delete restrict;
alter table volumes add foreign key (storage_id) references host_storages(id) on delete restrict;
alter table volumes add foreign key (vm_id) references virtual_machines(id) on delete set null;
alter table snapshots add foreign key (vm_id) references virtual_machines(id) on delete cascade;
alter table snapshots add foreign key (volume_id) references volumes(id) on delete cascade;
alter table snapshots add foreign key (created_by) references users(id) on delete set null;
alter table backup_jobs add foreign key (vm_id) references virtual_machines(id) on delete cascade;
alter table backups add foreign key (vm_id) references virtual_machines(id) on delete set null;
alter table backups add foreign key (project_id) references projects(id) on delete cascade;
alter table backups add foreign key (backup_job_id) references backup_jobs(id) on delete set null;
alter table adoptions add foreign key (project_id) references projects(id) on delete cascade;
alter table adoptions add foreign key (vm_id) references virtual_machines(id) on delete set null;
alter table adoptions add foreign key (requested_by) references users(id) on delete set null;
alter table image_sources add foreign key (default_release_id) references image_releases(id) on delete set null;
alter table image_releases add foreign key (source_id) references image_sources(id) on delete cascade;
alter table image_releases add foreign key (project_id) references projects(id) on delete cascade;
alter table image_builds add foreign key (release_id) references image_releases(id) on delete cascade;
alter table image_builds add foreign key (template_vmid) references vmids(vmid) on delete restrict;
alter table image_builds add foreign key (from_vm_id) references virtual_machines(id) on delete set null;
alter table image_build_fixes add foreign key (build_id) references image_builds(id) on delete cascade;
alter table host_image_cache add foreign key (host_id) references hosts(id) on delete cascade;
alter table host_image_cache add foreign key (build_id) references image_builds(id) on delete cascade;
alter table host_image_cache add foreign key (template_vmid) references vmids(vmid) on delete restrict;
alter table host_image_cache add foreign key (storage_id) references host_storages(id) on delete restrict;
alter table addon_dependencies add foreign key (addon_id) references addons(id) on delete cascade;
alter table addon_dependencies add foreign key (depends_on_id) references addons(id) on delete cascade;
alter table addon_distros add foreign key (addon_id) references addons(id) on delete cascade;
alter table addon_versions add foreign key (addon_id) references addons(id) on delete cascade;
alter table vm_addons add foreign key (vm_id) references virtual_machines(id) on delete cascade;
alter table vm_addons add foreign key (addon_id) references addons(id) on delete restrict;
alter table operations add foreign key (project_id) references projects(id) on delete cascade;
alter table operations add foreign key (resource_id) references resources(id) on delete set null;
alter table operations add foreign key (actor_id) references users(id) on delete set null;
alter table operations add foreign key (image_build_id) references image_builds(id) on delete set null;
alter table operations add foreign key (shape_id) references shapes(id) on delete set null;
alter table operations add foreign key (host_id) references hosts(id) on delete set null;
alter table operation_steps add foreign key (operation_id) references operations(id) on delete cascade;
alter table operation_addons add foreign key (operation_id) references operations(id) on delete cascade;
alter table operation_addons add foreign key (addon_id) references addons(id) on delete restrict;
alter table jobs add foreign key (resource_id) references resources(id) on delete cascade;
alter table jobs add foreign key (operation_id) references operations(id) on delete set null;
alter table event_outbox add foreign key (project_id) references projects(id) on delete cascade;
alter table audit_log add foreign key (actor_id) references users(id) on delete set null;
alter table alerts add foreign key (project_id) references projects(id) on delete cascade;
alter table alerts add foreign key (resource_id) references resources(id) on delete cascade;
alter table alert_reads add foreign key (alert_id) references alerts(id) on delete cascade;
alter table alert_reads add foreign key (user_id) references users(id) on delete cascade;
alter table proxmox_connections add foreign key (token_secret_id) references secrets(id) on delete restrict;
alter table agent_enrolment_tokens add foreign key (created_by) references users(id) on delete set null;
alter table agent_enrolment_tokens add foreign key (host_id) references hosts(id) on delete cascade;
alter table settings add foreign key (updated_by) references users(id) on delete set null;

-- indexes
create index on users (totp_secret_id);
create index on identity_providers (client_secret_id);
create index on oidc_group_mappings (project_id);
create index on sessions (expires_at);
create index on sessions (user_id);
create index on sessions (identity_id);
create index on projects (created_by);
create index on project_members (user_id);
create index on project_members (added_by);
create index on project_quotas (updated_by);
create index on resources (parent_id) where parent_id is not null;
create index on resources (id) where observed_generation < generation;
create index on resources (deleting_at) where deleting_at is not null;
create index on resources (kind);
create index on resources (parent_id);
create index on resources (created_by);
create index on vpcs (cf_tunnel_token_id);
create index on vpcs (cf_connection_id);
create index on vpc_gateways (host_id);
create index on subnets (vpc_id);
create index on security_group_rules (peer_group_id);
create index on vm_security_groups (security_group_id);
create index on pseudo_public_ips (vm_id);
create index on cloudflare_connections (api_token_id);
create unique index on cloudflare_zones ((true)) where is_default;
create index on cloudflare_zones (connection_id);
create index on project_cloudflare_zones (zone_id);
create index on public_routes (endpoint_id);
create index on public_routes (zone_id);
create unique index on tailscale_connections ((true)) where project_id is null;
create index on tailscale_connections (oauth_secret_id);
create index on tailscale_nodes (connection_id);
create unique index on storage_classes ((true)) where is_default;
create index on host_storages (storage_class_id);
create unique index on shapes ((true)) where is_default;
create index on virtual_machines (host_id) include (vcpu, memory_mib, power_state);
create index on virtual_machines (subnet_id);
create index on virtual_machines (pinned_host_id);
create index on virtual_machines (image_build_id);
create index on virtual_machines (shape_id);
create index on virtual_machines (boot_storage_class_id);
create index on virtual_machines (boot_storage_id);
create index on vm_ssh_keys (ssh_key_id);
create index on vm_ssh_keys (for_user_id);
create index on devices (host_id);
create index on project_device_access (project_id);
create index on volumes (storage_class_id);
create index on volumes (storage_id);
create index on snapshots (created_by);
create unique index on backup_jobs ((true)) where scope = 'pool';
create index on backups (vm_id);
create index on backups (project_id);
create index on backups (backup_job_id);
create unique index on adoptions (source_node, source_vmid) where status in ('copying', 'awaiting_confirm');
create index on adoptions (project_id);
create index on adoptions (requested_by);
create index on image_sources (default_release_id);
create index on image_releases (project_id);
create index on image_builds (release_id, pulled_at desc) where removed_at is null and test_result in ('full', 'basic');
create index on image_builds (from_vm_id);
create index on host_image_cache (build_id);
create index on host_image_cache (storage_id);
create index on addon_dependencies (depends_on_id);
create index on vm_addons (addon_id);
create index on operations (resource_id, created_at desc);
create index on operations (project_id, created_at desc);
create index on operations (image_build_id, created_at desc) where action = 'create';
create index on operations (actor_id);
create index on operations (image_build_id);
create index on operations (shape_id);
create index on operations (host_id);
create index on operation_addons (addon_id);
create index on jobs (run_after) where lease_owner is null;
create index on jobs (lease_expires_at) where lease_owner is not null;
create index on jobs (resource_id);
create index on jobs (operation_id);
create index on event_outbox using brin (created_at);
create index on event_outbox (project_id);
create index on audit_log using brin (at);
create index on audit_log (target_id, at desc);
create index on audit_log (actor_id);
create unique index on alerts (resource_id, alert_type) where resolved_at is null;
create index on alerts (project_id, raised_at desc) where resolved_at is null;
create index on alerts (project_id);
create index on alerts (resource_id);
create index on alert_reads (user_id);
create unique index on proxmox_connections ((true));
create index on proxmox_connections (token_secret_id);
create index on agent_enrolment_tokens (created_by);
create index on settings (updated_by);
