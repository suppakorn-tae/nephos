-- Track verified releases and administrator-initiated update runs.
create table releases (
  version text primary key,
  notes text not null,
  published_at timestamptz not null,
  agent_sha256 text not null,
  agent_minisig text not null,
  agent_path text not null,
  verified_at timestamptz
);

create table update_runs (
  id uuid primary key default uuidv7(),
  target_version text not null references releases(version) on delete restrict,
  state text not null,
  steps jsonb not null,
  started_by uuid not null references users(id) on delete restrict,
  started_at timestamptz not null default now(),
  updated_at timestamptz not null default now(),
  finished_at timestamptz
);
