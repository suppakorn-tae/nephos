-- Persist adoption identity, task and decision state, and reserve sources cluster-wide.
alter table adoptions
  add column source_identity text,
  add column source_task_upid text,
  add column decision text check (decision in ('confirm', 'rollback'));

drop index adoptions_source_node_source_vmid_idx;
create unique index adoptions_active_source_vmid_idx on adoptions (source_vmid)
  where status in ('copying', 'awaiting_confirm', 'failed');

alter table virtual_machines alter column image_build_id drop not null;
