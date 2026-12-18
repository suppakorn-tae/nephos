<!-- Generated from nephos-architecture.tex (LaTeX, formal copy on Tae's Mac). Figures are not reproduced here. Edit the LaTeX and regenerate, or change this file in a PR and note it so the LaTeX is updated. -->
<!-- AD-15 changed in a PR; update the LaTeX -->

# Nephos — Architecture (v0.1)

## What shapes the architecture

The requirements say *what* Nephos does; this document says *how* it is built. These requirements shape most of the design:

|                                              |                                                                                                                                                         |
|:---------------------------------------------|:--------------------------------------------------------------------------------------------------------------------------------------------------------|
| Driver                                       | Architectural answer                                                                                                                                    |
| NFR-01 running VMs survive Nephos being down | Split the **control plane** (panel) from the **data plane** (Proxmox, host agents, gateways). Nothing a running VM needs goes through the panel.        |
| ISO-01/02 never touch other VMs              | One Proxmox token scoped to pool `nephos`. The Proxmox client also refuses any call on an object without the three guards, even if the token allows it. |
| ARC-02/03 store first, retry safely          | Desired state lives in PostgreSQL. Reconcilers compare it with reality, and IDs are allocated in the database *before* anything exists in Proxmox.      |
| NFR-06 two-node quorum loss                  | A cluster gate in the engine pauses changing jobs while the cluster is read-only and resumes them afterwards.                                           |
| ARC-06/07 grow by resource kinds             | One resource table + a `Provider` trait per kind; API routes and dashboard lists come from the kind registry.                                           |
| NFR-05 one command to install                | One Docker Compose file: Rust server (`nephos`), Next.js server (`nephos-web`), PostgreSQL, Caddy.                                                      |
| UX-02/06 live progress                       | Every change is an *operation* with steps; changes stream to the browser over Server-Sent Events.                                                       |

## Architecture at a glance

**The parts.**

- **Dashboard** — a Next.js server (`nephos-web`) that renders pages and talks to the server only through the public API (ARC-01).

- **`nephos` server** — API, engine, scheduler, IPAM, console proxy and event hub in one process; each part can later run as its own process (`nephos serve –role=api|worker`).

- **PostgreSQL** — desired state, observed state, operations, jobs, audit; also the event bus (`LISTEN/NOTIFY`).

- **Proxmox VE** — does the real work: VMs, SDN EVPN/VXLAN, firewall, backups, consoles.

- **`nephos-node`** — a small agent on each Proxmox host that does what the Proxmox API cannot: NAT, VRF egress, keepalived and gateway container setup.

- **VPC gateway** — one LXC per VPC with the VPC’s access agents and its DHCP/DNS.

## Containers

|               |                                                            |                             |                                                                                                                                                                     |
|:--------------|:-----------------------------------------------------------|:----------------------------|:--------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Container     | Technology                                                 | Runs on                     | Responsibility                                                                                                                                                      |
| Caddy         | Caddy 2 + Cloudflare DNS module                            | panel VM 4022               | TLS for `cloud.example.com` by DNS-01 (EP-03); `/api`, `/console` → `nephos`, everything else → `nephos-web`; one origin; HTTP/2 + WebSocket |
| `nephos`      | Rust: tokio, Axum, sqlx, utoipa                            | panel VM 4022               | API, auth, engine, scheduler, IPAM, console proxy, SSE                                                                                                              |
| `nephos-web`  | Next.js (App Router, Node.js server), TypeScript, Tailwind | panel VM 4022               | dashboard: server-rendered pages, calls the API with the user’s session; no database access of its own                                                              |
| PostgreSQL    | PostgreSQL 19                                              | panel VM 4022               | state, queue, events; hourly dump to the NAS (NFR-03)                                                                                                               |
| Browser       | —                                                          | user’s device               | console UI, generated API client, own components (no native select/confirm)                                                                                         |
| `nephos-node` | Rust, systemd service                                      | node-1, node-2            | applies host config: nftables NAT + egress guard, VRF routes, keepalived, gateway containers                                                                        |
| Gateway LXC   | Debian template, unprivileged                              | any host (owned by its VPC) | `cloudflared` (remote-managed), `tailscaled` (subnet router), `dnsmasq` (DHCP reservations + DNS)                                                                   |

**Why one binary.** **AD-01** Nephos is a home-lab-sized control plane. One process with internal modules is easier to install (NFR-05), debug and back up than a set of microservices. The modules talk through PostgreSQL (jobs, events), not through each other’s memory, so splitting them later changes deployment, not code.

**Why a Next.js server.** **AD-02** The panel is private today, but Nephos must not assume it stays private (EP-05 public mode, other installs). A Next.js server lets pages render with the session on the server, keep tokens out of the browser, add security headers and middleware (sign-in redirects, rate limits) in one place, and load faster on slow links. It stays thin: it holds no state and reads data only through the public API, so the Rust server is still the only part that touches the database. Caddy serves both from one origin, so there is one cookie and no CORS.

## Inside the server

|                      |                                                                                                                         |
|:---------------------|:------------------------------------------------------------------------------------------------------------------------|
| **Crate**            | **Holds**                                                                                                               |
| nephos-core          | IDs (UUIDv7), `Resource`, `Kind`, `Provider` trait, conditions, errors with “what to do next” (UX-03)                   |
| nephos-store         | SQL schema, migrations, row types, job queue, outbox for events                                                         |
| nephos-api           | Axum routers per kind, request validation, OpenAPI document, session middleware                                         |
| nephos-engine        | workers, leases, backoff, drift loop, cluster gate, SDN apply batching                                                  |
| nephos-ipam          | VPC /24 allocator, pseudo-public pool, VMID allocator (all by database constraints)                                     |
| nephos-sched         | host capacity (CAP-01..04), placement, maintenance flag                                                                 |
| nephos-prov-\*       | `vpc`, `subnet`, `vm`, `volume`, `ip`, `secgroup`, `route`, `tsnode`, `image`, `addon` — behind Cargo features (ARC-07) |
| pve-client           | typed Proxmox API client; **guard layer** enforcing tag + pool + ID range; task (UPID) waiting                          |
| cf-client, ts-client | Cloudflare and Tailscale APIs, nothing else                                                                             |
| nephos-node          | the host agent binary and its config schema (`nodeconf`)                                                                |

## State and the resource model

**Superseded in detail by the database design v0.1 (accepted 6 Dec 2026).** The full schema (68 tables) is in [database/schema.md](database/schema.md) and `migrations/0001_init.sql`. Where the sketches below differ, the database design wins: kind-specific columns live in one typed subtype table per kind (DB-01), not in `spec`/`status` JSON.

### One resource table, typed allocations beside it

Every resource is one row with a *spec* (what the user wants) and a *status* (what is true). Values that must never collide (addresses, VMIDs, /24s) are *not* kept in JSON. They live in small typed tables where a unique index rules out a double allocation, even when two workers race.

    create table resources (
      id                  uuid primary key,          -- UUIDv7, also the Proxmox "nephos-uid"
      project_id          uuid not null references projects,
      kind                text not null,             -- vm, vpc, subnet, volume, ip, ...
      name                text not null,             -- generated if empty (Oracle style)
      parent_id           uuid references resources, -- owner (ARC-08): subnet -> vpc, gateway -> vpc
      spec                jsonb not null,
      status              jsonb not null default '{}',
      generation          bigint not null default 1,  -- +1 on every spec change
      observed_generation bigint not null default 0,  -- set by the reconciler when done
      deleting_at         timestamptz,                -- delete requested; children first
      created_by          uuid references users,
      unique (project_id, kind, name)
    );

    create table vpc_subnets (third_octet smallint primary key check (third_octet between 4 and 254),
                              subnet_id uuid unique not null references resources);
    create table pseudo_public_ips (pool_id uuid, address inet, holder_id uuid references resources,
                                    primary key (pool_id, address));
    create table vmids (vmid int primary key check (vmid >= 10000), resource_id uuid unique);

**Allocation is an insert.** IPAM picks the lowest free value and inserts it. A unique violation means another worker won, so it tries the next value. No lock is held across network calls, and the dashboard’s address map (NET-10) is a plain query.

### Everything else

### Spec, status, operation

|           |                                                                                                                                                                                                                       |
|:----------|:----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Term      | Meaning                                                                                                                                                                                                               |
| spec      | What the user asked for: `{"vcpu":4,"memory_mib":8192,"image":"ubuntu-24.04@2026-11-28",…}`. Only the API writes it. Every change bumps `generation`.                                                                 |
| status    | What is true, written only by the reconciler: Proxmox VMID, host, IPs, state, *conditions* (`Placed`, `Cloned`, `Configured`, `Booted`, `Ready`) and step checkpoints.                                                |
| operation | One user action (create, resize, publish, …) with its ordered steps. This is what the dashboard’s live progress shows (UX-02). An operation is done when `observed_generation = generation` and all its steps passed. |

## The engine: how changes happen

### The provider contract

    #[async_trait]
    pub trait Provider: Send + Sync {
        const KIND: &'static str;
        type Spec: DeserializeOwned + Serialize + JsonSchema;     // feeds OpenAPI + the UI form
        type Status: DeserializeOwned + Serialize + JsonSchema;

        /// Pure: shape checks, quota and capacity. Runs in the API before saving.
        async fn validate(&self, ctx: &Ctx, new: &Self::Spec, old: Option<&Self::Spec>) -> Result<(), Invalid>;
        /// Move the real world one step towards spec. Must be safe to call any number of times.
        async fn reconcile(&self, ctx: &Ctx, r: &mut Resource<Self::Spec, Self::Status>) -> Outcome;
        /// Remove what this resource created. Children are already gone.
        async fn delete(&self, ctx: &Ctx, r: &mut Resource<Self::Spec, Self::Status>) -> Outcome;
    }

    pub enum Outcome { Done, Progress(Step), Wait(Reason, Duration), Failed(UserError) }

### Rules that make retries safe (ARC-03)

1.  **Decide identity before creating.** VMID, VPC /24, VNI, VRF ID and pseudo-public address are allocated in the database first, then used in Proxmox. A retry finds the same values.

2.  **Mark every outside object** with the resource UUID: Proxmox tag `nephos-managed` + `nephos-uid=<uuid>` in the description; Cloudflare tunnel name `nephos-<vpc-uuid>`; Tailscale device tag + hostname. Before creating, the provider looks for its own object and adopts it if it is there.

3.  **Checkpoint long tasks.** A Proxmox UPID is stored in `status` before waiting on it; after a crash the worker waits on the same task instead of starting another clone.

4.  **One worker per resource.** The job lease is per resource; two jobs for the same resource never run at once. Jobs for different resources run in parallel (default 8).

5.  **Failure is a state.** `Failed` moves the resource to *Error* with the reason and next step, and releases allocations it no longer needs (VM-06).

6.  **Persist after every step, resume from persisted state.** Each step is committed in one transaction: the step row, the resource's phase and conditions, and whatever ends the run (the operation's final status, or the next wait job). A run keeps nothing in memory that a re-run cannot read back. After a crash the next worker loads the resource and its open operation, and carries on at the next `seq`; a run that already ended in *Error* is reported again, not repeated. A job that cannot finish (retries spent, or its worker kept dying and the reaper dead-lettered it) fails its operation and moves the resource to *Error* in the same transaction that deletes the job. Workers renew their lease while a job runs and reap expired ones, so a dead worker's job comes back within one lease (60 s).

7.  **A wait is one step.** A `Wait` for the same reason as the operation's last step updates that step (its end time and a repeat count) instead of adding a row, so a long wait, such as a cluster without quorum, does not grow the operation.

### Things that need a single lane

|                  |                                                                                                                                                                                                                                                   |
|:-----------------|:--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Shared thing     | How the engine handles it                                                                                                                                                                                                                         |
| SDN apply        | Proxmox applies SDN for the whole cluster at once (`PUT /cluster/sdn`). Zone/VNet/subnet edits are staged by their providers; one *SDN applier* batches them (debounce 3 s) and applies once. Providers take a ticket after staging and wait until the applier's `applied_seq` reaches it (`sdn_apply` table). **AD-05** |
| Cluster quorum   | The *cluster gate* polls `/cluster/status`. Not quorate $\Rightarrow$ every mutating job returns `Wait("cluster is read-only")`; the dashboard shows a banner; nothing fails (NFR-06).                                                            |
| Host capacity    | Placement and live resize take a row lock on the host’s capacity row only for the check-and-reserve, then release it.                                                                                                                             |
| Proxmox VM locks | A busy VM (`lock: clone/backup`) gives `Wait`, not an error.                                                                                                                                                                                      |

### Deleting

Delete sets `deleting_at`. The engine deletes *children first* (owner tree, ARC-08), then calls the provider’s `delete`, then frees allocations and removes the row. Deleting a project ends the same way: once its resources are gone, the finalize job removes the project row, so the name can be used again; operations and audit records keep the project ID. Data volumes are detached and kept unless the user ticked them (STO-04). A VPC is deleted last: VMs → routes and tunnel → gateway → subnets → zone → one SDN apply.

### Drift

Every 60 s the drift loop lists the `nephos` pool and the Nephos SDN zones and compares them with the database:

- **Known object, changed outside** (e.g. memory edited in Proxmox) — reconcile back to spec, and log it.

- **Known object, gone** — resource to *Error: missing in Proxmox*; nothing is recreated silently.

- **Unknown object with the Nephos tag** — listed for an admin as *orphan*; never deleted automatically.

## Data plane: what a Nephos object becomes

|                   |                                                                                                                                                                                                                                                       |                        |
|:------------------|:------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|:-----------------------|
| Nephos object     | Becomes                                                                                                                                                                                                                                               | Done by                |
| VPC               | SDN `evpn` zone (own VRF VXLAN ID), exit nodes node-1/node-2; gateway LXC; Cloudflare tunnel; firewall defaults                                                                                                                                     | Proxmox API, agent, CF |
| Subnet            | SDN VNet (VNI, 8-char ID) + subnet `172.16.n.0/24`, gateway `.1` (anycast on every host)                                                                                                                                                              | Proxmox API            |
| Virtual Machine   | full clone from the host’s cached template, or from the NAS template, onto the host’s local storage (`local-lvm`); ID 10000+, CPU type `x86-64-v3` (or host CPU, VM-11), pool `nephos`, tags; NIC on the subnet VNet; cloud-init snippet; serial port | Proxmox API            |
| VM address        | DHCP reservation (MAC → IP) on the VPC gateway’s `dnsmasq` **AD-06**                                                                                                                                                                      | agent                  |
| Pseudo-public IP  | VRRP address on the active exit node’s `vmbr0.40`; nftables 1:1 NAT into the VPC’s VRF; hairpin for traffic from any VPC (IP-07)                                                                                                                      | agent                  |
| VPC egress        | per-VRF default route out `vmbr0.98`, SNAT; `vpc_guard` drops private ranges except the pseudo-public pool, which is hairpinned                                                                                                                       | agent                  |
| VPC firewall      | VNet firewall (forward chain): allow inside, deny inbound                                                                                                                                                                                             | Proxmox API            |
| Security group    | cluster security group `ng<short-id>`, referenced in the VM’s firewall rules                                                                                                                                                                          | Proxmox API            |
| Volume            | disk on the host’s local storage (`local-lvm`, by storage class), attached as `scsiN` with serial `nephos-vol-<id>`                                                                                                                                   | Proxmox API            |
| Public route      | ingress rule on the VPC’s remote-managed tunnel + proxied CNAME                                                                                                                                                                                       | Cloudflare API         |
| Tailscale machine | one-time key → cloud-init or guest-agent `exec`                                                                                                                                                                                           | TS API, Proxmox        |
| Tailscale network | `tailscale set –advertise-routes` on the gateway                                                                                                                                                                                                      | TS API, agent          |
| Snapshot / backup | Proxmox snapshot; vzdump to backup storage; pool job weekly, keep 2                                                                                                                                                                                   | Proxmox API            |

### Paths through an exit node

### Why addresses come from the gateway

**AD-06** Static addresses in cloud-init only work for images that have cloud-init, so adopted VMs (UC-19) and *Basic* images (IMG-09) would need another method. Instead, the gateway’s `dnsmasq` serves DHCP with reservations only (no dynamic range, lease 7 days, MTU 1450 by option 26, **AD-12**) and DNS for `<name>.<vpc>.internal` (ARC-09). Every VM gets its address the same way. The gateway holds no state and is rebuilt from the database (NET-11); if it is down, VMs keep their leases for days (NFR-01).

## The host agent (`nephos-node`)

**AD-03** The Proxmox API covers VMs, SDN, firewall and backups, but not: nftables NAT, VRF egress routes, keepalived, or running commands in an LXC. Instead of giving the panel root SSH keys, each host runs a small agent.

- **Enrolment**: an admin runs `nephos-node join <token>` once; the agent gets a client certificate signed by the panel’s own CA. The token is single-use, 15 minutes.

- **Scope**: desired state only, never arbitrary commands. The config lists NAT pairs, VRF egress, VRRP addresses and per-gateway files; the agent turns them into commands itself.

- **Facts back**: applied version, keepalived state (MASTER/BACKUP), ARP-probe results for IP-06, gateway health.

- **Both exit nodes get the same NAT rules**; only the VRRP master holds the addresses, so takeover is just keepalived moving them.

## Key flows

### Create a Virtual Machine

### Other flows in short

|                          |                                                                                                                                                                                                                                     |
|:-------------------------|:------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Flow                     | Steps                                                                                                                                                                                                                               |
| Create project           | project + Owner membership → default VPC (auto name) → first /24 → zone, VNet, subnet staged → one SDN apply → gateway LXC → tunnel created (no routes yet) |
| Attach pseudo-public IP  | insert into `pseudo_public_ips` → ARP probe by agent (IP-06) → NAT pair, hairpin rule for all VPCs and VRRP address in both exit nodes’ NodeConfig → *Ready* when the master reports it         |
| Make public              | route row → Cloudflare: update tunnel ingress (remote-managed) + proxied CNAME `<app>-<project>.<apps-domain>`; nothing restarts in the VPC **AD-07**                                                                   |
| Add network to Tailscale | TS API: one-time key, tag `tag:nephos` → agent: `tailscale up` in the gateway with all the VPC’s /24s → routes auto-approved; adding a subnet re-renders the list                                           |
| Live resize              | capacity check + reserve → Proxmox hotplug (`vcpus`, memory) → guest agent confirms; shrink is marked *needs restart* (VM-05)                                                                               |
| Console                  | API checks role → asks Proxmox for a `termproxy`/`vncproxy` ticket → browser opens `wss://cloud.example.com/console/<id>` → panel relays bytes; the browser never sees Proxmox (VM-07)           |
| Adopt VM                 | backup or full clone to next VMID → tag, pool → NIC to subnet VNet, MAC kept → reservation → wait for confirm → old VM stopped and deleted                              |
| Cluster loses quorum     | gate flips → banner → jobs *waiting* → quorum back → jobs resume in order                                                                                                           |

## Security

|                            |                                                      |                       |
|:---------------------------|:-----------------------------------------------------|:----------------------|
| Secret                     | Scope                                                | Kept as               |
| Proxmox token              | `nephos@pve!panel`, pool + SDN + backup storage only | encrypted in DB       |
| Cloudflare token           | tunnels + DNS edit on the apps zone                  | encrypted in DB       |
| Tailscale OAuth            | keys + devices, `tag:nephos` only                    | encrypted in DB       |
| OIDC client secrets        | one per provider                                     | encrypted in DB       |
| Agent client certs         | one host each; panel CA                              | host disk; revocable  |
| User passwords             | —                                                    | argon2id hash         |
| Generated SSH private keys | shown once                                           | never stored (KEY-02) |

- **Encryption at rest** (NFR-02): XChaCha20-Poly1305 per secret with a data key; the master key is a file (`/etc/nephos/master.key`) outside the database and outside its backups.

- **Sessions**: random 256-bit IDs stored hashed; cookie `__Host-nephos`, `Secure`, `HttpOnly`, `SameSite=Strict` (EP-08); OIDC with PKCE and `nonce`.

- **Authorization** in one place: every route declares `project role >= X`; the store adds `project_id` to every query, so a missing check returns nothing rather than someone else’s data.

- **Guard layer** in `pve-client`: mutating calls on a VM require tag, pool and ID range, checked against a fresh read — a second check behind the pool-scoped token (ISO-01/02). One documented exception: `finish_untagged_create` tags a VM that `create_vm` just made (pool-scoped tokens cannot set tags at create). It needs ID range, pool membership, no tags, and a create token in the VM description that matches the caller's database; any mismatch changes nothing (`docs/dev-decisions.md`, 2026-12-08).

- **Audit** (NFR-04): one row per operation and per admin change, written in the same transaction.

## Deployment

### What happens when something fails

|                  |                                                                                                                                                              |
|:-----------------|:-------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Failure          | Effect                                                                                                                                                       |
| Panel VM down    | No dashboard, no changes. VMs, NAT, egress, tunnels, tailnet keep working (NFR-01). Jobs resume when it is back.                                             |
| node-1 down     | Panel down (it lives there); node-2 takes the pseudo-public addresses within 10–30 s; VMs on node-1 are down. Cluster loses quorum (no QDevice yet, R-03). |
| node-2 down     | VMs on node-2 down; panel works but is read-only for changes until quorum returns (NFR-06).                                                                 |
| Gateway LXC down | No new DHCP leases, tunnel and tailnet routes for that VPC stop; Nephos rebuilds it on any host. Existing leases keep working.                               |
| PostgreSQL lost  | Restore last hourly dump; drift loop re-reads Proxmox; anything created in the last hour shows up as *orphan* for an admin.                                  |
| Agent down       | Last applied config stays in force; panel marks the host *config stale*.                                                                                     |

## Scaling out

### More disks in a node

Proxmox can use extra disks in two ways, and Nephos supports both:

|                                                                          |                                                                     |                                                             |
|:-------------------------------------------------------------------------|:--------------------------------------------------------------------|:------------------------------------------------------------|
| Layout                                                                   | Good for                                                            | Watch out                                                   |
| One storage per disk (an LVM-thin or ZFS pool each)                      | mixing speeds (NVMe vs. SATA); a failed disk only takes its own VMs | space is split                                              |
| One pool over several disks (more PVs in `pve`, or a ZFS mirror / RAIDZ) | one large pool; with a mirror, a disk can die without data loss     | pooling without a mirror loses the whole pool with one disk |

**AD-13** Each Proxmox storage gets a *storage class* (e.g. `fast`, `bulk`) set by an admin (STO-09). A boot disk or volume asks for a class, and the scheduler picks a host *and* a storage of that class on it. Placement also counts free space per storage: a thin pool can promise more space than it has, and a full pool gives its VMs I/O errors, so new disks are refused above 80 % use and admins are warned at 85 % (CAP-07).

### More nodes

The design is cluster-wide from the start, so a third or fourth forge needs no redesign.

|            |                                                                                                                                    |
|:-----------|:-----------------------------------------------------------------------------------------------------------------------------------|
| Area       | With more nodes                                                                                                                    |
| Joining    | install Proxmox, join the cluster, run `nephos-node join`; the scheduler starts using it with its own CPU ratio and memory reserve |
| Quorum     | three or more nodes keep quorum with one down, so the read-only mode (NFR-06) and the QDevice question go away                     |
| VPCs       | EVPN zones span every node; a compute-only node needs MGMT and the VXLAN underlay, not VLAN 40 or 98                               |
| Exit nodes | two stay enough (node-1, node-2); more can join the VRRP group later                                                             |
| Images     | templates already live on the NAS; each new node keeps its own small cache (IMG-21)                                                |
| CPU type   | VMs default to `x86-64-v3`, so they can move between different CPUs; the admin can change the default via the `compute.default_cpu_type` setting; *host CPU* VMs stay on matching hosts (VM-11)                 |

**Pressure points as it grows.**

- **Panel on one VM** — if its host is down, nothing can be changed (running VMs are fine). Next step: a PostgreSQL replica and a standby panel VM on a second node.

- **NAS** — one box holds every template and backup, and parallel clones share its link. It is the single point of failure for new creates.

- **Local disks** — moving a VM between nodes copies its disks over the network (slower, but it works).

- **Several clusters or sites** — still not a goal.

## Dashboard architecture

- **Shape**: Next.js App Router on a Node.js server (`nephos-web`); server components fetch from the API with the user’s session cookie, client components use TanStack Query; one typed client generated from the server’s OpenAPI document (`openapi-typescript`), so UI and API never drift.

- **Live**: one SSE stream per tab (`/api/events?project=…`); events invalidate queries and push operation steps. SSE over HTTP/2 through Caddy, no WebSocket except the console.

- **Service-first navigation** built from the kind registry (ARC-11): *Compute → Virtual Machines*, *Networking → VPCs*, …; a new kind adds a page, not a redesign.

- **Components**: Tailwind with Nephos tokens (IBM-style grid and type scale), own select, dialog, toast and confirm components (no native ones), System/Light/Dark theme, WCAG 2.2 checks in CI (axe).

- **Console**: xterm.js for serial, noVNC for graphical, both against the panel’s WebSocket relay.

## Image catalog pipeline

**AD-10** Images follow the requirement rule *releases + security* (IMG-02..04, IMG-18..20): Nephos pulls a new LTS / major release, or a new build only when it fixes a high or critical security issue. Two engine jobs do this; everything after the decision is the normal download and test-boot path.

    create table image_sources  (id uuid primary key, name text,
                                 kind text,             -- 'ubuntu' | 'debian' | 'rocky' | 'url'
                                 track text,            -- 'lts' | 'stable' | 'all'
                                 offered int default 3, -- R newest releases offered (IMG-02)
                                 rule text default 'releases+security', -- or 'manual'
                                 default_release text, keep_builds int default 3);
    create table image_releases (id uuid primary key, source_id uuid references image_sources,
                                 release text,          -- '26.04', '24.04', '22.04'
                                 codename text, eol_standard date, offered bool);
    create table image_builds   (id uuid primary key, release_id uuid references image_releases,
                                 serial text,           -- '20261203'
                                 reason text,           -- 'new_release' | 'security' | 'manual'
                                 fixes text[],          -- e.g. {USN-7xxx-1, CVE-2026-xxxx}
                                 test_result text, packages jsonb, pulled_at timestamptz);

- **Release tracker** reads the source’s release index and keeps the newest $R$ releases of its track (Ubuntu: LTS only, $R = 3$ $\Rightarrow$ 26.04, 24.04, 22.04; Debian: $R = 2$ $\Rightarrow$ 13, 12; Rocky Linux: $R = 2$ $\Rightarrow$ 10, 9). A new one is downloaded and tested; once *Full* it is offered, and the oldest beyond $R$ (or past standard support) is hidden from Create VM.

- **Security check** compares the current build’s package list (recorded at test boot) with the distro feed. Only if a newer upstream build fixes an issue rated high or critical that the current build still has does it download that build, with the issue IDs stored in `fixes`.

- **Where templates live**: every build once on `backup-nfs` (shared NFS, `import` + `images` content). Each forge caches only one template per distro on `local-lvm`: the latest build of its newest release (today Ubuntu 26.04 LTS, Debian 13 and Rocky Linux 10, about 2 GB each, IMG-21). A create clones from the local cache when it has the build, otherwise straight from the NAS (about 20–30 s more on 1 GbE).

- **Trimming** keeps the last $N$ builds per release on the NAS (default 3) and removes older ones no VM still needs. A host replaces its cached template as soon as a newer build or release is published.

- **Manual rule**: neither job downloads; “Check now” shows what would be pulled and “Pull this build” pulls it with reason `manual`.

## Time, time zones and timings

### UTC inside, local time at the edge

**AD-11** Every timestamp is UTC from the database to the API; only the dashboard turns it into local time.

- **Default zone**: `NEPHOS_DEFAULT_TZ` (IANA name, default `Asia/Bangkok`), validated at start; served to the dashboard by `GET /api/config`. `users.timezone` (nullable) overrides it per user.

- **Schedules** are stored as a calendar rule plus a zone name (e.g. `sun 03:00 Asia/Bangkok`). Proxmox runs backup jobs in the *host’s* local time, so the backup adapter reads the host zone (`/nodes/{node}/time`) and converts when it writes the job.

- **Logs and audit** are UTC; CSV exports carry UTC plus a column in the viewer’s zone.

- **Relative times** (“2 h ago”) are computed in the browser; the exact time sits in the tooltip and in `<time datetime>` for screen readers.

### Provisioning time is recorded

Each operation step already has a start and an end, so recording timings takes one table. It answers “how long will this take?” now and “what got slower?” later (MON-08..10).

    create table operation_steps (
      operation_id uuid references operations, seq smallint,
      name text,                                       -- 'clone', 'boot', 'addons', ...
      started_at timestamptz, finished_at timestamptz, outcome text, detail jsonb,
      primary key (operation_id, seq));
    -- operations also keeps: image_build_id, shape, host, addons (sorted list), golden bool

    create view provisioning_times as
      select o.image_build_id, o.host, o.addons, s.name as step,
             extract(epoch from s.finished_at - s.started_at) as seconds, o.created_at
      from operations o join operation_steps s on s.operation_id = o.id
      where o.action = 'create' and s.outcome = 'ok';

- **Estimate**: median total of the last 20 successful creates with the same image release and add-on set (any host); shown as “usually about 1:30” next to the live elapsed time. No estimate until there are 5 samples.

- **Admin view**: median and 95th percentile per image, host and step over 30 days, with CSV export — the check for VM-04 (< 2 min).

- **Also on `/metrics`** as a histogram `nephos_operation_step_seconds{action,step,host}` for anyone running Prometheus.

## Configuration

The environment holds only what Nephos needs to start. Everything an admin changes later lives in the database and is edited in the dashboard (ARC-05).

|                        |                          |                                                            |
|:-----------------------|:-------------------------|:-----------------------------------------------------------|
| **Variable**           | **Default**              | **Meaning**                                                |
| NEPHOS_DATABASE_URL    | —                        | PostgreSQL connection                                      |
| NEPHOS_PUBLIC_URL      | —                        | e.g. `https://cloud.example.com`; cookies, OIDC redirects   |
| NEPHOS_LISTEN          | `0.0.0.0:8080`           | behind Caddy                                               |
| NEPHOS_AGENT_LISTEN    | `0.0.0.0:8443`           | mutual-TLS agent listener                                  |
| NEPHOS_AGENT_URL       | `https://<host of NEPHOS_PUBLIC_URL>:8443` | URL agents use after enrolment (mutual TLS) |
| NEPHOS_MASTER_KEY_FILE | `/etc/nephos/master.key` | secret encryption key (NFR-02)                             |
| NEPHOS_DEFAULT_TZ      | `Asia/Bangkok`           | display zone for users without their own (UX-09)           |
| NEPHOS_WORKERS         | `8`                      | parallel jobs                                              |
| NEPHOS_ROLE            | `all`                    | `all`, `api` or `worker` (AD-01)                           |
| NEPHOS_API_URL         | `http://nephos:8080`     | where `nephos-web` calls the API (internal network)        |
| NEPHOS_BOOTSTRAP_ADMIN | —                        | first admin username; password printed once on first start |
| NEPHOS_CLOUDFLARE_API_BASE | —                     | override the Cloudflare API base URL (tests use a fake server; default: the public Cloudflare API) |
| NEPHOS_TAILSCALE_API_BASE  | —                     | override the Tailscale API base URL (tests use a fake server; default: the public Tailscale API) |
| NEPHOS_TESTBOOT_BOOT_DEADLINE_SECS | `60`          | image test boot: wait for the VM to read `running`; whole seconds, 1 to 3600; set for hosts without KVM |
| NEPHOS_TESTBOOT_AGENT_DEADLINE_SECS | `60`         | image test boot: wait for the guest agent to answer; same rules |
| NEPHOS_TESTBOOT_CLOUDINIT_DEADLINE_SECS | `90`     | image test boot: wait for `cloud-init status` to report `done`; same rules |
| NEPHOS_EVPN_CONTROLLER | `evpn-controller-1`      | name of the cluster's pre-created Proxmox EVPN controller that every VPC zone references; 1 to 64 letters, digits, `-`, `_` or `.`; an empty or invalid value stops the worker at start-up |

Proxmox, Cloudflare, Tailscale, OIDC providers, IP pools, VPC range, image sources and host ratios are entered in *Administration* on first run and stored (secrets encrypted).

## Watching Nephos itself

- **Logs**: structured JSON (`tracing`), UTC, one span per request and per job with the operation ID, so one ID finds everything that happened.

- **Metrics** on `/metrics`: queue depth, job durations and failures by kind, reconcile errors, drift findings, agent config lag, Proxmox API latency.

- **Health**: `/healthz` (process up) and `/readyz` (database, Proxmox, cluster quorum); shown on the admin overview.

## Testing

|                |                                                                                                                         |
|:---------------|:------------------------------------------------------------------------------------------------------------------------|
| Level          | What                                                                                                                    |
| Unit           | providers against a fake `pve-client`: every step run twice gives the same result (ARC-03); IPAM races with two writers |
| Contract       | `pve-client`, `cf-client`, `ts-client` against a nested Proxmox VE 9 VM and sandbox accounts (R-06)                     |
| End to end     | Playwright on the dashboard: create project, create VM, make public, delete; axe checks for WCAG 2.2                    |
| Chaos (manual) | kill the panel mid-create, stop node-1, drop quorum: jobs resume, nothing duplicated                                   |

## Repository layout

    nephos/
      crates/
        core/
          nephos-core/  nephos-proto/
        platform/
          nephos-store/  nephos-api/  nephos-engine/  nephos-ipam/  nephos-sched/
        providers/
          nephos-prov-{vpc,subnet,vm,volume,ip,secgroup,route,tsnode,image,addon}/
        clients/
          pve-client/   cf-client/     ts-client/
        bin/
          nephos-node/  nephos/        -- the server binary: wires everything, `nephos serve`
      migrations/                     -- SQL migrations (sqlx), 0001 = database design v0.1
      web/                            -- Next.js dashboard (nephos-web, Node.js server), pnpm, Tailwind, React Aria Components
      addons/                         -- built-in toolchain manifests: go, node, python, rust, docker
      deploy/                         -- compose.yaml, Caddyfile, systemd unit for nephos-node, gateway template recipe
      docs/                           -- requirements, architecture, database, network proposal (Markdown + PDFs), UX drawio

`nephos-proto` (added 6 Dec 2026) holds the wire types between the server and `nephos-node`, so the agent protocol has one owner.

## Decisions

|        |                                                                                                                   |                                                                                                       |
|:-------|:------------------------------------------------------------------------------------------------------------------|:------------------------------------------------------------------------------------------------------|
| **ID** | Decision                                                                                                          | Why / instead of                                                                                      |
| AD-01  | One Rust binary with roles                                                                                        | simple install and ops; split by role later without code changes                                      |
| AD-02  | Next.js server for the dashboard                                                                                  | the panel may not stay private; server rendering, middleware and headers in one place; still API-only |
| AD-03  | Pull-based host agent                                                                                             | NAT, VRF, keepalived and `pct exec` are not in the Proxmox API; no root SSH keys on the panel         |
| AD-04  | PostgreSQL as queue and event bus                                                                                 | `SKIP LOCKED` + `LISTEN/NOTIFY` cover this scale; no Redis or NATS to run                             |
| AD-05  | One batched SDN applier                                                                                           | Proxmox applies SDN cluster-wide; parallel applies would race                                         |
| AD-06  | VPC addresses by DHCP reservation on the gateway                                                                  | one path for cloud-init, Basic and adopted VMs                                                        |
| AD-07  | Remote-managed Cloudflare tunnels                                                                                 | routes change by API; the gateway only holds a tunnel token                                           |
| AD-08  | Golden images built by Nephos itself (create VM → add-ons → clean → template) | reuses the normal VM pipeline and test boot; no Packer to install (ADD-07, v0.3)                      |
| AD-09  | UUIDv7 everywhere, readable names separate                                                                        | sortable IDs; Proxmox gets short derived IDs (VNet ≤ 8 chars, NET-08)                            |
| AD-10  | Release tracker + security check as engine jobs                                                                   | pulls only new LTS / major releases and high/critical security builds (IMG-02..04)                    |
| AD-11  | UTC everywhere, local time only in the dashboard                                                                  | one rule for storage, API and logs; zone from profile or `NEPHOS_DEFAULT_TZ`                          |
| AD-12  | VPC VMs use MTU 1450, set by the gateway’s DHCP                                                                   | room for VXLAN’s 50 bytes without touching switch or host MTU                                         |
| AD-13  | Storage classes and per-storage disk capacity in placement                                                        | several disks per node; thin pools never run full (STO-09, CAP-07)                                    |
| AD-14 | Rust for the server and the host agent | resource efficiency: Nephos is built primarily for home labs, where every megabyte must justify its existence; one small native binary per role, no garbage collector |
| AD-15 | Updates: updater service in the Compose stack, agent binary served by the panel, minisign signatures | one click for home labs without giving the panel container the Docker socket; hosts need no internet; a tampered release is refused (UPD-02..06) |

## Risks and spikes

Prove these by hand before code depends on them (matches rollout step 5 of the network proposal).

|        |                                                |                                                                                                                                |
|:-------|:-----------------------------------------------|:-------------------------------------------------------------------------------------------------------------------------------|
| **ID** | Risk                                           | Spike / mitigation                                                                                                             |
| R-01   | 1:1 NAT across a VRF boundary on the exit node | build one test VPC by hand: DNAT from `vmbr0.40` into the VRF and back, with conntrack zones; measure failover with keepalived |
| R-02   | SDN apply reloads networking on every host     | time an apply with running VMs; confirm no traffic drop on existing VNets                                                      |
| R-03   | Two-node cluster loses quorum with either node | accepted for now: Nephos waits while read-only (NFR-06). A corosync QDevice on witness-1 is added later, when Tae wants it        |
| R-04   | VXLAN MTU                                      | decided **AD-12**: VM MTU 1450 via DHCP option 26 from the gateway; spike only checks that it works end to end                 |
| R-05   | Panel lives on node-1 only                    | accepted for now (data plane is independent); later: PostgreSQL replica on node-2                                             |
| R-06   | Proxmox API changes between majors             | all calls in `pve-client` with contract tests against a nested PVE 9 VM in CI                                                  |

