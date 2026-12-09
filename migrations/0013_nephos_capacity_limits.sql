-- Nephos capacity limits per host and per storage (CAP-02, CAP-08, CAP-09).
-- NULL means the default: all threads; memory minus 4 GiB; no disk limit.
alter table hosts add column cpu_thread_limit integer;
alter table hosts add constraint hosts_cpu_thread_limit_check
  check (cpu_thread_limit is null or cpu_thread_limit between 1 and cpu_threads);
alter table hosts add column memory_limit_mib integer;
alter table hosts add constraint hosts_memory_limit_check
  check (memory_limit_mib is null or memory_limit_mib between 0 and memory_mib);
alter table host_storages add column disk_limit_gib integer;
alter table host_storages add constraint host_storages_disk_limit_check
  check (disk_limit_gib is null or disk_limit_gib >= 0);