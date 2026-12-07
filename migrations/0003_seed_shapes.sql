-- Seed the default n1 shape series with its 6 shapes (VM-02).
-- The n1 series is general-purpose, generation 1. Only default at install;
-- admins can add, edit, remove series and shapes afterwards.
-- Shape IDs are stable UUIDv7 literals (the same ids on every install);
-- future admin edits insert new rows.

-- n1 series: general purpose, gen 1
insert into shape_series (code, description, sort_order)
values ('n1', 'general purpose, gen 1', 0)
on conflict (code) do update set
    description = excluded.description,
    sort_order = excluded.sort_order;

-- n1.micro: 1 vCPU, 1 GiB
insert into shapes (id, series_code, size, vcpu, memory_mib, is_default, sort_order)
values (
    '0195f3c0-0a8e-7b3e-8c5f-0a8e7b3e8c5f'::uuid, -- stable UUIDv7 literal
    'n1', 'micro', 1, 1024, false, 0
)
on conflict (series_code, size) do update set
    vcpu = excluded.vcpu,
    memory_mib = excluded.memory_mib,
    is_default = excluded.is_default,
    sort_order = excluded.sort_order;

-- n1.xsmall: 2 vCPU, 2 GiB
insert into shapes (id, series_code, size, vcpu, memory_mib, is_default, sort_order)
values (
    '0195f3c0-0a8e-7b3e-8c5f-0a8e7b3e8c60'::uuid,
    'n1', 'xsmall', 2, 2048, false, 1
)
on conflict (series_code, size) do update set
    vcpu = excluded.vcpu,
    memory_mib = excluded.memory_mib,
    is_default = excluded.is_default,
    sort_order = excluded.sort_order;

-- n1.small: 2 vCPU, 4 GiB
insert into shapes (id, series_code, size, vcpu, memory_mib, is_default, sort_order)
values (
    '0195f3c0-0a8e-7b3e-8c5f-0a8e7b3e8c61'::uuid,
    'n1', 'small', 2, 4096, false, 2
)
on conflict (series_code, size) do update set
    vcpu = excluded.vcpu,
    memory_mib = excluded.memory_mib,
    is_default = excluded.is_default,
    sort_order = excluded.sort_order;

-- n1.medium: 4 vCPU, 8 GiB (default on Create, VM-02)
insert into shapes (id, series_code, size, vcpu, memory_mib, is_default, sort_order)
values (
    '0195f3c0-0a8e-7b3e-8c5f-0a8e7b3e8c62'::uuid,
    'n1', 'medium', 4, 8192, true, 3
)
on conflict (series_code, size) do update set
    vcpu = excluded.vcpu,
    memory_mib = excluded.memory_mib,
    is_default = excluded.is_default,
    sort_order = excluded.sort_order;

-- n1.large: 8 vCPU, 16 GiB
insert into shapes (id, series_code, size, vcpu, memory_mib, is_default, sort_order)
values (
    '0195f3c0-0a8e-7b3e-8c5f-0a8e7b3e8c63'::uuid,
    'n1', 'large', 8, 16384, false, 4
)
on conflict (series_code, size) do update set
    vcpu = excluded.vcpu,
    memory_mib = excluded.memory_mib,
    is_default = excluded.is_default,
    sort_order = excluded.sort_order;

-- n1.flex: custom sizes (CAP-03 limits); vcpu and memory_mib are NULL
insert into shapes (id, series_code, size, vcpu, memory_mib, is_default, sort_order)
values (
    '0195f3c0-0a8e-7b3e-8c5f-0a8e7b3e8c64'::uuid,
    'n1', 'flex', null, null, false, 5
)
on conflict (series_code, size) do update set
    vcpu = excluded.vcpu,
    memory_mib = excluded.memory_mib,
    is_default = excluded.is_default,
    sort_order = excluded.sort_order;
