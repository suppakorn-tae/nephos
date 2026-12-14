-- Pending vendor data remains available across worker and panel restarts.
alter table hosts add column agent_addon_snippets boolean not null default false;

create table vm_addon_snippets (
    vm_id uuid primary key references virtual_machines(id) on delete cascade,
    host_id uuid not null references hosts(id) on delete cascade,
    volid text not null,
    content text not null check (octet_length(content) <= 131072),
    checksum text not null
);
create index vm_addon_snippets_host on vm_addon_snippets (host_id, vm_id);

-- Keep the host revision and the bounded delivery batch in the same snapshot.
create function bump_addon_snippet_hosts() returns trigger language plpgsql as $$
begin
    update hosts set config_version = config_version + 1
    where id in (old.host_id, new.host_id);
    return null;
end;
$$;

create trigger vm_addon_snippet_delivery
after insert or update or delete on vm_addon_snippets
for each row execute function bump_addon_snippet_hosts();
