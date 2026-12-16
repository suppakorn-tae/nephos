//! The create path's boot-disk grow (VM-01): the configure step grows the
//! cloned disk with Proxmox's resize call, once, and never as a config value.

use super::rebuild_fake::{OLD_DISK, Pve};
use super::*;

struct Env {
    _test: TestDatabase,
    db: Database,
    pve: Pve,
    ctx: VmCtx,
    id: Uuid,
}

/// A cloned VM whose boot disk is 10 GiB, while the spec asks for `want_gib`.
async fn env(want_gib: i64) -> Option<Env> {
    let (test, db) = test_db().await?;
    let pool = db.pool();
    let (id, _) = seed_vm(pool).await;
    sqlx::query("update virtual_machines set boot_disk_gib = $2 where id = $1")
        .bind(id)
        .bind(want_gib)
        .execute(pool)
        .await
        .unwrap();
    let (pve, addr) = Pve::start("stopped", 10).await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    Some(Env {
        _test: test,
        db,
        pve,
        ctx,
        id,
    })
}

impl Env {
    /// One configure pass, as the reconcile loop runs it: the empty check,
    /// then the step. `None` when the VM was already configured.
    async fn configure(&self) -> Option<Outcome> {
        let row = row::load(self.db.pool(), self.id).await.unwrap().unwrap();
        let vm = self.ctx.pve.find_vm(10001).await.unwrap().unwrap();
        if VmProvider
            .configure_is_empty(&self.ctx, &row, &vm)
            .await
            .unwrap()
        {
            return None;
        }
        let mut row = row;
        let mut r = stopped_resource(self.id);
        r.spec = row.spec.clone();
        Some(
            VmProvider
                .step_configure(&self.ctx, &mut r, &mut row, &vm)
                .await
                .unwrap(),
        )
    }

    fn resizes(&self) -> Vec<(String, String)> {
        self.pve
            .writes()
            .into_iter()
            .filter(|c| c.path.ends_with("/resize"))
            .map(|c| {
                (
                    c.get("disk").unwrap_or_default().to_owned(),
                    c.get("size").unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }
}

#[tokio::test]
async fn the_boot_disk_grows_once_with_the_resize_call() {
    let Some(env) = env(20).await else { return };
    assert_eq!(env.pve.size_gib(OLD_DISK), Some(10));

    let first = env.configure().await;
    assert!(matches!(first, Some(Outcome::Progress(_))), "{first:?}");
    assert_eq!(env.pve.size_gib(OLD_DISK), Some(20));
    // The absolute size, to the boot disk, and no `scsi0` config value.
    assert_eq!(env.resizes(), vec![("scsi0".to_owned(), "20G".to_owned())]);
    assert!(env.pve.config_writes("scsi0").is_empty());

    // A retry finds the size and the config in place: nothing more is sent.
    assert!(env.configure().await.is_none(), "configured");
    assert_eq!(env.resizes().len(), 1, "no second resize");
}

#[tokio::test]
async fn a_retry_after_a_failed_grow_grows_once() {
    let Some(env) = env(20).await else { return };
    // The first resize is refused; the config keys went through.
    env.pve.fail_once(Method::PUT, "/resize", "size");
    assert!(
        VmProvider
            .step_configure(
                &env.ctx,
                &mut stopped_resource(env.id),
                &mut row::load(env.db.pool(), env.id).await.unwrap().unwrap(),
                &env.ctx.pve.find_vm(10001).await.unwrap().unwrap(),
            )
            .await
            .is_err()
    );
    assert_eq!(env.pve.size_gib(OLD_DISK), Some(10));

    // The retry sends only the grow, and the next pass has nothing left.
    assert!(env.configure().await.is_some());
    assert_eq!(env.pve.size_gib(OLD_DISK), Some(20));
    assert!(env.configure().await.is_none());
    assert_eq!(env.resizes().len(), 2, "one refused, one applied");
}

#[tokio::test]
async fn a_disk_that_already_has_the_size_is_not_resized() {
    let Some(env) = env(10).await else { return };
    // The remaining config keys still differ, the disk does not.
    assert!(env.configure().await.is_some());
    assert!(env.configure().await.is_none());
    assert!(env.resizes().is_empty());
    assert_eq!(env.pve.size_gib(OLD_DISK), Some(10));
}

#[tokio::test]
async fn a_disk_larger_than_the_spec_is_refused_and_not_resized() {
    let Some(env) = env(5).await else { return };
    let row = row::load(env.db.pool(), env.id).await.unwrap().unwrap();
    let vm = env.ctx.pve.find_vm(10001).await.unwrap().unwrap();
    let err = VmProvider
        .configure_is_empty(&env.ctx, &row, &vm)
        .await
        .unwrap_err();
    assert!(matches!(err, crate::Error::DiskTooSmall(10)), "{err:?}");
    assert!(env.resizes().is_empty());
}
