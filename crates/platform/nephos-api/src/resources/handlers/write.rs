//! Write routes: create, update and delete a resource.

use super::*;

/// `POST /api/projects/{id}/{kind}` create a resource; answers `202` with the operation.
#[utoipa::path(
    post,
    path = "/api/projects/{id}/{kind}",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("kind" = String, Path, description = "The resource kind, e.g. vm"),
    ),
    request_body = WriteResourceRequest,
    responses(
        (status = 202, description = "Accepted; watch the operation", body = Accepted),
        (status = 400, description = "The request cannot be used", body = ErrorView),
        (status = 403, description = "Viewers cannot create, or the role may not set a field (`pinned_host_id` is admin-only)", body = ErrorView),
        (status = 404, description = "Not a member, or unknown kind", body = ErrorView),
        (status = 409, description = "The name is taken, or the project is being deleted", body = ErrorView),
        (status = 422, description = "The spec is refused. Invalid add-on selections include unknown or disabled IDs, unavailable versions, missing dependencies, dependency cycles and selections whose rendered vendor data exceeds 128 KiB.", body = ErrorView),
        (status = 501, description = "The server cannot create this kind yet", body = ErrorView),
    )
)]
pub async fn create_resource(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, kind)): Path<(Uuid, String)>,
    Json(body): Json<WriteResourceRequest>,
) -> ApiResult<(StatusCode, Json<Accepted>)> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    require_kind(pool, &kind).await?;
    let store = store_for(&state, &kind)?;
    let mut spec = body
        .spec
        .ok_or(Error::BadRequest("a spec is required to create a resource"))?;
    let add_tailscale = kind == "vm" && take_tailscale_opt_in(&mut spec)?;
    let id = Uuid::now_v7();
    let name = match body.name.filter(|n| !n.is_empty()) {
        Some(name) => name,
        None => format!("{kind}-{}", &id.simple().to_string()[20..]),
    };
    if !is_valid_name(&name) {
        return Err(ApiError::Name(
            StatusCode::BAD_REQUEST,
            "a name is 1-63 characters: lower-case letters, digits and dashes, not starting or ending with a dash",
        ));
    }
    store.authorize(&member, &spec)?;
    store.validate(pool, project, &spec, None).await?;
    let spec = store.prepare(pool, &member, spec).await?;

    let mut tx = pool.begin().await?;
    nephos_store::projects::lock_for_resource_write(&mut tx, project)
        .await
        .map_err(Error::from)?;
    if let Some(parent) = body.parent_id {
        // The owner must be live and in this project: children are deleted
        // with their parent (ARC-08), so a foreign parent would cross projects.
        let ok: Option<(Uuid,)> = sqlx::query_as(
            "select id from resources where id = $1 and project_id = $2 \
             and deleting_at is null for share",
        )
        .bind(parent)
        .bind(project)
        .fetch_optional(&mut *tx)
        .await?;
        if ok.is_none() {
            return Err(ApiError::Name(
                StatusCode::UNPROCESSABLE_ENTITY,
                "the parent does not exist in this project or is being deleted",
            ));
        }
    }
    let resource: ResourceView = sqlx::query_as(concat!(
        "insert into resources (id, project_id, kind, name, parent_id, created_by) \
         values ($1, $2, $3, $4, $5, $6) returning ",
        cols!(),
        ""
    ))
    .bind(id)
    .bind(project)
    .bind(&kind)
    .bind(&name)
    .bind(body.parent_id)
    .bind(caller.id())
    .fetch_one(&mut *tx)
    .await
    .map_err(name_error)?;
    store.insert(&mut tx, id, &spec).await?;
    if kind == "vm"
        && spec["addons"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    {
        crate::resources::vm::pin_and_validate_vendor_data(&mut tx, id, add_tailscale).await?;
    }
    let operation_id = insert_operation(&mut tx, &member, &resource, "create", 1).await?;
    enqueue_reconcile(&mut tx, id, operation_id).await?;
    if add_tailscale {
        create_machine_node(&state, &mut tx, &member, id).await?;
    }
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted {
            resource_id: id,
            operation_id: Some(operation_id),
        }),
    ))
}

fn take_tailscale_opt_in(spec: &mut Value) -> ApiResult<bool> {
    match spec
        .as_object_mut()
        .and_then(|spec| spec.remove("tailscale"))
    {
        None | Some(Value::Bool(false)) => Ok(false),
        Some(Value::Bool(true)) => Ok(true),
        _ => Err(Error::BadRequest("tailscale must be a boolean").into()),
    }
}

async fn create_machine_node(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    member: &ProjectMember,
    vm: Uuid,
) -> ApiResult<()> {
    let store = store_for(state, "tsnode")?;
    let node = Uuid::now_v7();
    let resource: ResourceView = sqlx::query_as(concat!(
        "insert into resources (id, project_id, kind, name, parent_id, created_by)
         values ($1, $2, 'tsnode', $3, $4, $5) returning ",
        cols!()
    ))
    .bind(node)
    .bind(member.project_id)
    .bind(format!("nephos-{}", vm.simple()))
    .bind(vm)
    .bind(member.caller.id())
    .fetch_one(&mut *conn)
    .await
    .map_err(name_error)?;
    store
        .insert(
            conn,
            node,
            &serde_json::json!({"node_type": "machine", "vm_id": vm}),
        )
        .await?;
    let operation = insert_operation(conn, member, &resource, "create", 1).await?;
    enqueue_reconcile(conn, node, operation).await
}

/// `PATCH /api/projects/{id}/{kind}/{resource_id}` rename and/or change the spec.
///
/// A rename answers `200` and never touches Proxmox (PRJ-05). A spec change
/// bumps the generation, creates an operation and answers `202`.
#[utoipa::path(
    patch,
    path = "/api/projects/{id}/{kind}/{resource_id}",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("kind" = String, Path, description = "The resource kind, e.g. vm"),
        ("resource_id" = Uuid, Path, description = "The resource's id"),
    ),
    request_body = WriteResourceRequest,
    responses(
        (status = 200, description = "Renamed; nothing to apply", body = Accepted),
        (status = 202, description = "Accepted; watch the operation", body = Accepted),
        (status = 400, description = "The request cannot be used", body = ErrorView),
        (status = 403, description = "Viewers cannot change", body = ErrorView),
        (status = 404, description = "Not a member, unknown kind or resource", body = ErrorView),
        (status = 409, description = "The name is taken, or the project or resource is being deleted", body = ErrorView),
        (status = 422, description = "The spec is refused", body = ErrorView),
        (status = 501, description = "The server cannot change this kind yet", body = ErrorView),
    )
)]
pub async fn update_resource(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, kind, id)): Path<(Uuid, String, Uuid)>,
    Json(body): Json<WriteResourceRequest>,
) -> ApiResult<(StatusCode, Json<Accepted>)> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    require_kind(pool, &kind).await?;
    if body.name.is_none() && body.spec.is_none() {
        return Err(Error::BadRequest("give a name, a spec or both").into());
    }
    load_resource(pool, project, &kind, id).await?;
    if let Some(name) = &body.name
        && !is_valid_name(name)
    {
        return Err(ApiError::Name(
            StatusCode::BAD_REQUEST,
            "a name is 1-63 characters: lower-case letters, digits and dashes, not starting or ending with a dash",
        ));
    }
    let store = match &body.spec {
        Some(_) => Some(store_for(&state, &kind)?),
        None => None,
    };
    if let (Some(store), Some(spec)) = (store, &body.spec) {
        let old = store.read(pool, id).await?;
        store.validate(pool, project, spec, old.as_ref()).await?;
    }

    let mut tx = pool.begin().await?;
    nephos_store::projects::lock_for_resource_write(&mut tx, project)
        .await
        .map_err(Error::from)?;
    let current = lock_resource(&mut tx, project, &kind, id).await?;
    if current.deleting_at.is_some() {
        return Err(Error::Conflict("the resource is being deleted").into());
    }
    if kind == "vm" {
        let adoption: Option<bool> =
            sqlx::query_scalar("select status = 'confirmed' from adoptions where vm_id = $1")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        match adoption {
            Some(false) => {
                return Err(Error::Conflict("Virtual Machine adoption is unresolved").into());
            }
            Some(true) if body.spec.is_some() => {
                return Err(Error::Conflict(
                    "spec changes to adopted Virtual Machines are unavailable",
                )
                .into());
            }
            _ => {}
        }
    }
    // The name is the only column a rename changes: no generation bump, no job.
    sqlx::query("update resources set name = coalesce($2, name), updated_at = now() where id = $1")
        .bind(id)
        .bind(&body.name)
        .execute(&mut *tx)
        .await
        .map_err(name_error)?;
    let mut operation_id = None;
    if let (Some(store), Some(spec)) = (store, &body.spec) {
        store.update(&mut tx, id, spec).await?;
        let resource: ResourceView = sqlx::query_as(concat!(
            "update resources set generation = generation + 1, \
             phase = case when phase = 'pending' then phase else 'updating' end \
             where id = $1 returning ",
            cols!(),
            ""
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let op =
            insert_operation(&mut tx, &member, &resource, "update", resource.generation).await?;
        enqueue_reconcile(&mut tx, id, op).await?;
        operation_id = Some(op);
    }
    tx.commit().await?;
    let status = if operation_id.is_some() {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        Json(Accepted {
            resource_id: id,
            operation_id,
        }),
    ))
}

/// `DELETE /api/projects/{id}/{kind}/{resource_id}` request deletion; answers `202`.
///
/// The engine deletes owned children first (ARC-08). Asking twice returns
/// the first delete operation.
/// A security group delete returns `409` while references remain or when
/// the live reference scan is unavailable. The error message distinguishes
/// the two cases.
#[utoipa::path(
    delete,
    path = "/api/projects/{id}/{kind}/{resource_id}",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("kind" = String, Path, description = "The resource kind, e.g. vm"),
        ("resource_id" = Uuid, Path, description = "The resource's id"),
    ),
    responses(
        (status = 202, description = "Accepted; watch the operation", body = Accepted),
        (status = 403, description = "Viewers cannot delete", body = ErrorView),
        (status = 404, description = "Not a member, unknown kind or resource", body = ErrorView),
        (status = 409, description = "The project is being deleted, the security group still has references, or the security group reference scan is unavailable", body = ErrorView),
    )
)]
pub async fn delete_resource(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, kind, id)): Path<(Uuid, String, Uuid)>,
) -> ApiResult<(StatusCode, Json<Accepted>)> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    require_kind(pool, &kind).await?;
    let accepted = |operation_id| {
        (
            StatusCode::ACCEPTED,
            Json(Accepted {
                resource_id: id,
                operation_id: Some(operation_id),
            }),
        )
    };
    let mut tx = pool.begin().await?;
    nephos_store::projects::lock_for_resource_write(&mut tx, project)
        .await
        .map_err(Error::from)?;
    // The row lock makes concurrent deletes take turns: the second sees
    // `deleting_at` and returns the first one's operation.
    lock_resource(&mut tx, project, &kind, id).await?;
    if kind == "secgroup"
        && sqlx::query_scalar::<_, bool>(
            "select exists (select 1 from vm_security_groups where security_group_id = $1)
                 or exists (select 1 from resource_conditions c
                            join virtual_machines vm on vm.id = c.resource_id
                            where c.type = 'FirewallRuleDeletePending'
                              and c.reason = 'vm-sg-' || $1::uuid::text)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?
    {
        return Err(
            Error::Conflict("detach the security group from all Virtual Machines first").into(),
        );
    }
    // Operator-created rules can reference the group from any managed Virtual
    // Machine without an association or removal checkpoint. Require a clean
    // scan before recording the deletion.
    if kind == "secgroup" {
        const SCAN_UNAVAILABLE: Error =
            Error::Conflict("the security group reference scan is unavailable");
        let group: Option<String> =
            sqlx::query_scalar("select pve_group from security_groups where id = $1")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let (Some(group), Some(scanner)) = (group, state.secgroup_refs_source().await) else {
            return Err(SCAN_UNAVAILABLE.into());
        };
        let vmids: Vec<i32> = sqlx::query_scalar("select vmid from virtual_machines")
            .fetch_all(&mut *tx)
            .await?;
        let vmids: Vec<u32> = vmids
            .iter()
            .filter_map(|vmid| u32::try_from(*vmid).ok())
            .collect();
        let references = scanner
            .live_references(&vmids, &group)
            .await
            .map_err(|error| {
                tracing::warn!(
                    %error,
                    "live security-group reference scan failed; refusing the delete"
                );
                SCAN_UNAVAILABLE
            })?;
        if !references.is_empty() {
            return Err(Error::Conflict(
                "detach the security group from all Virtual Machines first",
            )
            .into());
        }
    }
    let op = nephos_engine::reconcile::request_delete(&mut tx, id, Some(caller.id()))
        .await?
        .ok_or(Error::NotFound)?;
    tx.commit().await?;
    Ok(accepted(op))
}
