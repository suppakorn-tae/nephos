-- Keep the requested attachment independent of the observed VM and SCSI slot.
alter table volumes add column desired_vm_id uuid references virtual_machines(id) on delete set null;
create index volumes_desired_vm_id_idx on volumes (desired_vm_id);

-- Preserve attachments recorded before desired and observed state were split.
update volumes set desired_vm_id = vm_id where vm_id is not null;
