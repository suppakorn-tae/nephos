//! Response and request bodies of the resource and operation routes.

use super::*;

/// A registered resource kind, for the dashboard's service list (ARC-11).
#[derive(Debug, Serialize, FromRow, ToSchema)]
pub struct KindView {
    /// The kind, e.g. `vm`; also the path segment of its routes.
    pub kind: String,
    /// The service it belongs to: `Compute`, `Networking`, `Storage`.
    pub service: String,
    /// The name shown in the dashboard, e.g. `Virtual Machines`.
    pub display_name: String,
    /// Whether users can create it through the API; `false` when the server
    /// has no spec writer for the kind yet.
    #[sqlx(skip)]
    pub writable: bool,
}

/// One resource as a list row.
#[derive(Debug, Serialize, FromRow, ToSchema)]
pub struct ResourceView {
    /// Permanent id (UUIDv7).
    pub id: Uuid,
    /// The project that owns it.
    pub project_id: Uuid,
    /// The kind, e.g. `vm`.
    pub kind: String,
    /// Name, unique per project and kind. Renaming never touches Proxmox.
    pub name: String,
    /// The owning resource, if any.
    pub parent_id: Option<Uuid>,
    /// Lifecycle phase: `pending`, `provisioning`, `ready`, `updating`, `error`, `deleting`.
    pub phase: String,
    /// Bumped on every spec change.
    pub generation: i64,
    /// The generation the reconciler has applied.
    pub observed_generation: i64,
    /// What failed, in user words.
    pub error_reason: Option<String>,
    /// What to do next.
    pub error_hint: Option<String>,
    /// Who created it.
    pub created_by: Option<Uuid>,
    /// Creation time, UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Last change, UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// When deletion was requested.
    #[serde(with = "time::serde::rfc3339::option")]
    pub deleting_at: Option<OffsetDateTime>,
}

/// One observed condition of a resource.
#[derive(Debug, Serialize, FromRow, ToSchema)]
pub struct ConditionView {
    /// The condition type, e.g. `Ready`.
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub kind: String,
    /// `true`, `false` or `unknown`.
    pub status: String,
    /// A short machine-friendly reason.
    pub reason: Option<String>,
    /// A sentence for people.
    pub message: Option<String>,
    /// The generation it was observed at.
    pub observed_generation: i64,
    /// When the status last changed, UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub last_transition_at: OffsetDateTime,
}

/// One resource with its spec and conditions.
#[derive(Debug, Serialize, ToSchema)]
pub struct ResourceDetail {
    /// The resource's own fields.
    #[serde(flatten)]
    pub resource: ResourceView,
    /// What the user asked for; the shape depends on the kind.
    pub spec: Option<Value>,
    /// What the reconciler observed.
    pub conditions: Vec<ConditionView>,
    /// The newest operation of this resource (running or finished), if any.
    pub current_operation_id: Option<Uuid>,
    /// Virtual Machines only: the newest tested build of the machine's image,
    /// which a rebuild would reinstall the OS disk from; `null` when none
    /// qualifies, for an adopted Virtual Machine and for other kinds.
    pub rebuild: Option<crate::resources::vm::rebuild::RebuildTargetView>,
    /// Virtual Machines only: whether a rebuild was requested and is not done yet.
    pub rebuild_pending: bool,
}

/// Body of `POST` and `PATCH` on a resource.
#[derive(Debug, Deserialize, ToSchema)]
pub struct WriteResourceRequest {
    /// The name. On create an empty or missing name is generated; on update
    /// it renames the resource without touching Proxmox (PRJ-05).
    #[serde(default)]
    pub name: Option<String>,
    /// The kind-specific spec. Required on create; on update a change bumps
    /// the generation and starts an operation.
    #[serde(default)]
    #[schema(schema_with = resource_write_spec_schema)]
    pub spec: Option<Value>,
    /// The owning resource, on create.
    #[serde(default)]
    pub parent_id: Option<Uuid>,
}

fn resource_write_spec_schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
    use utoipa::openapi::Ref;
    use utoipa::openapi::schema::{
        AdditionalProperties, ArrayBuilder, ObjectBuilder, SchemaType, Type,
    };

    ObjectBuilder::new()
        .schema_type(SchemaType::from_iter([Type::Object, Type::Null]))
        .description(Some(concat!(
            "The kind-specific spec. Required on create. ",
            "Changing it on update bumps the generation and starts an operation.",
        )))
        .property(
            "addons",
            ArrayBuilder::new()
                .items(Ref::from_schema_name("VmAddonSelection"))
                .description(Some(
                    concat!(
                        "Add-ons for project Virtual Machine creation. Select dependencies explicitly. ",
                        "Omit the list or send an empty list to create without add-ons.",
                    ),
                )),
        )
        .additional_properties(Some(AdditionalProperties::FreeForm(true)))
        .into()
}

/// The answer to a write: the operation to watch (VM-03).
#[derive(Debug, Serialize, ToSchema)]
pub struct Accepted {
    /// The resource the write changed.
    pub resource_id: Uuid,
    /// The operation applying the change; `null` for a rename, which has
    /// nothing to apply.
    pub operation_id: Option<Uuid>,
}

/// One step of an operation (UX-02).
#[derive(Debug, Serialize, FromRow, ToSchema)]
pub struct StepView {
    /// Position in the operation, from 0.
    pub seq: i16,
    /// Step name, e.g. `clone`.
    pub name: String,
    /// When it started, UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    /// When it finished, UTC; `null` while it runs.
    #[serde(with = "time::serde::rfc3339::option")]
    pub finished_at: Option<OffsetDateTime>,
    /// `ok`, `failed` or `skipped`; `null` while it runs.
    pub outcome: Option<String>,
    /// What a `wait` step waits for, in the provider's words; `null` for other steps.
    pub reason: Option<String>,
}

/// An operation with its steps.
#[derive(Debug, Serialize, ToSchema)]
pub struct OperationView {
    /// The operation id.
    pub id: Uuid,
    /// The project, `null` for an admin action.
    pub project_id: Option<Uuid>,
    /// The resource, `null` once it is gone.
    pub resource_id: Option<Uuid>,
    /// The resource's kind at the time.
    pub resource_kind: String,
    /// The resource's name at the time.
    pub resource_name: String,
    /// `create`, `update`, `delete`, ...
    pub action: String,
    /// `queued`, `running`, `waiting`, `succeeded`, `failed` or `cancelled`.
    pub status: String,
    /// The generation the operation applies.
    pub target_generation: Option<i64>,
    /// What failed, in user words.
    pub error_message: Option<String>,
    /// What to do next.
    pub error_hint: Option<String>,
    /// Queued at, UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Finished at, UTC.
    #[serde(with = "time::serde::rfc3339::option")]
    pub finished_at: Option<OffsetDateTime>,
    /// Typical provisioning time in seconds, when enough similar creates have finished.
    pub typical_seconds: Option<f64>,
    /// The steps recorded so far, in order.
    pub steps: Vec<StepView>,
}
