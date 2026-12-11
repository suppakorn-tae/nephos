-- Keep reservations whose gateway create outcome cannot be proven.
create table quarantined_vmids (
  vmid integer primary key references vmids(vmid) on delete restrict,
  gateway_id uuid not null,
  reason text not null,
  quarantined_at timestamptz not null default now()
);

comment on table quarantined_vmids is
  'Holds VMIDs whose create outcome cannot be proven, until an administrator clears them.';
