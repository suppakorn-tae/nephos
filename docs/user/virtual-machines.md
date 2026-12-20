<!-- Guide to the Virtual Machines list and detail pages: status, progress, console, metrics, snapshots, Tailscale, resize and delete. -->
# Virtual Machines

**Compute** → **Virtual Machines** lists the machines in the selected project
and opens one machine's own page. The top-bar **Project** switcher sets the
project; both pages show machines from that project only.

!!! warning "Early development"
    Nephos is in early development. This guide marks anything that is not
    available yet. Use a disposable or nested environment.

## The list

Open **Compute** → **Virtual Machines** (`/compute/virtual-machines`). The
table has three columns: **Name**, **Status** and **Created**. It sorts by name
by default; select a heading to sort by another column. When the project has
machines, **Search Virtual Machines** filters the list by name. Select a row to
open the machine.

The status badge shows:

| Status | What it means |
| --- | --- |
| **Ready** | The machine is provisioned. |
| **Provisioning** | The machine is being created. |
| **Pending** | The machine is waiting to start provisioning. |
| **Updating** | A change is being applied. |
| **Failed** | The machine has a problem. Open the machine to read the reason and the next step. |
| **Deleting** | Deletion is running. |

The status updates without a reload. If no project is selected, the page asks
you to choose one in the top-bar **Project** switcher.

**Create Virtual Machine** opens the create page from the list and from the
empty state. Steps 3–6 of [Your first Virtual Machine](quickstart.md) cover the
form, image, network, login and the first **Progress** view. The sections below
cover the detail page.

## The detail page

The header shows the machine's name and status, with **← All Virtual Machines**
above it. The project comes from the top-bar **Project** switcher. A link to a
machine in another project shows **Virtual Machine not found** and asks you to
switch projects.

On this page the status includes the requested power state: a ready machine
shows **Running**, **Stopped** or **Restarting**. Other phases show
**Provisioning**, **Pending**, **Updating**, **Deleting** or **Failed**. The
list shows **Ready** for a ready machine.

### Progress

When an operation is known, **Progress** lists its steps in order. Each step
has a name, a state (waiting, in progress, done or failed) and its elapsed
time. A skipped step says **Skipped**. The bar and the **x of y** count show
how many steps have finished.

The line below the steps shows **Elapsed** while the operation runs and
**Took** after it finishes. While it runs, the page also shows a typical
duration when one is known.

These API fields are behind the view:

| Field | On the page |
| --- | --- |
| `steps` | The ordered stages, each with a name, a state and elapsed time. |
| `error_message` | The reason a failed operation shows. |
| `error_hint` | The **What to do next** line. |

If an operation or the machine fails, a panel shows the reason and, when present,
**What to do next**. The
[operator runbook](../operations/runbook.md#operation-stuck-or-retrying) covers
reading the same fields from `/api/operations/{id}`.

The page follows the newest operation for the machine, or the one you just
started, so the steps stay visible after a reload or in a new tab. If the
machine is busy but no operation is known, the page says that live steps are
not available in this view yet.

## Console

Choose **Console** in the header. The control is enabled only while the machine
is running; otherwise it is shown disabled. The console page is at
`/compute/virtual-machines/{id}/console`.

The page has **Serial** and **Graphical** tabs. Switching tabs closes the
console in the other tab. The status line reads **Connecting…**, **Connected**,
or **Disconnected** followed by the reason; when disconnected, choose
**Reconnect**.

Both tabs use the panel's `/console/{vm}` WebSocket route, with `kind=serial`
or `kind=graphical`. The browser never connects to Proxmox directly.

- **Serial** is a text terminal. **Paste** sends clipboard text; `Ctrl+]` leaves
    the terminal, `Ctrl+Shift+C` copies the selection and `Ctrl+Shift+V` pastes.
- **Graphical** is a VNC viewer. **Ctrl+Alt+Del** sends the key combination,
    **Paste text** sends clipboard text through the VNC clipboard, and
    **Fit to window** scales the display.

The serial console needs a running machine with a serial port. Both tabs need
write access; a **Viewer** is read-only and cannot open the console. If the
serial console cannot open, the page says the machine must be running, have a
serial port, and that you need write access.

The [quickstart](quickstart.md) notes that SSH needs a working guest SSH
service, login credentials, a network path and firewall rules. The browser
console is the baseline when SSH is not set up.

## Metrics

**Metrics** shows the series Proxmox reports for this machine. Choose **Hour**,
**Day**, **Week**, **Month** or **Year**; **Hour** is the default. The panel
draws four charts:

- **CPU** — CPU in use as a percentage.
- **Memory** — memory in use against the memory assigned to the machine.
- **Disk** — read and write throughput.
- **Network** — traffic in and out.

Each chart shows its latest value beside the title. Above the charts, the panel
shows when the latest sample was taken and the guest uptime. **Filesystem usage**
shows the disk in use against its assigned size, with a percentage and a bar.

When Proxmox has no samples for the chosen time frame, the panel says so; an
empty chart says **No data for this time frame.** If the series cannot be
loaded, the panel shows the reason and **Try again**.

![The Metrics section: CPU, memory, disk and network charts, the time frame picker and filesystem usage](../screenshots/vm-metrics.png)

## Snapshots and backups

The **Snapshots** section lists this machine's snapshots, newest first, with
**Name**, **Created**, **Description** and **Actions**. A snapshot covers the
machine and its attached volumes.

1. Choose **Take snapshot**. Enter a name of 2–40 characters that starts with a
    letter, followed by letters, digits, hyphens or underscores, and an optional
    description. While the machine is running, **Include memory (RAM)** also
    saves its memory state. Choose **Take snapshot**.
2. On a row, choose **Roll back…**, **Restore as new…** or **Delete…**. Roll
    back asks for confirmation and warns that changes since the snapshot are
    lost and that a running machine stops first. Restore as new asks for a new
    machine name of up to 63 lowercase letters, digits or hyphens, starting and
    ending with a letter or digit, and creates a stopped machine from the
    snapshot while the source stays unchanged. Delete asks you to type the
    snapshot name.

Expected result: The section reports the action as it runs. A restore polls
until the operation finishes and offers **Open Virtual Machine** for the new
machine.

Snapshot actions are disabled while the machine is not ready. The page has no
backup controls. Backups for the project's machines are on the **Backups** page
under **Storage**; the Storage guide that covers snapshots and backups in full
is **not available yet**.

## Tailscale

**Add this machine** in the header adds the machine to the tailnet. It is
available while the machine is ready. The text beside it shows
**Checking Tailscale…**, **Adding to Tailscale…**, **Added to Tailscale**, or a
failure reason with a **Check status** button. While an enrolment is pending,
the page checks its progress every few seconds.

**Add this network** is the same control on a VPC network's detail page. It
advertises the VPC's subnets from the gateway, so machines in every subnet are
reachable by private IP.

Tailscale is off by default for a new machine; a Tailscale option on the create
page is **not available yet**. An administrator connects the Tailscale account
in **Administration** → **Connections** first; a project can use the global
connection or its own. The
[Tailnet section](../concepts/networking.md#tailnet) describes the intended
access path: a tailnet client reaches the joined machine directly, or reaches
VPC private addresses through the gateway's advertised routes. Permit the
client and traffic in tailnet policy and the target firewall; a route alone
does not grant access.

The standalone **Tailscale** page under **Networking** is **not available yet**;
the enrolment buttons on the machine and VPC pages are the shipped controls.
Removing a machine from the tailnet on this page is **not available yet**; the
status reports **Removing Tailscale access…** when a node is already being
removed.

## Resize

Choose **Resize** in the header. The dialog shows the current size and fields
for **vCPUs**, **Memory** in MiB and **Boot disk** in GiB. The boot disk grows
only.

1. Change one or more fields. vCPUs are 1–32; memory is 256 MiB to 1 TiB in
    256 MiB steps; the boot disk is 1 GiB to 64 TiB.
2. If you shrink vCPUs or memory, the dialog says a restart is required before
    the change applies; growth applies without one. Choose **Apply**.

Expected result: The dialog closes and **Progress** shows the resize operation.
If the API refuses the size (for example, the host cannot fit the growth), the
dialog stays open with the reason so you can pick a smaller size and retry.

![The Resize dialog: current size and fields for vCPUs, memory and boot disk](../screenshots/resize-panel.png)

## Delete

1. Choose **Delete** in the header. The dialog warns: "This removes the Virtual
    Machine, its disk and its address. Anything stored only on it is lost."
2. Type the machine's name in the confirmation field and choose **Delete**. The
    **Delete** button stays disabled until the name matches.

Expected result: Deletion runs, then the page reports
**This Virtual Machine has been deleted.** The machine, its disk and its address
are removed; data stored only on it is lost. The project and its default network
remain available.

## Next steps

- [Your first Virtual Machine](quickstart.md)
- [The dashboard](dashboard.md)
- [Networking and access paths](../concepts/networking.md)
- [Operator runbook](../operations/runbook.md)
