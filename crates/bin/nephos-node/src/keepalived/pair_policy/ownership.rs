//! Reports live VIP ownership and removes state files for retired VRRP instances.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use nephos_proto::KeepalivedInstance;

use crate::dataplane::DataPlaneError;
use crate::state::io;

use super::{Inventory, Runtime, Target};

impl Runtime<'_> {
    pub(super) fn states_current(
        &self,
        live: &Inventory,
        instances: &[KeepalivedInstance],
        targets: &[Target],
    ) -> Result<bool, DataPlaneError> {
        let owners = owners(live, instances, targets);
        Ok(self.retired_states(&owners)?.is_empty()
            && owners.into_iter().all(|(name, held)| {
                let reported = fs::read_to_string(self.state_dir.join(name)).unwrap_or_default();
                reported.trim() == observed_state(held, reported.trim(), None)
            }))
    }

    pub(super) fn reconcile_states(
        &self,
        live: &Inventory,
        instances: &[KeepalivedInstance],
        targets: &[Target],
        event: Option<(&str, &str)>,
    ) -> Result<(), DataPlaneError> {
        let owners = owners(live, instances, targets);
        if event.is_none() {
            for path in self.retired_states(&owners)? {
                fs::remove_file(&path).map_err(io(&path))?;
            }
        }
        for (name, held) in owners {
            let hook = match event {
                Some((instance, _)) if name != instance => continue,
                Some((_, state)) => Some(state),
                None => None,
            };
            let path = self.state_dir.join(name);
            let reported = fs::read_to_string(&path).unwrap_or_default();
            let state = observed_state(held, reported.trim(), hook);
            if reported.trim() != state {
                fs::write(&path, state).map_err(io(&path))?;
            }
        }
        Ok(())
    }

    fn retired_states(
        &self,
        owners: &BTreeMap<&str, bool>,
    ) -> Result<Vec<PathBuf>, DataPlaneError> {
        let mut retired = Vec::new();
        for entry in fs::read_dir(self.state_dir).map_err(io(self.state_dir))? {
            let entry = entry.map_err(io(self.state_dir))?;
            let name = entry.file_name();
            if let Some(name) = name.to_str()
                && super::super::notify::valid_instance_name(name)
                && !owners.contains_key(name)
                && entry.file_type().map_err(io(&entry.path()))?.is_file()
            {
                retired.push(entry.path());
            }
        }
        Ok(retired)
    }
}

fn owners<'a>(
    live: &Inventory,
    instances: &'a [KeepalivedInstance],
    targets: &'a [Target],
) -> BTreeMap<&'a str, bool> {
    let mut owners = BTreeMap::new();
    for instance in instances {
        if super::super::notify::valid_instance_name(&instance.name) {
            owners.insert(
                instance.name.as_str(),
                instance
                    .virtual_addresses
                    .iter()
                    .any(|&vip| live.holds(&instance.interface, vip)),
            );
        }
    }
    // Old pair journals did not record the full instance list.
    for target in targets {
        if super::super::notify::valid_instance_name(&target.instance) {
            *owners.entry(target.instance.as_str()).or_default() |=
                live.holds(&target.rule.public_interface, target.rule.public_address);
        }
    }
    owners
}

fn observed_state(held: bool, reported: &str, hook: Option<&str>) -> &'static str {
    if held {
        return "MASTER";
    }
    match hook {
        Some("FAULT") => "FAULT",
        Some("BACKUP") => "BACKUP",
        _ if reported == "FAULT" => "FAULT",
        _ => "BACKUP",
    }
}
