-- How a planned add-on reaches the guest, and where a guest-agent command that
-- did not finish can be resumed. Rows planned at VM create are delivered by
-- cloud-init (the default); the guest-agent installer only verifies those.
alter table vm_addons
  add column delivery text not null default 'cloud_init'
    check (delivery in ('cloud_init', 'agent')),
  add column agent_pid bigint,
  add column agent_stage text check (agent_stage in ('install', 'verify')),
  add check ((agent_pid is null) = (agent_stage is null));
