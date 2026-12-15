-- Resume a saved image clone from its accepted Proxmox task after a retry.
alter table image_builds add column save_clone_upid text;
