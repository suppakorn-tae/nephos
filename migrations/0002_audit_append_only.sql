-- audit_log is append-only (NFR-04): UPDATE is refused except for the single
-- sanctioned update — the FK `actor_id -> users(id) ON DELETE SET NULL` relies
-- on an UPDATE that nulls actor_id when the actor's user row is deleted, so an
-- UPDATE that changes only actor_id (non-NULL -> NULL) is allowed; DELETE passes
-- only through the retention job, and only for rows older than
-- settings['audit.retention_months'] (design.md, "Rules outside declarative
-- constraints": audit_append_only); TRUNCATE is refused outright — row triggers
-- do not fire on TRUNCATE, so a statement-level guard is needed too. Retention
-- is off by default: while the setting is absent, JSON null, below one month,
-- or not a whole number of months, every DELETE is refused (fail closed).

create function audit_log_append_only()
returns trigger
language plpgsql
as
$$
declare
  retention jsonb;
  months int;
begin
  -- Row triggers do not fire on TRUNCATE; refuse it here, at statement level.
  if tg_op = 'TRUNCATE' then
    raise exception 'audit_log is append-only: TRUNCATE is refused (NFR-04)'
      using errcode = '42501';
  end if;

  if tg_op = 'UPDATE' then
    -- Allow only the FK's SET NULL bookkeeping: actor_id flipped to NULL and
    -- every other column bit-identical (jsonb equality is order-insensitive).
    if not (
      new.actor_id is null and old.actor_id is not null
      and to_jsonb(new) - 'actor_id' = to_jsonb(old) - 'actor_id'
    ) then
      raise exception 'audit_log is append-only: UPDATE is refused (NFR-04)'
        using errcode = '42501';
    end if;
    return new;
  end if;

  select value into retention from settings where key = 'audit.retention_months';

  if retention is null then
    raise exception
      'audit_log is append-only: DELETE is refused while retention is off (NFR-04)'
      using errcode = '42501';
  end if;

  begin
    months := (retention #>> '{}')::int;
  exception when others then
    raise exception
      'audit_log is append-only: audit.retention_months must be a whole number of months, found % (NFR-04)',
      retention
      using errcode = '42501';
  end;

  -- Fail closed: a JSON null value (or any other cast to SQL NULL) would make
  -- `months < 1` NULL and silently allow every DELETE (NFR-04).
  if months is null or months < 1 then
    raise exception
      'audit_log is append-only: DELETE is refused while retention is off (NFR-04)'
      using errcode = '42501';
  end if;

  if not old.at < now() - make_interval(months => months) then
    raise exception
      'audit_log is append-only: row % is not older than % months (NFR-04)',
      old.id, months
      using errcode = '42501';
  end if;

  return old;
end;
$$;

create trigger audit_append_only
  before update or delete on audit_log
  for each row
execute function audit_log_append_only();

create trigger audit_append_only_truncate
  before truncate on audit_log
  for each statement
execute function audit_log_append_only();
