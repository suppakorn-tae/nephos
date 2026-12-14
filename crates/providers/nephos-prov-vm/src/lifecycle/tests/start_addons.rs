//! Verifies the cloud-init step waits for and idempotently attaches the planned snippet.

use nephos_core::condition::ConditionType;

use super::*;
use crate::cloudinit::{
    CloudInitAddon, CloudInitInput, addon_vendor_data, addon_vendor_snippet, cloud_init,
};

#[tokio::test]
async fn create_cloud_init_waits_for_the_addon_snippet_then_attaches_it_once() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, vmid) = seed_vm(pool).await;
    let scripts = nephos_core::addon::Scripts {
        install: "echo install-runtime".into(),
        verify: Some("echo verify-runtime".into()),
    };
    sqlx::query(
        "with addon as (
            insert into addons (name, display_name, manifest)
            values ('runtime', 'Runtime', '{}') returning id
         )
         insert into vm_addons (vm_id, addon_id, version, tag, install_order, install_scripts)
         select $1, id, '1.2.3', 'stable', 1, $2 from addon",
    )
    .bind(id)
    .bind(sqlx::types::Json(&scripts))
    .execute(pool)
    .await
    .unwrap();

    let (fake, addr) = FakePve::start().await;
    pool_member(&fake, vmid);
    vm_config(&fake, vmid);
    let content = "/nodes/node-1/storage/nephos-snippets/content";
    fake.on("GET", content, json!([]))
        .on("PUT", "/nodes/node-1/qemu/10001/config", Value::Null);
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let mut vm = ctx.pve.find_vm(vmid).await.unwrap().unwrap();
    let mut row = row::load(pool, id).await.unwrap().unwrap();
    let mut resource = stopped_resource(id);
    assert!(matches!(
        VmProvider
            .step_cloud_init(&ctx, &mut resource, &mut row, &vm, now())
            .await
            .unwrap(),
        Outcome::Wait(..)
    ));
    assert!(resource.condition(&ConditionType::Configured).is_none());
    assert!(fake.mutations().is_empty());

    let input = CloudInitInput {
        login_user: "ubuntu".into(),
        ssh_keys: Vec::new(),
        password_hash: None,
        hostname: resource.name.clone(),
        nameserver: Some("172.16.5.2".parse().unwrap()),
        search_domain: Some("vpc-1.internal".into()),
        package_upgrade: true,
        serial_console: true,
        install_tailscale: false,
    };
    let data = addon_vendor_data(
        &input,
        &[CloudInitAddon {
            scripts: &scripts,
            version: "1.2.3",
            run_as: "root",
        }],
    )
    .unwrap()
    .unwrap();
    let (volume, snippet) = addon_vendor_snippet(id, data);
    let pending: (Uuid, String, String, String) = sqlx::query_as(
        "select host_id, volid, content, checksum from vm_addon_snippets where vm_id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    let host = row.status.host_id.unwrap();
    assert_eq!(
        pending,
        (host, snippet.volid, snippet.content, snippet.checksum)
    );
    let revision = || {
        sqlx::query_scalar::<_, i64>("select config_version from hosts where id = $1")
            .bind(host)
            .fetch_one(pool)
    };
    let staged_revision = revision().await.unwrap();
    assert!(staged_revision > 0);
    assert!(matches!(
        VmProvider
            .step_cloud_init(&ctx, &mut resource, &mut row, &vm, now())
            .await
            .unwrap(),
        Outcome::Wait(..)
    ));
    assert_eq!(revision().await.unwrap(), staged_revision);
    assert!(fake.mutations().is_empty());

    fake.on("GET", content, json!([{"volid": volume}]));
    VmProvider
        .step_cloud_init(&ctx, &mut resource, &mut row, &vm, now())
        .await
        .unwrap();
    let writes = fake.mutations();
    assert_eq!(writes.len(), 1);
    let filename = volume.split_once('/').unwrap().1;
    assert!(writes[0].body.contains(&format!(
        "cicustom=vendor%3Dnephos-snippets%3Asnippets%2F{filename}"
    )));
    assert!(writes[0].body.contains("ciuser=ubuntu"));
    let pending: i64 =
        sqlx::query_scalar("select count(*) from vm_addon_snippets where vm_id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(pending, 0);
    assert_eq!(revision().await.unwrap(), staged_revision + 1);

    vm.config.extend(
        cloud_init(&input)
            .0
            .into_iter()
            .map(|(key, value)| (key, json!(value))),
    );
    vm.config
        .insert("cicustom".into(), json!(format!("vendor={volume}")));
    assert!(matches!(
        VmProvider.step_cloud_init(&ctx, &mut resource, &mut row, &vm, now()).await.unwrap(),
        Outcome::Progress(step) if step.outcome == StepOutcome::Skipped
    ));
    assert_eq!(fake.mutations().len(), 1);
}
