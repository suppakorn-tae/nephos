//! Verify the adoption copy and prepare its network without touching the source.

use super::*;
use crate::VmConfigUpdate;

type Config = BTreeMap<String, Value>;

/// The destination network and display name reserved by the provider.
#[derive(Debug)]
pub struct AdoptionNetwork<'a> {
    pub name: &'a str,
    pub vnet: &'a str,
    pub mac: &'a str,
}

impl PveClient {
    pub(super) async fn read_copy_configuration(
        &self,
        req: &AdoptionCloneRequest,
        upid: &Upid,
    ) -> Result<(Vm, AdoptionCopyIdentity)> {
        let vmid = req.new_vmid;
        self.guard().check_vmid(vmid)?;
        let refuse = |why: &str| refuse_copy(vmid, why);
        if !SOURCE_VMIDS.contains(&vmid)
            || req.source_vmid == vmid
            || req.adoption_id.is_nil()
            || !valid_name(&req.name)
        {
            return Err(refuse("invalid destination identity"));
        }
        let parts: Vec<_> = upid.as_str().split(':').collect();
        if parts.get(5) != Some(&"qmclone")
            || parts.get(6) != Some(&req.source_vmid.to_string().as_str())
        {
            return Err(refuse("task is not a clone of the source"));
        }
        let task = self.task_status(upid).await?;
        if task.status != "stopped" || task.exitstatus.as_deref() != Some("OK") {
            return Err(refuse("clone task did not finish successfully"));
        }
        let node = super::retire::retirement_node(&self.pool().await?, vmid)?.to_owned();
        let config: BTreeMap<String, Value> = self
            .get(
                &["nodes", &node, "qemu", &vmid.to_string(), "config"],
                &[("current", "1".into())],
            )
            .await?;
        let text = |key: &str| config.get(key).and_then(Value::as_str).unwrap_or("");
        let digest = text("digest");
        if digest.len() != 40
            || !digest.bytes().all(|b| b.is_ascii_hexdigit())
            || config.contains_key("lock")
        {
            return Err(refuse(
                "destination digest is missing or destination is locked",
            ));
        }
        let identity = AdoptionCopyIdentity {
            smbios_uuid: smbios_uuid(text("smbios1"))
                .ok_or_else(|| refuse("destination SMBIOS UUID is missing or invalid"))?,
            vmgenid: uuid::Uuid::parse_str(text("vmgenid"))
                .ok()
                .filter(|id| !id.is_nil())
                .ok_or_else(|| refuse("destination vmgenid is missing or invalid"))?,
        };
        let vm = Vm {
            vmid,
            node,
            tags: text("tags").to_owned(),
            config,
        };
        Ok((vm, identity))
    }

    /// Check that the reviewed source has devices supported by full clone.
    pub async fn check_adoption_devices(&self, req: &AdoptionCloneRequest) -> Result<()> {
        self.adoption_devices(req).await?;
        Ok(())
    }

    async fn adoption_devices(&self, req: &AdoptionCloneRequest) -> Result<Config> {
        let vmid = req.source_vmid;
        if !SOURCE_VMIDS.contains(&vmid) || vmid == req.new_vmid {
            return Err(refuse_copy(vmid, "invalid source VMID"));
        }
        let node = super::retire::retirement_node(&self.pool().await?, vmid)?.to_owned();
        let config: Config = self
            .get(
                &["nodes", &node, "qemu", &vmid.to_string(), "config"],
                &[("current", "1".into())],
            )
            .await?;
        let refuse = |why| refuse_copy(vmid, why);
        if source_identity(text(&config, "smbios1"), text(&config, "digest")).as_ref()
            != Some(&req.source_identity)
            || self
                .guard()
                .has_tag(text(&config, "tags").unwrap_or_default())
            || config.contains_key("lock")
        {
            return Err(refuse("source identity or configuration changed"));
        }
        let autoboot = config
            .get("onboot")
            .is_some_and(|value| value.as_u64() != Some(0) && value.as_bool() != Some(false));
        if autoboot
            || config.keys().any(|key| {
                matches!(
                    key.as_str(),
                    "args" | "hookscript" | "cicustom" | "ivshmem" | "vmstate"
                ) || ["hostpci", "usb", "virtiofs", "unused"]
                    .iter()
                    .any(|prefix| numbered_slot(key, prefix))
                    || (["serial", "parallel"]
                        .iter()
                        .any(|prefix| numbered_slot(key, prefix))
                        && text(&config, key) != Some("socket"))
            })
        {
            return Err(refuse(
                "source has unsupported host devices, custom configuration or automatic boot",
            ));
        }
        if !config.contains_key("net0") {
            return Err(refuse("source has no primary NIC"));
        }
        for (slot, value) in &config {
            if numbered_slot(slot, "net") {
                nic(value.as_str().unwrap_or_default(), None, None)
                    .ok_or_else(|| refuse("source has an unsupported NIC"))?;
            } else if disk_slot(slot)
                && !value.as_str().is_some_and(|disk| {
                    disk.starts_with("none,media=cdrom")
                        || disk.split(',').next().is_some_and(|vol| {
                            vol.split_once(':').is_some_and(|(store, file)| {
                                valid_name(store) && !file.is_empty() && !file.starts_with('/')
                            })
                        })
                })
            {
                return Err(refuse("source disk is not a managed storage volume"));
            }
        }
        Ok(config)
    }

    pub(super) async fn prepare_copy(
        &self,
        req: &AdoptionCloneRequest,
        upid: &Upid,
        identity: &AdoptionCopyIdentity,
        network: &AdoptionNetwork<'_>,
        apply: bool,
    ) -> Result<bool> {
        let refuse = |why| refuse_copy(req.new_vmid, why);
        self.guard().check_vmid(req.new_vmid)?;
        if req.source_vmid == req.new_vmid
            || !SOURCE_VMIDS.contains(&req.new_vmid)
            || !valid_name(network.name)
            || network.vnet.len() > 8
            || !network.vnet.starts_with(|c: char| c.is_ascii_lowercase())
            || !network
                .vnet
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            || !valid_mac(network.mac)
        {
            return Err(refuse("invalid destination VM or network settings"));
        }
        let source = self.adoption_devices(req).await?;
        let (vm, current) = self.read_copy_configuration(req, upid).await?;
        if &current != identity {
            return Err(refuse("destination identifiers changed"));
        }
        let marker = format!("nephos-adoption:{}", req.adoption_id);
        let marked = match vm.config.get("description") {
            Some(Value::String(description)) if description == &marker => {
                if !matches!(text(&vm.config, "name"), Some(name) if name == req.name || name == network.name)
                {
                    return Err(refuse("destination name does not match"));
                }
                true
            }
            description
                if description.is_none_or(|value| value.as_str() == Some(""))
                    && self.guard().has_tag(&vm.tags) =>
            {
                false
            }
            _ => return Err(refuse("destination marker does not match")),
        };
        let status = self.guest_status(GuestKind::Vm, &vm.node, vm.vmid).await?;
        if status.lock.is_some()
            || !matches!(
                (status.status.as_str(), status.qmpstatus.as_deref()),
                ("stopped", None | Some("stopped"))
            )
        {
            return Err(refuse("destination is locked or not stopped"));
        }
        let mut update = VmConfigUpdate::new();
        let mut changed = false;
        let source_devices = source.keys().filter(|key| device_slot(key));
        if !source_devices
            .clone()
            .eq(vm.config.keys().filter(|key| device_slot(key)))
        {
            return Err(refuse("copy device slots differ from source"));
        }
        for slot in source_devices {
            let original = text(&source, slot).ok_or_else(|| refuse("invalid source device"))?;
            let copied = text(&vm.config, slot).ok_or_else(|| refuse("invalid copy device"))?;
            if numbered_slot(slot, "net") {
                let destination = (slot == "net0").then_some(network);
                let model = original
                    .split_once('=')
                    .map(|(model, _)| model)
                    .ok_or_else(|| refuse("invalid source NIC"))?;
                let copied_parts = properties(copied).ok_or_else(|| refuse("invalid copy NIC"))?;
                let copy_mac = copied_parts
                    .get(model)
                    .copied()
                    .filter(|mac| valid_mac(mac))
                    .ok_or_else(|| refuse("copy NIC model or MAC is invalid"))?;
                let wanted = nic(original, destination, Some(copy_mac))
                    .ok_or_else(|| refuse("unsupported NIC"))?;
                let wanted_parts =
                    properties(&wanted).ok_or_else(|| refuse("invalid destination NIC"))?;
                if copied_parts != wanted_parts {
                    if !nic_options_match(original, copied) {
                        return Err(refuse("copy NIC settings differ from source"));
                    }
                    update = update.set(slot, wanted);
                    changed = true;
                }
            } else if disk_slot(slot) {
                if !disk_matches(original, copied, req.new_vmid) {
                    return Err(refuse("copy disk differs from source"));
                }
            } else if original != copied {
                return Err(refuse("copy device differs from source"));
            }
        }
        let cloud_init = source.keys().filter(|key| disk_slot(key)).any(|slot| {
            text(&source, slot)
                .is_some_and(|disk| cloud_init_volume(disk.split(',').next().unwrap_or("")))
        });
        for slot in vm
            .config
            .keys()
            .filter(|key| numbered_slot(key, "ipconfig"))
        {
            if !cloud_init || slot != "ipconfig0" {
                update = update.delete(slot);
                changed = true;
            }
        }
        if cloud_init && text(&vm.config, "ipconfig0") != Some("ip=dhcp") {
            update = update.set("ipconfig0", "ip=dhcp");
            changed = true;
        }
        if text(&vm.config, "name") != Some(network.name) {
            update = update.set("name", network.name);
            changed = true;
        }
        if !changed {
            return Ok(marked);
        }
        if !marked || !apply {
            return Err(refuse("prepared destination settings do not match"));
        }
        self.put_config(&vm, &update).await?;
        Ok(true)
    }
}

fn text<'a>(config: &'a Config, key: &str) -> Option<&'a str> {
    config.get(key).and_then(Value::as_str)
}

fn disk_slot(key: &str) -> bool {
    ["ide", "sata", "scsi", "virtio", "efidisk", "tpmstate"]
        .iter()
        .any(|prefix| numbered_slot(key, prefix))
}

fn device_slot(key: &str) -> bool {
    disk_slot(key)
        || [
            "net", "serial", "parallel", "rng", "audio", "usb", "hostpci", "virtiofs", "unused",
        ]
        .iter()
        .any(|prefix| numbered_slot(key, prefix))
}

fn disk_matches(source: &str, copy: &str, vmid: u32) -> bool {
    let mut source = source.split(',');
    let mut copy = copy.split(',');
    let (Some(src), Some(dst)) = (source.next(), copy.next()) else {
        return false;
    };
    let options: std::collections::BTreeSet<_> = source.collect();
    if options != copy.collect() {
        return false;
    }
    if options.contains("media=cdrom") && !cloud_init_volume(src) {
        return src == dst;
    }
    let (Some((src_store, _)), Some((dst_store, file))) =
        (src.split_once(':'), dst.split_once(':'))
    else {
        return false;
    };
    src != dst
        && src_store == dst_store
        && file
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with(&format!("vm-{vmid}-")))
}

fn cloud_init_volume(volume: &str) -> bool {
    let (stem, _) = volume.rsplit_once('.').unwrap_or((volume, ""));
    stem.ends_with("-cloudinit")
}

fn valid_mac(mac: &str) -> bool {
    mac.split(':').count() == 6
        && mac
            .split(':')
            .all(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn properties(value: &str) -> Option<BTreeMap<&str, &str>> {
    let mut result = BTreeMap::new();
    for option in value.split(',') {
        let (key, value) = option.split_once('=')?;
        if result.insert(key, value).is_some() {
            return None;
        }
    }
    Some(result)
}

const NETWORK_KEYS: &[&str] = &["bridge", "tag", "trunks", "link_down"];

fn nic_options_match(source: &str, copy: &str) -> bool {
    let without_network = |value: &str| {
        let model = value.split_once('=')?.0;
        Some(
            properties(value)?
                .into_iter()
                .filter(|(key, _)| *key != model && !NETWORK_KEYS.contains(key))
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>(),
        )
    };
    without_network(source) == without_network(copy)
}

fn nic(
    original: &str,
    destination: Option<&AdoptionNetwork<'_>>,
    copy_mac: Option<&str>,
) -> Option<String> {
    let (model, _) = original.split_once('=')?;
    let mut props = properties(original)?;
    let mac = props.remove(model)?;
    if !matches!(
        model,
        "virtio" | "e1000" | "e1000e" | "rtl8139" | "vmxnet3" | "ne2k_pci"
    ) || !valid_mac(mac)
    {
        return None;
    }
    for key in NETWORK_KEYS {
        props.remove(key);
    }
    let mut result = format!(
        "{model}={}",
        destination
            .map_or(copy_mac.unwrap_or(mac), |net| net.mac)
            .to_ascii_uppercase()
    );
    if let Some(net) = destination {
        result.push_str(&format!(",bridge={}", net.vnet));
    }
    // The guest OS can retain a static address. Keep it disconnected pending DHCP review.
    props.insert("link_down", "1");
    for (key, value) in props {
        result.push_str(&format!(",{key}={value}"));
    }
    Some(result)
}
