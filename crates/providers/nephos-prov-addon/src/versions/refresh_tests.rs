//! Refresh replays covering withdrawal evidence and the uv catalog join.

use semver::Version;

use super::tests::{
    PYTHON, age_cache, node, node_fixture, parse as parse_default, snapshot, uv_catalog, uv_entry,
};
use super::{RefreshError, UV_LATEST_RELEASE, parse, refresh};
use crate::{BUILTINS, seed_builtins, tests::fresh_database};

/// The NODE fixture with v23.0.0 withdrawn: a complete index that no longer
/// offers anything newer than the withdrawn version. Node.js publishes no
/// verifiable complete index, so the withdrawal has no evidence behind it:
/// the row and the aliases must be kept.
const NODE_WITHDRAWN: &[u8] = br#"[
    {"version":"v22.10.0","lts":"Jod","files":["linux-x64"]},
    {"version":"v22.9.0","lts":"Jod","files":["linux-x64"]},
    {"version":"v24.0.0","lts":false,"files":["win-x64"]},
    {"version":"v25.0.0-rc.1","lts":false,"files":["linux-x64"]}
]"#;

/// A truncated Node index holding only v22.9.0. It is indistinguishable from
/// a complete feed that withdrew 22.10.0 and 23.0.0, so it must not delete
/// the cached rows or roll the aliases backward.
const NODE_TRUNCATED: &[u8] = br#"[
    {"version":"v22.9.0","lts":"Jod","files":["linux-x64"]}
]"#;

/// The full Node fixture with the newest LTS release withdrawn.
const NODE_LTS_WITHDRAWN: &[u8] = br#"[
    {"version":"v23.0.0","lts":false,"files":["linux-x64"]},
    {"version":"v22.9.0","lts":"Jod","files":["linux-x64"]},
    {"version":"v24.0.0","lts":false,"files":["win-x64"]},
    {"version":"v25.0.0-rc.1","lts":false,"files":["linux-x64"]}
]"#;

#[tokio::test]
async fn truncated_node_index_keeps_cached_rows_and_aliases() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    refresh(pool, node(), node_fixture).await.unwrap();
    age_cache(pool, "nodejs").await;
    let initial = snapshot(pool).await;
    // The truncated refresh must commit: the cached 22.10.0 and 23.0.0 rows
    // survive and `latest`/`LTS` do not move backward.
    refresh(pool, node(), async |_| Ok(NODE_TRUNCATED.to_vec()))
        .await
        .unwrap();
    let rows: Vec<_> = snapshot(pool)
        .await
        .into_iter()
        .filter(|(name, _, _, _)| name == "nodejs")
        .collect();
    assert_eq!(
        rows.iter()
            .map(|(_, tag, version, _)| (tag.as_str(), version.as_str()))
            .collect::<Vec<_>>(),
        [
            ("22.10.0", "22.10.0"),
            ("22.9.0", "22.9.0"),
            ("23.0.0", "23.0.0"),
            ("LTS", "22.10.0"),
            ("latest", "23.0.0"),
        ]
    );
    // The commit replaced the rows, so the cache timestamp advanced.
    assert!(
        rows.iter()
            .all(|(_, _, _, resolved)| *resolved > initial[0].3)
    );
}

#[tokio::test]
async fn complete_node_withdrawal_keeps_rows_and_aliases() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    refresh(pool, node(), node_fixture).await.unwrap();
    // The refresh must commit repeatedly instead of failing with
    // AliasRollback, but without withdrawal evidence the cached 23.0.0 row
    // survives and `latest` never moves backward.
    for attempt in 0..2 {
        age_cache(pool, "nodejs").await;
        refresh(pool, node(), async |_| Ok(NODE_WITHDRAWN.to_vec()))
            .await
            .unwrap();
        let rows: Vec<_> = snapshot(pool)
            .await
            .into_iter()
            .filter(|(name, _, _, _)| name == "nodejs")
            .map(|(_, tag, version, _)| (tag, version))
            .collect();
        assert_eq!(
            rows,
            [
                ("22.10.0".to_owned(), "22.10.0".to_owned()),
                ("22.9.0".to_owned(), "22.9.0".to_owned()),
                ("23.0.0".to_owned(), "23.0.0".to_owned()),
                ("LTS".to_owned(), "22.10.0".to_owned()),
                ("latest".to_owned(), "23.0.0".to_owned()),
            ],
            "attempt {attempt}"
        );
    }
}

#[tokio::test]
async fn complete_node_lts_withdrawal_keeps_row_and_alias() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    refresh(pool, node(), node_fixture).await.unwrap();
    // Absence from the Node index is not proof of withdrawal. Each refresh
    // must commit while retaining the cached LTS row and its alias.
    for attempt in 0..2 {
        age_cache(pool, "nodejs").await;
        refresh(pool, node(), async |_| Ok(NODE_LTS_WITHDRAWN.to_vec()))
            .await
            .unwrap();
        let rows: Vec<_> = snapshot(pool)
            .await
            .into_iter()
            .filter(|(name, _, _, _)| name == "nodejs")
            .map(|(_, tag, version, _)| (tag, version))
            .collect();
        assert_eq!(
            rows,
            [
                ("22.10.0".to_owned(), "22.10.0".to_owned()),
                ("22.9.0".to_owned(), "22.9.0".to_owned()),
                ("23.0.0".to_owned(), "23.0.0".to_owned()),
                ("LTS".to_owned(), "22.10.0".to_owned()),
                ("latest".to_owned(), "23.0.0".to_owned()),
            ],
            "attempt {attempt}"
        );
    }
}

#[tokio::test]
async fn python_first_page_turnover_resolves_the_latest_uv_release() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    let python = BUILTINS
        .iter()
        .find(|addon| addon.display_name == "Python (uv)")
        .unwrap();
    // A valid first page whose versions the pinned uv 0.13.15 catalog cannot
    // provide: the refresh must resolve a newer uv catalog instead of failing
    // with Empty("latest") and leaving a fresh install without rows.
    let feed = br#"[
        {"tag_name":"20260115","draft":false,"prerelease":false,"assets":[
            {"name":"cpython-3.16.1+20260115-x86_64-unknown-linux-gnu-install_only.tar.gz"},
            {"name":"cpython-3.15.2+20260115-x86_64-unknown-linux-gnu-install_only.tar.gz"}
        ]}
    ]"#;
    let catalog = serde_json::json!({
        "cpython-3.16.1-linux-x86_64-gnu": uv_entry(16, 1, "linux", "20260115"),
        "cpython-3.15.2-linux-x86_64-gnu": uv_entry(15, 2, "linux", "20260115"),
    })
    .to_string()
    .into_bytes();
    let uv_tag = "0.16.0";
    let catalog_url = format!(
        "https://raw.githubusercontent.com/astral-sh/uv/{uv_tag}/crates/uv-python-managed/download-metadata.json"
    );
    let requested = std::cell::RefCell::new(Vec::new());
    let fetch = |url: String| {
        let body = if url
            == "https://api.github.com/repos/astral-sh/python-build-standalone/releases?per_page=10"
        {
            feed.to_vec()
        } else if url == UV_LATEST_RELEASE {
            format!(r#"{{"tag_name":"{uv_tag}"}}"#).into_bytes()
        } else if url == catalog_url {
            catalog.clone()
        } else {
            panic!("unexpected Python request {url}");
        };
        requested.borrow_mut().push(url);
        std::future::ready(Ok(body))
    };
    refresh(pool, python, fetch).await.unwrap();
    assert!(
        requested
            .borrow()
            .iter()
            .any(|url| url == UV_LATEST_RELEASE)
    );
    assert!(requested.borrow().iter().any(|url| url == &catalog_url));
    let rows: Vec<_> = snapshot(pool)
        .await
        .into_iter()
        .filter(|(name, _, _, _)| name == "python")
        .map(|(_, tag, version, _)| (tag, version))
        .collect();
    assert_eq!(
        rows,
        [
            ("3.15.2".to_owned(), "3.15.2".to_owned()),
            ("3.16.1".to_owned(), "3.16.1".to_owned()),
            ("latest".to_owned(), "3.16.1".to_owned()),
        ]
    );
}

#[test]
fn uv_entries_without_a_download_url_or_build_are_rejected() {
    // A matching version and platform with no download URL cannot stand for
    // an artifact uv installs; it must not be published as installable.
    let mut catalog: serde_json::Value = serde_json::from_slice(&uv_catalog()).unwrap();
    catalog["cpython-3.14.2-linux-x86_64-gnu"]
        .as_object_mut()
        .unwrap()
        .remove("url");
    assert!(matches!(
        parse::parse("python", "latest", PYTHON, Some(&catalog.to_string().into_bytes())),
        Err(RefreshError::UvEntry(entry)) if entry == "cpython-3.14.2-linux-x86_64-gnu"
    ));
    let mut catalog: serde_json::Value = serde_json::from_slice(&uv_catalog()).unwrap();
    catalog["cpython-3.13.11-linux-x86_64-gnu"]
        .as_object_mut()
        .unwrap()
        .remove("build");
    assert!(matches!(
        parse::parse("python", "latest", PYTHON, Some(&catalog.to_string().into_bytes())),
        Err(RefreshError::UvEntry(entry)) if entry == "cpython-3.13.11-linux-x86_64-gnu"
    ));
}

#[test]
fn a_uv_build_mismatch_cannot_stand_in_for_the_release_asset() {
    // The catalog offers a different build of 3.14.2 than the release asset
    // (3.14.2+20251209): the version may not be published as installable.
    let mut catalog: serde_json::Value = serde_json::from_slice(&uv_catalog()).unwrap();
    let entry = catalog["cpython-3.14.2-linux-x86_64-gnu"]
        .as_object_mut()
        .unwrap();
    entry["build"] = serde_json::json!("20251210");
    entry["url"] = serde_json::json!(
        "https://github.com/astral-sh/python-build-standalone/releases/download/20251210/cpython-3.14.2%2B20251210-x86_64-unknown-linux-gnu-install_only.tar.gz"
    );
    let rows = parse::parse(
        "python",
        "latest",
        PYTHON,
        Some(&catalog.to_string().into_bytes()),
    )
    .unwrap()
    .rows;
    assert!(!rows.contains_key("3.14.2"));
    assert_eq!(rows["latest"], Version::new(3, 13, 11));
    // The matching build of the same patch is published.
    let rows = parse_default("python", "latest", PYTHON).unwrap();
    assert_eq!(rows["latest"], Version::new(3, 14, 2));
}
