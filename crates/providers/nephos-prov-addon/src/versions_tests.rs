//! Upstream format fixtures and database refresh tests without HTTP.

use std::io::Write;

use flate2::{Compression, write::GzEncoder};
use time::OffsetDateTime;

use super::*;
use crate::{seed_builtins, tests::fresh_database};

const NODE: &[u8] = br#"[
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
const PYTHON: &[u8] = br#"[
    {"tag_name":"20251209","draft":false,"prerelease":false,"assets":[
        {"name":"cpython-3.14.2+20251209-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz"},
        {"name":"cpython-3.13.11+20251209-x86_64-unknown-linux-gnu-install_only.tar.gz"},
        {"name":"cpython-3.15.0a2+20251209-x86_64-unknown-linux-gnu-install_only.tar.gz"},
        {"name":"cpython-3.16.0+20251209-x86_64-pc-windows-msvc-install_only.tar.gz"}
    ]}
]"#;
const PACKAGES: &[u8] = b"Package: docker-ce\nVersion: 5:29.1.3-1~ubuntu.24.04~noble\n\n\
Package: docker-ce-cli\nVersion: 5:29.1.3-1~ubuntu.24.04~noble\n\n\
Package: docker-ce\nVersion: 5:29.2.0-1~ubuntu.24.04~noble\n\n\
Package: cuda-toolkit-13-1\nVersion: 13.1.0-1\n\n\
Package: cuda-toolkit-13-1-config-common\nVersion: 13.1.1-1\n";
const DOCKER_NEWEST: &[u8] = b"Package: docker-ce-cli\nVersion: 5:29.2.0-1~ubuntu.24.04~noble\n";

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

async fn snapshot(pool: &PgPool) -> Vec<(String, String, String, OffsetDateTime)> {
    sqlx::query_as(
        "SELECT a.name, v.tag, v.version, v.resolved_at FROM addon_versions v
         JOIN addons a ON a.id = v.addon_id ORDER BY a.name, v.tag COLLATE \"C\"",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn age_cache(pool: &PgPool, name: &str) {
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

async fn populate_docker_cache(pool: &PgPool) -> Vec<u8> {
    let complete = gzip(&[PACKAGES, b"\n", DOCKER_NEWEST].concat());
    refresh(pool, docker(), async |_| Ok(complete.clone()))
        .await
        .unwrap();
    age_cache(pool, "docker").await;
    complete
}

fn node() -> &'static Builtin {
    BUILTINS
        .iter()
        .find(|entry| entry.default_tag == "LTS")
        .unwrap()
}

async fn node_fixture(url: String) -> Result<Vec<u8>, RefreshError> {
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
    assert_eq!(
        current[1..]
            .iter()
            .map(|(_, tag, version, _)| (tag.as_str(), version.as_str()))
            .collect::<Vec<_>>(),
        [
            ("22.10.0", "22.10.0"),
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
    let result = refresh(pool, node(), async |_| Ok(bad_version.into_bytes())).await;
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
    let result = refresh(pool, docker(), async |_| Ok(malformed)).await;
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
        let result = refresh(pool, docker(), async |_| Ok(malformed)).await;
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

    for partial in [complete[..complete.len() - 4].to_vec(), gzip(PACKAGES)] {
        let result = refresh(pool, docker(), async |_| Ok(partial)).await;
        assert_eq!(snapshot(pool).await, initial);
        assert!(result.is_err());
    }
}

#[tokio::test]
async fn explicitly_empty_indexes_clear_only_the_target_cache() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    populate_docker_cache(pool).await;
    refresh(pool, node(), node_fixture).await.unwrap();
    age_cache(pool, "nodejs").await;
    let initial = snapshot(pool).await;

    refresh(pool, docker(), async |_| Ok(gzip(b"")))
        .await
        .unwrap();
    let node_rows: Vec<_> = initial
        .into_iter()
        .filter(|row| row.0 == "nodejs")
        .collect();
    assert!(!node_rows.is_empty());
    assert_eq!(snapshot(pool).await, node_rows);

    refresh(pool, node(), async |_| Ok(b"[]".to_vec()))
        .await
        .unwrap();
    assert!(snapshot(pool).await.is_empty());
}
