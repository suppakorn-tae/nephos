//! Exercises administrator authorization and idempotent copy admission.

use super::*;

#[tokio::test]
async fn only_admin_can_queue_a_catalog_copy() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (owner, owner_token) = signed_in(&server, "copy-owner", false).await;
    let (viewer, viewer_token) = signed_in(&server, "copy-viewer", false).await;
    let (_, reader_token) = signed_in(&server, "catalog-reader", false).await;
    let (_, admin_token) = signed_in(&server, "copy-admin", true).await;
    let pool = server.pool();
    let project = nephos_store::projects::create_project(pool, "images", None, owner.id, None)
        .await
        .unwrap();
    nephos_store::projects::add_member(pool, project.id, viewer.id, "viewer", owner.id)
        .await
        .unwrap();
    let source: Uuid = sqlx::query_scalar(
        "with r as (insert into image_releases (project_id, distro, release, display_name)
                    values ($1, 'custom', 'original', 'Original') returning id),
              v as (insert into vmids (vmid, purpose) values (11500, 'template') returning vmid)
         insert into image_builds (release_id, serial, reason, test_result, template_vmid)
         select r.id, '1', 'saved_vm', 'basic', v.vmid from r, v returning id",
    )
    .bind(project.id)
    .fetch_one(pool)
    .await
    .unwrap();
    let path = format!(
        "/api/projects/{}/images/builds/{source}/copy-to-catalog",
        project.id
    );
    let copy = |token| post_json(&server, &path, json!({"name": "shared-image"}), token);
    assert_eq!(copy(None).await.status, StatusCode::UNAUTHORIZED);
    for token in [&owner_token, &viewer_token] {
        let denied = copy(Some(token)).await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN);
        assert_eq!(
            denied.json(),
            json!({"error": "only an administrator can do this"})
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from jobs")
            .fetch_one(pool)
            .await
            .unwrap(),
        0
    );

    let (first, retry) = tokio::join!(copy(Some(&admin_token)), copy(Some(&admin_token)));
    assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.text);
    assert_eq!(retry.status, StatusCode::ACCEPTED, "{}", retry.text);
    let image = first.json();
    assert_eq!(retry.json(), image);
    assert_eq!(image["test_result"], "pending");
    let build_id: Uuid = image["build_id"].as_str().unwrap().parse().unwrap();
    let jobs: Vec<String> = sqlx::query_scalar("select dedupe_key from jobs")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(jobs, [format!("image_import:{build_id}")]);

    let (serial, provenance): (String, String) =
        sqlx::query_as("select serial, catalog_copy->>'source' from image_builds where id = $1")
            .bind(build_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(serial, image["id"].as_str().unwrap());
    assert_ne!(serial, source.to_string());
    assert_eq!(provenance, source.to_string());

    let catalogs = || get_json(&server, "/api/images/families", Some(&reader_token));
    let builds = || get_json(&server, "/api/images/builds", Some(&reader_token));
    assert_eq!(catalogs().await.json(), json!([]));
    assert_eq!(builds().await.json(), json!([]));
    // Use the old serial to exercise rows admitted before the privacy fix.
    for outcome in ["failed", "basic"] {
        sqlx::query(
            "update image_builds set test_result = $2::test_result, serial = $3 where id = $1",
        )
        .bind(build_id)
        .bind(outcome)
        .bind(source.to_string())
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(builds().await.json(), json!([]));
    }
    // The provider test exercises the worker's atomic publication; check that
    // a published standalone family and build are visible to catalog readers.
    sqlx::query("update image_releases set offered = true where project_id is null")
        .execute(pool)
        .await
        .unwrap();
    let visible = catalogs().await.json();
    assert_eq!(visible[0]["id"], image["id"]);
    assert_eq!(visible[0]["display_name"], "shared-image");
    assert!(visible[0].get("source_id").is_none());
    let visible = builds().await.json();
    assert_eq!(visible.as_array().unwrap().len(), 1);
    assert_eq!(visible[0]["id"], image["build_id"]);
    assert_eq!(visible[0]["serial"], serial);
    assert!(!visible.to_string().contains(&source.to_string()));
}
