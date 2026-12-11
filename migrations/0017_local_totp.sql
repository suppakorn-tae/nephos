-- Optional TOTP (AUTH-05, #586): the database state for local two-factor
-- sign-in, without touching existing local or OIDC credentials. The active
-- secret's foreign key moves from "set null" to "restrict" so a secret can
-- never vanish while a user still relies on it (no accidental password-only
-- fallback); `totp_last_used_step` remembers the last accepted step so a
-- replayed window is rejected. Pending enrolment, login challenges and
-- recovery codes live in their own tables and cascade away with the user.
alter table users
  drop constraint users_totp_secret_id_fkey,
  add foreign key (totp_secret_id) references secrets(id) on delete restrict,
  add column totp_last_used_step bigint check (totp_last_used_step >= 0);
alter table users add check ((totp_secret_id is null) = (totp_last_used_step is null));
alter table sessions add column totp_verified_at timestamptz
  check (totp_verified_at is null or method = 'password');
create table totp_enrolments (
  user_id uuid primary key references users(id) on delete cascade,
  session_hash bytea not null check (length(session_hash) = 32),
  secret_id uuid not null unique references secrets(id) on delete restrict,
  expires_at timestamptz not null,
  failures smallint not null default 0 check (failures between 0 and 5)
);
create table totp_login_challenges (
  user_id uuid primary key references users(id) on delete cascade,
  token_hash bytea not null unique check (length(token_hash) = 32),
  expires_at timestamptz not null,
  failures smallint not null default 0 check (failures between 0 and 5)
);
-- The issue text wrote `length(token_hash) = 32` here, but the column of
-- this table is `code_hash`; the intended check is applied.
create table totp_recovery_codes (
  user_id uuid not null references users(id) on delete cascade,
  code_hash bytea not null check (length(code_hash) = 32),
  primary key (user_id, code_hash)
);