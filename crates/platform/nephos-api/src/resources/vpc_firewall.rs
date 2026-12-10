//! Read and replace a VPC's firewall rules (issue #372).
//!
//! `GET` and `PUT /api/projects/{id}/vpcs/{vpc_id}/firewall`. Any project
//! member (viewer and above) reads the ordered rules of both directions; a
//! member with write permission replaces both in one transaction that also
//! bumps the VPC's generation and queues a reconcile job, so the provider
//! converges within ten seconds (FW-03). Applying the rules in Proxmox is out
//! of scope; this stores the intent.

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ipnet::Ipv4Net;
use nephos_store::vpc_firewall::{self as store, Action, Protocol, Rule};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value};
use sqlx::{PgConnection, PgPool};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{self, Caller, Error, ErrorView, project_member};

/// Path of `GET|PUT /api/projects/{id}/vpcs/{vpc_id}/firewall`.
const FIREWALL_PATH: &str = "/api/projects/{id}/vpcs/{vpc_id}/firewall";

/// The policy a VPC falls back to when a direction holds no rules.
const DEFAULTS: &str = "allow inside and outbound, deny inbound";

/// A rule action, spelled lowercase like the `fw_action` enum it maps to.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ActionView {
    Accept,
    Drop,
    Reject,
}

/// A rule protocol, spelled lowercase like the `ip_protocol` enum.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ProtocolView {
    Any,
    Tcp,
    Udp,
    Icmp,
}

/// One firewall rule as the API reads and writes it. `peer` is an IPv4 CIDR
/// and `ports` a single port (`"22"`) or an inclusive range (`"8000-8100"`).
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct RuleView {
    pub action: ActionView,
    pub protocol: ProtocolView,
    pub peer: Option<String>,
    pub ports: Option<String>,
    pub comment: Option<String>,
}

/// Both directions in evaluation order, plus the policy an empty direction
/// falls back to.
#[derive(Debug, Serialize, ToSchema)]
pub struct VpcFirewallView {
    pub inbound: Vec<RuleView>,
    pub outbound: Vec<RuleView>,
    pub defaults: String,
}

/// The body of `PUT .../firewall`: both directions, replaced together. The
/// handler parses the JSON itself so a bad rule answers `400` naming its index,
/// so this type documents the request shape for OpenAPI but is never built.
#[allow(dead_code)]
#[derive(Clone, Debug, Deserialize, ToSchema)]
pub struct ReplaceFirewallRequest {
    #[serde(default)]
    pub inbound: Vec<RuleView>,
    #[serde(default)]
    pub outbound: Vec<RuleView>,
}

/// Why a firewall request failed: an auth error, or a rule the API refuses.
#[derive(Debug)]
pub enum FirewallError {
    /// Sign-in, role, not-found and conflict, rendered by `auth::Error`.
    Auth(Error),
    /// A rule the body could not provide; the message names its index.
    BadRule(String),
}

impl From<Error> for FirewallError {
    fn from(error: Error) -> Self {
        Self::Auth(error)
    }
}

impl From<sqlx::Error> for FirewallError {
    fn from(error: sqlx::Error) -> Self {
        Self::Auth(error.into())
    }
}

impl From<store::Error> for FirewallError {
    fn from(error: store::Error) -> Self {
        match error {
            store::Error::Invalid(message) => Self::BadRule(message),
            store::Error::NotFound => Self::Auth(Error::NotFound),
            store::Error::Sql(error) => Self::Auth(error.into()),
        }
    }
}

impl IntoResponse for FirewallError {
    fn into_response(self) -> Response {
        match self {
            Self::Auth(error) => error.into_response(),
            Self::BadRule(message) => {
                (StatusCode::BAD_REQUEST, Json(ErrorView { error: message })).into_response()
            }
        }
    }
}

impl ActionView {
    fn into_store(self) -> Action {
        match self {
            Self::Accept => Action::Accept,
            Self::Drop => Action::Drop,
            Self::Reject => Action::Reject,
        }
    }
}

impl ProtocolView {
    fn into_store(self) -> Protocol {
        match self {
            Self::Any => Protocol::Any,
            Self::Tcp => Protocol::Tcp,
            Self::Udp => Protocol::Udp,
            Self::Icmp => Protocol::Icmp,
        }
    }
}

impl RuleView {
    /// The stored rule, parsing `peer` and `ports`; the error names the field.
    fn into_store(self) -> Result<Rule, String> {
        let protocol = self.protocol.into_store();
        let peer_cidr =
            match self.peer.as_deref() {
                None => None,
                Some(peer) => Some(peer.parse::<Ipv4Net>().map_err(|_| {
                    format!("`{peer}` is not a valid IPv4 CIDR such as 10.10.40.0/24")
                })?),
            };
        let port_range = match self.ports.as_deref() {
            None => None,
            Some(ports) => {
                if !matches!(protocol, Protocol::Tcp | Protocol::Udp) {
                    return Err("port ranges require TCP or UDP".into());
                }
                Some(parse_ports(ports)?)
            }
        };
        Ok(Rule {
            action: self.action.into_store(),
            protocol,
            peer_cidr,
            port_range,
            comment: self.comment,
        })
    }
}

/// Parses `"22"` or `"8000-8100"` into inclusive `u16` bounds.
fn parse_ports(ports: &str) -> Result<(u16, u16), String> {
    let (start, end) = match ports.split_once('-') {
        Some((start, end)) => (start, end),
        None => (ports, ports),
    };
    let bad = || format!("`{ports}` is not a port (22) or a range (8000-8100)");
    let start = start.parse::<u16>().map_err(|_| bad())?;
    let end = end.parse::<u16>().map_err(|_| bad())?;
    if start == 0 || start > end {
        return Err("port range must be ascending and use ports 1 to 65535".into());
    }
    Ok((start, end))
}

/// The API view of a stored firewall.
fn to_view(firewall: &store::VpcFirewall) -> VpcFirewallView {
    VpcFirewallView {
        inbound: firewall.inbound.iter().map(rule_to_view).collect(),
        outbound: firewall.outbound.iter().map(rule_to_view).collect(),
        defaults: DEFAULTS.to_owned(),
    }
}

/// One stored rule as the API view, formatting peer and ports back to strings.
fn rule_to_view(rule: &Rule) -> RuleView {
    RuleView {
        action: match rule.action {
            Action::Accept => ActionView::Accept,
            Action::Drop => ActionView::Drop,
            Action::Reject => ActionView::Reject,
        },
        protocol: match rule.protocol {
            Protocol::Any => ProtocolView::Any,
            Protocol::Tcp => ProtocolView::Tcp,
            Protocol::Udp => ProtocolView::Udp,
            Protocol::Icmp => ProtocolView::Icmp,
        },
        peer: rule.peer_cidr.map(|net| net.to_string()),
        ports: rule.port_range.map(|(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        }),
        comment: rule.comment.clone(),
    }
}

/// Parses the PUT body into both directions' stored rules, naming the index of
/// the first rule the API refuses.
fn parse_firewall(body: &Value) -> Result<(Vec<Rule>, Vec<Rule>), FirewallError> {
    let object = body
        .as_object()
        .ok_or_else(|| bad_rule("the body must be a JSON object"))?;
    let inbound = parse_direction(object, "inbound")?;
    let outbound = parse_direction(object, "outbound")?;
    Ok((inbound, outbound))
}

fn parse_direction(
    object: &serde_json::Map<String, Value>,
    direction: &str,
) -> Result<Vec<Rule>, FirewallError> {
    match object.get(direction) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut rules = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let rule = parse_rule(item)
                    .map_err(|reason| bad_rule(format!("{direction} rule {index}: {reason}")))?;
                rules.push(rule);
            }
            Ok(rules)
        }
        Some(_) => Err(bad_rule(format!("`{direction}` must be an array of rules"))),
    }
}

fn parse_rule(value: &Value) -> Result<Rule, String> {
    let view: RuleView = from_value(value.clone()).map_err(|error| error.to_string())?;
    view.into_store()
}

fn bad_rule(reason: impl Into<String>) -> FirewallError {
    FirewallError::BadRule(reason.into())
}

/// `404` unless `vpc_id` is a live VPC of `project`; a read takes no lock.
async fn vpc_in_project(pool: &PgPool, project: Uuid, vpc_id: Uuid) -> Result<(), FirewallError> {
    let found = sqlx::query_scalar::<_, Uuid>(
        "select id from resources where id = $1 and project_id = $2 and kind = 'vpc' \
         and deleting_at is null",
    )
    .bind(vpc_id)
    .bind(project)
    .fetch_optional(pool)
    .await?;
    if found.is_none() {
        return Err(Error::NotFound.into());
    }
    Ok(())
}

/// Locks the VPC row and returns its name; `404` when it is absent, belongs to
/// another project, or is deleting.
async fn lock_vpc_in_project(
    conn: &mut PgConnection,
    project: Uuid,
    vpc_id: Uuid,
) -> Result<String, FirewallError> {
    let name = sqlx::query_scalar::<_, String>(
        "select name from resources where id = $1 and project_id = $2 and kind = 'vpc' \
         and deleting_at is null for update",
    )
    .bind(vpc_id)
    .bind(project)
    .fetch_optional(conn)
    .await?;
    name.ok_or_else(|| Error::NotFound.into())
}

/// Read a VPC's firewall rules. Any member reads; a non-member gets `404` so
/// the project is not revealed (ACC-01).
#[utoipa::path(
    get,
    path = "/api/projects/{id}/vpcs/{vpc_id}/firewall",
    tag = "network",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vpc_id" = Uuid, Path, description = "The VPC's id"),
    ),
    responses(
        (status = 200, description = "The firewall rules of both directions", body = VpcFirewallView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member, or the VPC is not in the project", body = ErrorView),
    )
)]
pub async fn get_firewall(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vpc_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<VpcFirewallView>, FirewallError> {
    let pool = state.db().pool();
    project_member(pool, &caller, project).await?;
    vpc_in_project(pool, project, vpc_id).await?;
    let firewall = store::get(pool, vpc_id).await?;
    Ok(Json(to_view(&firewall)))
}

/// Replace both directions of a VPC firewall in one transaction, then bump the
/// generation and queue the reconcile job so the provider converges (FW-03).
#[utoipa::path(
    put,
    path = "/api/projects/{id}/vpcs/{vpc_id}/firewall",
    tag = "network",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vpc_id" = Uuid, Path, description = "The VPC's id"),
    ),
    request_body = ReplaceFirewallRequest,
    responses(
        (status = 200, description = "The firewall rules after the change", body = VpcFirewallView),
        (status = 400, description = "A rule is invalid; the message names its index", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "The caller may not write to the project", body = ErrorView),
        (status = 404, description = "Not a member, or the VPC is not in the project", body = ErrorView),
        (status = 409, description = "The project is being deleted", body = ErrorView),
    )
)]
pub async fn put_firewall(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vpc_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<Value>,
) -> Result<Json<VpcFirewallView>, FirewallError> {
    let pool = state.db().pool();
    project_member(pool, &caller, project)
        .await?
        .require_write()?;
    let (inbound, outbound) = parse_firewall(&body)?;
    let mut tx = pool.begin().await?;
    nephos_store::projects::lock_for_resource_write(&mut tx, project)
        .await
        .map_err(Error::from)?;
    let name = lock_vpc_in_project(&mut tx, project, vpc_id).await?;
    store::replace_both(&mut tx, vpc_id, &inbound, &outbound).await?;
    let generation = sqlx::query_scalar::<_, i64>(
        "update resources set generation = generation + 1, \
         phase = case when phase = 'pending' then phase else 'updating' end \
         where id = $1 returning generation",
    )
    .bind(vpc_id)
    .fetch_one(&mut *tx)
    .await?;
    let operation_id = sqlx::query_scalar::<_, Uuid>(
        "insert into operations (project_id, resource_id, resource_kind, resource_name, \
         action, actor_id, target_generation) values ($1, $2, $3, $4, $5, $6, $7) \
         returning id",
    )
    .bind(project)
    .bind(vpc_id)
    .bind("vpc")
    .bind(&name)
    .bind("update")
    .bind(caller.id())
    .bind(generation)
    .fetch_one(&mut *tx)
    .await?;
    nephos_engine::reconcile::request_reconcile(&mut tx, vpc_id, operation_id).await?;
    tx.commit().await?;
    let firewall = store::get(pool, vpc_id).await?;
    Ok(Json(to_view(&firewall)))
}

/// Builds the VPC firewall sub-router; every route needs a signed-in caller.
pub(crate) fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(FIREWALL_PATH, get(get_firewall).put(put_firewall))
        .route_layer(middleware::from_fn_with_state(state, auth::resolve_caller))
}
