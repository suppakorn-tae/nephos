-- Optional desired schedule and a durable reminder to clean up its Proxmox job.
alter table virtual_machines
    add column backup_schedule jsonb,
    add column backup_schedule_managed boolean not null default false,
    add constraint virtual_machines_backup_schedule_managed
        check (backup_schedule is null or backup_schedule_managed);
