//! Tests of the finalize job with backup rows and Tailscale secrets: archives are reclaimed before the cascade and the secret goes with the project row.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use sqlx::PgPool;
use uuid::Uuid;

use super::{Finalized, finalize};
use crate::backup_reclaim::{ArchiveError, BackupArchives, reclaim};
use crate::operations::Registry;
use crate::project::tests::{insert_project, test_db};
use crate::queue::Queue;
use crate::reconcile::{ReconcileOutcome, Reconciler};

const VOLID: &str = "backup-nfs:backup/vzdump-qemu-10001-2026_01_01-010000.vma.zst";
const OTHER_VOLID: &str = "backup-nfs:backup/vzdump-qemu-10002-2026_01_01-010000.vma.zst";

/// A backup storage that holds archives and can be told to fail.
#[derive(Default)]
struct Storage {
    archives: Mutex<BTreeSet<String>>,
    fail: Mutex<bool>,
    deletes: Mutex<Vec<String>>,
}

impl Storage {
    fn holding(volids: &[&str]) -> Arc<Self> {
        let storage = Self::default();
        storage
            .archives
            .lock()
            .expect("archives")
            .extend(volids.iter().map(|volid| (*volid).to_owned()));
        Arc::new(storage)
    }

    fn archives(&self) -> Vec<String> {
        self.archives
            .lock()
            .expect("archives")
            .iter()
            .cloned()
            .collect()
    }

    fn failing(&self, fail: bool) {
        *self.fail.lock().expect("flag") = fail;
    }
}

#[async_trait::async_trait]
impl BackupArchives for Storage {
    async fn delete_archive(&self, volid: &str, _: u32) -> Result<(), ArchiveError> {
        if *self.fail.lock().expect("flag") {
            return Err(ArchiveError::Failed("storage unreachable".into()));
        }
        self.deletes.lock().expect("deletes").push(volid.to_owned());
        self.archives.lock().expect("archives").remove(volid);
        Ok(())
    }
}

async fn deleting_project(pool: &PgPool, name: &str) -> Uuid {
    let project = insert_project(pool, name).await;
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project)
        .execute(pool)
        .await
        .expect("mark project deleting");
    project
}

/// The record of an archive that outlived its Virtual Machine (`vm_id` is null).
async fn kept_backup(pool: &PgPool, project: Uuid, vmid: i32, volid: &str) -> Uuid {
    sqlx::query_scalar(
        "insert into backups (vm_id, project_id, vmid, volid, started_at)
         values (null, $1, $2, $3, now()) returning id",
    )
    .bind(project)
    .bind(vmid)
    .bind(volid)
    .fetch_one(pool)
    .await
    .expect("insert backup")
}

/// A Tailscale connection with its own secret row; `project` null makes it global.
async fn connection(pool: &PgPool, name: &str, project: Option<Uuid>) -> Uuid {
    let secret: Uuid = sqlx::query_scalar(
        "insert into secrets (purpose, key_id, nonce, ciphertext)
         values ('tailscale_oauth', 'k1', decode(repeat('00', 24), 'hex'), '\\x00')
         returning id",
    )
    .fetch_one(pool)
    .await
    .expect("insert secret");
    sqlx::query(
        "insert into tailscale_connections (name, tailnet, oauth_client_id, oauth_secret_id, project_id)
         values ($1, 'example.com', 'client', $2, $3)",
    )
    .bind(name)
    .bind(secret)
    .bind(project)
    .execute(pool)
    .await
    .expect("insert connection");
    secret
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .expect("count")
}

async fn secret_exists(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("select exists (select 1 from secrets where id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("secret exists")
}

async fn job_keys(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("select dedupe_key from jobs where job_type = 'backup_reclaim' order by 1")
        .fetch_all(pool)
        .await
        .expect("read jobs")
}

#[tokio::test]
async fn a_kept_archive_is_deleted_before_the_project_goes() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project = deleting_project(pool, "teardown-backups").await;
    let other = insert_project(pool, "teardown-backups-other").await;
    let backup = kept_backup(pool, project, 10_001, VOLID).await;
    kept_backup(pool, other, 10_002, OTHER_VOLID).await;
    let storage = Storage::holding(&[VOLID, OTHER_VOLID]);

    // No resource is left, yet the first pass waits and queues the delete.
    assert_eq!(
        finalize(pool, project).await.expect("first"),
        Finalized::Waiting
    );
    assert_eq!(
        job_keys(pool).await,
        vec![format!("backup_reclaim:{backup}")]
    );

    // A failed archive delete keeps the row and the project waiting, with one job.
    storage.failing(true);
    reclaim(pool, storage.as_ref(), backup)
        .await
        .expect_err("the archive delete fails");
    assert_eq!(
        finalize(pool, project).await.expect("failed"),
        Finalized::Waiting
    );
    assert_eq!(job_keys(pool).await.len(), 1, "the job is not duplicated");
    assert_eq!(count(pool, "select count(*) from backups").await, 2);
    assert_eq!(storage.archives().len(), 2);

    // The retry deletes the archive and then the row; the next pass cascades.
    storage.failing(false);
    assert!(
        reclaim(pool, storage.as_ref(), backup)
            .await
            .expect("retry")
    );
    assert_eq!(storage.archives(), vec![OTHER_VOLID.to_owned()]);
    assert_eq!(
        finalize(pool, project).await.expect("done"),
        Finalized::Done
    );
    assert_eq!(
        finalize(pool, project).await.expect("again"),
        Finalized::Done
    );
    assert!(
        !sqlx::query_scalar::<_, bool>("select exists (select 1 from projects where id = $1)")
            .bind(project)
            .fetch_one(pool)
            .await
            .expect("project exists")
    );
    // The other project's record and archive are untouched.
    assert_eq!(
        count(
            pool,
            "select count(*) from backups where project_id is not null"
        )
        .await,
        1
    );
    assert_eq!(storage.deletes.lock().expect("deletes").as_slice(), [VOLID]);
}

#[tokio::test]
async fn the_reclaim_job_runs_through_the_reconciler() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project = deleting_project(pool, "teardown-backups-job").await;
    let backup = kept_backup(pool, project, 10_001, VOLID).await;
    let storage = Storage::holding(&[VOLID]);
    finalize(pool, project).await.expect("queue the delete");
    let reconciler = |archives: Option<Arc<dyn BackupArchives>>| {
        Reconciler::new(pool.clone(), Queue::new(pool), Registry::new())
            .with_backup_archives(archives)
    };

    // Without a provider the job waits and the row stays.
    let outcome = reconciler(None).run_once().await.expect("no provider");
    assert!(
        matches!(outcome, Some(ReconcileOutcome::Waiting { .. })),
        "{outcome:?}"
    );
    assert_eq!(count(pool, "select count(*) from backups").await, 1);

    // A failing provider errors, keeps the row and the job.
    sqlx::query("update jobs set run_after = now() where job_type = 'backup_reclaim'")
        .execute(pool)
        .await
        .expect("due");
    storage.failing(true);
    let failing: Arc<dyn BackupArchives> = storage.clone();
    reconciler(Some(failing.clone()))
        .run_once()
        .await
        .expect_err("the delete fails");
    assert_eq!(count(pool, "select count(*) from backups").await, 1);
    assert_eq!(
        job_keys(pool).await,
        vec![format!("backup_reclaim:{backup}")]
    );

    // Once it works the archive and the row are gone and the job ends.
    storage.failing(false);
    sqlx::query("update jobs set run_after = now() where job_type = 'backup_reclaim'")
        .execute(pool)
        .await
        .expect("due");
    let outcome = reconciler(Some(failing)).run_once().await.expect("reclaim");
    assert_eq!(outcome, Some(ReconcileOutcome::Current));
    assert!(storage.archives().is_empty());
    assert_eq!(count(pool, "select count(*) from backups").await, 0);
    assert!(job_keys(pool).await.is_empty());
}

#[tokio::test]
async fn a_live_projects_archive_is_never_reclaimed() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project = insert_project(pool, "teardown-backups-live").await;
    let backup = kept_backup(pool, project, 10_001, VOLID).await;
    let storage = Storage::holding(&[VOLID]);
    assert!(!reclaim(pool, storage.as_ref(), backup).await.expect("live"));
    assert_eq!(storage.archives(), vec![VOLID.to_owned()]);
    assert_eq!(count(pool, "select count(*) from backups").await, 1);
}

#[tokio::test]
async fn the_connection_secret_goes_with_the_project_row() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project = deleting_project(pool, "teardown-secrets").await;
    let other = insert_project(pool, "teardown-secrets-other").await;
    let own = connection(pool, "project-tailnet", Some(project)).await;
    let others = connection(pool, "other-tailnet", Some(other)).await;
    let global = connection(pool, "global-tailnet", None).await;

    assert_eq!(
        finalize(pool, project).await.expect("finalize"),
        Finalized::Done
    );
    assert!(
        !secret_exists(pool, own).await,
        "the project's secret is deleted"
    );
    assert!(secret_exists(pool, others).await);
    assert!(secret_exists(pool, global).await);
    assert_eq!(
        count(pool, "select count(*) from tailscale_connections").await,
        2
    );
    assert_eq!(
        finalize(pool, project).await.expect("again"),
        Finalized::Done
    );
}

#[tokio::test]
async fn a_secret_still_in_use_keeps_the_project_and_its_connection() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project = deleting_project(pool, "teardown-secret-shared").await;
    let secret = connection(pool, "project-tailnet", Some(project)).await;
    // Something else holds the secret, which only a bug could cause: fail closed.
    sqlx::query(
        "insert into cloudflare_connections (name, account_id, api_token_id)
         values ('cf', 'account', $1)",
    )
    .bind(secret)
    .execute(pool)
    .await
    .expect("share the secret");

    assert_eq!(
        finalize(pool, project).await.expect("blocked"),
        Finalized::Waiting
    );
    assert!(secret_exists(pool, secret).await);
    assert_eq!(
        count(pool, "select count(*) from tailscale_connections").await,
        1,
        "the rollback keeps the connection"
    );
    assert_eq!(count(pool, "select count(*) from projects").await, 1);
}
