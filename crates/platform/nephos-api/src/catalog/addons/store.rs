//! Queries and atomic writes for the add-on catalog and its version cache.

use std::collections::BTreeMap;

use nephos_core::addon::{Manifest, VersionSource};
use sqlx::{PgConnection, PgExecutor, PgPool};
use uuid::Uuid;

use super::{AddonError, AddonView, CatalogRow, CreateAddon, EditAddon, Error};

async fn read<'db>(
    db: impl PgExecutor<'db>,
    admin: bool,
    id: Option<Uuid>,
) -> Result<Vec<CatalogRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT a.id, a.name, coalesce(a.title_override, a.display_name) AS title,
                a.description, a.enabled, a.builtin, a.default_tag, a.manifest,
                coalesce((
                    SELECT jsonb_agg(jsonb_build_object('tag', v.tag, 'version', v.version)
                                     ORDER BY v.tag COLLATE \"C\")
                    FROM addon_versions v WHERE v.addon_id = a.id
                ), '[]'::jsonb) AS versions
         FROM addons a WHERE ($1 OR a.enabled) AND ($2::uuid IS NULL OR a.id = $2)
         ORDER BY a.name",
    )
    .bind(admin)
    .bind(id)
    .fetch_all(db)
    .await
}

pub(super) async fn list(pool: &PgPool, admin: bool) -> Result<Vec<CatalogRow>, sqlx::Error> {
    read(pool, admin, None).await
}

pub(super) async fn create(pool: &PgPool, input: CreateAddon) -> Result<AddonView, AddonError> {
    let manifest = StaticManifest::new(input.manifest)?;
    let mut tx = pool.begin().await?;
    let id = sqlx::query_scalar(
        "INSERT INTO addons (name, display_name, description, manifest, default_tag, requires_device)
         VALUES ($1, $2, $3, $4, $5, $6::text::device_kind)
         ON CONFLICT (name) DO NOTHING RETURNING id",
    )
    .bind(&manifest.parsed.name)
    .bind(&input.title)
    .bind(&input.description)
    .bind(&manifest.json)
    .bind(&manifest.default_tag)
    .bind(manifest.parsed.devices.first())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::Conflict("an add-on already uses this name"))?;
    manifest.sync_catalog(&mut tx, id).await?;
    let view = read_one(&mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}

pub(super) async fn edit(
    pool: &PgPool,
    id: Uuid,
    input: EditAddon,
) -> Result<AddonView, AddonError> {
    let replacement = input.manifest.map(StaticManifest::new).transpose()?;
    let mut tx = pool.begin().await?;
    let (name, builtin, current): (String, bool, String) = sqlx::query_as(
        "SELECT name, builtin, manifest FROM addons WHERE id = $1 FOR NO KEY UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AddonError::NotFound)?;

    if let Some(manifest) = replacement {
        if builtin || name != manifest.parsed.name {
            return Err(AddonError::Invalid(
                "only custom manifests can be replaced, and their name must stay the same".into(),
            ));
        }
        if current != manifest.json {
            sqlx::query(
                "UPDATE addons SET manifest = $2, default_tag = $3,
                    requires_device = $4::text::device_kind, tested_at = NULL, enabled = false
                 WHERE id = $1",
            )
            .bind(id)
            .bind(&manifest.json)
            .bind(&manifest.default_tag)
            .bind(manifest.parsed.devices.first())
            .execute(&mut *tx)
            .await?;
            manifest.sync_catalog(&mut tx, id).await?;
        }
    }

    let updated = sqlx::query(
        "UPDATE addons SET
             title_override = CASE WHEN builtin THEN coalesce($2, title_override) ELSE title_override END,
             display_name = CASE WHEN builtin THEN display_name ELSE coalesce($2, display_name) END,
             description = coalesce($3, description),
             enabled = coalesce($4, enabled)
         WHERE id = $1 AND ($4 IS DISTINCT FROM true OR tested_at IS NOT NULL)",
    )
    .bind(id)
    .bind(input.title)
    .bind(input.description)
    .bind(input.enabled)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(AddonError::Invalid(
            "the current manifest must pass a scratch install before enabling".into(),
        ));
    }
    let view = read_one(&mut tx, id).await?;
    tx.commit().await?;
    Ok(view)
}

async fn read_one(db: &mut PgConnection, id: Uuid) -> Result<AddonView, AddonError> {
    read(db, true, Some(id))
        .await?
        .pop()
        .ok_or(AddonError::NotFound)?
        .view(true)
}

struct StaticManifest {
    parsed: Manifest,
    json: String,
    default_tag: String,
    versions: BTreeMap<String, String>,
}

impl StaticManifest {
    fn new(manifest: Manifest) -> Result<Self, AddonError> {
        let json = serde_json::to_string(&manifest).map_err(|e| Error::Internal(e.to_string()))?;
        let parsed = Manifest::from_json(&json).map_err(|e| AddonError::Invalid(e.to_string()))?;
        // The version worker's trust policy permits only bundled upstream manifests.
        let VersionSource::Static { versions } = &parsed.version else {
            return Err(AddonError::Invalid(
                "custom manifests require static versions".into(),
            ));
        };
        let default_tag = versions
            .iter()
            .find(|v| v.preferred)
            .ok_or_else(|| AddonError::Invalid("select a preferred version".into()))?
            .tag
            .clone();

        if parsed
            .scripts
            .keys()
            .any(|distro| !distro.bytes().all(|c| c.is_ascii_lowercase()))
        {
            return Err(AddonError::Invalid(
                "catalog distro families must use lowercase letters".into(),
            ));
        }
        if parsed
            .devices
            .iter()
            .any(|device| !matches!(device.as_str(), "gpu" | "pci" | "usb"))
        {
            return Err(AddonError::Invalid(
                "catalog device requirements must be gpu, pci or usb".into(),
            ));
        }

        let mut cache: BTreeMap<_, _> = versions
            .iter()
            .map(|v| (v.version.clone(), v.version.clone()))
            .collect();
        for version in versions {
            if let Some(previous) = cache.insert(version.tag.clone(), version.version.clone())
                && previous != version.version
            {
                return Err(AddonError::Invalid(format!(
                    "ambiguous version tag {:?}",
                    version.tag
                )));
            }
        }
        Ok(Self {
            parsed,
            json,
            default_tag,
            versions: cache,
        })
    }

    async fn sync_catalog(&self, db: &mut PgConnection, id: Uuid) -> Result<(), AddonError> {
        let dependencies: Vec<_> = self
            .parsed
            .requires
            .iter()
            .map(|r| r.addon.as_str())
            .collect();
        let distros: Vec<_> = self.parsed.scripts.keys().map(String::as_str).collect();
        let (tags, versions): (Vec<_>, Vec<_>) = self
            .versions
            .iter()
            .map(|(tag, version)| (tag.as_str(), version.as_str()))
            .unzip();
        sqlx::query("DELETE FROM addon_dependencies WHERE addon_id = $1")
            .bind(id)
            .execute(&mut *db)
            .await?;
        let inserted = sqlx::query(
            "INSERT INTO addon_dependencies (addon_id, depends_on_id)
             SELECT $1, id FROM addons WHERE name = ANY($2) AND id <> $1",
        )
        .bind(id)
        .bind(&dependencies)
        .execute(&mut *db)
        .await?;
        if inserted.rows_affected() != dependencies.len() as u64 {
            return Err(AddonError::Invalid(
                "required add-ons must exist and cannot reference themselves".into(),
            ));
        }
        sqlx::query("DELETE FROM addon_distros WHERE addon_id = $1")
            .bind(id)
            .execute(&mut *db)
            .await?;
        sqlx::query("INSERT INTO addon_distros (addon_id, distro) SELECT $1, unnest($2::text[])")
            .bind(id)
            .bind(&distros)
            .execute(&mut *db)
            .await?;
        sqlx::query("DELETE FROM addon_versions WHERE addon_id = $1")
            .bind(id)
            .execute(&mut *db)
            .await?;
        sqlx::query(
            "INSERT INTO addon_versions (addon_id, tag, version)
             SELECT $1, tag, version FROM unnest($2::text[], $3::text[]) AS v(tag, version)",
        )
        .bind(id)
        .bind(&tags)
        .bind(&versions)
        .execute(db)
        .await?;
        Ok(())
    }
}
