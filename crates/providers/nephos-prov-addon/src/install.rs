//! Validates create-time add-on selections and records their initial status.

use std::collections::{BTreeMap, BTreeSet};

use nephos_core::addon::{Manifest, ManifestError, Scripts, VersionSource};
use semver::VersionReq;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgExecutor, PgPool, types::Json};
use utoipa::ToSchema;
use uuid::Uuid;

/// An add-on requested when creating a project Virtual Machine.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VmAddonSelection {
    /// The add-on's catalog ID.
    pub id: Uuid,
    /// An exact version from the cached list. Omit to use the cached default.
    pub version: Option<String>,
}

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
    #[error("no cached version matching {version} is available for {addon}")]
    UnavailableVersion { addon: String, version: String },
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
    cached_version: Option<String>,
    cached_tag: Option<String>,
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
        let tags: Vec<_> = selections
            .iter()
            .map(|item| Some(item.tag.as_str()))
            .collect();
        let versions: Vec<_> = selections
            .iter()
            .map(|item| Some(item.version.as_str()))
            .collect();
        let mut entries = catalog(pool, &ids, &tags, &versions).await?;
        let mut selected = BTreeMap::new();
        for item in selections {
            let entry = take_enabled(&mut entries, item.addon_id)?;
            selected.insert(entry.name.clone(), entry.install(distro, item.clone())?);
        }
        order(selected).map(Self)
    }

    /// Pins the requested versions, tags and scripts against one local catalog snapshot.
    pub async fn resolve(
        conn: &mut PgConnection,
        distro: &str,
        requests: &[VmAddonSelection],
    ) -> Result<Self, Error> {
        let ids: Vec<_> = requests.iter().map(|item| item.id).collect();
        let versions: Vec<_> = requests
            .iter()
            .map(|item| item.version.as_deref())
            .collect();
        let mut entries = catalog(conn, &ids, &vec![None; ids.len()], &versions).await?;
        let mut selected = BTreeMap::new();
        for request in requests {
            let entry = take_enabled(&mut entries, request.id)?;
            let (Some(version), Some(tag)) = (&entry.cached_version, &entry.cached_tag) else {
                return Err(Error::UnavailableVersion {
                    addon: entry.name,
                    version: request
                        .version
                        .clone()
                        .unwrap_or_else(|| "the default".into()),
                });
            };
            let item = Selection {
                addon_id: request.id,
                version: version.clone(),
                tag: tag.clone(),
            };
            selected.insert(entry.name.clone(), entry.install(distro, item)?);
        }
        order(selected).map(Self)
    }

    /// Returns the scripts in stable, dependency-first order.
    pub fn installs(&self) -> &[Install] {
        &self.0
    }

    /// Records a validated selection within the VM creation transaction.
    /// Replays preserve the installation status and reject changed selections.
    pub async fn record_pending(&self, conn: &mut PgConnection, vm_id: Uuid) -> Result<(), Error> {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM virtual_machines WHERE id = $1 FOR UPDATE")
            .bind(vm_id)
            .fetch_one(&mut *conn)
            .await?;
        let stored: BTreeMap<_, _> = sqlx::query_as::<_, (Uuid, String, String)>(
            "SELECT addon_id, version, tag FROM vm_addons WHERE vm_id = $1",
        )
        .bind(vm_id)
        .fetch_all(&mut *conn)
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
            let scripts: Vec<_> = self.0.iter().map(|i| Json(&i.scripts)).collect();
            sqlx::query(
                "INSERT INTO vm_addons
                    (vm_id, addon_id, version, tag, status, install_order, install_scripts)
                 SELECT $1, id, version, tag, 'pending'::addon_status, ordinality, scripts
                 FROM unnest($2::uuid[], $3::text[], $4::text[], $5::jsonb[])
                    WITH ORDINALITY AS s(id, version, tag, scripts)",
            )
            .bind(vm_id)
            .bind(ids)
            .bind(versions)
            .bind(tags)
            .bind(scripts)
            .execute(conn)
            .await?;
        }
        Ok(())
    }

    /// Records a validated selection for agent delivery on a running VM.
    /// Unlike `record_pending`, rows are inserted with `delivery = 'agent'`
    /// and no replay check: the engine's per-VM lease serializes runs.
    pub async fn record_agent_pending(
        &self,
        conn: &mut PgConnection,
        vm_id: Uuid,
    ) -> Result<(), Error> {
        if self.installs().is_empty() {
            return Ok(());
        }
        let ids: Vec<_> = self
            .installs()
            .iter()
            .map(|i| i.selection.addon_id)
            .collect();
        let versions: Vec<_> = self
            .installs()
            .iter()
            .map(|i| i.selection.version.as_str())
            .collect();
        let tags: Vec<_> = self
            .installs()
            .iter()
            .map(|i| i.selection.tag.as_str())
            .collect();
        let scripts: Vec<_> = self.installs().iter().map(|i| Json(&i.scripts)).collect();
        sqlx::query(
            "INSERT INTO vm_addons
                (vm_id, addon_id, version, tag, status, delivery, install_order, install_scripts)
             SELECT $1, id, version, tag, 'pending'::addon_status, 'agent', ordinality, scripts
             FROM unnest($2::uuid[], $3::text[], $4::text[], $5::jsonb[])
                WITH ORDINALITY AS s(id, version, tag, scripts)",
        )
        .bind(vm_id)
        .bind(ids)
        .bind(versions)
        .bind(tags)
        .bind(scripts)
        .execute(conn)
        .await?;
        Ok(())
    }
}

async fn catalog<'db>(
    db: impl PgExecutor<'db>,
    ids: &[Uuid],
    tags: &[Option<&str>],
    versions: &[Option<&str>],
) -> Result<BTreeMap<Uuid, CatalogEntry>, Error> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut seen = BTreeSet::new();
    for id in ids {
        if !seen.insert(*id) {
            return Err(Error::Duplicate(*id));
        }
    }
    Ok(sqlx::query_as::<_, CatalogEntry>(
        "SELECT a.id, a.name, a.manifest, a.enabled,
                v.version AS cached_version, v.tag AS cached_tag
         FROM unnest($1::uuid[], $2::text[], $3::text[]) AS s(id, tag, version)
         JOIN addons a ON a.id = s.id
         LEFT JOIN LATERAL (
            SELECT v.version, v.tag FROM addon_versions v WHERE v.addon_id = a.id
              AND (s.tag IS NULL OR v.tag = s.tag)
              AND (CASE WHEN s.version IS NULL THEN v.tag = a.default_tag
                        ELSE v.version = s.version END)
            ORDER BY (v.tag = a.default_tag) DESC, v.tag COLLATE \"C\"
            LIMIT 1
         ) v ON true",
    )
    .bind(ids)
    .bind(tags)
    .bind(versions)
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|entry| (entry.id, entry))
    .collect())
}

fn take_enabled(
    entries: &mut BTreeMap<Uuid, CatalogEntry>,
    id: Uuid,
) -> Result<CatalogEntry, Error> {
    let entry = entries.remove(&id).ok_or(Error::Unknown(id))?;
    if !entry.enabled {
        return Err(Error::Disabled(id));
    }
    Ok(entry)
}

impl CatalogEntry {
    fn install(&self, distro: &str, selection: Selection) -> Result<(Install, Manifest), Error> {
        let manifest =
            Manifest::from_json(&self.manifest).map_err(|error| Error::Manifest(self.id, error))?;
        if manifest.name != self.name {
            return Err(Error::Name(self.name.clone()));
        }
        let available = match &manifest.version {
            VersionSource::Static { versions } => versions
                .iter()
                .any(|v| v.tag == selection.tag && v.version == selection.version),
            VersionSource::Upstream { .. } => self.cached_version.is_some(),
        };
        if !available {
            return Err(Error::Version {
                addon: self.name.clone(),
                tag: selection.tag,
                version: selection.version,
            });
        }
        let scripts = manifest.scripts.get(distro).ok_or_else(|| Error::Distro {
            addon: self.name.clone(),
            distro: distro.to_owned(),
        })?;
        Ok((
            Install {
                selection,
                scripts: scripts.clone(),
            },
            manifest,
        ))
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
