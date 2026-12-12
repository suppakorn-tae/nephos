//! Host room re-check inside the write transaction (CAP-04, VM-05): a live
//! resize may only grow what the VM's host still has room for.

use nephos_prov_vm::VmSpec;
use sqlx::PgConnection;
use uuid::Uuid;

use super::super::spec::{SpecError, invalid};

/// The per-VM memory overhead capacity counts (the setting the placement
/// read uses), on the transaction's connection: the write never holds a
/// second pool connection (#202). Absent or out of range: the default.
async fn memory_overhead_mib(conn: &mut PgConnection) -> Result<u32, SpecError> {
    let value: Option<String> =
        sqlx::query_scalar("select value::text from settings where key = $1")
            .bind(nephos_store::VM_MEMORY_OVERHEAD_MIB_KEY)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(value
        .and_then(|text| serde_json::from_str::<u32>(&text).ok())
        .filter(|mib| (0..=1024).contains(mib))
        .unwrap_or(nephos_store::DEFAULT_VM_MEMORY_OVERHEAD_MIB))
}

/// Refuses a growth of `old` to `new` that the host would not fit (CAP-04).
///
/// The host's used totals already count this VM's current sizes, so only
/// the delta must fit. The host row is locked (`for update`, the same
/// doctrine as the project quota row in [`super::quota`]): concurrent
/// resizes on one host queue here until the running transaction commits.
/// A VM whose host row is gone (inventory refresh) is not blocked here:
/// placement and the drift machinery own that case.
pub(super) async fn check_growth(
    conn: &mut PgConnection,
    host_id: Uuid,
    old: &VmSpec,
    new: &VmSpec,
) -> Result<(), SpecError> {
    let overhead = memory_overhead_mib(conn).await?;
    let host = nephos_store::hosts::lock_candidate(conn, host_id, overhead)
        .await
        .map_err(store_database)?;
    let Some(host) = host else {
        return Ok(());
    };
    // The same capacity arithmetic the placement check runs (CAP-01,
    // CAP-08): the thread limit times the overcommit ratio, minus what is
    // already placed on the host — this VM included.
    if new.vcpu > old.vcpu {
        let free_vcpu = host.vcpu_capacity() - host.used_vcpu;
        let wanted_vcpu = i64::from(new.vcpu - old.vcpu);
        if wanted_vcpu > free_vcpu {
            return Err(no_room("vCPU"));
        }
    }
    if new.memory_mib > old.memory_mib {
        let free_memory_mib = host.free_memory_mib();
        let wanted_memory_mib = i64::try_from(new.memory_mib - old.memory_mib).unwrap_or(i64::MAX);
        if wanted_memory_mib > free_memory_mib {
            return Err(no_room("memory"));
        }
    }
    Ok(())
}

/// The refusal a project member sees (CAP-04: why, and what to do).
fn no_room(what: &str) -> SpecError {
    invalid(
        format!("the host has no room for the {what} growth"),
        "pick a smaller size, stop Virtual Machines on the host, or ask an admin",
    )
}

/// The store error on this path is a failed query; keep it a database
/// error, never a spec refusal.
fn store_database(error: nephos_store::Error) -> SpecError {
    match error {
        nephos_store::Error::Sql(sqlx) => SpecError::Database(sqlx),
        other => SpecError::Database(sqlx::Error::Protocol(other.to_string())),
    }
}
