//! Reconciles reported VRRP state for pair instances against observed VIP ownership.

use std::collections::BTreeMap;
use std::fs;

use crate::dataplane::DataPlaneError;
use crate::state::io;

use super::{Inventory, Runtime, Target};

impl Runtime<'_> {
    pub(super) fn states_current(&self, live: &Inventory, targets: &[Target]) -> bool {
        owners(live, targets).into_iter().all(|(name, held)| {
            let reported = fs::read_to_string(self.state_dir.join(name)).unwrap_or_default();
            reported.trim() == observed_state(held, reported.trim(), None)
        })
    }

    pub(super) fn reconcile_states(
        &self,
        live: &Inventory,
        targets: &[Target],
        event: Option<(&str, &str)>,
    ) -> Result<(), DataPlaneError> {
        for (name, held) in owners(live, targets) {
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
}

fn owners<'a>(live: &Inventory, targets: &'a [Target]) -> BTreeMap<&'a str, bool> {
    let mut owners = BTreeMap::new();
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
