-- Record the exit code of a failed add-on install or verify script.
alter table vm_addons add column exit_code integer;
