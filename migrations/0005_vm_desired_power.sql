-- Compute: desired power state of a VM, so start/stop/restart run as
-- idempotent reconcile operations (VM-07, ARC-03). The provider's reconcile
-- brings the observed `power_state` in line with `desired_power`.
alter table virtual_machines
  add column desired_power text not null default 'running'
  check (desired_power in ('running', 'stopped', 'restarting'));
