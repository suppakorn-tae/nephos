//! Exercises add-on admission, pinned status rows and provider rendering from VM create.

use nephos_core::addon::Scripts;
use nephos_proto::ADDON_SNIPPET_MAX_BYTES;
use nephos_prov_vm::cloudinit::{
    CloudInitAddon, CloudInitInput, addon_vendor_data, addon_vendor_data_for_vm,
};

use super::*;

async fn catalog_addon(pool: &PgPool, name: &str, requires: &[&str]) -> Uuid {
    let manifest = json!({
        "name": name,
        "category": "tool",
        "version": {"static": {"versions": [
            {"version": "1.2.3", "tag": "stable", "preferred": true},
            {"version": "1.1.0", "tag": "older"}
        ]}},
        "scripts": {"debian": {
            "install": format!("echo install-{name}"),
            "verify": format!("echo verify-{name}")
        }},
        "requires": requires.iter().map(|item| json!({"addon": item})).collect::<Vec<_>>(),
    });
    sqlx::query_scalar(
        "with addon as (
            insert into addons (name, display_name, manifest, enabled, default_tag)
            values ($1, $1, $2, true, 'stable') returning id
         )
         insert into addon_versions (addon_id, tag, version)
         select id, v.tag, v.version from addon cross join
           (values ('stable', '1.2.3'), ('older', '1.1.0')) as v(tag, version)
         returning addon_id",
    )
    .bind(name)
    .bind(manifest.to_string())
    .fetch_one(pool)
    .await
    .unwrap()
}

fn cloud_init_input() -> CloudInitInput {
    CloudInitInput {
        login_user: "debian".into(),
        ssh_keys: Vec::new(),
        password_hash: None,
        hostname: "web".into(),
        nameserver: None,
        search_domain: None,
        package_upgrade: true,
        serial_console: true,
        install_tailscale: false,
    }
}

#[tokio::test]
async fn create_vm_pins_pending_addons_and_renders_dependencies_first() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_user, token) = signed_in(&server, "tae", false).await;
    let project = project(&server, &token).await;
    let pool = server.pool();
    let world = seed_vm_world(pool, project).await;
    let runtime = catalog_addon(pool, "runtime", &[]).await;
    let application = catalog_addon(pool, "application", &["runtime"]).await;
    let mut body = vm_body(&world);
    body["spec"]["addons"] = json!([{"id": application, "version": "1.1.0"}, {"id": runtime}]);
    let base = format!("/api/projects/{project}/vm");
    let reply = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.text);
    let id = uuid_of(&reply.json(), "resource_id");
    let rows: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "select addon_id, version, tag, status::text from vm_addons
         where vm_id = $1 order by install_order",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            (runtime, "1.2.3".into(), "stable".into(), "pending".into()),
            (
                application,
                "1.1.0".into(),
                "older".into(),
                "pending".into()
            ),
        ]
    );

    sqlx::query("delete from addon_versions where addon_id = any($1)")
        .bind(&[runtime, application][..])
        .execute(pool)
        .await
        .unwrap();
    let data = addon_vendor_data_for_vm(pool, id, false)
        .await
        .unwrap()
        .unwrap();
    let mut previous = 0;
    for script in [
        "install-runtime",
        "verify-runtime",
        "install-application",
        "verify-application",
    ] {
        let offset = data.find(script).unwrap();
        assert!(offset > previous, "{data}");
        previous = offset;
    }
    for version in ["1.2.3", "1.1.0"] {
        assert!(data.contains(&format!("NEPHOS_ADDON_VERSION={version}")));
    }
    let patch = patch_json(
        &server,
        &format!("{base}/{id}"),
        json!({"spec": {"addons": []}}),
        Some(&token),
    )
    .await;
    assert_eq!(
        patch.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        patch.text
    );
}

#[tokio::test]
async fn create_vm_enforces_rendered_addon_vendor_data_byte_limit() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_user, token) = signed_in(&server, "tae", false).await;
    let project = project(&server, &token).await;
    let pool = server.pool();
    let world = seed_vm_world(pool, project).await;
    let base = format!("/api/projects/{project}/vm");
    let scripts = Scripts {
        install: format!(": # {}", "é".repeat(2046)),
        verify: Some(format!(": # {}", "é".repeat(2046))),
    };
    let mut last = Scripts {
        verify: Some(format!(": # {}", "x".repeat(4092))),
        ..scripts.clone()
    };
    let addons: Vec<_> = std::iter::repeat_n(&scripts, 15)
        .chain([&last])
        .map(|scripts| CloudInitAddon {
            scripts,
            version: "1.2.3",
            run_as: "root",
        })
        .collect();
    let oversized = addon_vendor_data(&cloud_init_input(), &addons)
        .unwrap()
        .unwrap();
    assert!(oversized.len() > ADDON_SNIPPET_MAX_BYTES);
    assert!(oversized.chars().count() < ADDON_SNIPPET_MAX_BYTES);

    let mut ids = Vec::new();
    for index in 0..16 {
        let id = catalog_addon(pool, &format!("tool-{index:02}"), &[]).await;
        set_catalog_scripts(pool, id, if index == 15 { &last } else { &scripts }).await;
        ids.push(id);
    }
    let mut body = vm_body(&world);
    body["spec"]["addons"] = json!(ids.iter().map(|id| json!({"id": id})).collect::<Vec<_>>());
    let counts = || async {
        sqlx::query_as::<_, (i64, i64, i64, i64, i64, i64)>(
            "select (select count(*) from resources), (select count(*) from virtual_machines),
                    (select count(*) from vmids), (select count(*) from vm_addons),
                    (select count(*) from operations), (select count(*) from jobs)",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let before = counts().await;
    let reply = post_json(&server, &base, body.clone(), Some(&token)).await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.text
    );
    assert!(reply.text.contains("rendered add-on vendor data exceeds"));
    assert_eq!(counts().await, before);

    let verify = last.verify.as_mut().unwrap();
    verify.truncate(verify.len() - (oversized.len() - ADDON_SNIPPET_MAX_BYTES + 1));
    set_catalog_scripts(pool, ids[15], &last).await;

    body["spec"]["tailscale"] = json!(true);
    let reply = post_json(&server, &base, body.clone(), Some(&token)).await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.text
    );
    assert!(reply.text.contains("rendered add-on vendor data exceeds"));
    assert_eq!(counts().await, before);

    body["spec"]["tailscale"] = json!(false);
    let reply = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.text);
    let id = uuid_of(&reply.json(), "resource_id");
    let data = addon_vendor_data_for_vm(pool, id, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(data.len(), ADDON_SNIPPET_MAX_BYTES - 1);
}

async fn set_catalog_scripts(pool: &PgPool, addon: Uuid, scripts: &Scripts) {
    sqlx::query(
        "update addons set manifest = jsonb_set(manifest::jsonb, '{scripts,debian}', $2)::text
         where id = $1",
    )
    .bind(addon)
    .bind(sqlx::types::Json(scripts))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn create_vm_refuses_invalid_addon_selections_without_creating_resources() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_user, token) = signed_in(&server, "tae", false).await;
    let project = project(&server, &token).await;
    let pool = server.pool();
    let world = seed_vm_world(pool, project).await;
    let runtime = catalog_addon(pool, "runtime", &[]).await;
    let application = catalog_addon(pool, "application", &["runtime"]).await;
    let left = catalog_addon(pool, "left", &["right"]).await;
    let right = catalog_addon(pool, "right", &["left"]).await;
    let base = format!("/api/projects/{project}/vm");

    for (selection, reason) in [
        (json!([{"id": Uuid::now_v7()}]), "unknown add-on"),
        (
            json!([{"id": application}]),
            "requires runtime to be selected",
        ),
        (json!([{"id": left}, {"id": right}]), "dependency cycle"),
        (
            json!([{"id": runtime, "version": "2.0.0"}]),
            "no cached version matching 2.0.0",
        ),
        (json!([{"id": "unusable"}]), "invalid add-on selection"),
    ] {
        let mut body = vm_body(&world);
        body["spec"]["addons"] = selection;
        let reply = post_json(&server, &base, body, Some(&token)).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            reply.text
        );
        assert!(
            reply.json()["error"].as_str().unwrap().contains(reason),
            "{}",
            reply.text
        );
    }
    let count: i64 = sqlx::query_scalar("select count(*) from resources where kind = 'vm'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn create_vm_with_empty_or_absent_addons_has_no_vendor_data_or_status_rows() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_user, token) = signed_in(&server, "tae", false).await;
    let project = project(&server, &token).await;
    let pool = server.pool();
    let world = seed_vm_world(pool, project).await;
    let base = format!("/api/projects/{project}/vm");
    for name in ["absent", "empty"] {
        let mut body = vm_body(&world);
        body["name"] = json!(name);
        if name == "empty" {
            body["spec"]["addons"] = json!([]);
        }
        let reply = post_json(&server, &base, body, Some(&token)).await;
        assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.text);
        let id = uuid_of(&reply.json(), "resource_id");
        assert_eq!(
            addon_vendor_data_for_vm(pool, id, false).await.unwrap(),
            None
        );
    }
    let count: i64 = sqlx::query_scalar("select count(*) from vm_addons")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}
