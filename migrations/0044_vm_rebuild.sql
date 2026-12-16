-- Rebuild a Virtual Machine's OS disk from the newest build of its image (IMG-12).
-- The API sets rebuild_build_id and rebuild_requested_at together; the provider
-- clears rebuild_build_id when the rebuild is done and keeps its own checkpoints
-- (rebuild_old_volid, rebuild_step) while it runs.
alter table virtual_machines
  add column rebuild_build_id uuid references image_builds(id) on delete restrict,
  add column rebuild_requested_at timestamptz,
  add column rebuild_old_volid text,
  add column rebuild_step text,
  add constraint vm_rebuild_request_together check (
    (rebuild_requested_at is null) = (rebuild_build_id is null)
  );

create index on virtual_machines (rebuild_build_id) where rebuild_build_id is not null;
