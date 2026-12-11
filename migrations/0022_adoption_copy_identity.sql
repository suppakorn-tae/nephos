-- Persist the destination identity observed after a successful adoption clone.
alter table adoptions
  add column copy_smbios_uuid text,
  add column copy_vmgenid text;
