//! Table-driven tests for placement.

use super::*;

const GIB: i64 = 1 << 30;

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

const CLASS: u128 = 1000;

fn storage(n: u128, class: u128, total_gib: i64, used_gib: i64) -> StorageCandidate {
    StorageCandidate {
        id: id(n),
        class_id: Some(id(class)),
        total_bytes: Some(total_gib * GIB),
        used_bytes: Some(used_gib * GIB),
        disk_limit_gib: None,
    }
}

/// 16 threads (limit 16 = all), ratio 1.5 (24 vCPUs), 32 GiB with a 28 GiB
/// memory limit (the 4 GiB default headroom), one 1000 GiB storage at 10 %
/// use, nothing placed.
fn host(n: u128) -> Candidate {
    Candidate {
        id: id(n),
        cpu_threads: 16,
        cpu_thread_limit: 16,
        cpu_overcommit_ratio: 1.5,
        memory_mib: 32768,
        memory_limit_mib: 28672,
        maintenance: false,
        used_vcpu: 0,
        used_memory_mib: 0,
        storages: vec![storage(n * 10, CLASS, 1000, 100)],
    }
}

fn req() -> Request {
    Request {
        vcpu: 2,
        memory_mib: 4096,
        disk_bytes: 20 * GIB,
        storage_class: id(CLASS),
        pinned_host: None,
    }
}

fn run(hosts: &[Candidate], r: &Request) -> Result<Placement, PlacementError> {
    place(hosts, r, Thresholds::default(), ClusterLimits::default())
}

fn run_with_limits(
    hosts: &[Candidate],
    r: &Request,
    limits: ClusterLimits,
) -> Result<Placement, PlacementError> {
    place(hosts, r, Thresholds::default(), limits)
}

fn reason_of(res: Result<Placement, PlacementError>) -> Reason {
    match res {
        Err(PlacementError::NoCapacity(mut v)) if v.len() == 1 => v.remove(0).1,
        other => panic!("expected one refusal, got {other:?}"),
    }
}

#[test]
fn most_free_memory_wins() {
    let mut a = host(1);
    a.used_memory_mib = 10000;
    let mut b = host(2);
    b.used_memory_mib = 2000;
    let mut c = host(3);
    c.used_memory_mib = 6000;
    let p = run(&[a, b, c], &req()).unwrap();
    assert_eq!(p.host_id, id(2));
    assert_eq!(p.storage_id, id(20));
}

#[test]
fn memory_tie_goes_to_the_lower_id_in_any_order() {
    for hosts in [[host(5), host(3)], [host(3), host(5)]] {
        assert_eq!(run(&hosts, &req()).unwrap().host_id, id(3));
    }
}

#[test]
fn memory_limit_caps_free_memory() {
    let mut small_limit = host(1);
    small_limit.memory_limit_mib = 24576; // 24 GiB, less than host 2
    let big_limit = host(2); // 28 GiB free
    assert_eq!(
        run(&[small_limit, big_limit], &req()).unwrap().host_id,
        id(2)
    );
}

#[test]
fn thread_limit_caps_vcpu_capacity() {
    // Capacity follows the thread limit (8 * 1.5 = 12), not the 16 hardware
    // threads (which would allow 24).
    let mut h = host(1);
    h.cpu_thread_limit = 8;
    h.used_vcpu = 11;
    let mut r = req();
    r.vcpu = 2;
    assert_eq!(
        reason_of(run(&[h.clone()], &r)),
        Reason::VcpuCapacity {
            requested: 2,
            free: 1
        }
    );
    h.used_vcpu = 12; // capacity used up
    assert_eq!(
        reason_of(run(&[h], &r)),
        Reason::VcpuCapacity {
            requested: 2,
            free: 0
        }
    );
}

#[test]
fn a_vm_above_the_thread_limit_is_refused() {
    // 9 vCPUs is above the limit of 8 even though overcommit would allow it.
    let mut h = host(1);
    h.cpu_thread_limit = 8;
    let mut r = req();
    r.vcpu = 9;
    assert_eq!(
        reason_of(run(&[h.clone()], &r)),
        Reason::VcpuAboveThreads {
            requested: 9,
            threads: 8
        }
    );
    // The whole overcommitted capacity (12) is still refused above the limit.
    let mut r = req();
    r.vcpu = 12;
    assert!(matches!(
        reason_of(run(&[h], &r)),
        Reason::VcpuAboveThreads { .. }
    ));
}

#[test]
fn table_of_refusals() {
    type Tweak = fn(&mut Candidate, &mut Request);
    let cases: Vec<(&str, Tweak, Reason)> = vec![
        (
            "maintenance",
            |h, _| h.maintenance = true,
            Reason::Maintenance,
        ),
        (
            "vcpu above threads even when overcommit would allow",
            |_, r| r.vcpu = 17,
            Reason::VcpuAboveThreads {
                requested: 17,
                threads: 16,
            },
        ),
        (
            "vcpu capacity used up",
            |h, _| h.used_vcpu = 23,
            Reason::VcpuCapacity {
                requested: 2,
                free: 1,
            },
        ),
        (
            "vcpu over capacity already",
            |h, _| h.used_vcpu = 30,
            Reason::VcpuCapacity {
                requested: 2,
                free: 0,
            },
        ),
        (
            "memory exceeds free",
            |h, _| h.used_memory_mib = 26000,
            Reason::Memory {
                requested_mib: 4096,
                free_mib: 2672,
            },
        ),
        (
            "memory above whole host",
            |_, r| r.memory_mib = 40000,
            Reason::Memory {
                requested_mib: 40000,
                free_mib: 28672,
            },
        ),
        (
            "no storage of the class",
            |_, r| r.storage_class = id(999),
            Reason::NoStorageOfClass,
        ),
        (
            "storage not observed yet",
            |h, _| h.storages[0].total_bytes = None,
            Reason::NoStorageOfClass,
        ),
        (
            "storage not used by Nephos",
            |h, _| h.storages[0].class_id = None,
            Reason::NoStorageOfClass,
        ),
        (
            "storage would pass 80 %",
            |h, _| h.storages[0].used_bytes = Some(790 * GIB),
            Reason::StorageFull { refuse_percent: 80 },
        ),
        (
            "storage would pass its disk limit",
            |h, _| h.storages[0].disk_limit_gib = Some(100),
            Reason::StorageOverDiskLimit {
                disk_limit_gib: 100,
            },
        ),
    ];
    for (name, tweak, want) in cases {
        let (mut h, mut r) = (host(1), req());
        tweak(&mut h, &mut r);
        assert_eq!(reason_of(run(&[h], &r)), want, "{name}");
    }
}

#[test]
fn boundaries_are_inclusive() {
    // Exactly full vCPU capacity (24), exactly full memory, exactly 80 % storage.
    let mut h = host(1);
    h.used_vcpu = 22;
    h.used_memory_mib = 28672 - 4096;
    h.storages[0].used_bytes = Some(780 * GIB);
    assert!(run(&[h.clone()], &req()).is_ok());
    // One more of each is refused.
    let mut r = req();
    r.vcpu = 3;
    assert!(run(&[h.clone()], &r).is_err());
    let mut r = req();
    r.memory_mib += 1;
    assert!(run(&[h.clone()], &r).is_err());
    let mut r = req();
    r.disk_bytes += 1;
    assert!(run(&[h], &r).is_err());
}

#[test]
fn vcpu_capacity_follows_the_per_host_ratio() {
    let mut h = host(1);
    h.cpu_overcommit_ratio = 1.0;
    h.used_vcpu = 15;
    let mut r = req();
    r.vcpu = 2;
    assert!(run(&[h.clone()], &r).is_err());
    h.cpu_overcommit_ratio = 2.0; // 32
    assert!(run(&[h], &r).is_ok());
}

#[test]
fn full_hosts_are_skipped_not_fatal() {
    let mut a = host(1);
    a.maintenance = true;
    let mut b = host(2);
    b.used_memory_mib = 27000; // most free memory would be a, but only c fits
    let c = host(3);
    assert_eq!(run(&[a, b, c], &req()).unwrap().host_id, id(3));
}

#[test]
fn no_capacity_lists_every_host_in_order() {
    let mut a = host(1);
    a.maintenance = true;
    let mut b = host(2);
    b.used_vcpu = 24;
    match run(&[a, b], &req()) {
        Err(PlacementError::NoCapacity(v)) => {
            assert_eq!(v.len(), 2);
            assert_eq!(v[0], (id(1), Reason::Maintenance));
            assert!(matches!(v[1].1, Reason::VcpuCapacity { .. }));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        run(&[], &req()),
        Err(PlacementError::NoCapacity(Vec::new()))
    );
}

#[test]
fn pinned_host_overrides_free_memory_choice() {
    let mut a = host(1);
    a.used_memory_mib = 20000; // less free than b, but pinned
    let b = host(2);
    let mut r = req();
    r.pinned_host = Some(id(1));
    assert_eq!(run(&[a, b], &r).unwrap().host_id, id(1));
}

#[test]
fn pinned_host_still_has_to_fit() {
    let mut a = host(1);
    a.used_memory_mib = 27000;
    let b = host(2);
    let mut r = req();
    r.pinned_host = Some(id(1));
    assert!(matches!(
        reason_of(run(&[a, b.clone()], &r)),
        Reason::Memory { .. }
    ));
    // Maintenance blocks a pinned host too.
    let mut m = host(3);
    m.maintenance = true;
    r.pinned_host = Some(id(3));
    assert_eq!(reason_of(run(&[m, b], &r)), Reason::Maintenance);
}

#[test]
fn pinned_unknown_host() {
    let mut r = req();
    r.pinned_host = Some(id(77));
    assert_eq!(run(&[host(1)], &r), Err(PlacementError::UnknownHost));
}

#[test]
fn storage_choice_prefers_most_free_after_and_lowest_id_on_tie() {
    let mut h = host(1);
    h.storages = vec![
        storage(30, CLASS, 1000, 300),
        storage(20, CLASS, 1000, 100),
        storage(25, CLASS, 1000, 100),
        storage(10, 2000, 5000, 0), // other class, ignored
    ];
    assert_eq!(run(&[h], &req()).unwrap().storage_id, id(20));
}

#[test]
fn full_storage_is_skipped_when_another_of_the_class_fits() {
    let mut h = host(1);
    h.storages = vec![storage(10, CLASS, 1000, 795), storage(20, CLASS, 1000, 500)];
    assert_eq!(run(&[h], &req()).unwrap().storage_id, id(20));
}

#[test]
fn disk_limit_refuses_a_disk_that_would_pass_it() {
    // 100 GiB used + 20 GiB disk = 120 GiB, past the 100 GiB limit.
    let mut h = host(1);
    h.storages[0].disk_limit_gib = Some(100);
    assert_eq!(
        reason_of(run(&[h], &req())),
        Reason::StorageOverDiskLimit {
            disk_limit_gib: 100
        }
    );
}

#[test]
fn disk_limit_at_the_limit_is_not_past_it() {
    // 100 + 20 == 120: at the limit, not past it.
    let mut h = host(1);
    h.storages[0].disk_limit_gib = Some(120);
    assert!(run(&[h], &req()).is_ok());
}

#[test]
fn over_limit_storage_is_skipped_when_another_of_the_class_fits() {
    let mut h = host(1);
    h.storages = vec![
        storage(10, CLASS, 1000, 100), // no limit: fits
        storage(20, CLASS, 1000, 100), // 100 + 20 = 120, past its 100 GiB limit
    ];
    h.storages[1].disk_limit_gib = Some(100);
    assert_eq!(run(&[h], &req()).unwrap().storage_id, id(10));
}

#[test]
fn no_disk_limit_keeps_the_old_behaviour() {
    let mut h = host(1); // disk_limit_gib is None
    // Below the refuse threshold: fits, as before.
    assert!(run(&[h.clone()], &req()).is_ok());
    // Above the refuse threshold: still refused by CAP-07.
    h.storages[0].used_bytes = Some(790 * GIB);
    assert_eq!(
        reason_of(run(&[h], &req())),
        Reason::StorageFull { refuse_percent: 80 }
    );
}

#[test]
fn thresholds_are_settings() {
    let mut h = host(1);
    h.storages[0].used_bytes = Some(500 * GIB);
    let strict = Thresholds {
        refuse_percent: 50,
        warn_percent: 60,
    };
    assert!(place(&[h.clone()], &req(), strict, ClusterLimits::default()).is_err());
    assert!(
        place(
            &[h],
            &req(),
            Thresholds::default(),
            ClusterLimits::default()
        )
        .is_ok()
    );
}

#[test]
fn storage_level_against_thresholds() {
    let t = Thresholds::default();
    for (used, want) in [
        (0, StorageLevel::Ok),
        (800, StorageLevel::Ok),
        (801, StorageLevel::Refusing),
        (850, StorageLevel::Refusing),
        (851, StorageLevel::Warning),
        (1000, StorageLevel::Warning),
    ] {
        let s = StorageCandidate {
            id: id(1),
            class_id: Some(id(CLASS)),
            total_bytes: Some(1000),
            used_bytes: Some(used),
            disk_limit_gib: None,
        };
        assert_eq!(storage_level(&s, t), want, "used {used}");
    }
    let unseen = StorageCandidate {
        id: id(1),
        class_id: None,
        total_bytes: None,
        used_bytes: None,
        disk_limit_gib: None,
    };
    assert_eq!(storage_level(&unseen, t), StorageLevel::Refusing);
}

#[test]
fn cluster_cpu_thread_limit_refuses_when_exceeded() {
    // Cluster-wide used vCPU is 0, the new VM needs 2, the cap is 1 thread.
    let h = host(1);
    assert_eq!(
        reason_of(run_with_limits(
            &[h],
            &req(),
            ClusterLimits {
                cpu_threads: Some(1),
                ..ClusterLimits::default()
            }
        )),
        Reason::ClusterOverLimit {
            kind: "cpu threads",
            used: 0,
            requested: 2,
            limit: 1,
        }
    );
}

#[test]
fn cluster_cpu_thread_limit_at_the_limit_passes() {
    // Exactly at the cap is fine: strict "greater than" only.
    let h = host(1);
    assert!(
        run_with_limits(
            &[h],
            &req(),
            ClusterLimits {
                cpu_threads: Some(2),
                ..ClusterLimits::default()
            }
        )
        .is_ok()
    );
}

#[test]
fn cluster_limit_unset_keeps_old_behaviour() {
    // No cluster limit: placement behaves as before.
    let h = host(1);
    assert!(run_with_limits(&[h], &req(), ClusterLimits::default()).is_ok());
}

#[test]
fn cluster_memory_limit_refuses_when_exceeded() {
    // Two hosts with 20 GiB used each: 40000 + 2000 MiB > 41000 MiB cap,
    // even though both hosts have free memory per-host.
    let mut a = host(1);
    a.used_memory_mib = 20000;
    let mut b = host(2);
    b.used_memory_mib = 20000;
    let mut r = req();
    r.memory_mib = 2000;
    match run_with_limits(
        &[a, b],
        &r,
        ClusterLimits {
            memory_mib: Some(41000),
            ..ClusterLimits::default()
        },
    ) {
        Err(PlacementError::NoCapacity(v)) => {
            assert_eq!(v.len(), 2);
            let want = Reason::ClusterOverLimit {
                kind: "memory",
                used: 40000,
                requested: 2000,
                limit: 41000,
            };
            assert_eq!(v[0], (id(1), want.clone()));
            assert_eq!(v[1], (id(2), want));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn cluster_disk_limit_refuses_when_exceeded() {
    // host(1)'s storage has 100 GiB used; the 20 GiB disk would take the
    // cluster to 120 GiB, past the 110 GiB cap.
    let h = host(1);
    assert_eq!(
        reason_of(run_with_limits(
            &[h],
            &req(),
            ClusterLimits {
                disk_bytes: Some(110 * GIB),
                ..ClusterLimits::default()
            }
        )),
        Reason::ClusterOverLimit {
            kind: "disk",
            used: 100 * GIB,
            requested: 20 * GIB,
            limit: 110 * GIB,
        }
    );
}

#[test]
fn cluster_disk_limit_at_the_limit_passes() {
    let h = host(1);
    assert!(
        run_with_limits(
            &[h],
            &req(),
            ClusterLimits {
                disk_bytes: Some(120 * GIB),
                ..ClusterLimits::default()
            }
        )
        .is_ok()
    );
}

#[test]
fn cluster_limit_refuses_every_host() {
    // Each host fits per-host, but the cluster CPU thread cap is 1 and the
    // VM needs 2 vCPUs: every host is refused with the cluster reason.
    match run_with_limits(
        &[host(1), host(2)],
        &req(),
        ClusterLimits {
            cpu_threads: Some(1),
            ..ClusterLimits::default()
        },
    ) {
        Err(PlacementError::NoCapacity(v)) => {
            assert_eq!(v.len(), 2);
            let want = (
                id(1),
                Reason::ClusterOverLimit {
                    kind: "cpu threads",
                    used: 0,
                    requested: 2,
                    limit: 1,
                },
            );
            assert_eq!(v[0], want);
            assert_eq!(v[1], (id(2), want.1));
        }
        other => panic!("{other:?}"),
    }
}
