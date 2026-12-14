//! Exercises add-on admission, pinned status rows and provider rendering from VM create.

use nephos_core::addon::Scripts;
use nephos_core::condition::{Condition, ConditionStatus, ConditionType};
use nephos_core::kinds::Kind;
use nephos_core::provider::{Outcome, Provider};
use nephos_core::resource::{Phase, Resource};
use nephos_proto::ADDON_SNIPPET_MAX_BYTES;
use nephos_prov_vm::cloudinit::{
    CloudInitAddon, CloudInitInput, addon_vendor_data, addon_vendor_data_for_vm,
};
use nephos_prov_vm::configure::{ConfigureInput, requested};
use nephos_prov_vm::{VmCtx, VmProvider, row};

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
    let data = addon_vendor_data_for_vm(pool, id).await.unwrap().unwrap();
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
async fn boundary_addon_plan_completes_after_a_pending_vm_gets_a_tailscale_node() {
    let Some(server) = server_with_tailscale().await else {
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
    let data = addon_vendor_data_for_vm(pool, id).await.unwrap().unwrap();
    assert_eq!(data.len(), ADDON_SNIPPET_MAX_BYTES - 1);

    let attached = post_json(
        &server,
        &format!("/api/projects/{project}/tsnode"),
        json!({"name": "late-node", "spec": {"node_type": "machine", "vm_id": id}}),
        Some(&token),
    )
    .await;
    assert_eq!(attached.status, StatusCode::ACCEPTED, "{}", attached.text);
    complete_create_with_snippet(pool, id, &data).await;
}

async fn server_with_tailscale() -> Option<TestServer> {
    let server = TestServer::start_with_specs(|pool| {
        KindSpecs::new()
            .with(Arc::new(VmSpecStore::new(pool.clone())))
            .with(Arc::new(crate::resources::TsnodeSpecStore))
    })
    .await;
    assert!(server.is_some() || std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
    let server = server?;
    sqlx::query(
        "with secret as (insert into secrets (purpose, key_id, nonce, ciphertext)
        values ('test', 'test', decode(repeat('00',24), 'hex'), decode('00', 'hex')) returning id)
        insert into tailscale_connections (name, tailnet, oauth_client_id, oauth_secret_id)
        select 'test', 'example.com', 'client', id from secret",
    )
    .execute(server.pool())
    .await
    .unwrap();
    Some(server)
}

async fn complete_create_with_snippet(pool: &PgPool, id: Uuid, admitted: &str) {
    use axum::{
        Json,
        routing::{get, post},
    };
    use std::sync::Mutex;

    // Resume the create at the cloned and configured hardware checkpoint.
    sqlx::query(
        "with host as (
           insert into hosts (name, pve_node, cpu_threads, memory_mib)
           values ('node-1', 'node-1', 16, 32768) returning id
         )
         update virtual_machines set host_id = host.id, private_ip = '172.16.5.10'
         from host where virtual_machines.id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    let vm = row::load(pool, id).await.unwrap().unwrap();
    let vmid = vm.status.vmid;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let pve = pve_client::PveClient::new(
        pve_client::Config::new(&url, "nephos@pve!test", "test-secret").unwrap(),
    )
    .unwrap();
    let config = requested(&ConfigureInput {
        spec: &vm.spec,
        status: &vm.status,
        name: &vm.name,
        uid: id,
        tag: pve.guard().tag(),
        vnet_id: "nxsub001",
        disk: None,
        config: &Default::default(),
    });
    let staged = Arc::new(Mutex::new(Vec::<Value>::new()));
    let writes = Arc::new(Mutex::new(Vec::<String>::new()));
    let served = staged.clone();
    let recorded = writes.clone();
    let prefix = format!("/api2/json/nodes/node-1/qemu/{vmid}");
    let fake = Router::new()
        .route("/api2/json/pools/nephos", get(move || async move {
            Json(json!({"data": {"members": [{"id": format!("qemu/{vmid}"), "type": "qemu", "vmid": vmid, "node": "node-1"}]}}))
        }))
        .route(&format!("{prefix}/config"), get(move || async move { Json(json!({"data": config})) })
            .put(move |body: String| async move {
                recorded.lock().unwrap().push(body);
                Json(json!({"data": null}))
            }))
        .route("/api2/json/nodes/node-1/storage/nephos-snippets/content", get(move || async move {
            Json(json!({"data": *served.lock().unwrap()}))
        }))
        .route(&format!("{prefix}/status/current"), get(|| async {
            Json(json!({"data": {"status": "running", "qmpstatus": "running"}}))
        }))
        .route(&format!("{prefix}/firewall/rules"), get(|| async { Json(json!({"data": []})) }))
        .route(&format!("{prefix}/agent/ping"), post(|| async { Json(json!({"data": null})) }))
        .route(&format!("{prefix}/agent/network-get-interfaces"), get(|| async {
            Json(json!({"data": {"result": [{"name": "eth0", "ip-addresses": [
                {"ip-address": "172.16.5.10", "ip-address-type": "ipv4", "prefix": 24}
            ]}]}}))
        }));
    let task = tokio::spawn(async move { axum::serve(listener, fake).await.unwrap() });
    let now = time::OffsetDateTime::now_utc();
    let mut resource = Resource::new(
        id.into(),
        vm.spec.project_id,
        Kind::Vm,
        vm.name,
        None,
        vm.spec,
        vm.status,
        None,
        now,
    )
    .unwrap();
    resource.set_condition(Condition::new(
        ConditionType::Cloned,
        ConditionStatus::True,
        1,
        now,
    ));
    let ctx = VmCtx::new(pool.clone(), pve);
    let queued = || async {
        sqlx::query_as::<_, (String, String)>(
            "select volid, content from vm_addon_snippets where vm_id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Wait(..)), "{outcome:?}");
    let pending = queued().await;
    assert_eq!(pending.1, admitted);
    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Wait(..)), "{outcome:?}");
    assert_eq!(queued().await, pending);
    assert!(writes.lock().unwrap().is_empty());

    let filename = pending.0.strip_prefix("nephos-snippets:").unwrap();
    let volume = format!("nephos-snippets:snippets/{filename}");
    staged.lock().unwrap().push(json!({"volid": volume}));
    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Progress(step) if step.name == "cloud-init"));
    assert!(writes.lock().unwrap()[0].contains(&format!(
        "cicustom=vendor%3Dnephos-snippets%3Asnippets%2F{filename}"
    )));
    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    assert_eq!(resource.phase, Phase::Ready);
    task.abort();
}

#[tokio::test]
async fn create_vm_includes_tailscale_opt_in_in_the_admitted_addon_data() {
    let Some(server) = server_with_tailscale().await else {
        return;
    };
    let (_, token) = signed_in(&server, "tae", false).await;
    let project = project(&server, &token).await;
    let pool = server.pool();
    let world = seed_vm_world(pool, project).await;
    let addon = catalog_addon(pool, "nodejs", &[]).await;
    sqlx::query("update addons set builtin = true where id = $1")
        .bind(addon)
        .execute(pool)
        .await
        .unwrap();
    let mut body = vm_body(&world);
    body["spec"]["addons"] = json!([{"id": addon}]);
    body["spec"]["tailscale"] = json!(true);
    let path = format!("/api/projects/{project}/vm");
    let reply = post_json(&server, &path, body, Some(&token)).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.text);
    let id = uuid_of(&reply.json(), "resource_id");
    let input = CloudInitInput {
        install_tailscale: true,
        ..cloud_init_input()
    };
    let expected = addon_vendor_data(
        &input,
        &[CloudInitAddon {
            scripts: &Scripts {
                install: "echo install-nodejs".into(),
                verify: Some("echo verify-nodejs".into()),
            },
            version: "1.2.3",
            run_as: "debian",
        }],
    )
    .unwrap()
    .unwrap();
    let data = addon_vendor_data_for_vm(pool, id).await.unwrap().unwrap();
    assert_eq!(data, expected);
    assert!(data.contains("tailscale"));

    let reply = patch_json(
        &server,
        &format!("{path}/{id}"),
        json!({"spec": {"login_user": "later-user"}}),
        Some(&token),
    )
    .await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.text);
    assert_eq!(
        addon_vendor_data_for_vm(pool, id).await.unwrap(),
        Some(expected)
    );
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
        assert_eq!(addon_vendor_data_for_vm(pool, id).await.unwrap(), None);
    }
    let count: i64 = sqlx::query_scalar("select count(*) from vm_addons")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}
