-- The version the host agent last reported (UPD-01). NULL until it reports.
alter table hosts add column agent_version text;
alter table hosts add constraint hosts_agent_version_check
  check (agent_version is null or length(agent_version) between 1 and 64);
