-- Memory given to each VPC gateway container, MiB (NET-11). NULL until the
-- container is created; host capacity sums it (CAP-02).
alter table vpc_gateways add column memory_mib integer;
alter table vpc_gateways add constraint vpc_gateways_memory_mib_check
  check (memory_mib is null or memory_mib between 64 and 65536);
