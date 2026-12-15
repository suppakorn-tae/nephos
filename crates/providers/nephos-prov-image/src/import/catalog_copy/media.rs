//! Detects external references that Proxmox leaves attached in a full clone.

use pve_client::Vm;

pub(super) fn external_media(vm: &Vm) -> bool {
    let cloud_init = format!("vm-{}-cloudinit", vm.vmid);
    vm.config.contains_key("cicustom")
        || vm.config.contains_key("hookscript")
        || vm
            .config
            .values()
            .filter_map(serde_json::Value::as_str)
            .any(|value| {
                let mut fields = value.split(',');
                let file = fields.next().unwrap_or_default();
                let volume = file.strip_prefix("file=").unwrap_or(file);
                fields.any(|field| field == "media=cdrom")
                    && volume != "none"
                    && !volume.rsplit(['/', ':']).next().is_some_and(|disk| {
                        disk.strip_prefix(&cloud_init)
                            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('.'))
                    })
            })
}
