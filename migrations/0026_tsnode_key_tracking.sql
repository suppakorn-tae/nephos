-- Distinguish node-scoped enrollment keys from legacy untracked keys.
alter table tailscale_nodes add column node_scoped_key boolean not null default false,
  add column key_reserved_at timestamptz;
