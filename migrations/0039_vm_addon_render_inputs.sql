-- Snapshot the VM-wide inputs used to render the admitted add-on scripts.
alter table virtual_machines
  add column addon_install_tailscale boolean not null default false,
  add column addon_install_login_user text;

-- Earlier draft plans only recorded the Tailscale opt-in as a child created
-- in the same transaction as the VM. Later attachments have a different timestamp.
update virtual_machines m
set addon_install_login_user = m.login_user,
    addon_install_tailscale = exists (
      select 1 from tailscale_nodes t join resources child on child.id = t.id
      where t.vm_id = m.id and t.node_type = 'machine'
        and child.parent_id = m.id and child.created_at = vm.created_at
    )
from resources vm
where vm.id = m.id and exists (
  select 1 from vm_addons a where a.vm_id = m.id and a.install_order is not null
);
