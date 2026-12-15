//! Exercises snippet staging through the apply and report cycle on temporary storage.

use std::os::unix::fs::{MetadataExt, symlink};

use nephos_proto::{ADDON_SNIPPETS_VERSION, ApplyOutcome};

use super::*;
use crate::cycle::{Agent, CycleOutcome};
use crate::dataplane::{FileDataPlane, testutil};
use crate::host::FakeHost;
use crate::state::StateDir;
use crate::tests::FakePanel;

fn snippet(filename: &str) -> AddonSnippet {
    let content = "#cloud-config\nruncmd: []\n".to_owned();
    AddonSnippet {
        volid: format!("{STORAGE}:{filename}"),
        checksum: hex::encode(Sha256::digest(content.as_bytes())),
        content,
    }
}

fn fixture(
    root: &Path,
    storage_config: &str,
    snippets: Vec<AddonSnippet>,
) -> Agent<FakePanel, AddonSnippetPlane<FileDataPlane>, FakeHost> {
    let config_path = root.join("storage.cfg");
    fs::write(&config_path, storage_config).unwrap();
    let state = StateDir::new(root.join("agent"));
    state.initialize().unwrap();
    let mut config = testutil::empty_config();
    config.protocol_version = ADDON_SNIPPETS_VERSION;
    config.vpc_firewalls = Some(Vec::new());
    config.addon_snippets = snippets;
    Agent {
        panel: FakePanel::serving(Some(serde_json::to_vec(&config).unwrap())),
        dataplane: AddonSnippetPlane::new(FileDataPlane::new(state.rendered_dir()), config_path),
        host: FakeHost::new([]),
        state,
    }
}

fn storage_config(root: &Path) -> String {
    format!(
        "dir: local\n\tpath /var/lib/vz\n\tcontent iso\n\ndir: {STORAGE}\n\tpath {}\n\tcontent iso,snippets\n",
        root.display()
    )
}

#[tokio::test]
async fn writes_once_and_reports_the_verified_snippet_on_every_apply() {
    assert_staging("", "snippets").await;
    assert_staging(
        "\tcontent-dirs iso=media,snippets=custom/cloud-init\n",
        "custom/cloud-init",
    )
    .await;
}

async fn assert_staging(content_dirs: &str, subdir: &str) {
    let root = tempfile::tempdir().unwrap();
    let desired = snippet("addons-example.yaml");
    let config = storage_config(root.path()) + content_dirs;
    let agent = fixture(root.path(), &config, vec![desired.clone()]);
    let path = root.path().join(subdir).join("addons-example.yaml");
    assert!(matches!(
        agent.run_once(true).await.unwrap(),
        CycleOutcome::DryRun(plan) if plan.iter().any(|change| change.section == ConfigSection::AddonSnippets)
    ));
    assert!(!path.parent().unwrap().exists());

    assert!(matches!(
        agent.run_once(false).await.unwrap(),
        CycleOutcome::Done { changed, outcome: ApplyOutcome::Applied } if changed.contains(&ConfigSection::AddonSnippets)
    ));
    let inode = fs::metadata(&path).unwrap().ino();
    assert_eq!(fs::read_to_string(&path).unwrap(), desired.content);
    if !content_dirs.is_empty() {
        assert!(!root.path().join("snippets").exists());
    }

    assert_eq!(
        agent.run_once(false).await.unwrap(),
        CycleOutcome::Done {
            changed: vec![],
            outcome: ApplyOutcome::Applied
        }
    );
    assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    let reports = agent.panel.reports.lock().unwrap();
    assert_eq!(reports.len(), 2);
    for report in reports.iter() {
        assert_eq!(report.applied_addon_snippets, [desired.volid.as_str()]);
    }
}

#[tokio::test]
async fn bad_checksum_leaves_no_file_and_reports_the_error() {
    let root = tempfile::tempdir().unwrap();
    let mut desired = snippet("bad.yaml");
    desired.checksum = "a".repeat(64);
    let agent = fixture(root.path(), &storage_config(root.path()), vec![desired]);
    agent.run_once(false).await.unwrap();
    assert!(!root.path().join("snippets").exists());
    let reports = agent.panel.reports.lock().unwrap();
    assert_eq!(reports[0].outcome, ApplyOutcome::PartiallyApplied);
    assert!(reports[0].applied_addon_snippets.is_empty());
    assert_eq!(reports[0].messages[0].section, ConfigSection::AddonSnippets);
    assert!(reports[0].messages[0].message.contains("SHA-256 checksum"));
}

#[tokio::test]
async fn storage_errors_are_distinct_and_an_escaped_directory_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let config = storage_config(root.path());
    let snippets = root.path().join("snippets");
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), &snippets).unwrap();
    for (config, expected) in [
        (
            "dir: local\n\tcontent snippets\n".to_owned(),
            "storage nephos-snippets is absent",
        ),
        (
            config.replace("iso,snippets", "iso"),
            "does not enable snippets content",
        ),
        (config.clone(), "is not writable"),
        (
            config.clone() + "\tcontent-dirs snippets=snippets/nested\n",
            "is not writable",
        ),
        (
            config.clone() + "\tcontent-dirs snippets=../snippets\n",
            "must be relative to the storage root",
        ),
        (
            config + &format!("\tcontent-dirs snippets={}\n", outside.path().display()),
            "must be relative to the storage root",
        ),
    ] {
        let agent = fixture(root.path(), &config, vec![snippet("addons-example.yaml")]);
        assert!(matches!(
            agent.run_once(false).await.unwrap(),
            CycleOutcome::Done {
                outcome: ApplyOutcome::PartiallyApplied,
                ..
            }
        ));
        let report = &agent.panel.reports.lock().unwrap()[0];
        assert_eq!(report.messages[0].section, ConfigSection::AddonSnippets);
        assert!(report.messages[0].message.contains(expected), "{report:?}");
        assert!(report.applied_addon_snippets.is_empty());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn symlink_destinations_are_refused_while_other_snippets_can_apply() {
    let root = tempfile::tempdir().unwrap();
    let outside = root.path().join("outside");
    fs::write(&outside, "untouched").unwrap();
    let dir = root.path().join("snippets");
    fs::create_dir(&dir).unwrap();
    symlink(&outside, dir.join("linked.yaml")).unwrap();
    fs::write(dir.join("valid.yaml"), "old content").unwrap();
    let valid = snippet("valid.yaml");
    let agent = fixture(
        root.path(),
        &storage_config(root.path()),
        vec![snippet("linked.yaml"), valid.clone()],
    );
    agent.run_once(false).await.unwrap();
    assert_eq!(fs::read_to_string(outside).unwrap(), "untouched");
    assert_eq!(
        fs::read_to_string(dir.join("valid.yaml")).unwrap(),
        valid.content
    );
    assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
    let report = &agent.panel.reports.lock().unwrap()[0];
    assert_eq!(report.outcome, ApplyOutcome::PartiallyApplied);
    assert_eq!(report.applied_addon_snippets, [valid.volid]);
}
