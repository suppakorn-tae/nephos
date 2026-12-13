//! Tests for admin settings (settings.rs).

use uuid::Uuid;

use super::*;
use crate::{Database, TestDatabase};

pub(super) async fn fresh() -> Option<(TestDatabase, Database)> {
    let test = TestDatabase::new().await.ok()?;
    let db = Database::connect(test.url())
        .await
        .expect("connect and migrate");
    // `test` must outlive `db`: dropping it drops the database (see
    // testdb docs). Bind it to `_test` so it lives to the end of the test.
    Some((test, db))
}

#[tokio::test]
async fn absent_setting_is_none() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    assert_eq!(
        get_setting(db.pool(), "compute.missing")
            .await
            .expect("query"),
        None
    );
}

#[tokio::test]
async fn setting_reads_back_what_was_written() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    set_setting(db.pool(), "compute.default_cpu_type", "\"host\"")
        .await
        .expect("write");
    assert_eq!(
        get_setting(db.pool(), "compute.default_cpu_type")
            .await
            .expect("read"),
        Some("\"host\"".to_owned())
    );
}

#[tokio::test]
async fn overwrite_replaces_the_value() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    set_setting(db.pool(), "compute.default_cpu_type", "\"host\"")
        .await
        .expect("first write");
    set_setting(db.pool(), "compute.default_cpu_type", "\"x86-64-v3\"")
        .await
        .expect("second write");
    assert_eq!(
        get_setting(db.pool(), "compute.default_cpu_type")
            .await
            .expect("read"),
        Some("\"x86-64-v3\"".to_owned())
    );
}

#[tokio::test]
async fn default_cpu_type_falls_back_to_x86_64_v3() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    assert_eq!(
        default_cpu_type(db.pool()).await.expect("default"),
        DEFAULT_CPU_TYPE
    );
}

#[tokio::test]
async fn gateway_memory_defaults_to_128() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    assert_eq!(gateway_memory_mib(db.pool()).await.expect("default"), 128);
}

#[tokio::test]
async fn gateway_memory_reads_the_setting() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    set_setting(db.pool(), GATEWAY_MEMORY_MIB_KEY, "256")
        .await
        .expect("write");
    assert_eq!(gateway_memory_mib(db.pool()).await.expect("read"), 256);
}

#[tokio::test]
async fn gateway_memory_ignores_an_invalid_setting() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    for value in [r#""abc""#, "32", "65537", "256.0"] {
        set_setting(db.pool(), GATEWAY_MEMORY_MIB_KEY, value)
            .await
            .expect("write");
        assert_eq!(gateway_memory_mib(db.pool()).await.expect("fallback"), 128);
    }
}

#[tokio::test]
async fn gateway_cpuunits_defaults_to_50_and_reads_the_setting() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    assert_eq!(gateway_cpuunits(db.pool()).await.expect("default"), 50);
    for (value, expected) in [("200", 200), ("0", 50)] {
        set_setting(db.pool(), GATEWAY_CPUUNITS_KEY, value)
            .await
            .expect("write");
        assert_eq!(gateway_cpuunits(db.pool()).await.expect("read"), expected);
    }
}

#[tokio::test]
async fn gateway_swap_defaults_to_128_and_reads_the_setting() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    assert_eq!(gateway_swap_mib(db.pool()).await.expect("default"), 128);
    for (value, expected) in [("0", 0), ("-1", 128)] {
        set_setting(db.pool(), GATEWAY_SWAP_MIB_KEY, value)
            .await
            .expect("write");
        assert_eq!(gateway_swap_mib(db.pool()).await.expect("read"), expected);
    }
}

#[tokio::test]
async fn vm_memory_overhead_defaults_to_64() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    assert_eq!(
        vm_memory_overhead_mib(db.pool()).await.expect("default"),
        64
    );
}

#[tokio::test]
async fn vm_memory_overhead_refuses_above_1024() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    set_setting(db.pool(), VM_MEMORY_OVERHEAD_MIB_KEY, "1025")
        .await
        .expect("write");
    assert_eq!(
        vm_memory_overhead_mib(db.pool()).await.expect("fallback"),
        64
    );
}

#[tokio::test]
async fn cluster_limits_absent_is_no_limit() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    assert_eq!(
        cluster_limits(db.pool()).await.expect("read"),
        nephos_sched::ClusterLimits::default()
    );
}

#[tokio::test]
async fn cluster_limits_reads_back_what_was_written() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    set_setting(
        db.pool(),
        CLUSTER_LIMITS_KEY,
        r#"{"cpu_threads": 64, "memory_mib": 131072, "disk_bytes": 1099511627776}"#,
    )
    .await
    .expect("write");
    assert_eq!(
        cluster_limits(db.pool()).await.expect("read"),
        nephos_sched::ClusterLimits {
            cpu_threads: Some(64),
            memory_mib: Some(131072),
            disk_bytes: Some(1099511627776),
        }
    );
}

#[tokio::test]
async fn cluster_limits_ignores_invalid_values() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    for value in [
        r#"{"cpu_threads": "abc"}"#,
        r#"{"memory_mib": "128"}"#,
        r#"{"unknown": 1}"#,
    ] {
        set_setting(db.pool(), CLUSTER_LIMITS_KEY, value)
            .await
            .expect("write");
        assert_eq!(
            cluster_limits(db.pool()).await.expect("fallback"),
            nephos_sched::ClusterLimits::default()
        );
    }
}

#[tokio::test]
async fn both_writers_validate_security_evidence_urls() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let key = SECURITY_EVIDENCE_URL_KEY;
    for url in [
        "http://example.com/feed",
        "https:///feed",
        "https://user@example.com/feed",
        "https://example.com/feed?token=example-secret",
        "https://example.com/feed?",
        "https://example.com/feed#preview",
    ] {
        let value = serde_json::json!(url);
        assert!(matches!(
            set_setting(pool, key, &value.to_string()).await,
            Err(crate::Error::InvalidSetting(_))
        ));
        assert!(matches!(
            set_admin_setting(pool, key, &value, Uuid::nil()).await,
            Err(crate::Error::InvalidSetting(_))
        ));
        assert_eq!(get_setting(pool, key).await.unwrap(), None);
    }
    set_setting(pool, key, r#""https://example.com/feed""#)
        .await
        .unwrap();
    assert!(get_setting(pool, key).await.unwrap().is_some());
    set_admin_setting(pool, key, &Value::Null, Uuid::nil())
        .await
        .unwrap();
    assert_eq!(get_setting(pool, key).await.unwrap(), None);
}
