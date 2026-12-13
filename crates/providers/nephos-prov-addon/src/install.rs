//! Validates create-time add-on selections and records their initial status.

use std::collections::{BTreeMap, BTreeSet};

use nephos_core::addon::{Manifest, ManifestError, Scripts, VersionSource};
use semver::VersionReq;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

/// The exact version and display tag selected for a VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    pub addon_id: Uuid,
    pub version: String,
    pub tag: String,
}

/// A validated selection and its manifest scripts for the guest distro.
#[derive(Debug, PartialEq, Eq)]
pub struct Install {
    pub selection: Selection,
    pub scripts: Scripts,
}

/// Validated add-ons in dependency order.
#[derive(Debug)]
pub struct Plan(Vec<Install>);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("unknown add-on {0}")]
    Unknown(Uuid),
    #[error("duplicate add-on selection {0}")]
    Duplicate(Uuid),
    #[error("add-on {0} is disabled")]
    Disabled(Uuid),
    #[error("invalid manifest for add-on {0}: {1}")]
    Manifest(Uuid, #[source] ManifestError),
    #[error("manifest name does not match catalog entry {0}")]
    Name(String),
    #[error("add-on {addon} does not support {distro}")]
    Distro { addon: String, distro: String },
    #[error("version {version} with tag {tag} is unavailable for {addon}")]
    Version {
        addon: String,
        tag: String,
        version: String,
    },
    #[error("add-on {addon} requires {dependency} to be selected")]
    Missing { addon: String, dependency: String },
    #[error("add-on {addon} requires {dependency} {constraint}")]
    Constraint {
        addon: String,
        dependency: String,
        constraint: String,
    },
    #[error("selected add-ons contain a dependency cycle")]
    Cycle,
    #[error("VM {0} already has a different add-on selection")]
    SelectionChanged(Uuid),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

#[derive(sqlx::FromRow)]
struct CatalogEntry {
    id: Uuid,
    name: String,
    manifest: String,
    enabled: bool,
    cached_version: bool,
}

impl Plan {
    /// Checks exact selections against a single catalog snapshot. Dependencies
    /// must be selected explicitly so their versions are pinned as well.
    pub async fn validate(
        pool: &PgPool,
        distro: &str,
        selections: &[Selection],
    ) -> Result<Self, Error> {
        let ids: Vec<_> = selections.iter().map(|item| item.addon_id).collect();
        let tags: Vec<_> = selections.iter().map(|item| item.tag.as_str()).collect();
        let versions: Vec<_> = selections
            .iter()
            .map(|item| item.version.as_str())
            .collect();
        if ids.is_empty() {
            return Ok(Self(Vec::new()));
        }
        let mut seen = BTreeSet::new();
        for id in &ids {
            if !seen.insert(*id) {
                return Err(Error::Duplicate(*id));
            }
        }
        let mut entries: BTreeMap<_, _> = sqlx::query_as::<_, CatalogEntry>(
            "SELECT a.id, a.name, a.manifest, a.enabled, v.addon_id IS NOT NULL AS cached_version
             FROM unnest($1::uuid[], $2::text[], $3::text[]) AS s(id, tag, version)
             JOIN addons a ON a.id = s.id
             LEFT JOIN addon_versions v ON v.addon_id = s.id AND v.tag = s.tag
                 AND v.version = s.version",
        )
        .bind(&ids)
        .bind(&tags)
        .bind(&versions)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|entry| (entry.id, entry))
        .collect();

        let mut selected = BTreeMap::new();
        for item in selections {
            let entry = entries
                .remove(&item.addon_id)
                .ok_or(Error::Unknown(item.addon_id))?;
            if !entry.enabled {
                return Err(Error::Disabled(item.addon_id));
            }
            let manifest = Manifest::from_json(&entry.manifest)
                .map_err(|error| Error::Manifest(item.addon_id, error))?;
            if manifest.name != entry.name {
                return Err(Error::Name(entry.name));
            }
            let available = match &manifest.version {
                VersionSource::Static { versions } => versions
                    .iter()
                    .any(|v| v.tag == item.tag && v.version == item.version),
                VersionSource::Upstream { .. } => entry.cached_version,
            };
            if !available {
                return Err(Error::Version {
                    addon: entry.name,
                    tag: item.tag.clone(),
                    version: item.version.clone(),
                });
            }
            let scripts = manifest.scripts.get(distro).ok_or_else(|| Error::Distro {
                addon: entry.name.clone(),
                distro: distro.to_owned(),
            })?;
            let install = Install {
                selection: item.clone(),
                scripts: scripts.clone(),
            };
            selected.insert(entry.name, (install, manifest));
        }
        order(selected).map(Self)
    }

    /// Returns the scripts in stable, dependency-first order.
    pub fn installs(&self) -> &[Install] {
        &self.0
    }

    /// Records a validated selection within the VM creation transaction.
    /// Replays preserve the installation status and reject changed selections.
    pub async fn record_pending(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        vm_id: Uuid,
    ) -> Result<(), Error> {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM virtual_machines WHERE id = $1 FOR UPDATE")
            .bind(vm_id)
            .fetch_one(&mut **tx)
            .await?;
        let stored: BTreeMap<_, _> = sqlx::query_as::<_, (Uuid, String, String)>(
            "SELECT addon_id, version, tag FROM vm_addons WHERE vm_id = $1",
        )
        .bind(vm_id)
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .map(|(id, version, tag)| (id, (version, tag)))
        .collect();
        if !stored.is_empty() {
            let matches = stored.len() == self.0.len()
                && self.0.iter().all(|install| {
                    let item = &install.selection;
                    stored
                        .get(&item.addon_id)
                        .is_some_and(|(version, tag)| version == &item.version && tag == &item.tag)
                });
            return matches.then_some(()).ok_or(Error::SelectionChanged(vm_id));
        }
        if !self.0.is_empty() {
            let ids: Vec<_> = self.0.iter().map(|i| i.selection.addon_id).collect();
            let versions: Vec<_> = self
                .0
                .iter()
                .map(|i| i.selection.version.as_str())
                .collect();
            let tags: Vec<_> = self.0.iter().map(|i| i.selection.tag.as_str()).collect();
            sqlx::query(
                "INSERT INTO vm_addons (vm_id, addon_id, version, tag, status)
                 SELECT $1, id, version, tag, 'pending'::addon_status
                 FROM unnest($2::uuid[], $3::text[], $4::text[]) AS s(id, version, tag)",
            )
            .bind(vm_id)
            .bind(ids)
            .bind(versions)
            .bind(tags)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }
}

fn order(mut selected: BTreeMap<String, (Install, Manifest)>) -> Result<Vec<Install>, Error> {
    let mut counts = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut ready = BTreeSet::new();
    for (name, (_, manifest)) in &selected {
        counts.insert(name.clone(), manifest.requires.len());
        if manifest.requires.is_empty() {
            ready.insert(name.clone());
        }
        for requirement in &manifest.requires {
            let (dependency, _) =
                selected
                    .get(&requirement.addon)
                    .ok_or_else(|| Error::Missing {
                        addon: name.clone(),
                        dependency: requirement.addon.clone(),
                    })?;
            if let Some(constraint) = &requirement.version {
                let matches = VersionReq::parse(constraint)
                    .ok()
                    .zip(semver::Version::parse(&dependency.selection.version).ok())
                    .is_some_and(|(req, version)| req.matches(&version));
                if !matches {
                    return Err(Error::Constraint {
                        addon: name.clone(),
                        dependency: requirement.addon.clone(),
                        constraint: constraint.clone(),
                    });
                }
            }
            dependents
                .entry(requirement.addon.clone())
                .or_default()
                .push(name.clone());
        }
    }
    let mut ordered = Vec::with_capacity(selected.len());
    while let Some(name) = ready.pop_first() {
        if let Some((install, _)) = selected.remove(&name) {
            ordered.push(install);
        }
        for dependent in dependents.remove(&name).into_iter().flatten() {
            if let Some(count) = counts.get_mut(&dependent) {
                *count -= 1;
                if *count == 0 {
                    ready.insert(dependent);
                }
            }
        }
    }
    selected.is_empty().then_some(ordered).ok_or(Error::Cycle)
}
