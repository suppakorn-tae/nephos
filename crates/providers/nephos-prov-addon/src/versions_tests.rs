//! Upstream format fixtures and database refresh tests without HTTP.

use std::{collections::BTreeMap, io::Write};

use flate2::{Compression, write::GzEncoder};
use time::OffsetDateTime;

use super::*;
use crate::{seed_builtins, tests::fresh_database};

pub(super) const NODE: &[u8] = br#"[
    {"version":"v22.10.0","lts":"Jod","files":["linux-x64"]},
    {"version":"v22.9.0","lts":"Jod","files":["linux-x64"]},
    {"version":"v23.0.0","lts":false,"files":["linux-x64"]},
    {"version":"v24.0.0","lts":false,"files":["win-x64"]},
    {"version":"v25.0.0-rc.1","lts":false,"files":["linux-x64"]}
]"#;
const NODE_UPDATED: &[u8] = br#"[
    {"version":"v23.1.0","lts":false,"files":["linux-x64"]},
    {"version":"v22.10.0","lts":"Jod","files":["linux-x64"]}
]"#;
const GO: &[u8] = br#"[
    {"version":"go1.25.10","stable":true,"files":[{"filename":"go1.25.10.linux-amd64.tar.gz"}]},
    {"version":"go1.25.9","stable":true,"files":[{"filename":"go1.25.9.linux-amd64.tar.gz"}]},
    {"version":"go1.20","stable":true,"files":[{"filename":"go1.20.linux-amd64.tar.gz"}]},
    {"version":"go1.26rc1","stable":false,"files":[]}
]"#;
const RUST: &[u8] = br#"[
    {"tag_name":"1.92.0","draft":false,"prerelease":false,"assets":[]},
    {"tag_name":"1.93.0","draft":false,"prerelease":true,"assets":[]}
]"#;
pub(super) const PYTHON: &[u8] = br#"[
    {"tag_name":"20251209","draft":false,"prerelease":false,"assets":[
        {"name":"cpython-3.14.2+20251209-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz"},
        {"name":"cpython-3.13.11+20251209-x86_64-unknown-linux-gnu-install_only.tar.gz"},
        {"name":"cpython-3.15.0a2+20251209-x86_64-unknown-linux-gnu-install_only.tar.gz"},
        {"name":"cpython-3.16.0+20251209-x86_64-pc-windows-msvc-install_only.tar.gz"}
    ]}
]"#;
const PACKAGES: &[u8] = b"Package: docker-ce\nVersion: 5:29.1.3-1~ubuntu.24.04~noble\n\n\
Package: docker-ce-cli\nVersion: 5:29.1.3-1~ubuntu.24.04~noble\n\n\
Package: containerd.io\nVersion: 1.7.28-1~ubuntu.24.04~noble\n\n\
Package: docker-ce\nVersion: 5:29.2.0-1~ubuntu.24.04~noble\n\n\
Package: cuda-toolkit-13-1\nVersion: 13.1.0-1\n\n\
Package: cuda-toolkit-13-1-config-common\nVersion: 13.1.1-1\n";
const DOCKER_NEWEST: &[u8] = b"Package: docker-ce-cli\nVersion: 5:29.2.0-1~ubuntu.24.04~noble\n";
const DOCKER_OLD: &[u8] = b"Package: docker-ce\nVersion: 5:29.0.0-1~ubuntu.24.04~noble\n\n\
Package: docker-ce-cli\nVersion: 5:29.0.0-1~ubuntu.24.04~noble\n";

/// One uv catalog entry in the shape uv publishes: the URL and build ID
/// identify the exact artifact uv downloads.
pub(super) fn uv_entry(minor: u64, patch: u64, os: &str, build: &str) -> serde_json::Value {
    let version = format!("3.{minor}.{patch}");
    serde_json::json!({
        "name": "cpython", "os": os,
        "arch": {"family": "x86_64"},
        "libc": if os == "linux" { "gnu" } else { "none" },
        "prerelease": "", "major": 3, "minor": minor, "patch": patch,
        "url": format!(
            "https://github.com/astral-sh/python-build-standalone/releases/download/\
             {build}/cpython-{version}%2B{build}-x86_64-unknown-linux-gnu-install_only.tar.gz"
        ),
        "sha256": "a".repeat(64),
        "variant": null,
        "build": build,
    })
}

/// A catalog covering the builds of the PYTHON fixture (build 20251209).
pub(super) fn uv_catalog() -> Vec<u8> {
    serde_json::json!({
        "cpython-3.14.2-linux-x86_64-gnu": uv_entry(14, 2, "linux", "20251209"),
        "cpython-3.13.11-linux-x86_64-gnu": uv_entry(13, 11, "linux", "20251209"),
        "cpython-3.15.3-windows-x86_64-none": uv_entry(15, 3, "windows", "20251209"),
    })
    .to_string()
    .into_bytes()
}

pub(super) fn parse(
    addon: &str,
    default: &'static str,
    body: &[u8],
) -> Result<BTreeMap<String, Version>, RefreshError> {
    parse::parse(addon, default, body, Some(&uv_catalog())).map(|snapshot| snapshot.rows)
}

fn gzip(text: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(text).unwrap();
    encoder.finish().unwrap()
}

#[test]
fn upstream_fixtures_resolve_exact_versions_and_aliases() {
    type Fixture<'a> = (&'a str, &'static str, &'a [u8], &'a [(&'a str, &'a str)]);
    let packages = gzip(PACKAGES);
    let fixtures: [Fixture<'_>; 6] = [
        (
            "go",
            "latest",
            GO,
            &[
                ("latest", "1.25.10"),
                ("1.25.9", "1.25.9"),
                ("1.25.10", "1.25.10"),
            ],
        ),
        (
            "nodejs",
            "LTS",
            NODE,
            &[
                ("latest", "23.0.0"),
                ("LTS", "22.10.0"),
                ("22.10.0", "22.10.0"),
                ("22.9.0", "22.9.0"),
                ("23.0.0", "23.0.0"),
            ],
        ),
        (
            "rust",
            "stable",
            RUST,
            &[
                ("latest", "1.92.0"),
                ("stable", "1.92.0"),
                ("1.92.0", "1.92.0"),
            ],
        ),
        (
            "python",
            "latest",
            PYTHON,
            &[
                ("latest", "3.14.2"),
                ("3.14.2", "3.14.2"),
                ("3.13.11", "3.13.11"),
            ],
        ),
        (
            "docker",
            "stable",
            &packages,
            &[
                ("latest", "29.1.3"),
                ("stable", "29.1.3"),
                ("29.1.3", "29.1.3"),
            ],
        ),
        (
            "nvidia-cuda",
            "latest",
            &packages,
            &[("latest", "13.1.0"), ("13.1.0", "13.1.0")],
        ),
    ];
    for (addon, default, body, expected) in fixtures {
        let expected = expected
            .iter()
            .map(|&(tag, version)| (tag.into(), Version::parse(version).unwrap()))
            .collect();
        assert_eq!(parse(addon, default, body).unwrap(), expected, "{addon}");
    }
    assert!(parse("docker", "stable", &packages[..packages.len() - 4]).is_err());
}

#[test]
fn package_revisions_distinguish_other_builds_from_malformed_entries() {
    let other_docker_build = b"Package: docker-ce-cli\nVersion: 5:29.2.0-2~ubuntu.24.04~noble\n";
    let packages = gzip(&[PACKAGES, b"\n", other_docker_build].concat());
    let versions = parse("docker", "stable", &packages).unwrap();
    assert_eq!(versions["latest"], Version::new(29, 1, 3));

    for version in ["13.1.0-", "13.1.0", "x:13.1.0-1", "13.1.0-1junk"] {
        let package = format!("Package: cuda-toolkit-13-1\nVersion: {version}\n");
        let packages = gzip(&[PACKAGES, b"\n", package.as_bytes()].concat());
        assert!(matches!(
            parse("nvidia-cuda", "latest", &packages),
            Err(RefreshError::Version(skipped)) if skipped == version
        ));
    }
}

pub(super) async fn snapshot(pool: &PgPool) -> Vec<(String, String, String, OffsetDateTime)> {
    sqlx::query_as(
        "SELECT a.name, v.tag, v.version, v.resolved_at FROM addon_versions v
         JOIN addons a ON a.id = v.addon_id ORDER BY a.name, v.tag COLLATE \"C\"",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

pub(super) async fn age_cache(pool: &PgPool, name: &str) {
    sqlx::query(
        "UPDATE addon_versions SET resolved_at = now() - interval '25 hours'
         WHERE addon_id = (SELECT id FROM addons WHERE name = $1)",
    )
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
}

fn docker() -> &'static Builtin {
    BUILTINS
        .iter()
        .find(|entry| entry.display_name == "Docker")
        .unwrap()
}

async fn docker_release(pool: &PgPool, compressed: &[u8]) -> Vec<u8> {
    let digest: String = sqlx::query_scalar("SELECT encode(sha256($1::bytea), 'hex')")
        .bind(compressed)
        .fetch_one(pool)
        .await
        .unwrap();
    format!(
        "SHA256:\n {digest} {} stable/binary-amd64/Packages.gz\n",
        compressed.len()
    )
    .into_bytes()
}

async fn refresh_docker(pool: &PgPool, compressed: &[u8]) -> Result<(), RefreshError> {
    let release = docker_release(pool, compressed).await;
    refresh_docker_index(pool, compressed, &release).await
}

async fn refresh_docker_index(
    pool: &PgPool,
    compressed: &[u8],
    release: &[u8],
) -> Result<(), RefreshError> {
    refresh(pool, docker(), async |url| match url.as_str() {
        DOCKER_RELEASE => Ok(release.to_vec()),
        "https://download.docker.com/linux/ubuntu/dists/noble/stable/binary-amd64/Packages.gz" => {
            Ok(compressed.to_vec())
        }
        _ => panic!("unexpected Docker request {url}"),
    })
    .await
}

async fn populate_docker_cache(pool: &PgPool) -> Vec<u8> {
    let complete = gzip(&[PACKAGES, b"\n", DOCKER_NEWEST].concat());
    refresh_docker(pool, &complete).await.unwrap();
    age_cache(pool, "docker").await;
    complete
}

pub(super) fn node() -> &'static Builtin {
    BUILTINS
        .iter()
        .find(|entry| entry.default_tag == "LTS")
        .unwrap()
}

pub(super) async fn node_fixture(url: String) -> Result<Vec<u8>, RefreshError> {
    assert_eq!(url, "https://nodejs.org/dist/index.json");
    Ok(NODE.to_vec())
}

#[tokio::test]
async fn due_refresh_replaces_only_the_target_and_skips_fresh_entries() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    refresh(pool, node(), node_fixture).await.unwrap();
    sqlx::query(
        "INSERT INTO addon_versions (addon_id, tag, version)
         SELECT id, 'latest', '1.25.9' FROM addons WHERE name = 'go'",
    )
    .execute(pool)
    .await
    .unwrap();

    let initial = snapshot(pool).await;
    refresh(pool, node(), async |_| {
        panic!("fresh cache should not fetch")
    })
    .await
    .unwrap();
    assert_eq!(snapshot(pool).await, initial);

    age_cache(pool, "nodejs").await;
    refresh(pool, node(), async |_| Ok(NODE_UPDATED.to_vec()))
        .await
        .unwrap();
    let current = snapshot(pool).await;
    assert_eq!(current[0], initial[0]);
    // NODE_UPDATED is a subset that still offers newer versions, so it cannot
    // prove the cached exact versions withdrawn: they stay installable.
    assert_eq!(
        current[1..]
            .iter()
            .map(|(_, tag, version, _)| (tag.as_str(), version.as_str()))
            .collect::<Vec<_>>(),
        [
            ("22.10.0", "22.10.0"),
            ("22.9.0", "22.9.0"),
            ("23.0.0", "23.0.0"),
            ("23.1.0", "23.1.0"),
            ("LTS", "22.10.0"),
            ("latest", "23.1.0")
        ]
    );
}

#[tokio::test]
async fn failed_fetch_or_invalid_feed_preserves_cache_and_timestamp() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    refresh(pool, node(), node_fixture).await.unwrap();
    age_cache(pool, "nodejs").await;
    let initial = snapshot(pool).await;

    let result = refresh(pool, node(), async |_| {
        Err(RefreshError::Status(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
        ))
    })
    .await;
    assert!(matches!(result, Err(RefreshError::Status(_))));
    assert_eq!(snapshot(pool).await, initial);

    for body in [
        b"not JSON".as_slice(),
        &NODE_UPDATED[..NODE_UPDATED.len() - 1],
        b"[{\"version\":\"v25.0.0\",\"lts\":false,\"files\":[\"linux-x64\"]}]",
    ] {
        assert!(
            refresh(pool, node(), async |_| Ok(body.to_vec()))
                .await
                .is_err()
        );
        assert_eq!(snapshot(pool).await, initial);
    }

    let bad_version = std::str::from_utf8(NODE)
        .unwrap()
        .replace("v22.9.0", "v22.9.o");
    let result = refresh(pool, node(), async |_| Ok(bad_version.as_bytes().to_vec())).await;
    assert!(matches!(result, Err(RefreshError::Version(version)) if version == "22.9.o"));
    assert_eq!(snapshot(pool).await, initial);
}

#[tokio::test]
async fn malformed_docker_cli_stanza_preserves_newest_release_and_aliases() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    populate_docker_cache(pool).await;
    let initial = snapshot(pool).await;
    for tag in ["29.2.0", "latest", "stable"] {
        assert!(
            initial
                .iter()
                .any(|(_, key, version, _)| key == tag && version == "29.2.0")
        );
    }

    let malformed = gzip(&[PACKAGES, b"\nPackage: docker-ce-cli\n"].concat());
    let result = refresh_docker(pool, &malformed).await;
    assert_eq!(snapshot(pool).await, initial);
    assert!(matches!(
        result,
        Err(RefreshError::PackageField(_, "Version"))
    ));
}

#[tokio::test]
async fn malformed_docker_versions_preserve_the_cache_and_timestamp() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    populate_docker_cache(pool).await;
    let initial = snapshot(pool).await;
    let tags: Vec<_> = initial
        .iter()
        .map(|(_, tag, version, _)| (tag.as_str(), version.as_str()))
        .collect();
    assert_eq!(
        tags,
        [
            ("29.1.3", "29.1.3"),
            ("29.2.0", "29.2.0"),
            ("latest", "29.2.0"),
            ("stable", "29.2.0"),
        ],
    );

    let packages = std::str::from_utf8(PACKAGES).unwrap();
    for version in [
        "5:29.1.3-",
        "",
        "5:29.1.3",
        "5:29.1.3--1~ubuntu.24.04~noble",
        "x:29.1.3-1~ubuntu.24.04~noble",
        "5:29.1.3junk-1~ubuntu.24.04~noble",
        "5:29.1.3-1~ubuntu.24.04~noblejunk",
        "5:29.1.3-1~ubuntu.24.04~noble!",
    ] {
        let packages = packages.replacen("5:29.1.3-1~ubuntu.24.04~noble", version, 1);
        let malformed = gzip(&[packages.as_bytes(), b"\n", DOCKER_NEWEST].concat());
        let result = refresh_docker(pool, &malformed).await;
        assert_eq!(snapshot(pool).await, initial, "{version:?}");
        let error = result.unwrap_err();
        if version.is_empty() {
            assert!(matches!(error, RefreshError::PackageField(1, "Version")));
        } else {
            assert!(matches!(&error, RefreshError::Version(skipped) if skipped == version));
        }
        assert!(error.to_string().starts_with("skipped "));
    }
}

#[tokio::test]
async fn partial_docker_indexes_preserve_the_cache() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    let complete = populate_docker_cache(pool).await;
    let initial = snapshot(pool).await;

    assert!(
        refresh_docker(pool, &complete[..complete.len() - 4])
            .await
            .is_err()
    );
    assert_eq!(snapshot(pool).await, initial);
    let release = docker_release(pool, &complete).await;
    assert!(matches!(
        refresh_docker_index(pool, &gzip(PACKAGES), &release).await,
        Err(RefreshError::PackageChecksum)
    ));
    assert_eq!(snapshot(pool).await, initial);
}

#[tokio::test]
async fn empty_indexes_preserve_rows_and_timestamps() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    populate_docker_cache(pool).await;
    refresh(pool, node(), node_fixture).await.unwrap();
    age_cache(pool, "nodejs").await;
    let initial = snapshot(pool).await;

    for body in [b"".as_slice(), b" \t\n\n  "] {
        assert!(matches!(
            refresh_docker(pool, &gzip(body)).await,
            Err(RefreshError::Empty("latest"))
        ));
        assert_eq!(snapshot(pool).await, initial);
    }

    assert!(matches!(
        refresh(pool, node(), async |_| Ok(b"[]".to_vec())).await,
        Err(RefreshError::Empty("latest"))
    ));
    assert_eq!(snapshot(pool).await, initial);
}

#[tokio::test]
async fn verified_docker_withdrawal_replaces_aliases_and_exact_versions() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    let original_index = populate_docker_cache(pool).await;
    let initial = snapshot(pool).await;
    let without_withdrawn = String::from_utf8(PACKAGES.to_vec()).unwrap().replace(
        "Package: docker-ce\nVersion: 5:29.2.0-1~ubuntu.24.04~noble\n\n",
        "",
    );
    let withdrawn = gzip(without_withdrawn.as_bytes());

    // A valid gzip with the same size still needs to match the repository digest.
    let old_release = docker_release(pool, &original_index).await;
    let old_release = String::from_utf8(old_release).unwrap().replace(
        &format!(" {} ", original_index.len()),
        &format!(" {} ", withdrawn.len()),
    );
    let result = refresh_docker_index(pool, &withdrawn, old_release.as_bytes()).await;
    assert!(matches!(result, Err(RefreshError::PackageChecksum)));
    assert_eq!(snapshot(pool).await, initial);

    refresh_docker(pool, &withdrawn).await.unwrap();
    let current = snapshot(pool).await;
    assert_eq!(
        current
            .iter()
            .map(|(_, tag, _, _)| tag.as_str())
            .collect::<Vec<_>>(),
        ["29.1.3", "latest", "stable"]
    );
    assert!(
        current
            .iter()
            .all(|(_, _, version, resolved)| { version == "29.1.3" && *resolved > initial[0].3 })
    );
}

#[tokio::test]
async fn malformed_containerd_preserves_exact_versions_and_freshness() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    let newest = [PACKAGES, b"\n", DOCKER_NEWEST].concat();
    let complete = gzip(&[&newest[..], b"\n", DOCKER_OLD].concat());
    refresh_docker(pool, &complete).await.unwrap();
    age_cache(pool, "docker").await;
    let initial = snapshot(pool).await;
    assert!(initial.iter().any(|(_, tag, _, _)| tag == "29.0.0"));

    let newest = String::from_utf8(newest).unwrap();
    for malformed in [
        "1.7.27-",
        "x:1.7.27-1",
        "2147483648:1.7.27-1",
        "v1.7.27-1",
        "1.7.27-1_",
    ] {
        let body = gzip(
            newest
                .replace("1.7.28-1~ubuntu.24.04~noble", malformed)
                .as_bytes(),
        );
        assert!(matches!(
            refresh_docker(pool, &body).await,
            Err(RefreshError::Version(value)) if value == malformed
        ));
        assert_eq!(snapshot(pool).await, initial);
    }
}

#[tokio::test]
async fn python_refresh_bounds_release_page_and_resolves_the_uv_catalog() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    let python = BUILTINS
        .iter()
        .find(|addon| addon.display_name == "Python (uv)")
        .unwrap();
    // The installer is unpinned: it installs the same latest uv that the
    // refresh resolves the catalog from, so both can advance together.
    let manifest = Manifest::from_json(python.json).unwrap();
    let install = &manifest.scripts["ubuntu"].install;
    assert!(install.contains("https://astral.sh/uv/install.sh"));
    assert!(!install.contains("astral.sh/uv/0."));
    let uv_tag = "0.16.0";
    let catalog_url = format!(
        "https://raw.githubusercontent.com/astral-sh/uv/{uv_tag}/crates/uv-python-managed/download-metadata.json"
    );
    let feed = String::from_utf8(PYTHON.to_vec())
        .unwrap()
        .replace("3.15.0a2+", "3.15.3+");
    let requested = std::cell::RefCell::new(Vec::new());
    let fetch = |url: String| {
        let body = if url
            == "https://api.github.com/repos/astral-sh/python-build-standalone/releases?per_page=10"
        {
            feed.as_bytes().to_vec()
        } else if url == UV_LATEST_RELEASE {
            format!(r#"{{"tag_name":"{uv_tag}"}}"#).into_bytes()
        } else if url == catalog_url {
            uv_catalog()
        } else {
            panic!("unexpected Python request {url}");
        };
        requested.borrow_mut().push(url);
        std::future::ready(Ok(body))
    };
    // Seed a fresh install and check that an older refresh's unsupported
    // alias can also be repaired when the cache next becomes due.
    refresh(pool, python, fetch).await.unwrap();
    assert_eq!(requested.borrow().len(), 3);
    let seeded = snapshot(pool).await;
    assert_eq!(seeded.len(), 3);
    assert!(
        seeded
            .iter()
            .any(|(_, tag, version, _)| tag == "latest" && version == "3.14.2")
    );
    assert!(seeded.iter().all(|(_, _, version, _)| version != "3.15.3"));
    sqlx::query("UPDATE addon_versions SET version = '3.15.3' WHERE tag = 'latest'")
        .execute(pool)
        .await
        .unwrap();
    age_cache(pool, "python").await;
    refresh(pool, python, fetch).await.unwrap();
    assert_eq!(
        snapshot(pool)
            .await
            .into_iter()
            .map(|(_, tag, version, _)| (tag, version))
            .collect::<Vec<_>>(),
        seeded
            .into_iter()
            .map(|(_, tag, version, _)| (tag, version))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn simultaneous_due_refreshers_fetch_once_per_addon() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    refresh(pool, node(), node_fixture).await.unwrap();
    age_cache(pool, "nodejs").await;

    let started = tokio::sync::Notify::new();
    let resume = tokio::sync::Notify::new();
    let first = refresh(pool, node(), async |_| {
        started.notify_one();
        resume.notified().await;
        Ok(NODE_UPDATED.to_vec())
    });
    let second = async {
        started.notified().await;
        refresh(pool, node(), async |_| {
            panic!("concurrent refresher fetched Node.js")
        })
        .await
        .unwrap();
        resume.notify_one();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(first, second)
    })
    .await
    .unwrap();
    result.unwrap();
    assert!(
        snapshot(pool)
            .await
            .iter()
            .any(|(_, tag, version, _)| tag == "latest" && version == "23.1.0")
    );
}

#[tokio::test]
async fn catalog_row_lock_timeout_allows_later_addons_to_refresh() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    refresh(pool, node(), node_fixture).await.unwrap();
    age_cache(pool, "nodejs").await;
    let node_before = snapshot(pool).await;
    let mut locked = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM addons WHERE name = 'nodejs' FOR UPDATE")
        .execute(&mut *locked)
        .await
        .unwrap();

    let node_fetches = std::cell::Cell::new(0);
    tokio::time::timeout(
        Duration::from_secs(5),
        refresh_all(pool, async |url| {
            if url == "https://nodejs.org/dist/index.json" {
                node_fetches.set(node_fetches.get() + 1);
                Ok(NODE_UPDATED.to_vec())
            } else if url == "https://api.github.com/repos/rust-lang/rust/releases" {
                Ok(RUST.to_vec())
            } else {
                Err(RefreshError::Status(
                    reqwest::StatusCode::SERVICE_UNAVAILABLE,
                ))
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(node_fetches.get(), 1);
    let current = snapshot(pool).await;
    assert_eq!(
        current
            .iter()
            .filter(|row| row.0 == "nodejs")
            .cloned()
            .collect::<Vec<_>>(),
        node_before
    );
    assert!(
        current
            .iter()
            .any(|(addon, tag, version, _)| addon == "rust"
                && tag == "stable"
                && version == "1.92.0")
    );
    locked.rollback().await.unwrap();
    refresh(pool, node(), async |_| Ok(NODE_UPDATED.to_vec()))
        .await
        .unwrap();
    assert!(
        snapshot(pool)
            .await
            .iter()
            .any(|(addon, tag, version, _)| addon == "nodejs"
                && tag == "latest"
                && version == "23.1.0")
    );
}

#[test]
fn malformed_lts_codenames_and_python_build_ids_are_rejected() {
    let node = std::str::from_utf8(NODE).unwrap();
    for codename in [" ", " Jod", "Jod ", "J0d", "Jod\t", "jod"] {
        let feed = node.replace("\"Jod\"", &serde_json::to_string(codename).unwrap());
        assert!(matches!(
            parse("nodejs", "LTS", feed.as_bytes()),
            Err(RefreshError::Lts(_))
        ));
    }
    let python = std::str::from_utf8(PYTHON).unwrap();
    for build_id in ["", "broken", "20251208"] {
        let feed = python.replace("3.14.2+20251209", &format!("99.0.0+{build_id}"));
        assert!(matches!(
            parse("python", "latest", feed.as_bytes()),
            Err(RefreshError::Version(_))
        ));
    }
}

#[test]
fn cuda_lists_only_the_package_name_constructed_by_the_installer() {
    let packages = gzip(
        &[
            PACKAGES,
            b"\nPackage: cuda-toolkit-13-01\nVersion: 13.1.1-1\n",
        ]
        .concat(),
    );
    let rows = parse("nvidia-cuda", "latest", &packages).unwrap();
    assert_eq!(rows["latest"], Version::new(13, 1, 0));
    assert!(!rows.contains_key("13.1.1"));
}

#[test]
fn parsing_and_decompression_use_the_blocking_executor() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        // Occupy the only blocking thread and poll the real parser once. A
        // parser running inline on the async thread would already be ready.
        let (release, occupied) = std::sync::mpsc::channel();
        let (started, running) = tokio::sync::oneshot::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            occupied.recv().ok();
        });
        running.await.unwrap();
        let mut parser =
            std::pin::pin!(parse_feed("docker".into(), "stable", gzip(PACKAGES), None));
        std::future::poll_fn(|cx| {
            assert!(parser.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        release.send(()).unwrap();
        assert_eq!(
            parser.await.unwrap().0.rows["stable"],
            Version::new(29, 1, 3)
        );
        blocker.await.unwrap();
    });
}
