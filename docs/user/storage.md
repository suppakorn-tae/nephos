<!-- Guide to the Storage pages: Block Volumes, the Snapshots section and Backups. -->

# Storage

Manage a project's block volumes, Virtual Machine snapshots and Virtual Machine
backups. The console shows the state and asks Proxmox to perform the work.

!!! warning "Early development"
    Nephos is in early development. This page describes the Storage pages as
    shipped; features that are not in the console are marked **not available yet**.

!!! note
    This guide covers project resources only. The [control-plane backup and
    restore guide](../operations/backup-restore.md) covers the Nephos database,
    keyring and deployment configuration; it does not back up project Virtual
    Machines or block volumes.

## Block Volumes

Open **Storage** → **Block Volumes**. The page lists the selected project's
block volumes with their name, size in GiB, phase and attachment state. An
unattached volume shows **Not attached**; otherwise the row shows **Desired
attachment: <name>**. **Refresh** reloads the list.

The page offers create, attach, detach, grow and delete. It has no volume detail
page, no usage figures and no per-volume snapshot list; those are **not
available yet**. The attach, detach, grow and delete controls are enabled only
while the volume's phase is `ready`.

### Create a volume

1. Enter a **Volume name**, set **Size** in GiB (at least 1), choose a
   **Storage class**, then choose **Create volume**. The default storage class
   is preselected.

   Expected result: the volume appears in the list with its phase.

### Attach, detach and grow

1. To attach an unattached volume, choose a Virtual Machine under **Virtual
   Machine for <name>** and choose **Attach**.

   Expected result: the volume shows **Desired attachment: <name>** and the
   action changes to **Detach**.

2. To detach it, choose **Detach**.

   Expected result: the volume shows **Not attached** and remains in the project
   with its data.

3. To grow it, enter a **New size** in GiB larger than the current size and
   choose **Grow**.

   Expected result: the list shows the new size. The page does not offer
   shrinking.

### Delete a volume

1. Choose **Delete**, type the volume's name in the confirmation field, then
   choose **Delete** again.

   Expected result: the volume and its data are removed. **Delete** is offered
   only for an unattached volume whose phase is `ready`.

## Snapshots

The **Storage** → **Snapshots** sidebar entry opens a placeholder page. The
snapshot section is on each Virtual Machine's detail page, below its volumes.

The section lists the Virtual Machine's snapshots with their **Name**,
**Created**, **Description** and **Actions**. It sorts by **Created**, newest
first, by default, and shows times in your time zone. The empty state is **No
snapshots yet**.

**Roll back** changes this Virtual Machine back to the snapshot; **Restore as
new** creates a new Virtual Machine and leaves the source unchanged. Taking,
rolling back, restoring and deleting need project write access; the API refuses
Viewers. The section disables its actions while a snapshot action is running or
its outcome is unconfirmed, and while the Virtual Machine is not ready.

### Take a snapshot

1. Choose **Take snapshot**, enter a **Snapshot name** and an optional
   **Description**. Names are 2–40 characters, start with a letter, and use
   letters, digits, hyphens or underscores; the name must be free on this
   Virtual Machine. Check **Include memory (RAM)** to save the running memory
   state; the option appears only while the Virtual Machine runs.

2. Choose **Take snapshot**.

   Expected result: the section reports **Snapshot taken** and the new snapshot
   appears in the list.

### Roll back

1. On the snapshot row choose **Roll back…**, then confirm with **Roll back**.

   Expected result: the Virtual Machine returns to the snapshot and changes made
   since it are lost. If the Virtual Machine was running, Nephos stops it first
   and the result says so.

### Restore as a new Virtual Machine

1. On the snapshot row choose **Restore as new…**. Enter a **New Virtual Machine
   name** and choose **Restore**. Names are up to 63 lowercase letters, digits
   or hyphens, starting and ending with a letter or digit.

   Expected result: a new, stopped Virtual Machine appears in the same project
   and the section shows **Restored as a new Virtual Machine** with an **Open
   Virtual Machine** link. The source Virtual Machine stays unchanged.

   The API accepts the restore only when the source Virtual Machine was created
   from an image and placed on a host, and when quota and an address are
   available; it refuses other sources and snapshots it cannot reproduce.

### Delete a snapshot

1. On the snapshot row choose **Delete…**, type the snapshot's name, then
   choose **Delete snapshot**.

   Expected result: the snapshot is removed. The Virtual Machine keeps its
   current state.

!!! warning
    If a snapshot action times out or its response is lost, the section cannot
    confirm the outcome. It keeps polling the list and disables snapshot actions
    until you reload the page. Check the list before trying the action again.

## Backups

Open **Storage** → **Backups**. The page shows the project's Virtual Machines,
their backups on one Proxmox backup storage, the pool backup job for
administrators, and a warning about block volumes that no backup covers.

The page has these parts:

- **Pool backup job** — the administrator card with the job summary and **Edit
  job**. Members see a note that the schedule is set by administrators.
- **Uncovered volumes** — a warning when the project has block volumes with no
  attached Virtual Machine; see [Uncovered volumes](#uncovered-volumes).
- **Backup storage** — the Proxmox storage that holds the backup files, for
  example `backup-nfs`. The page loads backups from this storage, and the pool
  job prefills it when the job names a storage.
- **Backups table** — one row per project Virtual Machine with **Virtual
  Machine**, **Last backup**, **Size**, **Schedule** and **Actions**. The
  **Schedule** column shows the pool job's schedule for administrators; members
  see a dash.

Project owners and members can back up or restore; the API refuses Viewers.

### Back up now

1. Enter the **Backup storage** that holds the backup files. The page loads the
   backups of each Virtual Machine from that storage.

2. Choose **Back up now** on the Virtual Machine. In the dialog, check the
   **Backup storage** and choose a **Backup mode**: **Proxmox default**,
   **snapshot** (the machine keeps running), **suspend** (it is paused during
   the backup) or **stop** (it is stopped and started again). Then choose **Back
   up now**.

   Expected result: the page reports **Backup finished** and the backup is on
   the chosen storage. The list shows backups for the page's **Backup storage**.

   If Proxmox has not finished, the page reports that the backup is still
   running and closes the dialog. A failure leaves the dialog open and reports
   the error.

### Restore a backup as new

1. Choose **Restore as new…** on a Virtual Machine that has at least one backup.
   The dialog lists its backups, newest first, with the newest preselected.
   Choose the backup and choose **Restore**.

   Expected result: the page reports **Restored as a new Virtual Machine**. The
   original Virtual Machine and its backups stay unchanged.

   If Proxmox has not finished, the page reports that the restore is still
   running.

!!! warning "The restored copy is a Proxmox Virtual Machine"
    **Restore as new…** restores the backup at a fresh Proxmox ID. It does not
    add the copy as a managed Nephos Virtual Machine: the copy does not appear
    under **Virtual Machines** and is not in the project's resources. A console
    action that restores a backup as a managed Virtual Machine is **not available
    yet**. Snapshot **Restore as new** creates a managed project Virtual Machine;
    this action does not.

### Per-Virtual Machine schedules

The Virtual Machine spec accepts an optional `backup_schedule` for a more
frequent job. The console does not offer a control for it yet; set it through
the API. Send a PATCH to `/api/projects/{id}/{kind}/{resource_id}` with `kind`
set to `vm` and the Virtual Machine's id, and this body:

```json
{"spec":{"backup_schedule":{"time":"03:00","weekday":"sun","keep":2}}}
```

`time` is HH:MM in the Proxmox nodes' time zone. `weekday` is one of `mon` to
`sun`; omit it for a daily job. `keep` is the number of marked backups to keep,
at least 1. Send `null` instead of the object to turn the schedule off, which is
the default. The API returns an operation; Nephos checks schedules each minute
and reconciles the Proxmox job.

The job writes to the backup storage named by the pool job and keeps `keep`
archives marked for that Virtual Machine; manual backups are left alone. The
pool job applies its own retention separately, and the pool job must name a
backup storage. Clearing the schedule or deleting the Virtual Machine removes
the job and keeps its existing archives.

### The pool backup job

Administrators see the **Pool backup job** card at the top of the page. The job
backs up every Virtual Machine in the pool on its schedule. **Edit job** changes
the five-field cron **Schedule**, the **Keep** count (at least 1), the
**Storage** and whether the job runs. Saving applies the replacement job to
Proxmox once and stores the desired state in Nephos.

The card shows a **Default** badge when Nephos has no stored job; the defaults
are weekly on Monday at 01:00 with two backups kept. A **Paused** badge means the
job does not run. Proxmox evaluates the cron schedule in the nodes' time zone.
Nephos edits the pool job that Proxmox already has; it does not create one, and
saving is refused when Proxmox has no such job.

The same settings are available through `GET` and `PUT /api/admin/backup-job`.
Both require an administrator. `GET` returns the stored job or the defaults.
`PUT` takes `schedule`, `retention`, `storage` and `enabled`, checks the schedule
and the keep count before changing anything, applies the job to Proxmox, then
stores it. The Administration guide is **not available yet**.

## Uncovered volumes

The **Uncovered volumes** warning appears above the Backups table when the
project has block volumes that are not attached to a Virtual Machine. It lists
each volume's name and size in GiB. The warning is hidden when none are
uncovered.

A volume is covered by a backup only while a Virtual Machine is attached to it,
because Proxmox backs up a Virtual Machine's disks together. A requested
attachment that has not completed still counts as uncovered. The same list is
available from `GET /api/projects/{id}/backups/uncovered-volumes`, which reads
Nephos's records and does not ask Proxmox.

1. Open **Storage** → **Block Volumes**, attach each volume to the Virtual
   Machine that should own it, and wait for the attachment to complete. Reload
   the **Backups** page to see the updated warning.

2. Include that Virtual Machine in a backup. The pool backup job backs up every
   Virtual Machine in the pool on its schedule, a
   [per-Virtual-Machine schedule](#per-virtual-machine-schedules) adds its own
   job, or choose **Back up now** for one backup.

   Expected result: after the attachment completes and the page reloads, the
   volume is no longer listed as uncovered. The next backup of that Virtual
   Machine includes it. If you do not need a backup, accept that the volume has
   none.

## Next steps

- [The dashboard guide](dashboard.md#built-and-not-built-yet) lists the built
  and placeholder pages.
- [Your first Virtual Machine](quickstart.md)
- The storage concept guide (`concepts/storage.md`) is **not written yet**.
