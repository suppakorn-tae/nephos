-- Persist adoption identity, task and decision state, and reserve sources cluster-wide.
alter table adoptions
  add column source_identity text,
  add column source_task_upid text,
  add column decision text check (decision in ('confirm', 'rollback'));

-- The old index allowed cross-node live duplicates and any number of failures.
-- Keep the latest live row, or the latest failure if none is live.
with ranked as (
  select id, row_number() over (
    partition by source_vmid
    order by (status <> 'failed') desc, created_at desc, id desc
  ) as position
  from adoptions
  where status in ('copying', 'awaiting_confirm', 'failed')
)
update adoptions a
set status = 'rolled_back'
from ranked
where a.id = ranked.id and ranked.position > 1;

drop index adoptions_source_node_source_vmid_idx;
create unique index adoptions_active_source_vmid_idx on adoptions (source_vmid)
  where status in ('copying', 'awaiting_confirm', 'failed');

alter table virtual_machines alter column image_build_id drop not null;
