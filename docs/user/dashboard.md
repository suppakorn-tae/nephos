<!-- Guide to the console shell: sign-in, top bar, sidebar, project switcher, notifications, theme, command palette, and which pages are built. -->
# The dashboard

The dashboard is the console: one origin, one project at a time, and the
services grouped in a sidebar. Administrators also get an Administration
entry at the foot of the sidebar.

![The Nephos console: top bar, sidebar and one page area](dashboard-layout.drawio.svg)

!!! warning "Early development"
    Nephos is in early development. Several sidebar destinations are honest
    placeholders that say **This page is not built yet**; the table at the end
    of this page lists exactly which pages are built and which are not.

## Signing in

Open the panel address of your installation, for example
`https://cloud.example.com`, and sign in at `/sign-in` with a local username
and password. If the account has two-factor enabled, sign-in continues with
the TOTP step.

The first administrator is different: the server prints a one-time password
for the bootstrap account on its first start; save it from the logs and sign
in with it. See [Install Nephos](../install/README.md).

Your session is a cookie. Sign out from the user menu in the top bar.

## The shell

The top bar carries, left to right: the **project switcher**, the **command
palette**, the **theme menu**, the **notifications bell** and the **user
menu**.

The sidebar groups the pages by service. The groups are built from the
registered resource kinds, so a new kind adds a sidebar entry without a UI
change (ARC-11): **Compute** (Virtual Machines, Images, Devices),
**Storage** (Block Volumes, Snapshots, Backups), **Networking** (VPC
Networks, Subnets, Security Groups, Pseudo-public IPs, Public Endpoints,
Tailscale), then **Identity & Access** (Members & Roles), **Observability**
(Monitoring, Alerts, Activity Log) and **Project** (Quotas, Settings).
**Administration** sits at the foot and is shown only to administrators.

The first tab stop is a skip link to the page content. Press `?` for the
keyboard shortcut list, `Esc` to close a dialog and `Ctrl+]` to leave the
Virtual Machine console.

## Projects and the switcher

The console shows one project at a time. The project switcher in the top bar
is a searchable popover: pick a project and the whole console reloads around
it. The choice is remembered in a cookie for a year, so server-rendered pages
see it too; with no choice stored, the first project you can access is used.

The **Quotas** entry (`/projects`) shows the selected project's usage against
its quota.

!!! note
    Some older guides and warnings still describe the switcher as a
    placeholder. It selects real projects now; the placeholder warnings are
    being refreshed.

## Notifications and live state

The bell shows the unread count and opens a panel with your alerts (MON-05).
Open pages subscribe to a server-sent events stream (`/api/events`) so
operations and alerts update without a reload. The stream reports its state —
`connecting`, `live`, `paused` or `unauthenticated` — and reconnects with
backoff; it stays quiet when the API is down.

## Theme

The theme menu offers light, dark and system. Your choice is stored with your
user and follows you to other browsers.

## Command palette

Open the palette with `Ctrl+K` (`Cmd+K` on macOS) or its top-bar button. It
searches the sidebar pages and, for administrators, the administration pages:
Hosts, Users, Sign-in providers, Administration settings, Shapes, Add-ons,
Image sources, Updates and Provisioning statistics.

## Built and not built yet

The table lists every sidebar destination as of December 2026. Placeholder
pages render **This page is not built yet** instead of a 404.

| Area | Page | Route | Status |
| --- | --- | --- | --- |
| Sign-in | Sign in | `/sign-in` | Built |
| Compute | Virtual Machines | `/compute/virtual-machines` | Built |
| Compute | Create Virtual Machine | `/compute/virtual-machines/new` | Built |
| Compute | Machine detail and console | `/compute/virtual-machines/{id}` | Built |
| Compute | Images | `/compute/images` | Not built |
| Compute | Devices | `/compute/devices` | Not built |
| Storage | Block Volumes | `/storage/block-volumes` | Built |
| Storage | Snapshots | `/storage/snapshots` | Not built — the snapshots section lives on the machine detail page |
| Storage | Backups | `/storage/backups` | Built |
| Networking | VPC Networks | `/networking/vpc` | Built, with a detail page per VPC |
| Networking | Subnets | `/networking/subnets` | Not built — subnets are on the VPC detail page |
| Networking | Security Groups | `/networking/security-groups` | Built |
| Networking | Pseudo-public IPs | `/networking/pseudo-public-ips` | Built |
| Networking | Public Endpoints | `/networking/public-endpoints` | Built |
| Networking | Tailscale | `/networking/tailscale` | Not built — the enrolment buttons live on the machine detail page |
| Identity & Access | Members & Roles | `/members` | Built |
| Observability | Monitoring | `/monitoring` | Not built |
| Observability | Alerts | `/alerts` | Not built |
| Observability | Activity Log | `/activity` | Not built |
| Project | Dashboard home | `/` | Placeholder — the project overview is planned |
| Project | Quotas | `/projects` | Built — usage versus quota |
| Project | Settings | `/settings` | Not built |
| Profile | Profile and tokens | `/profile`, `/profile/tokens` | Built |
| Administration | Overview | `/admin` | Built |
| Administration | Hosts | `/admin/hosts` | Built |
| Administration | Users | `/admin/users` | Built |
| Administration | Sign-in providers | `/admin/sign-in` | Built |
| Administration | Administration settings | `/admin/settings` | Built |
| Administration | Shapes | `/admin/shapes` | Built |
| Administration | Add-ons | `/admin/addons` | Built |
| Administration | Image sources | `/admin/images` | Built |
| Administration | IP pools | `/admin/ip-pools` | Built |
| Administration | Connections | `/admin/connections` | Built |
| Administration | Adoptions | `/admin/adoptions` | Built |
| Administration | Drift | `/admin/drift` | Built |
| Administration | Updates | `/admin/updates` | Built |
| Administration | Provisioning statistics | `/admin/provisioning` | Built |

## Next steps

- [Your first Virtual Machine](quickstart.md)
- [Concepts](../concepts/index.md)
- [Install Nephos](../install/README.md)
- [Operator runbook](../operations/runbook.md)