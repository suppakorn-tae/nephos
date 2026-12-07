-- Seed resource kinds (ARC-06). Must exist before any resources are created.
-- Ordered by service for admin UI grouping.

-- Compute
insert into resource_kinds (kind, service, display_name, owned_only, enabled)
values
    ('vm',      'Compute',       'Virtual Machines', false, true),
    ('volume',  'Storage',       'Block Volumes',    false, true),
    ('image',   'Compute',       'Images',           false, true),
    ('addon',   'Compute',       'Add-ons',          false, true),
    ('shape',   'Compute',       'Shapes',           true,  true),

-- Networking
    ('vpc',     'Networking',    'VPCs',             false, true),
    ('subnet',  'Networking',    'Subnets',          false, true),
    ('ip',      'Networking',    'Pseudo-public IPs', false, true),
    ('secgroup','Networking',    'Security Groups',  false, true),
    ('route',   'Networking',    'Public Routes',    false, true),
    ('tsnode',  'Networking',    'Tailscale Nodes',  false, true),

-- Access
    ('gateway', 'Networking',    'Gateways',         true,  true)

on conflict (kind) do update set
    service = excluded.service,
    display_name = excluded.display_name,
    owned_only = excluded.owned_only,
    enabled = excluded.enabled;
