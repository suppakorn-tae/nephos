//! Withdraws unsafe ingress before NAT replacement and during incomplete inventory.

use std::path::PathBuf;

use nephos_proto::KeepalivedInstance;

use super::{Inventory, Journal, Runtime, Target, kernel, policy_result};
use crate::dataplane::DataPlaneError;
use crate::egress::pairs::PairError;
use crate::host::Host;

impl Runtime<'_> {
    pub(super) fn topology_path(&self) -> PathBuf {
        self.state_dir.with_extension("policy-topology.json")
    }

    pub(super) fn load_topology(&self) -> Result<Option<Journal>, DataPlaneError> {
        Ok(Self::load_from(&self.topology_path())?.map(|mut journal| {
            journal.installed.clear();
            journal
        }))
    }

    pub(in crate::keepalived) fn apply_nat(
        &self,
        host: &impl Host,
        targets: &[Target],
        configure: impl FnOnce() -> Result<(), DataPlaneError>,
    ) -> Result<(), DataPlaneError> {
        let _lock = self.lock()?;
        let previous = self.load()?;
        let had_journal = previous.is_some();
        let previous = match previous {
            Some(journal) => Some(journal),
            None => self.load_topology()?,
        };
        let has_topology = previous.is_some();
        let mut journal = previous.unwrap_or_default();
        let update = (|| {
            let mut live = read_ownership(host)?;
            let active: Vec<_> = journal
                .targets
                .iter()
                .filter(|target| {
                    targets.contains(target)
                        && live.holds(&target.rule.public_interface, target.rule.public_address)
                })
                .collect();
            let mut errors = live.withdraw_ingress(host, |entry| {
                !active.iter().any(|target| entry.ingress_for(target))
            });
            errors.extend(journal.egress.withdraw_lost(host, &mut live, None));
            policy_result(errors)?;

            // Old hooks must lose authorization before their guard can disappear.
            let previous_count = journal.targets.len();
            journal.targets.retain(|target| targets.contains(target));
            if journal.targets.len() != previous_count {
                if had_journal {
                    self.save(&journal)?;
                } else {
                    // Recovery reads the topology file: persist the revocation
                    // there before the guard disappears, so a failed apply
                    // cannot leave stale authorization a later hook resurrects.
                    Self::save_to(&self.topology_path(), &journal)?;
                }
            }
            configure()
        })();
        match update {
            Err(error) if has_topology => {
                // Catch a VIP released while the nftables transaction was running.
                let mut errors = vec![error];
                if had_journal && let Ok(mut live) = Inventory::read(host) {
                    let retired: Vec<_> = journal
                        .installed
                        .iter()
                        .filter(|policy| !live.holds(&policy.pool.dev, policy.vip))
                        .cloned()
                        .collect();
                    let installed_count = journal.installed.len();
                    for policy in retired {
                        self.withdraw(host, &mut live, &mut journal, &policy, &mut errors);
                    }
                    if journal.installed.len() != installed_count {
                        errors.extend(self.save(&journal).err());
                    }
                }
                errors.extend(self.withdraw_lost(
                    host,
                    &journal,
                    &journal.instances,
                    &journal.targets,
                    None,
                ));
                policy_result(errors)
            }
            result => result,
        }
    }

    pub(super) fn withdraw_lost(
        &self,
        host: &impl Host,
        journal: &Journal,
        instances: &[KeepalivedInstance],
        targets: &[Target],
        event: Option<(&str, &str)>,
    ) -> Vec<DataPlaneError> {
        let mut errors = Vec::new();
        let mut live = Inventory::default();
        match kernel::addresses(host) {
            Ok(addresses) => live.addresses = addresses,
            Err(error) => return vec![error.into()],
        }
        let scoped = |name: &str| event.is_none_or(|(instance, _)| instance == name);
        let lost: Vec<_> = journal
            .targets
            .iter()
            .filter(|target| {
                scoped(&target.instance)
                    && !live.holds(&target.rule.public_interface, target.rule.public_address)
            })
            .collect();
        let installed: Vec<_> = journal
            .installed
            .iter()
            .filter(|policy| {
                scoped(&policy.instance)
                    && (!live.holds(&policy.pool.dev, policy.vip)
                        || !journal.targets.iter().any(|target| {
                            target.instance == policy.instance
                                && target.rule.public_address == policy.vip
                                && target.rule.private_address == policy.guest
                                && target.rule.public_interface == policy.pool.dev
                                && target.rule.vrf_id == policy.realm
                        }))
            })
            .map(|policy| policy.rules()[2].clone())
            .collect();

        match kernel::rules(host) {
            Ok(rules) => {
                live.rules = rules;
                errors.extend(live.withdraw_ingress(host, |entry| {
                    installed.contains(entry) || lost.iter().any(|target| entry.ingress_for(target))
                }));
                let instance =
                    event.and_then(|(name, _)| journal.instances.iter().find(|i| i.name == name));
                if event.is_none() || instance.is_some() {
                    errors.extend(journal.egress.withdraw_lost(host, &mut live, instance));
                }
            }
            Err(error) => {
                errors.push(error.into());
                for entry in installed {
                    errors.extend(entry.change(host, "del").err().map(Into::into));
                }
            }
        }
        errors.extend(
            self.reconcile_states(&live, instances, targets, event)
                .err(),
        );
        errors
    }

    pub(super) fn recover_event(
        &self,
        host: &impl Host,
        event: (&str, &str),
    ) -> Result<(), DataPlaneError> {
        let Some(mut journal) = self.load_topology()? else {
            return Ok(());
        };
        let mut live = match Inventory::read(host) {
            Ok(live) => live,
            Err(error) => {
                let mut errors = vec![error.into()];
                errors.extend(self.withdraw_lost(
                    host,
                    &journal,
                    &journal.instances,
                    &journal.targets,
                    Some(event),
                ));
                return policy_result(errors);
            }
        };
        // Recover identities, including shared tables, without retiring unknown policy.
        journal.installed = live.known_policies(&journal.targets);
        let mut errors = live.withdraw_unclaimed_return(host, &journal.installed, &journal.targets);
        let mut torn = Vec::new();
        for policy in &journal.installed {
            if policy.instance == event.0 && !live.holds(&policy.pool.dev, policy.vip) {
                let table = policy.return_table.to_string();
                let reply = &policy.rules()[0];
                let shared = live
                    .rules
                    .iter()
                    .any(|row| row["table"] == table && !reply.matches(row));
                match policy.teardown(host, &mut live, shared) {
                    Ok(()) => torn.push(policy.clone()),
                    Err(error) => errors.push(error),
                }
            }
        }
        // Drop the withdrawn identities so reconciliation does not tear a
        // shared table down a second time with different sharing rules.
        journal.installed.retain(|policy| !torn.contains(policy));
        errors.extend(self.withdraw_lost(
            host,
            &journal,
            &journal.instances,
            &journal.targets,
            Some(event),
        ));
        policy_result(errors)?;
        // The journal is lost, but the accepted topology still authorizes the
        // instance: rebuild it from live VIP ownership and run the
        // instance-scoped reconciliation, so this hook reinstalls and records
        // the pair and subnet rules instead of only reporting the new state.
        self.reconcile(host, &mut journal, Some(event))
    }
}

fn read_ownership(host: &impl Host) -> Result<Inventory, PairError> {
    let mut live = Inventory::default();
    live.rules = kernel::rules(host)?;
    live.addresses = kernel::addresses(host)?;
    Ok(live)
}
