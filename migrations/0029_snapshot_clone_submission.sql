-- Record an attempted snapshot clone even if its Proxmox reply is lost.
alter table virtual_machines
  add column restore_clone_submitted_at timestamptz,
  add column restore_clone_source_vmid integer,
  add constraint vm_restore_clone_submission check (
    (restore_clone_submitted_at is null and restore_clone_source_vmid is null)
    or (restore_snapshot_id is not null and restore_clone_submitted_at is not null
        and restore_clone_source_vmid is not null and restore_clone_source_vmid > 0)
  );
