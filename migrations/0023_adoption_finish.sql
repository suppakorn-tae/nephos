-- Checkpoint each cutover write before submitting it to Proxmox.
alter table adoptions
  add column finalize_state text check (finalize_state in ('submitting', 'done')),
  add column source_stop_task_upid text,
  add column source_delete_task_upid text,
  add column copy_delete_task_upid text;
