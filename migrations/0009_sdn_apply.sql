-- The batched SDN applier's state (AD-05). One row.
-- Providers stage zone/VNet/subnet edits in Proxmox, then call `request` to
-- take a ticket. The applier runs `PUT /cluster/sdn` for everything requested
-- so far and, when the task finishes, sets `applied_seq`. A provider is done
-- waiting when `applied_seq >= ticket`.
create table sdn_apply (
  id smallint not null default 1,
  requested_seq bigint not null default 0,   -- last ticket handed out
  applied_seq bigint not null default 0,     -- every ticket <= this is live
  first_pending_at timestamptz,              -- oldest request not yet applied
  last_requested_at timestamptz,             -- newest request (debounce)
  running_seq bigint,                        -- requested_seq when the running apply started
  running_upid text,                         -- its Proxmox task
  last_error text,                           -- last failed apply, cleared on success
  retry_after timestamptz,                   -- no new apply before this after a failure
  updated_at timestamptz not null default now(),
  primary key (id),
  check (id = 1),
  check ((running_seq is null) = (running_upid is null))
);
insert into sdn_apply (id) values (1);
