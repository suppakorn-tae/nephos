//! Project-scoped VPC summaries and details for the Networking console.

use axum::Json;
use axum::extract::{Path, State};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use sqlx::types::Json as DbJson;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::address_map::configured_range;
use crate::auth::{Caller, Error, ErrorView, project_member};

pub(super) const LIST_PATH: &str = "/api/projects/{id}/vpcs";
pub(super) const DETAIL_PATH: &str = "/api/projects/{id}/vpcs/{vpc_id}";

#[derive(FromRow, Serialize, ToSchema)]
pub(crate) struct VpcView {
    id: Uuid,
    name: String,
    /// Configured allocation range shared by VPCs. Each subnet has its own CIDR.
    cidr: String,
    /// Number of live subnets in the VPC.
    subnet_count: i64,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct VpcDetailView {
    #[serde(flatten)]
    vpc: VpcView,
    /// Stored lifecycle phase of the live gateway resource, when present.
    gateway_status: Option<String>,
    /// Name of the gateway's assigned host, when placed.
    gateway_host: Option<String>,
    subnets: Vec<VpcSubnetView>,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub(crate) struct VpcSubnetView {
    id: Uuid,
    name: String,
    cidr: String,
    /// Reserved gateway address when the gateway has a host assignment.
    gateway_ip: Option<String>,
    snat: bool,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

#[derive(FromRow)]
struct VpcRow {
    #[sqlx(flatten)]
    vpc: VpcView,
    gateway_status: Option<String>,
    gateway_host: Option<String>,
    subnets: DbJson<Vec<VpcSubnetView>>,
}

// With an ID, aggregate the detail in the same statement so the summary and
// the subnet list describe the same database snapshot.
const READ_VPCS: &str = "
    select v.id, v.name, v.created_at, $3::text as cidr, subnet.subnet_count,
           gateway.status as gateway_status, gateway.host as gateway_host,
           coalesce(subnet.items, '[]'::jsonb) as subnets
    from resources v
    left join lateral (
        select r.phase::text as status, h.name as host, g.host_id
        from vpc_gateways g
        join resources r on r.id = g.id and r.project_id = v.project_id
        left join hosts h on h.id = g.host_id
        where g.vpc_id = v.id and r.deleting_at is null
    ) gateway on $2::uuid is not null
    cross join lateral (
        select count(*) as subnet_count,
               jsonb_agg(jsonb_build_object(
                   'id', r.id, 'name', r.name, 'cidr', s.cidr::text,
                   'gateway_ip', case when gateway.host_id is not null
                       then host(s.cidr::inet + 2) end,
                   'snat', s.internet_access, 'created_at', r.created_at
               ) order by r.created_at, r.id) filter (where $2::uuid is not null) as items
        from subnets s
        join resources r on r.id = s.id and r.project_id = v.project_id
        where s.vpc_id = v.id and r.deleting_at is null
    ) subnet
    where v.project_id = $1 and v.kind = 'vpc' and v.deleting_at is null
        and ($2::uuid is null or v.id = $2)
    order by v.name
";

/// List the project's VPCs.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/vpcs",
    tag = "network",
    params(("id" = Uuid, Path, description = "The project's id")),
    responses(
        (status = 200, description = "The project's VPCs", body = Vec<VpcView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member of the project", body = ErrorView),
    )
)]
pub(crate) async fn list_vpcs(
    State(state): State<AppState>,
    caller: Caller,
    Path(project): Path<Uuid>,
) -> Result<Json<Vec<VpcView>>, Error> {
    let pool = state.db().pool();
    project_member(pool, &caller, project).await?;
    let rows = sqlx::query_as(READ_VPCS)
        .bind(project)
        .bind(None::<Uuid>)
        .bind(configured_range(pool).await?.to_string())
        .fetch_all(pool)
        .await?;
    Ok(Json(rows))
}

/// Read a VPC with its subnets and gateway placement.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/vpcs/{vpc_id}",
    tag = "network",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vpc_id" = Uuid, Path, description = "The VPC's id"),
    ),
    responses(
        (status = 200, description = "The VPC and its subnets", body = VpcDetailView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member, or the VPC is not in the project", body = ErrorView),
    )
)]
pub(crate) async fn get_vpc(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vpc_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<VpcDetailView>, Error> {
    let pool = state.db().pool();
    project_member(pool, &caller, project).await?;
    let row: VpcRow = sqlx::query_as(READ_VPCS)
        .bind(project)
        .bind(vpc_id)
        .bind(configured_range(pool).await?.to_string())
        .fetch_optional(pool)
        .await?
        .ok_or(Error::NotFound)?;
    Ok(Json(VpcDetailView {
        vpc: row.vpc,
        gateway_status: row.gateway_status,
        gateway_host: row.gateway_host,
        subnets: row.subnets.0,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use nephos_store::{Database, TestDatabase};
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    const BEARER: &str = "nph_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    async fn get(app: &Router, path: &str, auth: (&str, &str), expected: StatusCode) -> Value {
        let response = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header(auth.0, auth.1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, 1 << 20).await.unwrap();
        assert_eq!(
            parts.status,
            expected,
            "{path}: {}",
            String::from_utf8_lossy(&body)
        );
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn project_vpc_reads_and_isolation() {
        let Ok(test_db) = TestDatabase::new().await else {
            return;
        };
        let db = Database::connect(test_db.url())
            .await
            .expect("migrate test database");
        let pool = db.pool();
        sqlx::raw_sql("
            insert into users (username, first_name, last_name)
            select name, 'Test', 'User' from unnest(array['owner','member','viewer','outsider']) name;
            insert into sessions (token_hash, user_id, method, expires_at)
            select sha256(convert_to(username, 'UTF8')), id, 'password', now() + interval '1 day'
            from users where username in ('member', 'viewer', 'outsider');
            insert into settings (key, value) values ('network.vpc_range', to_jsonb('10.10.0.0/16'::text));
            insert into projects (name) values ('alpha'), ('beta');
            insert into project_members (project_id, user_id, role)
            select p.id, u.id, u.username::project_role from projects p cross join users u
            where p.name in ('alpha', 'beta')
                and (u.username = 'owner' or (p.name = 'alpha' and u.username in ('member','viewer')));
            insert into resources (project_id, kind, name)
            select id, 'vpc', 'test-vpc' from projects where name in ('alpha', 'beta');
        ").execute(pool).await.unwrap();
        sqlx::query(
            "insert into api_tokens (user_id, name, token_hash, expires_at)
                     select id, 'test', sha256(convert_to($1, 'UTF8')), now() + interval '1 day'
                     from users where username = 'viewer'",
        )
        .bind(BEARER)
        .execute(pool)
        .await
        .unwrap();

        let (project, vpc): (Uuid, Uuid) = sqlx::query_as(
            "select p.id, r.id from projects p join resources r on r.project_id = p.id
             where p.name = 'alpha' and r.name = 'test-vpc'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let list = format!("/api/projects/{project}/vpcs");
        let detail = format!("{list}/{vpc}");
        let member = ("cookie", "__Host-nephos=member");
        let viewer = ("cookie", "__Host-nephos=viewer");
        let outsider = ("cookie", "__Host-nephos=outsider");
        let app = crate::router(AppState::new(db.clone()));
        let pending = get(&app, &detail, member, StatusCode::OK).await;
        assert_eq!(pending["subnets"], json!([]));
        assert!(pending["gateway_status"].is_null());

        sqlx::query(
            "with vpc as (
                insert into vpcs (id, vrf_vni, sdn_zone) values ($2, 1000, 'nxtest') returning id
             ), subnet as (
                insert into resources (project_id, parent_id, kind, name)
                values ($1, $2, 'subnet', 'test-subnet') returning id
             ), subnet_spec as (
                insert into subnets (id, vpc_id, cidr, vni, vnet_id, internet_access)
                select subnet.id, vpc.id, '10.10.40.0/24', 1001, 'nxsub', false from subnet, vpc
             ), gateway as (
                insert into resources (project_id, parent_id, kind, name, phase)
                values ($1, $2, 'gateway', 'test-gateway', 'ready') returning id
             ), host as (
                insert into hosts (name, pve_node, cpu_threads, memory_mib)
                values ('node-1', 'node-1', 8, 16384) returning id
             )
             insert into vpc_gateways (id, vpc_id, host_id)
             select gateway.id, vpc.id, host.id from gateway, vpc, host",
        )
        .bind(project)
        .bind(vpc)
        .execute(pool)
        .await
        .unwrap();

        let bearer = format!("Bearer {BEARER}");
        for auth in [member, viewer, ("authorization", &bearer)] {
            let rows = get(&app, &list, auth, StatusCode::OK).await;
            let rows = rows.as_array().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["id"], json!(vpc));
            assert_eq!(rows[0]["name"], "test-vpc");
            assert_eq!(rows[0]["cidr"], "10.10.0.0/16");
            assert_eq!(rows[0]["subnet_count"], 1);
            assert!(rows[0]["created_at"].as_str().unwrap().ends_with('Z'));
            let detail = get(&app, &detail, auth, StatusCode::OK).await;
            for (field, value) in rows[0].as_object().unwrap() {
                assert_eq!(detail[field], *value);
            }
            assert_eq!(detail["gateway_status"], "ready");
            assert_eq!(detail["gateway_host"], "node-1");
            let subnet = &detail["subnets"][0];
            assert_eq!(subnet["name"], "test-subnet");
            assert_eq!(subnet["cidr"], "10.10.40.0/24");
            assert_eq!(subnet["gateway_ip"], "10.10.40.2");
            assert_eq!(subnet["snat"], false);
            assert!(subnet["created_at"].as_str().unwrap().ends_with('Z'));
        }
        for path in [&list, &detail] {
            get(&app, path, outsider, StatusCode::NOT_FOUND).await;
        }
        // A known VPC from beta is absent even to a member querying alpha.
        let foreign_vpc: Uuid =
            sqlx::query_scalar("select id from resources where project_id <> $1 and kind = 'vpc'")
                .bind(project)
                .fetch_one(pool)
                .await
                .unwrap();
        for missing in [Uuid::now_v7(), foreign_vpc] {
            let path = format!("{list}/{missing}");
            get(&app, &path, member, StatusCode::NOT_FOUND).await;
        }
    }
}
