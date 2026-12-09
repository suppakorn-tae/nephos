//! SNAT and delete tests.

use super::*;

#[tokio::test]
async fn snat_change_reaches_the_sdn() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = subnet_resource(
        &pool,
        project,
        "sub-1",
        spec_for(vpc_id, None),
        at("2026-12-06T08:00:00Z"),
    )
    .await;
    run(&SubnetProvider, &ctx, &mut r).await;
    assert!(sdn.subnets()[0].2, "created with snat on");
    r.spec.snat = false;
    run(&SubnetProvider, &ctx, &mut r).await;
    assert!(!sdn.subnets()[0].2, "snat switched off in the SDN");
    assert!(!r.status.snat);
    assert_eq!(sdn.subnets().len(), 1);
    assert_eq!(sdn.subnet_deletes(), 0, "updated in place, never deleted");
    assert!(!internet_access(&pool, r.id).await, "column follows snat");
    // and back on, twice over
    r.spec.snat = true;
    run(&SubnetProvider, &ctx, &mut r).await;
    let settled = r.clone();
    run(&SubnetProvider, &ctx, &mut r).await;
    assert_eq!(r, settled);
    assert!(sdn.subnets()[0].2);
    assert_eq!(sdn.subnet_deletes(), 0);
    assert!(internet_access(&pool, r.id).await);
}

#[tokio::test]
async fn delete_removes_by_lookup_applies_and_is_idempotent() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = subnet_resource(
        &pool,
        project,
        "sub-1",
        spec_for(vpc_id, None),
        at("2026-12-06T08:00:00Z"),
    )
    .await;
    run(&SubnetProvider, &ctx, &mut r).await;
    // The create flags were lost: delete must still find the objects.
    r.status.vnet_created = false;
    r.status.subnet_created = false;
    for _ in 0..2 {
        for _ in 0..8 {
            if matches!(SubnetProvider.delete(&ctx, &mut r).await, Outcome::Done) {
                break;
            }
        }
        assert!(sdn.vnets().is_empty());
        assert!(sdn.subnets().is_empty());
    }
    let applied = requested_seq(&pool).await;
    assert!(applied >= 2, "the removal was requested");
}

#[tokio::test]
async fn snat_toggle_not_missed_when_subnet_created_lost() {
    // Simulate a crash that lost the `subnet_created` flag (and with it
    // the recorded `snat`) after the subnet already exists in the SDN.
    // Step 3 must adopt the existing subnet without pretending its SNAT is
    // already the desired one, so step 4 still performs the toggle.
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = subnet_resource(
        &pool,
        project,
        "sub-1",
        spec_for(vpc_id, None),
        at("2026-12-06T08:00:00Z"),
    )
    .await;
    run(&SubnetProvider, &ctx, &mut r).await;
    assert!(sdn.subnets()[0].2, "created with snat on");

    // Flip the desired SNAT and lose the recorded flags, as a crash would.
    r.spec.snat = false;
    r.status.subnet_created = false;
    r.status.snat = true; // stale: claims the switch already happened

    run(&SubnetProvider, &ctx, &mut r).await;
    // The real SDN subnet must reflect the new flag, not the stale status.
    assert!(
        !sdn.subnets()[0].2,
        "snat switched off in the SDN even though flags were lost"
    );
    assert!(!r.status.snat, "status.snat reconciled to the spec");
}

#[tokio::test]
async fn delete_rebuilds_targets_from_db_when_status_lost() {
    // A subnet was created, then its status lost `vnet_id`/`cidr`. Delete
    // must re-read the targets from the `subnets` row and remove the VNet
    // instead of returning `Done` and orphaning it.
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = subnet_resource(
        &pool,
        project,
        "sub-1",
        spec_for(vpc_id, None),
        at("2026-12-06T08:00:00Z"),
    )
    .await;
    run(&SubnetProvider, &ctx, &mut r).await;
    let vnet_id = r.status.vnet_id.clone().expect("vnet id");
    assert!(!sdn.vnets().is_empty(), "VNet staged");
    assert!(!sdn.subnets().is_empty(), "subnet staged");

    // Lose the status identifiers (and the create/apply flags).
    r.status.vnet_id = None;
    r.status.cidr = None;
    r.status.vnet_created = false;
    r.status.subnet_created = false;
    r.status.needs_apply = false;

    let mut done = false;
    for _ in 0..10 {
        match SubnetProvider.delete(&ctx, &mut r).await {
            Outcome::Done => {
                done = true;
                break;
            }
            Outcome::Wait(..) => {
                // Simulate the batched applier reaching the removal ticket.
                apply_ticket(&pool).await;
            }
            Outcome::Progress(_) => {}
            other => panic!("unexpected delete outcome {other:?}"),
        }
    }
    assert!(done, "delete should settle to Done");
    assert!(
        sdn.vnets().iter().all(|(_, id, _, _)| id != &vnet_id),
        "VNet must be removed, not orphaned"
    );
    assert!(
        sdn.subnets().iter().all(|(v, _, _)| v != &vnet_id),
        "subnet must be removed"
    );
    assert!(requested_seq(&pool).await >= 1, "the removal was requested");
}

#[tokio::test]
async fn internet_access_is_written_and_a_lost_write_is_repaired() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut spec = spec_for(vpc_id, None);
    spec.snat = false;
    let mut r = new_subnet(&pool, project, "sub-1", spec).await;
    run(&SubnetProvider, &ctx, &mut r).await;
    assert!(!internet_access(&pool, r.id).await, "private subnet");
    sqlx::query("update subnets set internet_access = true where id = $1")
        .bind(r.id.as_uuid())
        .execute(&pool)
        .await
        .expect("tamper");
    run(&SubnetProvider, &ctx, &mut r).await;
    assert!(
        !internet_access(&pool, r.id).await,
        "back in step with status.snat"
    );
}

#[tokio::test]
async fn delete_applies_the_removal_even_when_the_status_write_was_lost() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    run(&SubnetProvider, &ctx, &mut r).await;
    let before = r.status.clone();
    // delete the VNet and subnet, then lose everything the status learned
    let (vnet, cidr) = (
        r.status.vnet_id.clone().unwrap(),
        r.status.cidr.clone().unwrap(),
    );
    assert!(sdn.delete_subnet(&vnet, &cidr).await.unwrap());
    assert!(sdn.delete_vnet(&vnet).await.unwrap());
    let applied = requested_seq(&pool).await;
    r.status = before;
    r.status.needs_apply = false;
    r.status.removal_applied = false;
    let mut done = false;
    for _ in 0..8 {
        match SubnetProvider.delete(&ctx, &mut r).await {
            Outcome::Done => {
                done = true;
                break;
            }
            Outcome::Wait(..) => {
                // Simulate the batched applier reaching the removal ticket.
                apply_ticket(&pool).await;
            }
            Outcome::Progress(_) => {}
            other => panic!("unexpected delete outcome {other:?}"),
        }
    }
    assert!(
        done,
        "delete must finish once the removal ticket is applied"
    );
    assert_eq!(
        requested_seq(&pool).await,
        applied + 1,
        "the removal is applied"
    );
    // repeating is the same result and takes no new ticket
    let settled = r.clone();
    assert_eq!(SubnetProvider.delete(&ctx, &mut r).await, Outcome::Done);
    assert_eq!(r, settled);
    assert_eq!(requested_seq(&pool).await, applied + 1);
}

async fn insert_vm(pool: &sqlx::PgPool, subnet: &Resource<Spec, Status>, number: u8) -> ResourceId {
    let name = format!("vm-{number}");
    let storage_class_id: uuid::Uuid =
        sqlx::query_scalar("insert into storage_classes (name) values ($1) returning id")
            .bind(&name)
            .fetch_one(pool)
            .await
            .expect("storage class");
    let release_id: uuid::Uuid = sqlx::query_scalar(
        "insert into image_releases (distro, release, display_name)
         values ('ubuntu', $1, 'Ubuntu') returning id",
    )
    .bind(&name)
    .fetch_one(pool)
    .await
    .expect("image release");
    let image_build_id: uuid::Uuid = sqlx::query_scalar(
        "insert into image_builds (release_id, serial, reason)
         values ($1, '1', 'manual') returning id",
    )
    .bind(release_id)
    .fetch_one(pool)
    .await
    .expect("image build");
    let vmid = 10_000 + i32::from(number);
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'vm')")
        .bind(vmid)
        .execute(pool)
        .await
        .expect("vmid");
    let id = ResourceId::new();
    insert_resource(pool, subnet.project_id.as_uuid(), id, "vm", &name).await;
    sqlx::query(
        "insert into virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, memory_mib,
         boot_disk_gib, boot_storage_class_id, mac_address, login_user)
         values ($1, $2, $3, $4, 1, 512, 10, $5, $6::macaddr, 'ubuntu')",
    )
    .bind(id.as_uuid())
    .bind(vmid)
    .bind(subnet.id.as_uuid())
    .bind(image_build_id)
    .bind(storage_class_id)
    .bind(format!("02:00:00:00:00:{number:02x}"))
    .execute(pool)
    .await
    .expect("virtual machine");
    id
}

#[tokio::test]
async fn delete_waits_while_a_deleting_vm_uses_the_subnet() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    run(&SubnetProvider, &ctx, &mut r).await;
    let deleting_vm = insert_vm(&pool, &r, 1).await;
    sqlx::query("update resources set deleting_at = now() where id = $1")
        .bind(deleting_vm.as_uuid())
        .execute(&pool)
        .await
        .expect("mark VM as deleting");

    // A settled ticket must stay unchanged while the VM still uses the subnet.
    r.status.apply_ticket = Some(requested_seq(&pool).await);
    let before = r.clone();
    let expected = Outcome::Wait(
        WaitReason::new("waiting for the subnet's VMs to be deleted"),
        Duration::from_secs(10),
    );
    assert_eq!(SubnetProvider.delete(&ctx, &mut r).await, expected);
    insert_vm(&pool, &r, 2).await;
    assert_eq!(SubnetProvider.delete(&ctx, &mut r).await, expected);
    sqlx::query("delete from resources where id = $1")
        .bind(deleting_vm.as_uuid())
        .execute(&pool)
        .await
        .expect("finish VM deletion");
    assert!(matches!(
        SubnetProvider.delete(&ctx, &mut r).await,
        Outcome::Failed(_)
    ));
    assert_eq!(r, before);
    assert_eq!(sdn.vnets().len(), 1);
    assert_eq!(sdn.subnets().len(), 1);
    assert_eq!(sdn.subnet_deletes(), 0);
}

#[tokio::test]
async fn delete_fails_while_a_live_vm_uses_the_subnet() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    run(&SubnetProvider, &ctx, &mut r).await;
    insert_vm(&pool, &r, 1).await;

    let before = r.clone();
    let expected = Outcome::Failed(UserError::new(
        "the subnet still has virtual machines",
        Some("delete or move its VMs first".into()),
    ));
    for _ in 0..2 {
        assert_eq!(SubnetProvider.delete(&ctx, &mut r).await, expected);
    }
    assert_eq!(r, before);
    assert_eq!(sdn.vnets().len(), 1);
    assert_eq!(sdn.subnets().len(), 1);
    assert_eq!(sdn.subnet_deletes(), 0);
}

#[tokio::test]
async fn delete_proceeds_when_no_vm_uses_it() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    run(&SubnetProvider, &ctx, &mut r).await;
    let mut other = new_subnet(&pool, project, "sub-2", spec_for(vpc_id, None)).await;
    run(&SubnetProvider, &ctx, &mut other).await;
    insert_vm(&pool, &other, 1).await;

    assert!(matches!(
        SubnetProvider.delete(&ctx, &mut r).await,
        Outcome::Progress(Step {
            name: "delete-subnet",
            ..
        })
    ));
    assert!(matches!(
        SubnetProvider.delete(&ctx, &mut r).await,
        Outcome::Progress(Step {
            name: "delete-vnet",
            ..
        })
    ));
    assert_eq!(
        SubnetProvider.delete(&ctx, &mut r).await,
        Outcome::Wait(WaitReason::new("sdn apply"), APPLY_POLL)
    );
    apply_ticket(&pool).await;
    for _ in 0..2 {
        assert_eq!(SubnetProvider.delete(&ctx, &mut r).await, Outcome::Done);
    }
    assert_eq!(sdn.vnets().len(), 1);
    assert_eq!(sdn.subnets().len(), 1);
    assert_eq!(sdn.subnet_deletes(), 1);
}

#[tokio::test]
async fn delete_waits_if_it_cannot_check_for_vms() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    run(&SubnetProvider, &ctx, &mut r).await;
    pool.close().await;

    let before = r.clone();
    assert_eq!(
        SubnetProvider.delete(&ctx, &mut r).await,
        Outcome::Wait(WaitReason::new("reading the subnet"), RETRY_AFTER)
    );
    assert_eq!(r, before);
    assert_eq!(sdn.vnets().len(), 1);
    assert_eq!(sdn.subnets().len(), 1);
    assert_eq!(sdn.subnet_deletes(), 0);
}
