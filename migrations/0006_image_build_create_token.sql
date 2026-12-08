-- Images: record "this build's template VM is being created" before Proxmox is asked (issue #160).
-- A pool-scoped token cannot set tags when it creates a VM, so a create is: create untagged with
-- this token in the VM description, then tag. If the process dies between the two, the token is
-- what proves the untagged VM is ours (pve-client `finish_untagged_create`).
-- template_create_token set and template_created_at null = being created.
alter table image_builds
  add column template_create_token uuid,
  add column template_created_at timestamptz;
