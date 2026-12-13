//! Serializes VRRP hooks and normal apply around the policy journal and kernel state.

use std::fs::{self, File, Permissions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nephos_proto::KeepalivedInstance;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::dataplane::DataPlaneError;
use crate::host::{Host, RealHost};
use crate::state::{io, write_atomic};

use super::super::policy::EgressPolicy;
use super::{Inventory, PairPolicy, Target, kernel, topology::wanted};

/// The journal is outside the reported VRRP state directory. Record identities
/// before installing them so interrupted writes can be cleaned up on retry.
pub(in crate::keepalived) struct Runtime<'a> {
    pub(super) state_dir: &'a Path,
    path: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Journal {
    pub(super) targets: Vec<Target>,
    pub(super) installed: Vec<PairPolicy>,
    #[serde(default)]
    instances: Vec<KeepalivedInstance>,
    #[serde(default)]
    egress: EgressPolicy,
}

impl<'a> Runtime<'a> {
    pub fn new(state_dir: &'a Path) -> Self {
        Self {
            state_dir,
            path: state_dir.with_extension("nat-pairs.json"),
        }
    }

    fn load(&self) -> Result<Option<Journal>, DataPlaneError> {
        match fs::read(&self.path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(journal) => Ok(Some(journal)),
                Err(error) => {
                    warn!(path = %self.path.display(), %error, "recovering unreadable policy journal from kernel inventory");
                    Ok(None)
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io(&self.path)(error).into()),
        }
    }

    fn save(&self, journal: &Journal) -> Result<(), DataPlaneError> {
        let bytes = serde_json::to_vec(journal).map_err(|source| DataPlaneError::Render {
            section: "keepalived",
            source,
        })?;
        write_atomic(&self.path, &bytes, 0o600)?;
        Ok(())
    }

    pub(super) fn lock(&self) -> Result<File, DataPlaneError> {
        let path = self.path.with_extension("lock");
        fs::create_dir_all(self.state_dir).map_err(io(self.state_dir))?;
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(io(&path))?;
        // Repair an existing lock created by an earlier agent.
        lock.set_permissions(Permissions::from_mode(0o600))
            .map_err(io(&path))?;
        lock.lock().map_err(io(&path))?;
        Ok(lock)
    }

    pub fn current(
        &self,
        host: &impl Host,
        targets: &[Target],
        instances: &[KeepalivedInstance],
        egress: &EgressPolicy,
    ) -> Result<bool, DataPlaneError> {
        let Some(journal) = self.load()? else {
            return Ok(false);
        };
        if journal.targets != targets || journal.instances != instances || journal.egress != *egress
        {
            return Ok(false);
        }
        let live = Inventory::read(host)?;
        let (wanted, errors) = wanted(host, &live, &journal, None)?;
        Ok(errors.is_empty()
            && self.states_current(&live, instances, targets)?
            && egress.current(host, &live)
            && wanted.len() == journal.installed.len()
            && wanted
                .iter()
                .all(|p| journal.installed.contains(p) && p.complete(&live)))
    }

    pub fn apply(
        &self,
        host: &impl Host,
        targets: Vec<Target>,
        instances: Vec<KeepalivedInstance>,
        egress: EgressPolicy,
        configure: impl FnOnce() -> Result<(), DataPlaneError>,
    ) -> Result<(), DataPlaneError> {
        let _lock = self.lock()?;
        let previous = self.load()?;
        let recovering = previous.is_none();
        let mut journal = previous.unwrap_or_default();

        // Old hooks can only act on targets still authorized by the desired
        // config. Revoke retired targets before any reload that might fail.
        let old_targets = journal.targets.len();
        let old_instances = journal.instances.len();
        journal.targets.retain(|target| targets.contains(target));
        journal
            .instances
            .retain(|instance| instances.iter().any(|new| new.name == instance.name));
        if !recovering
            && (journal.targets.len() != old_targets || journal.instances.len() != old_instances)
        {
            self.save(&journal)?;
        }

        let mut live = self.read_live(host, &journal, &instances, &targets, None)?;
        let mut errors = Vec::new();
        let allowed = if recovering {
            let (installed, recovery_errors) = live.recover(host, &targets);
            journal.installed = installed;
            errors.extend(recovery_errors);
            &targets
        } else {
            &journal.targets
        };
        let retired: Vec<_> = journal
            .installed
            .iter()
            .filter(|policy| {
                !allowed.iter().any(|target| {
                    target.instance == policy.instance
                        && target.rule.public_address == policy.vip
                        && target.rule.private_address == policy.guest
                        && live.holds(&target.rule.public_interface, policy.vip)
                })
            })
            .cloned()
            .collect();
        let installed = journal.installed.len();
        for policy in retired {
            self.withdraw(host, &mut live, &mut journal, &policy, &mut errors);
        }
        if !recovering && journal.installed.len() != installed {
            errors.extend(self.save(&journal).err());
        }
        errors.extend(
            self.reconcile_states(&live, &instances, &targets, None)
                .err(),
        );
        policy_result(errors)?;

        configure()?;
        journal.targets = targets;
        journal.instances = instances;
        journal.egress = egress;
        self.save(&journal)?;
        self.reconcile(host, &mut journal, None)
    }

    fn reconcile(
        &self,
        host: &impl Host,
        journal: &mut Journal,
        event: Option<(&str, &str)>,
    ) -> Result<(), DataPlaneError> {
        let instance = event.map(|(name, _)| name);
        let mut live =
            self.read_live(host, journal, &journal.instances, &journal.targets, event)?;
        let (wanted, mut errors) = wanted(host, &live, journal, instance)
            .unwrap_or_else(|error| (Vec::new(), vec![error.into()]));
        let installed_count = journal.installed.len();
        for old in journal.installed.clone() {
            if instance.is_none_or(|name| name == old.instance) && !wanted.contains(&old) {
                self.withdraw(host, &mut live, journal, &old, &mut errors);
            }
        }
        if journal.installed.len() != installed_count {
            errors.extend(self.save(journal).err());
        }
        for policy in wanted {
            if journal
                .installed
                .iter()
                .any(|old| old != &policy && (old.vip == policy.vip || old.guest == policy.guest))
            {
                // A previous withdrawal failed. Retry it before switching this pair.
                continue;
            }
            if !journal.installed.contains(&policy) {
                journal.installed.push(policy.clone());
                if let Err(error) = self.save(journal) {
                    journal.installed.pop();
                    errors.push(error);
                    continue;
                }
            }
            let installed = policy.install(host, &mut live);
            if installed.is_err() || !policy.complete(&live) {
                match Inventory::read(host) {
                    Ok(mut actual) => {
                        self.withdraw(host, &mut actual, journal, &policy, &mut errors);
                        errors.extend(self.save(journal).err());
                        live = actual;
                    }
                    Err(error) => {
                        errors.push(error.into());
                        errors.extend(policy.rules()[2].change(host, "del").err().map(Into::into));
                    }
                }
                errors.extend(installed.err().map(Into::into));
            }
        }
        // Use an address read independent of the route dump, including after an
        // install raced a VIP loss.
        match kernel::addresses(host) {
            Ok(addresses) => live.addresses = addresses,
            Err(error) => errors.push(error.into()),
        }
        errors.extend(journal.egress.reconcile(host, &mut live).err());
        errors.extend(
            self.reconcile_states(&live, &journal.instances, &journal.targets, event)
                .err(),
        );
        policy_result(errors)
    }

    fn withdraw(
        &self,
        host: &impl Host,
        live: &mut Inventory,
        journal: &mut Journal,
        policy: &PairPolicy,
        errors: &mut Vec<DataPlaneError>,
    ) {
        let shared = journal
            .installed
            .iter()
            .any(|other| other != policy && other.return_table == policy.return_table);
        match policy.teardown(host, live, shared) {
            Ok(()) => {
                journal.installed.retain(|old| old != policy);
            }
            Err(error) => errors.push(error),
        }
    }

    fn read_live(
        &self,
        host: &impl Host,
        journal: &Journal,
        instances: &[KeepalivedInstance],
        targets: &[Target],
        event: Option<(&str, &str)>,
    ) -> Result<Inventory, DataPlaneError> {
        let failure = match Inventory::read(host) {
            Ok(live) => return Ok(live),
            Err(error) => error,
        };
        let mut errors = vec![failure.into()];
        let selected: Vec<_> = journal
            .installed
            .iter()
            .filter(|policy| event.is_none_or(|(name, _)| name == policy.instance))
            .map(|policy| policy.rules()[2].clone())
            .collect();
        match kernel::rules(host) {
            Ok(rules) => {
                let selected = (event.is_some()
                    && (!journal.instances.is_empty() || !journal.targets.is_empty()))
                .then_some(selected.as_slice());
                errors.extend(Inventory::withdraw_ingress(host, rules, selected));
            }
            Err(error) => {
                errors.push(error.into());
                for entry in selected {
                    errors.extend(entry.change(host, "del").err().map(Into::into));
                }
            }
        }
        match kernel::addresses(host) {
            Ok(addresses) => {
                let mut live = Inventory::default();
                live.addresses = addresses;
                errors.extend(
                    self.reconcile_states(&live, instances, targets, event)
                        .err(),
                );
            }
            Err(error) => errors.push(error.into()),
        }
        policy_result(errors).map(|()| Inventory::default())
    }

    pub(super) fn event(
        &self,
        host: &impl Host,
        instance: &str,
        state: &str,
    ) -> Result<(), DataPlaneError> {
        let _lock = self.lock()?;
        let mut journal = match self.load()? {
            Some(journal) => journal,
            None => {
                // Rules do not encode the VIP-to-instance mapping. Without it,
                // withdraw unclaimed tagged entries and let normal apply restore owners.
                let event = Some((instance, state));
                let mut live = self.read_live(host, &Journal::default(), &[], &[], event)?;
                let (_, mut errors) = live.recover(host, &[]);
                errors.extend(EgressPolicy::default().reconcile(host, &mut live).err());
                errors.extend(self.reconcile_states(&live, &[], &[], None).err());
                return policy_result(errors);
            }
        };
        self.reconcile(host, &mut journal, Some((instance, state)))
    }
}

pub(in crate::keepalived) fn policy_result(
    mut errors: Vec<DataPlaneError>,
) -> Result<(), DataPlaneError> {
    if errors.len() > 1 {
        return Err(DataPlaneError::KeepalivedPolicy(
            errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
        ));
    }
    errors.pop().map_or(Ok(()), Err)
}

pub(crate) fn event(state_dir: &Path, instance: &str, state: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        matches!(state, "MASTER" | "BACKUP" | "FAULT"),
        "invalid VRRP state"
    );
    anyhow::ensure!(
        super::super::notify::valid_instance_name(instance),
        "invalid VRRP instance name"
    );
    Ok(Runtime::new(state_dir).event(&RealHost, instance, state)?)
}
