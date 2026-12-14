//! Plans create-time add-ons against the VM image and local catalog cache.

use nephos_prov_addon::install::{Error, Plan, VmAddonSelection};

use super::*;

pub(super) async fn plan(
    conn: &mut PgConnection,
    image_build: Uuid,
    selections: Option<Value>,
) -> Result<Option<Plan>, SpecError> {
    let Some(selections) = selections else {
        return Ok(None);
    };
    let selections: Vec<VmAddonSelection> = serde_json::from_value(selections).map_err(|e| {
        invalid(
            format!("invalid add-on selection: {e}"),
            "send an array of {id, version?}",
        )
    })?;
    if selections.is_empty() {
        return Ok(None);
    }
    let distro: Option<String> = sqlx::query_scalar(
        "select r.distro from image_builds b join image_releases r on r.id = b.release_id
         where b.id = $1 and b.test_result = 'full'",
    )
    .bind(image_build)
    .fetch_optional(&mut *conn)
    .await?;
    let distro = distro.ok_or_else(|| {
        invalid(
            "add-ons require an image with full cloud-init support",
            "pick a Full image",
        )
    })?;
    Plan::resolve(conn, &distro, &selections)
        .await
        .map(Some)
        .map_err(refused)
}

pub(super) fn refused(error: Error) -> SpecError {
    match error {
        Error::Database(error) => SpecError::Database(error),
        other => invalid(
            other.to_string(),
            "check the selection against the add-on catalog",
        ),
    }
}
