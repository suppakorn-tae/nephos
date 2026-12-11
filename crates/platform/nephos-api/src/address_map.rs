//! Address-map endpoint: `GET /api/address-map` (NET-10).
//!
//! Returns every /24 of a VPC range as reserved, free, or used (project and
//! subnet names), so the dashboard can suggest the next free /24 and let the
//! user pick any other free one when creating a subnet.

use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::middleware;
use axum::routing::get;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::AppState;
use crate::auth::{Caller, Error};

/// Path of `GET /api/address-map`.
pub const ADDRESS_MAP_PATH: &str = "/api/address-map";

/// Query of `GET /api/address-map`.
#[derive(Debug, Deserialize)]
pub struct AddressMapQuery {
    /// VPC range to show, as a /16 CIDR. Defaults to `172.16.0.0/16` (NET-02).
    /// Must equal the configured VPC range (`network.vpc_range`).
    #[serde(default = "default_range")]
    pub range: String,
}

fn default_range() -> String {
    DEFAULT_RANGE.to_owned()
}

const DEFAULT_RANGE: &str = "172.16.0.0/16";

/// The VPC range from the `network.vpc_range` setting (default `172.16.0.0/16`).
pub(crate) async fn configured_range(pool: &sqlx::PgPool) -> Result<ipnet::Ipv4Net, Error> {
    let value: Option<String> =
        sqlx::query_scalar("select value #>> '{}' from settings where key = 'network.vpc_range'")
            .fetch_optional(pool)
            .await
            .map_err(|e| Error::Internal(e.to_string()))?;
    value
        .as_deref()
        .unwrap_or(DEFAULT_RANGE)
        .parse()
        .map_err(|_| Error::Internal("network.vpc_range is not a valid CIDR".to_owned()))
}

/// One row of the address map: the third octet and its state (NET-10).
#[derive(Debug, Serialize, ToSchema)]
pub struct AddressMapEntry {
    /// The third octet of the /24 (0..=255).
    pub octet: u8,
    /// The state of the /24.
    pub state: AddressMapState,
}

/// The state of one /24 in the address map (NET-10).
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", content = "detail")]
pub enum AddressMapState {
    /// One of the reserved first four /24s, never allocated (NET-09).
    Reserved,
    /// Free to allocate.
    Free,
    /// Allocated to a subnet. The names are present only for projects the
    /// caller is a member of (or for an administrator); otherwise they are
    /// left out so no other project's names leak.
    Used {
        /// The project that owns the subnet.
        #[serde(skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        /// The subnet's name.
        #[serde(skip_serializing_if = "Option::is_none")]
        subnet: Option<String>,
    },
}

/// `GET /api/address-map` — the address map of a VPC range (NET-10).
#[utoipa::path(
    get,
    path = "/api/address-map",
    tag = "network",
    params(("range" = Option<String>, Query, description = "VPC range as a /16 CIDR, defaults to 172.16.0.0/16")),
    responses(
        (status = 200, description = "The address map of the range", body = Vec<AddressMapEntry>),
        (status = 400, description = "The range is not the configured /16 VPC range", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
    )
)]
pub async fn address_map(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<AddressMapQuery>,
) -> Result<Json<Vec<AddressMapEntry>>, Error> {
    let pool = state.db().pool();
    let configured = configured_range(pool).await?;
    let range: ipnet::Ipv4Net = query
        .range
        .parse()
        .map_err(|_| Error::BadRequest("the range must be a CIDR such as 172.16.0.0/16"))?;
    if range.prefix_len() != 16 || range.network() != range.addr() {
        return Err(Error::BadRequest(
            "the range must be a /16 network such as 172.16.0.0/16",
        ));
    }
    if range != configured {
        return Err(Error::BadRequest(
            "the range must be the configured VPC range",
        ));
    }
    // Names of other projects are never shown: only members (and admins) see them.
    let visible: Vec<String> = if caller.is_admin() {
        Vec::new()
    } else {
        sqlx::query_scalar(
            "select p.name from projects p \
               join project_effective_members e on e.project_id = p.id where e.user_id = $1",
        )
        .bind(caller.id())
        .fetch_all(pool)
        .await
        .map_err(|e| Error::Internal(e.to_string()))?
    };
    let rows = nephos_ipam::address_map(pool, range)
        .await
        .map_err(|e| Error::Internal(e.to_string()))?;
    Ok(Json(
        rows.into_iter()
            .map(|row| AddressMapEntry {
                octet: row.octet,
                state: match row.state {
                    nephos_ipam::SubnetState::Reserved => AddressMapState::Reserved,
                    nephos_ipam::SubnetState::Free => AddressMapState::Free,
                    nephos_ipam::SubnetState::Used { project, subnet } => {
                        if caller.is_admin() || visible.contains(&project) {
                            AddressMapState::Used {
                                project: Some(project),
                                subnet: Some(subnet),
                            }
                        } else {
                            AddressMapState::Used {
                                project: None,
                                subnet: None,
                            }
                        }
                    }
                },
            })
            .collect(),
    ))
}

/// Builds the address-map sub-router.
///
/// `resolve_caller` runs outermost so the route requires a signed-in caller
/// (the dashboard is authenticated; data is never served anonymously).
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(ADDRESS_MAP_PATH, get(address_map))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

#[cfg(test)]
mod tests {
    //! The address-map route through the real router and a real database.

    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use nephos_store::users::{self, NewUser};
    use nephos_store::{Database, TestDatabase};
    use serde_json::{Value, json};
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use crate::AppState;
    use crate::auth::{LOGIN_PATH, hash};

    async fn start() -> Option<(axum::Router, AppState, TestDatabase)> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        let state = AppState::new(db);
        Some((crate::router(state.clone()), state, database))
    }

    async fn call(
        app: &axum::Router,
        method: Method,
        path: &str,
        body: Option<Value>,
        token: Option<&str>,
    ) -> (StatusCode, String) {
        let mut b = Request::builder().method(method).uri(path);
        if let Some(t) = token {
            b = b.header(header::COOKIE, format!("__Host-nephos={t}"));
        }
        let body = match body {
            Some(v) => {
                b = b.header(header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(&v).expect("json"))
            }
            None => Body::empty(),
        };
        let res = app
            .clone()
            .oneshot(b.body(body).expect("request"))
            .await
            .expect("response");
        let status = res.status();
        let cookie = res
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|c| c.to_str().ok())
            .map(str::to_owned);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("body");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        (status, cookie.unwrap_or(text))
    }

    async fn user_token(
        app: &axum::Router,
        state: &AppState,
        name: &str,
        admin: bool,
    ) -> (Uuid, String) {
        let user = users::create(
            state.db().pool(),
            None,
            &NewUser {
                username: name.to_owned(),
                first_name: "Test".to_owned(),
                last_name: "Person".to_owned(),
                email: Some(format!("{name}@example.com")),
                is_admin: admin,
                password_hash: Some(hash("correct horse battery").expect("hash")),
                must_change: false,
            },
        )
        .await
        .expect("user");
        let (status, cookie) = call(
            app,
            Method::POST,
            LOGIN_PATH,
            Some(json!({"username": name, "password": "correct horse battery"})),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{cookie}");
        let pair = cookie.split(';').next().expect("pair");
        (user.id, pair.split_once('=').expect("value").1.to_owned())
    }

    /// A project with one subnet at `172.16.<octet>.0/24` (VPC rows included).
    async fn used_subnet(
        pool: &sqlx::PgPool,
        project: &str,
        subnet: &str,
        octet: u8,
        member: Option<Uuid>,
    ) {
        let pid = Uuid::now_v7();
        sqlx::query("insert into projects (id, name) values ($1, $2)")
            .bind(pid)
            .bind(project)
            .execute(pool)
            .await
            .expect("project");
        if let Some(u) = member {
            sqlx::query(
                "insert into project_members (project_id, user_id, role) values ($1, $2, 'owner')",
            )
            .bind(pid)
            .bind(u)
            .execute(pool)
            .await
            .expect("member");
        }
        let vpc = Uuid::now_v7();
        let sub = Uuid::now_v7();
        for (id, kind, name) in [(vpc, "vpc", "vpc-1"), (sub, "subnet", subnet)] {
            sqlx::query(
                "insert into resources (id, project_id, kind, name) values ($1, $2, $3, $4)",
            )
            .bind(id)
            .bind(pid)
            .bind(kind)
            .bind(name)
            .execute(pool)
            .await
            .expect("resource");
        }
        sqlx::query("insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', $2, $3)")
            .bind(vpc)
            .bind(1000 + i32::from(octet))
            .bind(format!("nxz{octet:05}"))
            .execute(pool)
            .await
            .expect("vpc");
        sqlx::query(
            "insert into subnets (id, vpc_id, cidr, vni, vnet_id) values ($1, $2, $3::cidr, $4, $5)",
        )
        .bind(sub)
        .bind(vpc)
        .bind(format!("172.16.{octet}.0/24"))
        .bind(i32::from(octet))
        .bind(format!("nxs{octet:05}"))
        .execute(pool)
        .await
        .expect("subnet");
    }

    #[tokio::test]
    async fn requires_a_session() {
        let Some((app, _state, _db)) = start().await else {
            return;
        };
        let (status, _) = call(&app, Method::GET, "/api/address-map", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn bad_or_foreign_range_is_a_400() {
        let Some((app, state, _db)) = start().await else {
            return;
        };
        let (_, token) = user_token(&app, &state, "ann", false).await;
        for range in ["nonsense", "172.16.4.0/24", "10.0.0.0/16"] {
            let path = format!("/api/address-map?range={}", range.replace('/', "%2F"));
            let (status, body) = call(&app, Method::GET, &path, None, Some(&token)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{range}: {body}");
        }
    }

    #[tokio::test]
    async fn maps_reserved_free_and_used_and_hides_foreign_names() {
        let Some((app, state, _db)) = start().await else {
            return;
        };
        let (ann, ann_token) = user_token(&app, &state, "ann", false).await;
        let (_, admin_token) = user_token(&app, &state, "root", true).await;
        let pool = state.db().pool();
        used_subnet(pool, "mine", "web", 5, Some(ann)).await;
        used_subnet(pool, "theirs", "secret", 6, None).await;

        let fetch = |token: String| {
            let app = app.clone();
            async move {
                let (status, body) =
                    call(&app, Method::GET, "/api/address-map", None, Some(&token)).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                serde_json::from_str::<Value>(&body).expect("json")
            }
        };

        let map = fetch(ann_token).await;
        let rows = map.as_array().expect("array");
        assert_eq!(rows.len(), 256);
        assert_eq!(rows[0]["state"]["state"], "Reserved");
        assert_eq!(rows[3]["state"]["state"], "Reserved");
        assert_eq!(rows[4]["state"]["state"], "Free");
        assert_eq!(rows[5]["state"]["detail"]["project"], "mine");
        assert_eq!(rows[5]["state"]["detail"]["subnet"], "web");
        // Another project's /24 is shown as used, without names.
        assert_eq!(rows[6]["state"]["state"], "Used");
        let text = rows[6].to_string();
        assert!(
            !text.contains("theirs") && !text.contains("secret"),
            "{text}"
        );

        // An administrator sees everything.
        let map = fetch(admin_token).await;
        assert_eq!(map[6]["state"]["detail"]["project"], "theirs");
        assert_eq!(map[6]["state"]["detail"]["subnet"], "secret");
    }
}
