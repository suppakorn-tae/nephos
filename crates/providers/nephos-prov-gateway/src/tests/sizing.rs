//! Container sizing from the gateway settings (NET-11, CAP-02).

use super::create::create_and_start;
use super::*;

impl Fixture {
    pub(super) async fn memory_mib(&self) -> Option<i32> {
        sqlx::query_scalar("select memory_mib from vpc_gateways where id = $1")
            .bind(self.id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Runs the create flow with one subnet and returns the create request.
    async fn create_one(&self) -> LxcCreate {
        self.host_with_storage("node-1").await;
        self.subnet("10.10.40.0/24", "vneta", false).await;
        let mut r = self.resource().await;
        assert_eq!(
            GatewayProvider.reconcile(&self.ctx(), &mut r).await,
            watching()
        );
        self.pve.assert_finished();
        self.pve.created().remove(0)
    }
}

#[tokio::test]
async fn sizes_the_container_from_the_setting() {
    let Some(f) = Fixture::new(create_and_start("node-1")).await else {
        return;
    };
    nephos_store::set_setting(&f.pool, "network.gateway_memory_mib", "256")
        .await
        .unwrap();
    let req = f.create_one().await;
    assert_eq!(req.memory_mib, Some(256));
    assert_eq!(f.memory_mib().await, Some(256));
}

#[tokio::test]
async fn defaults_to_128_without_a_setting() {
    let Some(f) = Fixture::new(create_and_start("node-1")).await else {
        return;
    };
    let req = f.create_one().await;
    assert_eq!(req.memory_mib, Some(128));
    assert_eq!(f.memory_mib().await, Some(128));
}

#[tokio::test]
async fn a_retry_keeps_the_stored_size_after_the_setting_changes() {
    let mut calls = create_and_start("node-1");
    calls.truncate(2);
    calls.push(Call::Task("vzcreate", None));
    let Some(f) = Fixture::new(calls).await else {
        return;
    };
    nephos_store::set_setting(&f.pool, "network.gateway_memory_mib", "256")
        .await
        .unwrap();
    f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    let first = GatewayProvider.reconcile(&f.ctx(), &mut r).await;
    assert!(matches!(first, Outcome::Wait(..)), "{first:?}");
    assert_eq!(f.memory_mib().await, Some(256));

    nephos_store::set_setting(&f.pool, "network.gateway_memory_mib", "512")
        .await
        .unwrap();
    // The first create finishes, but another actor removes it before the retry.
    f.pve.push([
        Call::Task("vzcreate", Some("OK")),
        Call::Find(None),
        Call::Create("node-1"),
        Call::Task("vzcreate", Some("OK")),
        Call::FindVmid(DEFAULT_VMID_MIN as u32, None),
    ]);
    // The template is already stored, so the retry skips `ensure_appliance`.
    f.pve.push(create_and_start("node-1").into_iter().skip(3));
    assert!(matches!(f.reconcile(&mut r).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R6'' ")));
    assert_eq!(f.reconcile(&mut r).await, watching());
    let created = f.pve.created();
    assert_eq!(created.len(), 2);
    assert_eq!(created[1].memory_mib, Some(256));
    assert_eq!(f.memory_mib().await, Some(256));
}

#[tokio::test]
async fn placement_waits_when_no_host_has_room() {
    let Some(f) = Fixture::new([]).await else {
        return;
    };
    f.host("node-1").await;
    // The host has 32768 MiB and the gateway wants more than that.
    nephos_store::set_setting(&f.pool, "network.gateway_memory_mib", "40000")
        .await
        .unwrap();
    let mut r = f.resource().await;
    assert_eq!(
        GatewayProvider.reconcile(&f.ctx(), &mut r).await,
        Outcome::Wait(
            "no host has 40000 MiB free for a gateway".into(),
            Duration::from_secs(30)
        )
    );
    assert_eq!(f.memory_mib().await, None);
    assert_eq!(r.status.node, None);
    f.pve.assert_finished();
}

#[tokio::test]
async fn sets_the_cpu_weight_from_the_setting() {
    let Some(f) = Fixture::new(create_and_start("node-1")).await else {
        return;
    };
    assert_eq!(f.create_one().await.cpuunits, Some(50));

    let Some(f) = Fixture::new(create_and_start("node-1")).await else {
        return;
    };
    nephos_store::set_setting(&f.pool, "network.gateway_cpuunits", "200")
        .await
        .unwrap();
    assert_eq!(f.create_one().await.cpuunits, Some(200));
}

#[tokio::test]
async fn sends_swap_128_by_default() {
    let Some(f) = Fixture::new(create_and_start("node-1")).await else {
        return;
    };
    assert_eq!(f.create_one().await.swap_mib, Some(128));
}
