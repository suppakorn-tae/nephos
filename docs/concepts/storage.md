<!-- Explains how Nephos models disks, snapshots, and backups. -->
# Storage

!!! warning "Test release"
    Nephos is a first test release: use it in a disposable lab. The full installation checklist on real hardware has not been verified end to end.

![Guest storage shows one Virtual Machine with a boot disk and an attached block volume, alongside its snapshots and guest backups. A separate control-plane backup box contains the PostgreSQL dump and keyring.](storage-model.drawio.svg)

## Boot disks and volumes

The boot disk holds the operating system and belongs to the Virtual Machine.
When you create a machine from an image, Nephos clones the image onto storage
in the requested class. A block volume is a separate
[project resource](projects.md) that you can attach as a data disk. Both kinds
of disk live on host-local Proxmox storage. Administrators assign storage
classes to those stores, and Nephos uses the requested class when placing a disk
([AD-13](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md#more-disks-in-a-node)).

A volume attaches to one Virtual Machine at a time in the same project and on
the same host. Detaching leaves the volume and its data in the project. Deleting
a Virtual Machine also keeps its data volumes by default. You can grow boot
disks and block volumes, with sizes in GiB. Moving a volume to another host for
attachment is **not available yet**.

## Snapshots

Proxmox takes a point-in-time snapshot of a Virtual Machine and its attached
volumes. You can include the running machine's memory. Take snapshots from
the Virtual Machine's detail page. Standalone volume snapshots are
**not available yet**.

- **Roll back** returns the same Virtual Machine to the snapshot, discarding
  later changes. Nephos stops the machine first if it is running.
- **Restore as new** creates a stopped, managed Virtual Machine in the same
  project and leaves the source alone. It requires a placed, image-backed
  source and a supported snapshot. A snapshot with an attached data disk
  cannot be restored as new.

## Backups

**Guest backups.** Proxmox backs up the Virtual Machine's disks to Proxmox
backup storage, on a schedule or when you choose **Back up now**. The dashboard
flags unattached volumes because no guest backup covers them
([STO-06 and STO-08](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#storage-and-backup)).
An optional per-machine schedule can run more often than the pool job, using
the same backup storage and its own retention count. You can set it through the API.
Editing per-machine schedules in the dashboard is **not available yet**.

Restoring a guest backup creates a new Virtual Machine in Proxmox and leaves
the source intact. Registering that copy as a managed project resource during
restore is **not available yet**.

**Control-plane backups.** The PostgreSQL dump saves Nephos state, including
resource records and encrypted secrets. Keep the matching keyring separately
so Nephos can read those secrets after a restore. The database backup has an
hourly objective
([NFR-03](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#quality-targets)).
See [Control-plane backup and restore](../operations/backup-restore.md) for
the recovery procedure. Guest disks recover separately through Proxmox.

## The pool backup job

A single Proxmox job targets the Nephos pool. Administrators can change its
schedule, retention, backup storage, and whether it runs. When Nephos has no
stored job settings, `GET /api/admin/backup-job` shows the defaults: weekly on
Monday at 01:00 in the Proxmox nodes' time zone, with two backups kept and
backup storage unset. Saving edits updates the existing Proxmox pool job.

See the [Storage dashboard guide](../user/storage.md) to manage volumes,
snapshots, and backups.
