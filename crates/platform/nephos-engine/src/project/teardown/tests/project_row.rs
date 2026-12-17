//! Tests of the finalize job's last step: the `projects` row goes with the teardown, its name is free again.

use super::*;

/// What the providers leave behind once every resource is deleted. A subnet's
/// foreign key to its VPC blocks the VPC row, so the subnet goes first.
async fn tear_down_resources(pool: &PgPool, project: Uuid, subnet: Uuid) {
    sqlx::query("delete from resources where id = $1")
        .bind(subnet)
        .execute(pool)
        .await
        .expect("delete subnet");
    sqlx::query("delete from resources where project_id = $1")
        .bind(project)
        .execute(pool)
        .await
        .expect("delete the rest");
}

/// The project's `delete` operations; their resource ids are null once the rows are gone.
async fn delete_operation_count(pool: &PgPool, project: Uuid) -> i64 {
    sqlx::query_scalar(
        "select count(*) from operations where project_id = $1 and action = 'delete'",
    )
    .bind(project)
    .fetch_one(pool)
    .await
    .expect("count operations")
}

async fn project_exists(pool: &PgPool, project: Uuid) -> bool {
    sqlx::query_scalar("select exists (select 1 from projects where id = $1)")
        .bind(project)
        .fetch_one(pool)
        .await
        .expect("read project")
}

#[tokio::test]
async fn finalize_deletes_the_project_row_and_frees_the_name() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let actor = insert_user(pool).await;
    let (project, _, subnet, _) = project_with_resources(pool, "teardown-name-reuse").await;
    sqlx::query("insert into project_members (project_id, user_id, role) values ($1, $2, 'owner')")
        .bind(project)
        .bind(actor)
        .execute(pool)
        .await
        .expect("add member");
    request_delete(pool, project, actor).await.expect("request");
    sqlx::query(
        "insert into audit_log (actor_kind, actor_name, project_id, action, outcome)
         values ('user', 'owner', $1, 'project.delete', 'ok')",
    )
    .bind(project)
    .execute(pool)
    .await
    .expect("audit the delete");
    let operations = delete_operation_count(pool, project).await;
    assert!(operations > 0);
    tear_down_resources(pool, project, subnet).await;

    assert_eq!(
        finalize(pool, project).await.expect("finalize"),
        Finalized::Done
    );
    assert!(!project_exists(pool, project).await, "the row is gone");
    let members: i64 = sqlx::query_scalar("select count(*) from project_members")
        .fetch_one(pool)
        .await
        .expect("count members");
    assert_eq!(members, 0, "memberships go with the project");

    // History keeps the project id as plain data.
    assert_eq!(delete_operation_count(pool, project).await, operations);
    let audited: i64 = sqlx::query_scalar("select count(*) from audit_log where project_id = $1")
        .bind(project)
        .fetch_one(pool)
        .await
        .expect("count audit rows");
    assert_eq!(audited, 1);

    // The name is free: a new project takes it.
    let again = insert_project(pool, "teardown-name-reuse").await;
    assert_ne!(again, project);

    // Twice is the same, and the new project of that name is left alone.
    assert_eq!(
        finalize(pool, project).await.expect("again"),
        Finalized::Done
    );
    assert_eq!(
        finalize(pool, again).await.expect("live project"),
        Finalized::Done
    );
    assert!(project_exists(pool, again).await);
}

#[tokio::test]
async fn finalize_keeps_the_row_while_teardown_waits() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let actor = insert_user(pool).await;
    let (project, ..) = project_with_resources(pool, "teardown-keeps-row").await;
    request_delete(pool, project, actor).await.expect("request");

    assert_eq!(
        finalize(pool, project).await.expect("finalize"),
        Finalized::Waiting
    );
    let deleting: Option<bool> =
        sqlx::query_scalar("select deleting_at is not null from projects where id = $1")
            .bind(project)
            .fetch_optional(pool)
            .await
            .expect("read project");
    assert_eq!(deleting, Some(true), "the row stays, still deleting");
    let taken = sqlx::query("insert into projects (name) values ('teardown-keeps-row')")
        .execute(pool)
        .await;
    assert!(taken.is_err(), "the name is taken until the row is gone");
}

#[tokio::test]
async fn finalize_waits_when_a_foreign_key_still_blocks_the_project() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project = insert_project(pool, "teardown-blocked").await;
    sqlx::raw_sql(
        "create table project_blocker (
             project_id uuid not null references projects(id) on delete restrict
         )",
    )
    .execute(pool)
    .await
    .expect("add a blocking foreign key");
    sqlx::query("insert into project_blocker (project_id) values ($1)")
        .bind(project)
        .execute(pool)
        .await
        .expect("reference the project");
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project)
        .execute(pool)
        .await
        .expect("mark deleting");

    for _ in 0..2 {
        assert_eq!(
            finalize(pool, project).await.expect("blocked"),
            Finalized::Waiting
        );
        assert!(project_exists(pool, project).await, "fail closed: kept");
    }

    sqlx::query("delete from project_blocker")
        .execute(pool)
        .await
        .expect("drop the reference");
    assert_eq!(
        finalize(pool, project).await.expect("unblocked"),
        Finalized::Done
    );
    assert!(!project_exists(pool, project).await);
}
