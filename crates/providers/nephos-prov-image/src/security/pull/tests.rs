//! Tests for the daily security build pull (issue #721): the pure fix
//! decision, and the job against a real database with a scripted Proxmox
//! (the download fake and a guest that answers everything).
//!
//! The Done-when cases (issue #721): a fixing build is pulled once with
//! reason `security` and its fixes recorded; no fix = no download; an
//! unknown manifest = no download; a second run does nothing. The database
//! tests start their own fresh database and return early when no test
//! PostgreSQL is reachable (the harness prints why).

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use super::{
    CandidateBuild, CandidateImage, PullConfig, PullOutcome, ReleaseCheck, SecurityPull,
    fixed_issues, version_scheme,
};
use crate::builds::{TestResult, store as builds_store};
use crate::download::tests::Fake as ImageFake;
use crate::download::{Checksum, ChecksumAlgorithm};
use crate::security::{SecurityIssue, Severity, VersionScheme};
use crate::templates::SharedStorage;
use crate::testboot::{TestBootConfig, VmOps};
use crate::testutil::{Seed, fresh_db, seed_build, seed_release};
use pve_client::{AgentExecStatus, CloneRequest, Error as PveError, Upid, VmConfigUpdate};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "tests_evidence.rs"]
mod evidence_tests;

// ---- helpers and fakes ----------------------------------------------------

fn fixture(name: &str) -> String {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("tests/fixtures");
    path.push(name);
    std::fs::read_to_string(path).expect("read fixture")
}

fn issue(id: &str, package: &str, fixed: Option<&str>, severity: Severity) -> SecurityIssue {
    SecurityIssue {
        id: id.to_owned(),
        package: package.to_owned(),
        fixed_version: fixed.map(str::to_owned),
        severity,
        cvss: None,
    }
}

fn packages_json(list: &[(&str, &str)]) -> Value {
    Value::Array(
        list.iter()
            .map(|(name, version)| json!({ "name": name, "version": version }))
            .collect(),
    )
}

/// A candidate build with the given recorded manifest.
fn candidate(serial: &str, manifest: Option<String>) -> CandidateBuild {
    CandidateBuild {
        serial: serial.to_owned(),
        manifest,
        image: CandidateImage {
            url: format!("https://203.0.113.10/ubuntu-24.04-{serial}.qcow2"),
            filename: format!("ubuntu-24.04-{serial}.qcow2"),
            checksum: Checksum::new(ChecksumAlgorithm::Sha256, &"ab".repeat(32))
                .expect("a valid checksum"),
        },
    }
}

fn pull_config() -> PullConfig {
    PullConfig {
        shared: SharedStorage {
            node: "node-1".to_owned(),
            storage: "backup-nfs".to_owned(),
            vmid_min: nephos_ipam::DEFAULT_VMID_MIN,
            task_timeout: Duration::from_millis(50),
        },
        testboot: TestBootConfig {
            vmid_min: nephos_ipam::DEFAULT_VMID_MIN,
            task_timeout: Duration::from_millis(20),
            boot_deadline: Duration::from_millis(250),
            agent_deadline: Duration::from_millis(150),
            cloudinit_deadline: Duration::from_millis(150),
            packages_deadline: Duration::from_millis(100),
            status_poll: Duration::from_millis(1),
            exec_poll: Duration::from_millis(1),
        },
    }
}

/// A release with one tested build whose package list the check compares:
/// the release id and the current build's id.
async fn seed_current_build(pool: &sqlx::PgPool, source: &str) -> (Uuid, Uuid) {
    let release_id = seed_release(pool, source).await;
    let build_id = seed_build(
        pool,
        release_id,
        &Seed {
            serial: "20261201",
            reason: "new_release",
            label: "full",
            pulled_minutes: 50,
            ..Default::default()
        },
    )
    .await;
    // The package list the test boot recorded (IMG-04): openssl below the
    // fix, so USN-7001-1 is open.
    sqlx::query("update image_builds set packages = $2 where id = $1")
        .bind(build_id)
        .bind(packages_json(&[("openssl", "3.0.13-0ubuntu3.3")]))
        .execute(pool)
        .await
        .expect("record packages");
    (release_id, build_id)
}

fn upid(task: &str) -> Upid {
    Upid::parse(&format!(
        "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:{task}:10001:nephos@pve!panel:"
    ))
    .expect("valid task id in tests")
}

fn exec_status(exited: bool, exitcode: Option<i32>, out: Option<&str>) -> AgentExecStatus {
    AgentExecStatus {
        exited,
        exitcode,
        signal: None,
        out_data: out.map(str::to_owned),
        err_data: None,
        out_truncated: false,
        err_truncated: false,
    }
}

#[derive(Default)]
struct GuestState {
    calls: Vec<String>,
    vm_exists: bool,
    vm_running: bool,
    last_command: Vec<String>,
}

/// A fake [`VmOps`] for the pull tests: a guest that answers everything, so
/// the test boot labels the pulled build Full and records a package list
/// that proves the fix (the pulled image's packages).
#[derive(Default)]
struct FakeGuest(Mutex<GuestState>);

impl FakeGuest {
    fn state<R>(&self, f: impl FnOnce(&mut GuestState) -> R) -> R {
        f(&mut self.0.lock().expect("fake state"))
    }
}

#[async_trait::async_trait]
impl VmOps for FakeGuest {
    async fn clone_vm(&self, req: &CloneRequest) -> Result<Option<Upid>, PveError> {
        self.state(|s| {
            s.calls.push(format!("clone {}", req.new_vmid));
            if s.vm_exists {
                return Ok(None); // the clone is already there (ARC-03)
            }
            s.vm_exists = true;
            Ok(Some(upid("qmclone")))
        })
    }

    async fn wait_task(&self, _upid: &Upid, _timeout: Duration) -> Result<(), PveError> {
        Ok(())
    }

    async fn set_vm_config(&self, _vmid: u32, _update: &VmConfigUpdate) -> Result<(), PveError> {
        Ok(())
    }

    async fn start_vm(&self, vmid: u32) -> Result<Option<Upid>, PveError> {
        self.state(|s| {
            s.calls.push(format!("start {vmid}"));
            if !s.vm_exists {
                return Err(PveError::Config(format!("fake: no such vm {vmid}")));
            }
            s.vm_running = true;
            Ok(Some(upid("qmstart")))
        })
    }

    async fn stop_vm(&self, _vmid: u32) -> Result<Option<Upid>, PveError> {
        self.state(|s| {
            s.calls.push("stop".to_owned());
            if !s.vm_running {
                return Ok(None); // already off: nothing left to do
            }
            s.vm_running = false;
            Ok(Some(upid("qmstop")))
        })
    }

    async fn delete_vm(&self, _vmid: u32) -> Result<Option<Upid>, PveError> {
        self.state(|s| {
            s.calls.push("delete".to_owned());
            if !s.vm_exists {
                return Ok(None); // already gone: nothing left to do
            }
            s.vm_exists = false;
            s.vm_running = false;
            Ok(Some(upid("qmdestroy")))
        })
    }

    async fn is_running(&self, _vmid: u32) -> Result<bool, PveError> {
        Ok(self.state(|s| s.vm_running))
    }

    async fn agent_ping(&self, _vmid: u32) -> Result<(), PveError> {
        Ok(())
    }

    async fn agent_exec(&self, _vmid: u32, command: &[String]) -> Result<u64, PveError> {
        self.state(|s| {
            s.calls.push(format!("exec {}", command.join(" ")));
            s.last_command = command.to_vec();
            Ok(42)
        })
    }

    async fn agent_exec_status(&self, _vmid: u32, pid: u64) -> Result<AgentExecStatus, PveError> {
        if pid != 42 {
            return Err(PveError::Config("fake: unknown pid".to_owned()));
        }
        let command = self.state(|s| s.last_command.clone());
        let text = command.first().map(String::as_str).unwrap_or_default();
        if text.contains("cloud-init") {
            return Ok(exec_status(true, Some(0), Some("status: done\n")));
        }
        // The package query: the pulled image's packages, openssl at the
        // manifest's version — the fix is in the recorded list.
        Ok(exec_status(
            true,
            Some(0),
            Some("openssl 3.0.13-0ubuntu3.16\ncurl 8.5.0-2ubuntu10.3\n"),
        ))
    }

    async fn console_ok(&self, _vmid: u32) -> Result<bool, PveError> {
        Ok(true)
    }
}

// ---- the pure fix decision (IMG-04, #720) ---------------------------------

#[test]
fn a_candidate_at_or_above_the_fix_fixes_the_issue() {
    let open = vec!["USN-7001-1".to_owned()];
    let issues = [issue(
        "USN-7001-1",
        "openssl",
        Some("3.0.13-0ubuntu3.4"),
        Severity::High,
    )];
    let at =
        std::collections::BTreeMap::from([("openssl".to_owned(), "3.0.13-0ubuntu3.4".to_owned())]);
    let above =
        std::collections::BTreeMap::from([("openssl".to_owned(), "3.0.13-0ubuntu3.16".to_owned())]);
    let below =
        std::collections::BTreeMap::from([("openssl".to_owned(), "3.0.13-0ubuntu3.3".to_owned())]);
    assert_eq!(
        fixed_issues(&open, &issues, &at, VersionScheme::Deb).len(),
        1,
        "the candidate at the fix version fixes the issue"
    );
    assert_eq!(
        fixed_issues(&open, &issues, &above, VersionScheme::Deb).len(),
        1
    );
    assert!(
        fixed_issues(&open, &issues, &below, VersionScheme::Deb).is_empty(),
        "below the fix is not a fix"
    );
}

#[test]
fn a_package_the_manifest_does_not_state_is_never_a_fix() {
    // Fail-closed (IMG-04): the manifest must state the issue's package.
    let open = vec!["USN-7001-1".to_owned()];
    let issues = [issue(
        "USN-7001-1",
        "openssl",
        Some("3.0.13-0ubuntu3.4"),
        Severity::High,
    )];
    let other = std::collections::BTreeMap::from([("curl".to_owned(), "9.9.9".to_owned())]);
    assert!(fixed_issues(&open, &issues, &other, VersionScheme::Deb).is_empty());
}

#[test]
fn an_issue_not_open_or_unfixed_is_never_a_fix() {
    let candidate =
        std::collections::BTreeMap::from([("openssl".to_owned(), "3.0.13-0ubuntu3.16".to_owned())]);
    // The issue is not open in the current build: the candidate is not
    // pulled for it here (it is not an open major issue).
    let issues = [issue(
        "USN-7001-1",
        "openssl",
        Some("3.0.13-0ubuntu3.4"),
        Severity::High,
    )];
    assert!(fixed_issues(&[], &issues, &candidate, VersionScheme::Deb).is_empty());
    // The feed states no fixed version: nothing to prove.
    let unfixed = [issue("USN-7003-1", "openssl", None, Severity::Critical)];
    assert!(
        fixed_issues(
            &["USN-7003-1".to_owned()],
            &unfixed,
            &candidate,
            VersionScheme::Deb
        )
        .is_empty()
    );
}

#[test]
fn the_rpm_scheme_compares_with_rpm_order() {
    let open = vec!["RLSA-2026:1234".to_owned()];
    let issues = [issue(
        "RLSA-2026:1234",
        "kernel",
        Some("5.14.0-570.el9_1"),
        Severity::High,
    )];
    let below =
        std::collections::BTreeMap::from([("kernel".to_owned(), "5.14.0-570.el9".to_owned())]);
    let at =
        std::collections::BTreeMap::from([("kernel".to_owned(), "5.14.0-570.el9_1".to_owned())]);
    assert!(fixed_issues(&open, &issues, &below, VersionScheme::Rpm).is_empty());
    assert_eq!(
        fixed_issues(&open, &issues, &at, VersionScheme::Rpm).len(),
        1
    );
    // The scheme follows the distro: Rocky is RPM, the rest Debian order.
    assert_eq!(version_scheme("rocky"), VersionScheme::Rpm);
    assert_eq!(version_scheme("ubuntu"), VersionScheme::Deb);
    assert_eq!(version_scheme("debian"), VersionScheme::Deb);
}

// ---- the job against a real database (issue #721's Done-when) ------------

#[tokio::test]
async fn a_fixing_build_is_pulled_once_with_reason_security_and_fixes_recorded() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    let (release_id, _current) = seed_current_build(pool, "ubuntu-721").await;
    let issues = [issue(
        "USN-7001-1",
        "openssl",
        Some("3.0.13-0ubuntu3.4"),
        Severity::High,
    )];
    // The candidate: the recorded Ubuntu manifest fixture states openssl
    // 3.0.13-0ubuntu3.16 — at or above the fix, so it fixes USN-7001-1.
    let candidate = candidate("20261210", Some(fixture("ubuntu-manifest.txt")));
    let image_fake = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image_fake, &guest, pull_config());
    let check = ReleaseCheck {
        release_id,
        distro: "ubuntu",
        issues: &issues,
        candidate: Some(&candidate),
    };

    let outcome = pull.process_release(&check).await.expect("the pull runs");
    let PullOutcome::Pulled { build_id, fixed } = &outcome else {
        panic!("the fixing build is pulled: {outcome:?}");
    };
    assert_eq!(fixed, &["USN-7001-1".to_owned()]);

    // The build row: the candidate's serial, pulled with the security
    // reason, and the test boot labelled it (the guest answered).
    let (serial, reason): (String, String) =
        sqlx::query_as("select b.serial, b.reason::text from image_builds b where b.id = $1")
            .bind(build_id)
            .fetch_one(pool)
            .await
            .expect("the build row");
    assert_eq!(serial, "20261210");
    assert_eq!(reason, "security");
    // The download went through the existing path, once.
    assert_eq!(image_fake.state(|s| s.downloads), 1);
    // The test boot labelled it Full and made the template.
    let build = builds_store::get_build_for_testing(pool, *build_id)
        .await
        .expect("the build is readable");
    assert_eq!(build.test_result, TestResult::Full);
    assert!(build.template_vmid.is_some(), "the template was made");

    // The fixes are recorded: one row per issue the build fixes (IMG-20).
    let fixes: Vec<(String, String)> = sqlx::query_as(
        "select issue_id, severity from image_build_fixes \
         where build_id = $1 order by issue_id",
    )
    .bind(build_id)
    .fetch_all(pool)
    .await
    .expect("the fixes read back");
    assert_eq!(fixes, vec![("USN-7001-1".to_owned(), "high".to_owned())]);
}

#[tokio::test]
async fn a_second_run_does_nothing() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    let (release_id, _current) = seed_current_build(pool, "ubuntu-721").await;
    let issues = [issue(
        "USN-7001-1",
        "openssl",
        Some("3.0.13-0ubuntu3.4"),
        Severity::High,
    )];
    let candidate = candidate("20261210", Some(fixture("ubuntu-manifest.txt")));
    let image_fake = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image_fake, &guest, pull_config());
    let check = ReleaseCheck {
        release_id,
        distro: "ubuntu",
        issues: &issues,
        candidate: Some(&candidate),
    };

    let first = pull.process_release(&check).await.expect("first run");
    let build_id = match &first {
        PullOutcome::Pulled { build_id, .. } => *build_id,
        other => panic!("the first run pulls: {other:?}"),
    };
    let calls_after_first = guest.state(|s| s.calls.len());

    // The natural second run: the pulled build's recorded package list now
    // proves the fix, so there is no open major issue and nothing happens.
    let second = pull.process_release(&check).await.expect("second run");
    assert_eq!(second, PullOutcome::NoOpenIssues);
    assert_eq!(guest.state(|s| s.calls.len()), calls_after_first);
    assert_eq!(image_fake.state(|s| s.downloads), 1, "still one download");

    // The fixes-row gate: when the pulled build's packages cannot prove the
    // fix (the test boot read none), the recorded fixes still keep the build
    // from being pulled twice (issue #721: a fixing build is pulled once).
    sqlx::query("update image_builds set packages = null where id = $1")
        .bind(build_id)
        .execute(pool)
        .await
        .expect("drop the recorded packages");
    let third = pull.process_release(&check).await.expect("third run");
    assert_eq!(third, PullOutcome::AlreadyPulled);
    assert_eq!(image_fake.state(|s| s.downloads), 1, "still one download");

    // One build for the candidate serial, one fixes row: nothing duplicated.
    let builds: i64 = sqlx::query_scalar(
        "select count(*) from image_builds where release_id = $1 and serial = '20261210'",
    )
    .bind(release_id)
    .fetch_one(pool)
    .await
    .expect("count");
    assert_eq!(builds, 1);
    let fixes: i64 = sqlx::query_scalar("select count(*) from image_build_fixes")
        .fetch_one(pool)
        .await
        .expect("count");
    assert_eq!(fixes, 1);
}

#[tokio::test]
async fn no_fix_means_no_download() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    let (release_id, _current) = seed_current_build(pool, "ubuntu-721").await;
    let issues = [issue(
        "USN-7001-1",
        "openssl",
        Some("3.0.13-0ubuntu3.4"),
        Severity::High,
    )];
    // A valid manifest whose openssl is still below the fix: it fixes
    // nothing, so nothing is downloaded (issue #721's Done-when).
    let candidate = candidate("20261210", Some("openssl\t3.0.13-0ubuntu3.3\n".to_owned()));
    let image_fake = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image_fake, &guest, pull_config());
    let check = ReleaseCheck {
        release_id,
        distro: "ubuntu",
        issues: &issues,
        candidate: Some(&candidate),
    };

    let outcome = pull.process_release(&check).await.expect("the check runs");
    assert_eq!(outcome, PullOutcome::NoFix);
    assert_eq!(image_fake.state(|s| s.downloads), 0, "no download");
    let builds: i64 = sqlx::query_scalar(
        "select count(*) from image_builds where release_id = $1 and serial = '20261210'",
    )
    .bind(release_id)
    .fetch_one(pool)
    .await
    .expect("count");
    assert_eq!(builds, 0, "the candidate is not pulled");
    let fixes: i64 = sqlx::query_scalar("select count(*) from image_build_fixes")
        .fetch_one(pool)
        .await
        .expect("count");
    assert_eq!(fixes, 0);
}

#[tokio::test]
async fn an_unknown_or_malformed_manifest_means_no_download() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    let (release_id, _current) = seed_current_build(pool, "ubuntu-721").await;
    let issues = [issue(
        "USN-7001-1",
        "openssl",
        Some("3.0.13-0ubuntu3.4"),
        Severity::High,
    )];
    let image_fake = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image_fake, &guest, pull_config());

    // Fail-closed (IMG-04, #720): a missing manifest, and a malformed one,
    // are both no evidence — the build is never pulled on a guess.
    for manifest in [None, Some("not a manifest line".to_owned())] {
        let candidate = candidate("20261210", manifest);
        let check = ReleaseCheck {
            release_id,
            distro: "ubuntu",
            issues: &issues,
            candidate: Some(&candidate),
        };
        let outcome = pull.process_release(&check).await.expect("the check runs");
        assert_eq!(outcome, PullOutcome::NoManifestEvidence);
    }
    assert_eq!(image_fake.state(|s| s.downloads), 0, "no download");
    let builds: i64 = sqlx::query_scalar("select count(*) from image_builds")
        .fetch_one(pool)
        .await
        .expect("count");
    assert_eq!(builds, 1, "only the current build exists");
}

#[tokio::test]
async fn no_open_issue_no_candidate_no_tested_build_means_no_download() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    let image_fake = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image_fake, &guest, pull_config());
    let issues = [issue(
        "USN-7001-1",
        "openssl",
        Some("3.0.13-0ubuntu3.4"),
        Severity::High,
    )];

    // The current build already carries the fix: no open major issue, so
    // even a fixing candidate is not pulled.
    let fixed_release = seed_release(pool, "ubuntu-721-fixed").await;
    let build = seed_build(
        pool,
        fixed_release,
        &Seed {
            label: "full",
            pulled_minutes: 10,
            ..Default::default()
        },
    )
    .await;
    sqlx::query("update image_builds set packages = $2 where id = $1")
        .bind(build)
        .bind(packages_json(&[("openssl", "3.0.13-0ubuntu3.4")]))
        .execute(pool)
        .await
        .expect("record packages");
    let candidate = candidate("20261210", Some(fixture("ubuntu-manifest.txt")));
    let check = ReleaseCheck {
        release_id: fixed_release,
        distro: "ubuntu",
        issues: &issues,
        candidate: Some(&candidate),
    };
    assert_eq!(
        pull.process_release(&check).await.expect("check"),
        PullOutcome::NoOpenIssues
    );

    // Open issues but no newer upstream build to evaluate: nothing to do.
    let (open_release, _current) = seed_current_build(pool, "ubuntu-721-open").await;
    let check = ReleaseCheck {
        release_id: open_release,
        distro: "ubuntu",
        issues: &issues,
        candidate: None,
    };
    assert_eq!(
        pull.process_release(&check).await.expect("check"),
        PullOutcome::NoCandidate
    );

    // A release whose builds were never test-booted has no package list to
    // compare: the check has no evidence and pulls nothing.
    let untested = seed_release(pool, "ubuntu-721-untested").await;
    let check = ReleaseCheck {
        release_id: untested,
        distro: "ubuntu",
        issues: &issues,
        candidate: Some(&candidate),
    };
    assert_eq!(
        pull.process_release(&check).await.expect("check"),
        PullOutcome::NoCurrentBuild
    );

    assert_eq!(image_fake.state(|s| s.downloads), 0, "no download");
}

// ---- the daily pass --------------------------------------------------------

#[tokio::test]
async fn the_daily_pass_targets_only_offered_releases_security_sources() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    // An offered release of an enabled `releases_security` source: a target.
    seed_current_build(pool, "ubuntu-721-target").await;
    // A release of another `releases_security` source that is not offered:
    // not a target.
    let unoffered = seed_release(pool, "ubuntu-721-unoffered").await;
    sqlx::query("update image_releases set offered = false where id = $1")
        .bind(unoffered)
        .execute(pool)
        .await
        .expect("unoffer");
    // A release of a `manual` source: never a security target (IMG-03).
    let manual = crate::sources::store::create_source(
        pool,
        crate::sources::model::CreateSource {
            name: "manual-source".to_owned(),
            source_kind: crate::sources::model::ImageSourceKind::Debian,
            distro: "debian".to_owned(),
            index_url: None,
            track: crate::sources::model::ImageTrack::Stable,
            offered: 3,
            update_rule: crate::sources::model::UpdateRule::Manual,
            default_release_id: None,
            keep_builds: 3,
            default_login_user: "admin".to_owned(),
            enabled: true,
        },
    )
    .await
    .expect("source");
    crate::sources::store::create_release(
        pool,
        manual.id,
        &crate::sources::store::NewRelease {
            distro: "debian".to_owned(),
            release: "13".to_owned(),
            codename: Some("trixie".to_owned()),
            display_name: "Debian 13".to_owned(),
            eol_standard: None,
            offered: true,
            login_user: Some("admin".to_owned()),
            keep_builds: 3,
        },
    )
    .await
    .expect("release");

    nephos_store::set_setting(
        pool,
        nephos_store::SECURITY_EVIDENCE_URL_KEY,
        r#""https://example.com/evidence.json""#,
    )
    .await
    .expect("configure evidence source");
    let image = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image, &guest, pull_config());
    let targets = super::job::daily_pass(
        &pull,
        || true,
        async |_| Ok(br#"{"version":1,"releases":[]}"#.to_vec()),
    )
    .await
    .expect("the pass runs");
    assert_eq!(targets, 1, "only the offered releases_security release");
}
