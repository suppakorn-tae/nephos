-- A gateway's leg change is recorded here before Proxmox is asked to make it,
-- so a worker that dies after Proxmox accepts the change still bumps the host
-- config on the next run (NET-11, #427). Cleared with the bump.
alter table vpc_gateways add column config_bump_pending boolean not null default false;
