-- Persist the snapshot selected for a VM restore across job retries.
alter table virtual_machines add column restore_snapshot_id uuid;
create index on virtual_machines (restore_snapshot_id) where restore_snapshot_id is not null;
