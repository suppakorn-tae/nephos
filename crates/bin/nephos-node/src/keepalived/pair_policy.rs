//! Keeps 1:1 NAT routing policy synchronized with desired topology and VRRP ownership.

mod kernel;
#[cfg(test)]
mod tests;
mod topology;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use nephos_proto::NatRule;
use serde::{Deserialize, Serialize};

use crate::dataplane::DataPlaneError;
use crate::egress::pairs::{PairError, PoolRouting, RETURN_MARK, invalid, resolve_each};
use crate::host::{Host, RealHost};
use crate::state::{StateError, io, write_atomic};

use self::kernel::Inventory;
pub(super) use self::topology::{Target, targets};

const FIRST_TABLE: u32 = 10400;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Pool {
    dev: String,
    prefix: String,
    gateway: Ipv4Addr,
    subnets: BTreeSet<Ipv4Addr>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PairPolicy {
    instance: String,
    vip: Ipv4Addr,
    guest: Ipv4Addr,
    realm: u32,
    vrf_table: u32,
    return_table: u32,
    pool: Pool,
}

impl PairPolicy {
    fn complete(&self, live: &Inventory) -> bool {
        self.rules()
            .iter()
            .chain(&self.routes())
            .all(|entry| live.has(entry))
    }

    fn install(&self, host: &impl Host, live: &mut Inventory) -> Result<(), PairError> {
        if !self.complete(live) {
            let rules = self.rules();
            live.remove(host, &rules[2])?;
            for entry in self.routes().iter().chain(&rules[..2]) {
                live.add(host, entry)?;
            }
            if kernel::addresses(host)?.contains(&(self.pool.dev.clone(), self.vip)) {
                live.add(host, &rules[2])?;
            }
        }
        Ok(())
    }

    fn teardown(
        &self,
        host: &impl Host,
        live: &mut Inventory,
        shared: bool,
    ) -> Result<(), PairError> {
        for entry in self.rules().iter().rev() {
            live.remove(host, entry)?;
        }
        if !shared {
            for route in self.routes().iter().rev() {
                live.remove(host, route)?;
            }
        }
        Ok(())
    }
}

/// The journal is outside the reported VRRP state directory. Keepalived
/// notifications and agent applies use the same lock. Write identities before
/// changing the kernel so the next owner can clean up an interrupted install.
pub(super) struct Runtime<'a> {
    state_dir: &'a Path,
    path: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
struct Journal {
    targets: Vec<Target>,
    installed: Vec<PairPolicy>,
}

impl<'a> Runtime<'a> {
    pub fn new(state_dir: &'a Path) -> Self {
        Self {
            state_dir,
            path: state_dir.with_extension("nat-pairs.json"),
        }
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    fn load(&self) -> Result<Journal, DataPlaneError> {
        match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|source| {
                StateError::Corrupt {
                    path: self.path.clone(),
                    source,
                }
                .into()
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Journal::default()),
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

    fn lock(&self) -> Result<File, DataPlaneError> {
        let path = self.path.with_extension("lock");
        fs::create_dir_all(self.state_dir).map_err(io(self.state_dir))?;
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(io(&path))?;
        lock.lock().map_err(io(&path))?;
        Ok(lock)
    }

    pub fn current(&self, host: &impl Host, targets: &[Target]) -> Result<bool, DataPlaneError> {
        let journal = self.load()?;
        if journal.targets != targets {
            return Ok(false);
        }
        if targets.is_empty() && journal.installed.is_empty() {
            return Ok(true);
        }
        let live = Inventory::read(host)?;
        let (wanted, error) = Self::wanted(host, &live, &journal, None)?;
        Ok(error.is_none()
            && wanted.len() == journal.installed.len()
            && wanted
                .iter()
                .all(|p| journal.installed.contains(p) && p.complete(&live)))
    }

    pub fn apply(
        &self,
        host: &impl Host,
        targets: Vec<Target>,
        configure: impl FnOnce() -> Result<(), DataPlaneError>,
    ) -> Result<(), DataPlaneError> {
        let _lock = self.lock()?;
        let mut journal = self.load()?;
        if journal.targets != targets {
            journal.targets.retain(|old| targets.contains(old));
            self.save(&journal)?;
            let retired: Vec<_> = journal
                .installed
                .iter()
                .filter(|old| {
                    !journal.targets.iter().any(|target| {
                        target.instance == old.instance
                            && target.rule.public_address == old.vip
                            && target.rule.private_address == old.guest
                    })
                })
                .cloned()
                .collect();
            if !retired.is_empty() {
                let mut live = Self::read_live(host, &journal, None)?;
                for policy in retired {
                    self.withdraw(host, &mut live, &mut journal, &policy)?;
                }
            }
        }
        configure()?;
        if journal.targets != targets {
            journal.targets = targets;
            self.save(&journal)?;
        }
        self.reconcile(host, &mut journal, None)
    }

    fn wanted(
        host: &impl Host,
        live: &Inventory,
        journal: &Journal,
        instance: Option<&str>,
    ) -> Result<(Vec<PairPolicy>, Option<PairError>), PairError> {
        let mut rules = Vec::new();
        let mut owners = BTreeMap::new();
        for target in &journal.targets {
            let rule = &target.rule;
            if instance.is_none_or(|name| name == target.instance)
                && live.holds(&rule.public_interface, rule.public_address)
            {
                owners.insert(rule.ip_id, target.instance.clone());
                rules.push(NatRule::OneToOne(rule.clone()));
            }
        }
        let blocked = live.blocked_tables(&journal.installed);
        let mut used = blocked.clone();
        let mut pools = BTreeMap::new();
        for policy in &journal.installed {
            used.insert(policy.return_table);
            if !blocked.contains(&policy.return_table) {
                pools.insert(policy.pool.clone(), policy.return_table);
            }
        }
        let mut wanted = Vec::new();
        let mut error = None;
        for resolved in resolve_each(&rules, host)? {
            let result = resolved.and_then(|pair| {
                let rule = pair.rule;
                let routing = rule
                    .routing
                    .as_ref()
                    .ok_or_else(|| invalid(rule, "missing pool routing"))?;
                let pool = Pool {
                    dev: rule.public_interface.clone(),
                    prefix: routing.pool_subnet.to_string(),
                    gateway: routing.pool_gateway,
                    subnets: routing.vpc_subnets.iter().copied().collect(),
                };
                let return_table = pools
                    .get(&pool)
                    .copied()
                    .or_else(|| (FIRST_TABLE..=u32::MAX).find(|table| !used.contains(table)))
                    .ok_or_else(|| invalid(rule, "no free pair return routing table"))?;
                pair.pool_subnets(&PoolRouting {
                    network: routing.pool_subnet.addr(),
                    prefix: routing.pool_subnet.prefix_len(),
                    gateway: pool.gateway,
                    return_table,
                    vpc_subnets: &routing.vpc_subnets,
                })?;
                used.insert(return_table);
                pools.insert(pool.clone(), return_table);
                Ok(PairPolicy {
                    instance: owners
                        .remove(&rule.ip_id)
                        .ok_or_else(|| invalid(rule, "missing keepalived owner"))?,
                    vip: rule.public_address,
                    guest: rule.private_address,
                    realm: rule.vrf_id,
                    vrf_table: pair.table,
                    return_table,
                    pool,
                })
            });
            match result {
                Ok(policy) => wanted.push(policy),
                Err(failure) => {
                    error.get_or_insert(failure);
                }
            }
        }
        Ok((wanted, error))
    }

    fn reconcile(
        &self,
        host: &impl Host,
        journal: &mut Journal,
        event: Option<(&str, &str)>,
    ) -> Result<(), DataPlaneError> {
        if journal.targets.is_empty() && journal.installed.is_empty() {
            return Ok(());
        }
        let instance = event.map(|(name, _)| name);
        let mut live = Self::read_live(host, journal, instance)?;
        if let Some((name, state)) = event {
            self.record_state(journal, &live, name, state)?;
        }
        let (wanted, mut error) = Self::wanted(host, &live, journal, instance)
            .unwrap_or_else(|error| (Vec::new(), Some(error)));
        for old in journal.installed.clone() {
            if instance.is_none_or(|name| name == old.instance) && !wanted.contains(&old) {
                self.withdraw(host, &mut live, journal, &old)?;
            }
        }
        for policy in wanted {
            if !journal.installed.contains(&policy) {
                journal.installed.push(policy.clone());
                self.save(journal)?;
            }
            let installed = policy.install(host, &mut live);
            if installed.is_err() || !policy.complete(&live) {
                // Re-read after an ambiguous command failure. Even if reading
                // fails, try the journal's exact ingress deletion.
                match Inventory::read(host) {
                    Ok(mut actual) => {
                        self.withdraw(host, &mut actual, journal, &policy)?;
                        live = actual;
                    }
                    Err(_) => {
                        let _ = policy.rules()[2].change(host, "del");
                    }
                }
                if let Err(failure) = installed {
                    error.get_or_insert(failure);
                }
            }
        }
        error.map_or(Ok(()), |error| Err(error.into()))
    }

    fn withdraw(
        &self,
        host: &impl Host,
        live: &mut Inventory,
        journal: &mut Journal,
        policy: &PairPolicy,
    ) -> Result<(), DataPlaneError> {
        let shared = journal
            .installed
            .iter()
            .any(|other| other != policy && other.return_table == policy.return_table);
        policy.teardown(host, live, shared)?;
        journal.installed.retain(|old| old != policy);
        self.save(journal)
    }

    fn read_live(
        host: &impl Host,
        journal: &Journal,
        instance: Option<&str>,
    ) -> Result<Inventory, PairError> {
        Inventory::read(host).inspect_err(|_| {
            for policy in &journal.installed {
                if instance.is_none_or(|name| policy.instance == name) {
                    let _ = policy.rules()[2].change(host, "del");
                }
            }
        })
    }

    fn event(&self, host: &impl Host, instance: &str, state: &str) -> Result<(), DataPlaneError> {
        let _lock = self.lock()?;
        self.reconcile(host, &mut self.load()?, Some((instance, state)))
    }

    fn record_state(
        &self,
        journal: &Journal,
        live: &Inventory,
        instance: &str,
        state: &str,
    ) -> Result<(), DataPlaneError> {
        // Keepalived can deliver hooks out of order. Ownership follows the VIP
        // while BACKUP and FAULT remain distinguishable after it is gone.
        let holds_vip = journal.targets.iter().any(|target| {
            target.instance == instance
                && live.holds(&target.rule.public_interface, target.rule.public_address)
        });
        let path = self.state_dir.join(instance);
        if holds_vip || state != "MASTER" {
            fs::write(&path, if holds_vip { "MASTER" } else { state }).map_err(io(&path))?;
        }
        Ok(())
    }
}

pub(crate) fn event(state_dir: &Path, instance: &str, state: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        matches!(state, "MASTER" | "BACKUP" | "FAULT"),
        "invalid VRRP state"
    );
    anyhow::ensure!(
        !instance.is_empty()
            && !instance.starts_with(['-', '.'])
            && instance
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)),
        "invalid VRRP instance name"
    );
    Ok(Runtime::new(state_dir).event(&RealHost, instance, state)?)
}
