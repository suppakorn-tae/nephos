-- A gateway that moved hosts left its old container behind (NET-11, #423).
-- Both NULL, or both set until that container is removed and its VMID released.
alter table vpc_gateways add column stale_ct_vmid integer references vmids(vmid) on delete restrict;
alter table vpc_gateways add column stale_node text;
alter table vpc_gateways add constraint vpc_gateways_stale_pair_check
  check ((stale_ct_vmid is null) = (stale_node is null));
