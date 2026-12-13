-- Pending upload bytes and their build share one transaction and lifecycle.
alter table image_builds
  add column import_upload_format text,
  add column import_upload_oid oid unique,
  add constraint image_builds_upload_source check (
    (import_upload_format is null and import_upload_oid is null)
    or (import_upload_format is not null and import_upload_format in ('qcow2', 'raw', 'ova')
        and reason = 'upload' and import_url is null and size_bytes is not null
        and (import_upload_oid is not null) = (test_result = 'pending'))
  );

create function release_image_upload() returns trigger language plpgsql as $$
begin
  if tg_op = 'DELETE' then
    if old.import_upload_oid is not null then
      perform lo_unlink(old.import_upload_oid);
    end if;
    return old;
  end if;

  if old.import_upload_oid is not null and new.test_result <> 'pending' then
    perform lo_unlink(old.import_upload_oid);
    new.import_upload_oid := null;
  end if;
  return new;
end;
$$;

create trigger release_image_upload
  before update of test_result or delete on image_builds
  for each row when (old.import_upload_oid is not null)
  execute function release_image_upload();
