-- Snapshot the validated scripts and dependency order when a VM is created.
alter table vm_addons
  add column install_order integer,
  add column install_scripts jsonb,
  add check ((install_order is null) = (install_scripts is null)),
  add check (install_order > 0),
  add unique (vm_id, install_order);
