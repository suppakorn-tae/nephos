//! Tests for the subnet provider.

use super::*;
use nephos_core::ids::ProjectId;
use nephos_core::ids::UserId;
use nephos_core::kinds::Kind;
use nephos_core::resource::Phase;

#[test]
fn gateway_is_first_host() {
    let net: Ipv4Net = "172.16.4.0/24".parse().unwrap();
    assert_eq!(gateway_of(&net), "172.16.4.1".parse::<Ipv4Addr>().unwrap());
}

#[test]
fn third_octet_derives_vni() {
    let net: Ipv4Net = "172.16.4.0/24".parse().unwrap();
    assert_eq!(third_octet(&net), 4);
}

#[test]
fn vnet_id_has_prefix_and_fits() {
    let id = pick_vnet_id(ResourceId::new(), &[]).unwrap();
    assert!(id.starts_with("nx"));
    assert!(id.len() <= 8);
}

#[test]
fn vnet_id_probes_past_taken_candidates_deterministically() {
    let rid = ResourceId::new();
    let first = pick_vnet_id(rid, &[]).unwrap();
    let second = pick_vnet_id(rid, std::slice::from_ref(&first)).unwrap();
    assert_ne!(first, second);
    assert_eq!(pick_vnet_id(rid, &[]).unwrap(), first, "deterministic");
}

#[test]
fn in_range_rejects_outsider() {
    let range: Ipv4Net = "172.16.0.0/16".parse().unwrap();
    let inside: Ipv4Net = "172.16.4.0/24".parse().unwrap();
    let outside: Ipv4Net = "10.0.0.0/24".parse().unwrap();
    assert!(nephos_ipam::in_range(&range, &inside));
    assert!(!nephos_ipam::in_range(&range, &outside));
}

pub(super) fn at(s: &str) -> OffsetDateTime {
    let format =
        time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");
    let defaults = time::parsing::Parsed::new()
        .with_offset_hour(0)
        .expect("offset hour")
        .with_offset_minute_signed(0)
        .expect("offset minute");
    OffsetDateTime::parse_with_defaults(s.as_bytes(), &format, defaults).expect("time")
}

pub(super) fn resource(spec: Spec, status: Status, now: OffsetDateTime) -> Resource<Spec, Status> {
    Resource::new(
        ResourceId::new(),
        ProjectId::new(),
        Kind::Subnet,
        "sub-1",
        None,
        spec,
        status,
        Some(UserId::new()),
        now,
    )
    .expect("valid resource")
}

/// A migrated test database, or `None` when no test Postgres is reachable.
pub(super) async fn setup() -> Option<(nephos_store::TestDatabase, sqlx::PgPool)> {
    let test = match nephos_store::TestDatabase::new().await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("nephos-prov-subnet: no test Postgres: {e}");
            return None;
        }
    };
    let pool = nephos_store::Database::connect(test.url())
        .await
        .expect("migrate")
        .pool()
        .clone();
    Some((test, pool))
}

pub(super) async fn insert_project_and_vpc(pool: &sqlx::PgPool) -> (uuid::Uuid, ResourceId) {
    let project = uuid::Uuid::now_v7();
    sqlx::query("insert into projects (id, name) values ($1, 'proj')")
        .bind(project)
        .execute(pool)
        .await
        .expect("project");
    let vpc_id = ResourceId::new();
    insert_resource(pool, project, vpc_id, "vpc", "vpc-1").await;
    sqlx::query(
        "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', 1000, 'nxaabbcc')",
    )
    .bind(vpc_id.as_uuid())
    .execute(pool)
    .await
    .expect("vpc");
    (project, vpc_id)
}

/// A `resources` row: `vpcs` and `subnets` rows have an FK on `(id, kind)`.
pub(super) async fn insert_resource(
    pool: &sqlx::PgPool,
    project: uuid::Uuid,
    id: ResourceId,
    kind: &str,
    name: &str,
) {
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, $3, $4)")
        .bind(id.as_uuid())
        .bind(project)
        .bind(kind)
        .bind(name)
        .execute(pool)
        .await
        .expect("resource");
}

/// A subnet resource with its backing `resources` row.
pub(super) async fn subnet_resource(
    pool: &sqlx::PgPool,
    project: uuid::Uuid,
    name: &str,
    spec: Spec,
    now: OffsetDateTime,
) -> Resource<Spec, Status> {
    let mut r = resource(spec, Status::default(), now);
    r.project_id = ProjectId::from_uuid(project);
    r.name = name.to_owned();
    insert_resource(pool, project, r.id, "subnet", name).await;
    r
}

pub(super) fn spec_for(vpc_id: ResourceId, cidr: Option<&str>) -> Spec {
    Spec {
        vpc_id,
        cidr: cidr.map(ToString::to_string),
        snat: true,
        vni: None,
    }
}

pub(super) fn ctx_for(pool: &sqlx::PgPool, sdn: &FakeSdn) -> Ctx {
    Ctx {
        pool: pool.clone(),
        sdn: Box::new(sdn.clone()),
        range: "172.16.0.0/16".parse().unwrap(),
    }
}

pub(super) async fn run(provider: &SubnetProvider, ctx: &Ctx, r: &mut Resource<Spec, Status>) {
    for _ in 0..12 {
        match provider.reconcile(ctx, r).await {
            Outcome::Done => return,
            Outcome::Wait(..) => {
                // Simulate the batched SDN applier reaching the ticket.
                apply_ticket(&ctx.pool).await;
            }
            Outcome::Progress(_) => {}
            other => panic!("unexpected outcome {other:?}"),
        }
    }
    panic!("did not settle");
}

/// Simulate the batched SDN applier reaching the newest ticket, so a provider
/// waiting on `apply_ticket` can progress.
pub(super) async fn apply_ticket(pool: &sqlx::PgPool) {
    let _ = sqlx::query("UPDATE sdn_apply SET applied_seq = requested_seq WHERE id = 1")
        .execute(pool)
        .await;
}

/// The newest SDN apply ticket requested (`requested_seq`), or `0` if none.
pub(super) async fn requested_seq(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("select coalesce(requested_seq, 0) from sdn_apply where id = 1")
        .fetch_one(pool)
        .await
        .expect("requested_seq")
}

pub(super) async fn internet_access(pool: &sqlx::PgPool, id: ResourceId) -> bool {
    sqlx::query_scalar("select internet_access from subnets where id = $1")
        .bind(id.as_uuid())
        .fetch_one(pool)
        .await
        .expect("internet_access")
}

pub(super) async fn new_subnet(
    pool: &sqlx::PgPool,
    project: uuid::Uuid,
    name: &str,
    spec: Spec,
) -> Resource<Spec, Status> {
    subnet_resource(pool, project, name, spec, at("2026-12-06T08:00:00Z")).await
}

mod allocate;
mod apply;
mod gateway_wake;
mod parent_wait;
mod snat_delete;
