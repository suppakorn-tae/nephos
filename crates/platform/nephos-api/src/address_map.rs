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
    #[serde(default = "default_range")]
    pub range: String,
}

fn default_range() -> String {
    "172.16.0.0/16".to_owned()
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
    /// Allocated to a subnet.
    Used {
        /// The project that owns the subnet.
        project: String,
        /// The subnet's name.
        subnet: String,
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
        (status = 400, description = "The range is not a /16 network", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
    )
)]
pub async fn address_map(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<AddressMapQuery>,
) -> Result<Json<Vec<AddressMapEntry>>, Error> {
    let _ = caller; // any signed-in caller may read the address map
    let pool = state.db().pool();
    let range: ipnet::Ipv4Net = query
        .range
        .parse()
        .map_err(|_| Error::BadRequest("the range must be a CIDR such as 172.16.0.0/16"))?;
    if range.prefix_len() != 16 || range.network() != range.addr() {
        return Err(Error::BadRequest(
            "the range must be a /16 network such as 172.16.0.0/16",
        ));
    }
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
                        AddressMapState::Used { project, subnet }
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
