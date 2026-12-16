//! Tests of the latest-build lookup behind the VM rebuild (IMG-12).

use super::*;
use crate::{Database, TestDatabase};

/// One build to insert: how it differs from a ready, passed build.
struct Build<'a> {
    release: Uuid,
    serial: &'a str,
    result: &'a str,
    pulled_days_ago: i32,
    template_vmid: Option<i32>,
    nas_volid: Option<&'a str>,
    ready: bool,
    removed: bool,
}

impl<'a> Build<'a> {
    fn ready(release: Uuid, serial: &'a str, pulled_days_ago: i32) -> Self {
        Self {
            release,
            serial,
            result: "full",
            pulled_days_ago,
            template_vmid: None,
            nas_volid: Some("nas:vztmpl/x"),
            ready: true,
            removed: false,
        }
    }

    async fn insert(self, pool: &sqlx::PgPool) -> Uuid {
        let vmid_ref = match self.template_vmid {
            Some(vmid) => {
                sqlx::query("insert into vmids (vmid, purpose) values ($1, 'template')")
                    .bind(vmid)
                    .execute(pool)
                    .await
                    .unwrap();
                Some(vmid)
            }
            None => None,
        };
        sqlx::query_scalar(
            "insert into image_builds (release_id, serial, reason, test_result, pulled_at, \
             template_vmid, nas_volid, template_created_at, removed_at) \
             values ($1, $2, 'manual', $3::test_result, now() - make_interval(days => $4), $5, \
             case when $6::text is null then null else $6 || '/' || $2 end, \
             case when $7 then now() end, case when $8 then now() end) returning id",
        )
        .bind(self.release)
        .bind(self.serial)
        .bind(self.result)
        .bind(self.pulled_days_ago)
        .bind(vmid_ref)
        .bind(self.nas_volid)
        .bind(self.ready)
        .bind(self.removed)
        .fetch_one(pool)
        .await
        .unwrap()
    }
}

async fn release(pool: &sqlx::PgPool, version: &str) -> Uuid {
    sqlx::query_scalar(
        "insert into image_releases (distro, release, display_name, offered) \
         values ('debian', $1, $1, true) returning id",
    )
    .bind(version)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn picks_the_newest_passed_ready_build_of_the_same_release() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("no test Postgres");
        return;
    };
    let db = Database::connect(test.url()).await.unwrap();
    let pool = db.pool();
    let (r12, r13) = (release(pool, "12").await, release(pool, "13").await);
    let old = Build::ready(r12, "20260101", 30).insert(pool).await;
    let newest = Build::ready(r12, "20260301", 10).insert(pool).await;
    Build {
        result: "basic",
        ..Build::ready(r12, "20260201", 20)
    }
    .insert(pool)
    .await;
    // Newer builds that must all be skipped.
    let skipped = [
        Build {
            result: "failed",
            ..Build::ready(r12, "20260401", 5)
        },
        Build {
            result: "pending",
            ..Build::ready(r12, "20260402", 4)
        },
        Build {
            ready: false,
            ..Build::ready(r12, "20260403", 3)
        },
        Build {
            nas_volid: None,
            ..Build::ready(r12, "20260404", 2)
        },
        Build {
            removed: true,
            ..Build::ready(r12, "20260405", 1)
        },
        Build::ready(r13, "20260406", 0),
    ];
    for build in skipped {
        build.insert(pool).await;
    }
    for from in [old, newest] {
        let found = latest_build_for(pool, from).await.unwrap();
        assert_eq!(found, Some((newest, "20260301".to_owned())));
    }
}

#[tokio::test]
async fn a_template_vmid_counts_as_ready_and_nothing_qualifying_is_none() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("no test Postgres");
        return;
    };
    let db = Database::connect(test.url()).await.unwrap();
    let pool = db.pool();
    let rel = release(pool, "12").await;
    let failed = Build {
        result: "failed",
        ..Build::ready(rel, "1", 2)
    }
    .insert(pool)
    .await;
    assert_eq!(latest_build_for(pool, failed).await.unwrap(), None);
    assert_eq!(latest_build_for(pool, Uuid::now_v7()).await.unwrap(), None);
    let by_vmid = Build {
        nas_volid: None,
        template_vmid: Some(9000),
        ..Build::ready(rel, "2", 1)
    }
    .insert(pool)
    .await;
    assert_eq!(
        latest_build_for(pool, failed).await.unwrap(),
        Some((by_vmid, "2".to_owned()))
    );
}

#[tokio::test]
async fn equal_pull_times_break_the_tie_on_the_newer_id() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("no test Postgres");
        return;
    };
    let db = Database::connect(test.url()).await.unwrap();
    let pool = db.pool();
    let rel = release(pool, "12").await;
    let first = Build::ready(rel, "a", 1).insert(pool).await;
    let second = Build::ready(rel, "b", 1).insert(pool).await;
    sqlx::query("update image_builds set pulled_at = '2026-01-01T00:00:00Z'")
        .execute(pool)
        .await
        .unwrap();
    let expected = first.max(second);
    let found = latest_build_for(pool, first).await.unwrap().unwrap();
    assert_eq!(found.0, expected);
}
