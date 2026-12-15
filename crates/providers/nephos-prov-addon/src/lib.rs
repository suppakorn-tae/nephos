//! Provider for add-ons: manifest catalog, version lists, install via cloud-init / guest agent.

pub mod agent_install;
pub mod install;
pub mod newer;
pub mod versions;

pub use newer::newer_version;

use nephos_core::addon::{Manifest, ManifestError};
use sqlx::PgPool;

struct Builtin {
    display_name: &'static str,
    default_tag: &'static str,
    json: &'static str,
}

const BUILTINS: &[Builtin] = &[
    Builtin {
        display_name: "Go",
        default_tag: "latest",
        json: include_str!("../manifests/go.json"),
    },
    Builtin {
        display_name: "Node.js (nvm)",
        default_tag: "LTS",
        json: include_str!("../manifests/nodejs.json"),
    },
    Builtin {
        display_name: "Python (uv)",
        default_tag: "latest",
        json: include_str!("../manifests/python.json"),
    },
    Builtin {
        display_name: "Rust (rustup)",
        default_tag: "stable",
        json: include_str!("../manifests/rust.json"),
    },
    Builtin {
        display_name: "Docker",
        default_tag: "stable",
        json: include_str!("../manifests/docker.json"),
    },
    Builtin {
        display_name: "NVIDIA Driver and CUDA",
        default_tag: "latest",
        json: include_str!("../manifests/nvidia-cuda.json"),
    },
];

/// Failure while populating the built-in catalog.
#[derive(Debug, thiserror::Error)]
pub enum SeedError {
    #[error("invalid built-in manifest for {name}: {source}")]
    Manifest {
        name: &'static str,
        source: ManifestError,
    },
    #[error("could not write the built-in add-on catalog: {0}")]
    Database(#[from] sqlx::Error),
}

/// Loads the bundled manifests into a migrated database. A custom entry
/// with a matching name retains ownership of that key.
pub async fn seed_builtins(pool: &PgPool) -> Result<(), SeedError> {
    let mut tx = pool.begin().await?;
    for builtin in BUILTINS {
        let manifest = Manifest::from_json(builtin.json).map_err(|source| SeedError::Manifest {
            name: builtin.display_name,
            source,
        })?;
        sqlx::query(
            "INSERT INTO addons (name, display_name, manifest, builtin, default_tag, requires_device)
             VALUES ($1, $2, $3, true, $4, $5::text::device_kind)
             ON CONFLICT (name) DO UPDATE SET
                display_name = excluded.display_name,
                manifest = excluded.manifest,
                default_tag = excluded.default_tag,
                requires_device = excluded.requires_device,
                enabled = addons.enabled AND addons.manifest = excluded.manifest,
                tested_at = CASE WHEN addons.manifest = excluded.manifest THEN addons.tested_at END
             WHERE addons.builtin AND
                 (addons.display_name, addons.manifest, addons.default_tag, addons.requires_device)
                 IS DISTINCT FROM
                 (excluded.display_name, excluded.manifest, excluded.default_tag, excluded.requires_device)",
        )
        .bind(&manifest.name)
        .bind(builtin.display_name)
        .bind(builtin.json)
        .bind(builtin.default_tag)
        .bind(manifest.devices.first())
        .execute(&mut *tx)
        .await?;

        let distros: Vec<_> = manifest.scripts.keys().map(String::as_str).collect();
        sqlx::query(
            "DELETE FROM addon_distros d USING addons a
             WHERE a.name = $1 AND a.builtin AND d.addon_id = a.id
               AND d.distro <> ALL($2)",
        )
        .bind(&manifest.name)
        .bind(&distros)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO addon_distros (addon_id, distro)
             SELECT a.id, distro FROM addons a CROSS JOIN unnest($2::text[]) AS distro
             WHERE a.name = $1 AND a.builtin
             ON CONFLICT DO NOTHING",
        )
        .bind(&manifest.name)
        .bind(&distros)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests;
