-- Durable copy identity and Proxmox submission state on the destination build.
alter table image_builds add column catalog_copy jsonb;
