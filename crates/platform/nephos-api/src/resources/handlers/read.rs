//! Read routes: the kind list, a project's resources of one kind, and one resource.

use super::*;

/// `GET /api/kinds` the registered kinds, for the dashboard's service list (ARC-11).
#[utoipa::path(
    get,
    path = "/api/kinds",
    tag = "resources",
    responses(
        (status = 200, description = "The kinds users can list and create", body = Vec<KindView>),
        (status = 401, description = "Not signed in", body = ErrorView),
    )
)]
pub async fn list_kinds(
    State(state): State<AppState>,
    _caller: Caller,
) -> ApiResult<Json<Vec<KindView>>> {
    let mut kinds: Vec<KindView> = sqlx::query_as(
        "select kind, service, display_name from resource_kinds \
         where enabled and not owned_only order by service, display_name",
    )
    .fetch_all(state.db().pool())
    .await?;
    for k in &mut kinds {
        k.writable = state.kind_specs().get(&k.kind).is_some();
    }
    Ok(Json(kinds))
}

/// `GET /api/projects/{id}/{kind}` the project's resources of one kind.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/{kind}",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("kind" = String, Path, description = "The resource kind, e.g. vm"),
    ),
    responses(
        (status = 200, description = "The resources", body = Vec<ResourceView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member, or unknown kind", body = ErrorView),
    )
)]
pub async fn list_resources(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, kind)): Path<(Uuid, String)>,
) -> ApiResult<Json<Vec<ResourceView>>> {
    let pool = state.db().pool();
    project_member(pool, &caller, project).await?;
    require_kind(pool, &kind).await?;
    let rows = sqlx::query_as(concat!(
        "select ",
        cols!(),
        " from resources where project_id = $1 and kind = $2 \
         order by created_at, id"
    ))
    .bind(project)
    .bind(&kind)
    .fetch_all(pool)
    .await?;
    Ok(Json(rows))
}

/// `GET /api/projects/{id}/{kind}/{resource_id}` one resource with spec and conditions.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/{kind}/{resource_id}",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("kind" = String, Path, description = "The resource kind, e.g. vm"),
        ("resource_id" = Uuid, Path, description = "The resource's id"),
    ),
    responses(
        (status = 200, description = "The resource", body = ResourceDetail),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member, unknown kind or resource", body = ErrorView),
    )
)]
pub async fn get_resource(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, kind, id)): Path<(Uuid, String, Uuid)>,
) -> ApiResult<Json<ResourceDetail>> {
    let pool = state.db().pool();
    project_member(pool, &caller, project).await?;
    require_kind(pool, &kind).await?;
    let resource = load_resource(pool, project, &kind, id).await?;
    let spec = match state.kind_specs().get(&kind) {
        Some(store) => store.read(pool, id).await?,
        None => None,
    };
    let conditions = sqlx::query_as(
        "select type, status::text as status, reason, message, observed_generation, \
         last_transition_at from resource_conditions where resource_id = $1 order by type",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    // The newest operation drives the detail page's steps after a refresh (#182).
    let current_operation_id: Option<Uuid> = sqlx::query_scalar(
        "select id from operations where resource_id = $1 order by created_at desc limit 1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let rebuild = match kind.as_str() {
        "vm" => crate::resources::vm::rebuild::detail_info(pool, id).await?,
        _ => Default::default(),
    };
    Ok(Json(ResourceDetail {
        resource,
        spec,
        conditions,
        current_operation_id,
        rebuild: rebuild.target,
        rebuild_pending: rebuild.pending,
    }))
}
