-- Enrolled hosts advertise support in their authenticated protocol reports.
alter table hosts add column agent_vpc_firewall boolean not null default false;

-- Nephos EVPN zones have no node restriction; all enrolled nodes with
-- protocol 1.1 can receive every VPC with a subnet.
create function bump_vpc_firewall_hosts() returns void language sql as $$
    update hosts set config_version = config_version + 1
    where agent_vpc_firewall and agent_cert_fingerprint is not null;
$$;

create function bump_vpc_firewall_placement() returns trigger language plpgsql as $$
begin
    perform bump_vpc_firewall_hosts();
    return null;
end;
$$;

-- The allocation exists before SDN applies it and remains until removal.
create trigger vpc_firewall_subnet_membership
after insert or delete on subnets
for each row execute function bump_vpc_firewall_placement();

create trigger vpc_firewall_subnet_placement
after update on subnets for each row
when ((old.vpc_id, old.cidr, old.vnet_id) is distinct from (new.vpc_id, new.cidr, new.vnet_id))
execute function bump_vpc_firewall_placement();

create trigger vpc_firewall_zone_placement
after update on vpcs for each row
when (old.sdn_zone is distinct from new.sdn_zone)
execute function bump_vpc_firewall_placement();
