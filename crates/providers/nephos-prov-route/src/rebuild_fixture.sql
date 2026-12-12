-- Two VPCs in one project, each with one Virtual Machine and endpoint.
insert into projects (name) values ('test');

insert into resources (project_id, kind, name)
select projects.id, 'vpc', names.name from projects cross join (values ('vpc1'), ('vpc2')) as names(name);

insert into vpcs (id, vrf_vni, sdn_zone)
select id, case name when 'vpc1' then 101 else 102 end, name from resources where kind = 'vpc';

insert into resources (project_id, kind, name, parent_id)
select project_id, 'subnet', 'sub' || name, id from resources where kind = 'vpc';

insert into subnets (id, vpc_id, cidr, vni, vnet_id)
select r.id, v.id,
       (case v.sdn_zone when 'vpc1' then '10.10.40.0/24' else '10.10.41.0/24' end)::cidr,
       v.vrf_vni + 100, r.name
from resources r join vpcs v on v.id = r.parent_id where r.kind = 'subnet';

insert into storage_classes (name) values ('test');
insert into image_releases (distro, release, codename, display_name, offered)
values ('ubuntu', '24.04', 'noble', 'Ubuntu 24.04', true);
insert into vmids (vmid, purpose) values (9001, 'template'), (10001, 'vm'), (10002, 'vm');
insert into image_builds (release_id, serial, reason, test_result, nas_volid, template_vmid)
select id, '1', 'manual', 'full', 'nas:import/test.qcow2', 9001 from image_releases;

insert into resources (project_id, kind, name, parent_id)
select project_id, 'vm', 'vm' || right(name, 1), id from resources where kind = 'subnet';

insert into virtual_machines (id, vmid, subnet_id, image_build_id, boot_storage_class_id,
                              vcpu, memory_mib, boot_disk_gib, mac_address, private_ip, login_user)
select r.id, case r.name when 'vm1' then 10001 else 10002 end, r.parent_id, i.id, s.id,
       2, 4096, 20, ('02:00:00:00:00:0' || right(r.name, 1))::macaddr,
       (case r.name when 'vm1' then '10.10.40.10' else '10.10.41.10' end)::inet, 'ubuntu'
from resources r cross join image_builds i cross join storage_classes s where r.kind = 'vm';

insert into endpoints (resource_id, name, port)
select id, 'http', 8080 from virtual_machines;
