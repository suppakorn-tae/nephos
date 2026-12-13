//! Resolve the single disk of an OVA through Proxmox import metadata.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::{PveClient, valid_storage, valid_volume_id};
use crate::{Error, Result};

#[derive(Deserialize)]
struct Metadata {
    #[serde(default)]
    disks: Disks,
    #[serde(default, rename = "create-args")]
    create_args: CreateArgs,
}

#[derive(Default, Deserialize)]
struct Disks {
    efidisk0: Option<u64>,
    #[serde(flatten)]
    data: BTreeMap<String, Disk>,
}

#[derive(Default, Deserialize)]
struct CreateArgs {
    bios: Option<String>,
}

#[derive(Deserialize)]
struct Disk {
    volid: String,
}

impl PveClient {
    /// Resolves one importable disk within the named OVA. The metadata must
    /// point back into the same archive. Only single-disk BIOS appliances are
    /// supported by the image template configuration.
    pub async fn ova_disk(&self, node: &str, archive: &str) -> Result<String> {
        valid_storage(node, "node")?;
        let Some((storage, path)) = archive.split_once(':') else {
            return Err(Error::Config("invalid OVA archive volume".into()));
        };
        if !valid_volume_id(archive)
            || !path
                .strip_prefix("import/")
                .is_some_and(|name| !name.contains('/') && name.ends_with(".ova"))
        {
            return Err(Error::Config("invalid OVA archive volume".into()));
        }
        let metadata: Metadata = self
            .get(
                &["nodes", node, "storage", storage, "import-metadata"],
                &[("volume", path.to_owned())],
            )
            .await?;
        single_archive_disk(archive, metadata)
    }
}

fn single_archive_disk(archive: &str, metadata: Metadata) -> Result<String> {
    if metadata.disks.efidisk0.is_some() || metadata.create_args.bios.as_deref() == Some("ovmf") {
        return Err(Error::Config("UEFI OVA imports are unsupported".into()));
    }
    let prefix = format!("{archive}/");
    let mut disks = metadata.disks.data.into_values();
    match (disks.next(), disks.next()) {
        (Some(disk), None)
            if valid_volume_id(&disk.volid)
                && disk.volid.strip_prefix(&prefix).is_some_and(|member| {
                    !member.contains('/')
                        && [".raw", ".qcow2", ".vmdk"]
                            .iter()
                            .any(|ext| member.ends_with(ext))
                }) =>
        {
            Ok(disk.volid)
        }
        _ => Err(Error::Config(
            "OVA must contain one supported disk within the archive".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn metadata_accepts_only_one_disk_inside_the_selected_ova() {
        let archive = "nas:import/image.ova";
        let disk = "nas:import/image.ova/root.vmdk";
        let metadata =
            serde_json::from_value(json!({"disks": {"scsi0": {"volid": disk}}})).unwrap();
        assert_eq!(single_archive_disk(archive, metadata).unwrap(), disk);
        for disks in [
            json!({"scsi0": {"volid": "nas:import/other.ova/root.vmdk"}}),
            json!({"scsi0": {"volid": "nas:import/image.ova/../root.vmdk"}}),
            json!({"scsi0": {"volid": disk}, "scsi1": {"volid": disk}}),
        ] {
            let metadata = serde_json::from_value(json!({"disks": disks})).unwrap();
            assert!(single_archive_disk(archive, metadata).is_err());
        }
    }

    #[test]
    fn uefi_firmware_metadata_is_recognized_and_explicitly_rejected() {
        let archive = "nas:import/image.ova";
        let disk = json!({"volid": "nas:import/image.ova/root.vmdk", "size": 1048576});
        for response in [
            json!({"disks": {"scsi0": disk, "efidisk0": 1}}),
            json!({"disks": {"scsi0": disk}, "create-args": {"bios": "ovmf"}}),
        ] {
            let metadata = serde_json::from_value(response).unwrap();
            assert!(matches!(
                single_archive_disk(archive, metadata),
                Err(Error::Config(message)) if message == "UEFI OVA imports are unsupported"
            ));
        }
    }
}
