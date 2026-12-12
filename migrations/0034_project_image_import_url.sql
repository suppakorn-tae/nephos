-- Durable source, download target and test-boot checkpoint for project URL imports.
alter table image_builds
  add column import_url text,
  add column import_download_node text,
  add column import_download_storage text,
  add constraint image_builds_import_download_target check
    ((import_download_node is null) = (import_download_storage is null)),
  add column import_test_started_at timestamptz;
