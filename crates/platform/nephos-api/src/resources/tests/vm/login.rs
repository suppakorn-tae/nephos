//! VM spec store tests: login keys, password and key sanitising on create.

use super::*;

#[tokio::test]
async fn vm_create_with_login_keys_and_password() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (owner, token) = signed_in(&server, "tae", false).await;
    let (friend, _) = signed_in(&server, "friend", false).await;
    let p = project(&server, &token).await;
    add_member(server.pool(), p, friend.id, "member").await;
    let world = seed_vm_world(server.pool(), p).await;
    let saved = save_key(
        server.pool(),
        owner.id,
        "laptop",
        KEY_SAVED,
        "SHA256:7ZhLSINvkskRJ0QOpNvvvAv/hwX8+Cy+nkz3owif038",
    )
    .await;
    save_key(
        server.pool(),
        friend.id,
        "desk",
        KEY_MEMBER,
        "SHA256:3ZYTnWxgnnQ2AKtQHIyf+3jvdM0GjQ5vciVNRHoDXYc",
    )
    .await;
    let base = format!("/api/projects/{p}/vm");

    let mut body = vm_body(&world);
    body["spec"]["ssh_key_ids"] = json!([saved]);
    body["spec"]["ssh_public_keys"] = json!([KEY_PASTED, KEY_SAVED]);
    body["spec"]["member_key_user_ids"] = json!([friend.id]);
    body["spec"]["password_login"] = json!(true);
    body["spec"]["password"] = json!("s3cret-pass-phrase");
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let rid = uuid_of(&r.json(), "resource_id");

    // One row per key (the pasted copy of the saved key is deduplicated).
    let rows: Vec<(String, String)> = sqlx::query_as(
        "select source::text, public_key from vm_ssh_keys where vm_id = $1 order by source::text",
    )
    .bind(rid)
    .fetch_all(server.pool())
    .await
    .expect("keys");
    let sources: Vec<&str> = rows.iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(sources, ["member", "saved", "uploaded"], "{rows:?}");
    // Only the hash is stored; the password is not in the row or the answers.
    let hash: String =
        sqlx::query_scalar("select password_hash from virtual_machines where id = $1")
            .bind(rid)
            .fetch_one(server.pool())
            .await
            .expect("hash");
    assert!(hash.starts_with("$6$"), "{hash}");
    assert!(!hash.contains("s3cret"));
    let g = get_json(&server, &format!("{base}/{rid}"), Some(&token)).await;
    assert!(
        !g.text.contains("s3cret") && !g.text.contains("$6$"),
        "{}",
        g.text
    );
    assert_eq!(g.json()["spec"]["password_login"], true);
    assert!(g.json()["spec"].get("password").is_none());
}

#[tokio::test]
async fn vm_create_refuses_bad_login_fields() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_owner, token) = signed_in(&server, "tae", false).await;
    let (other, _) = signed_in(&server, "other", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let theirs = save_key(
        server.pool(),
        other.id,
        "theirs",
        KEY_SAVED,
        "SHA256:theirs",
    )
    .await;
    let base = format!("/api/projects/{p}/vm");

    for (field, value) in [
        ("ssh_key_ids", json!([theirs])),
        ("ssh_key_ids", json!([Uuid::now_v7()])),
        ("ssh_public_keys", json!(["not a key"])),
        ("member_key_user_ids", json!([other.id])),
        ("password", json!("longenough")), // password_login is false
    ] {
        let mut body = vm_body(&world);
        body["spec"][field] = value.clone();
        let r = post_json(&server, &base, body, Some(&token)).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{field}: {}",
            r.text
        );
    }
    let mut body = vm_body(&world);
    body["spec"]["password_login"] = json!(true);
    body["spec"]["password"] = json!("short");
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(!r.text.contains("short\""), "{}", r.text);
    let (n,): (i64,) = sqlx::query_as("select count(*) from virtual_machines")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(n, 0);

    // Login fields are create-only.
    let r = post_json(&server, &base, vm_body(&world), Some(&token)).await;
    let rid = uuid_of(&r.json(), "resource_id");
    let r = patch_json(
        &server,
        &format!("{base}/{rid}"),
        json!({"spec": {"password": "longenough-pw"}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
}

#[tokio::test]
async fn vm_create_never_places_a_key_with_a_newline() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (owner, token) = signed_in(&server, "tae", false).await;
    let (friend, _) = signed_in(&server, "friend", false).await;
    let p = project(&server, &token).await;
    add_member(server.pool(), p, friend.id, "member").await;
    let world = seed_vm_world(server.pool(), p).await;
    let evil = format!("{KEY_SAVED}\nssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQC evil@x");
    let saved = save_key(server.pool(), owner.id, "bad", &evil, "SHA256:bad1").await;
    save_key(server.pool(), friend.id, "bad", &evil, "SHA256:bad2").await;
    let base = format!("/api/projects/{p}/vm");

    // A pasted key whose comment holds a newline is cleaned or refused.
    let mut body = vm_body(&world);
    body["spec"]["ssh_public_keys"] = json!([format!("{KEY_PASTED}\nssh-rsa AAAAB3 evil")]);
    body["spec"]["member_key_user_ids"] = json!([friend.id]);
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert!(
        r.status == StatusCode::ACCEPTED || r.status == StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        r.text
    );
    // A saved key with a newline in its stored text is cleaned or refused.
    let mut body = vm_body(&world);
    body["name"] = json!("web2");
    body["spec"]["ssh_key_ids"] = json!([saved]);
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert!(
        r.status == StatusCode::ACCEPTED || r.status == StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        r.text
    );
    let bad: i64 = sqlx::query_scalar(
        "select count(*) from vm_ssh_keys where public_key ~ '[[:cntrl:]]' or public_key like '%evil%'",
    )
    .fetch_one(server.pool())
    .await
    .expect("count");
    assert_eq!(bad, 0, "no stored key line holds a control character");
}

/// Links an OIDC identity to `user` and grants it `role` in `project`,
/// without any manual `project_members` row (issue #574).
async fn add_oidc_grant(pool: &sqlx::PgPool, user: Uuid, project: Uuid, role: &str) {
    let tag = format!("provider-{user}");
    sqlx::query(
        "with secret as (
             insert into secrets (purpose, key_id, nonce, ciphertext)
             values ('oidc', 'test', repeat('a', 24)::bytea, ''::bytea) returning id
         ), provider as (
             insert into identity_providers (name, issuer_url, client_id, client_secret_id)
             select $2, format('https://%s.example.com', $3), 'test', id from secret returning id
         ), ident as (
             insert into user_identities (user_id, provider_id, subject)
             select $1, id, concat('subject-', $2) from provider returning id
         )
         insert into oidc_project_grants (identity_id, project_id, role)
         select id, $4, $5::project_role from ident",
    )
    .bind(user)
    .bind(&tag)
    .bind(&tag)
    .bind(project)
    .bind(role)
    .execute(pool)
    .await
    .expect("add oidc grant");
}

#[tokio::test]
async fn vm_create_accepts_oidc_only_member_as_login_user() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_owner, token) = signed_in(&server, "tae", false).await;
    let (member, _) = signed_in(&server, "member", false).await;
    let p = project(&server, &token).await;
    add_oidc_grant(server.pool(), member.id, p, "member").await;
    let world = seed_vm_world(server.pool(), p).await;
    save_key(
        server.pool(),
        member.id,
        "laptop",
        KEY_MEMBER,
        "SHA256:3ZYTnWxgnnQ2AKtQHIyf+3jvdM0GjQ5vciVNRHoDXYc",
    )
    .await;
    let base = format!("/api/projects/{p}/vm");
    let mut body = vm_body(&world);
    body["spec"]["member_key_user_ids"] = json!([member.id]);
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
}

#[tokio::test]
async fn vm_create_counts_overlapping_oidc_and_manual_member_once() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_owner, token) = signed_in(&server, "tae", false).await;
    let (member, _) = signed_in(&server, "member", false).await;
    let p = project(&server, &token).await;
    add_member(server.pool(), p, member.id, "member").await;
    add_oidc_grant(server.pool(), member.id, p, "owner").await;
    let world = seed_vm_world(server.pool(), p).await;
    save_key(
        server.pool(),
        member.id,
        "laptop",
        KEY_MEMBER,
        "SHA256:3ZYTnWxgnnQ2AKtQHIyf+3jvdM0GjQ5vciVNRHoDXYc",
    )
    .await;
    let base = format!("/api/projects/{p}/vm");
    let mut body = vm_body(&world);
    // The same user is a manual member and an OIDC grant holder; they still
    // count as a single eligible user even when named twice.
    body["spec"]["member_key_user_ids"] = json!([member.id, member.id]);
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
}

#[tokio::test]
async fn vm_create_refuses_when_oidc_grant_removed() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_owner, token) = signed_in(&server, "tae", false).await;
    let (member, _) = signed_in(&server, "member", false).await;
    let p = project(&server, &token).await;
    add_oidc_grant(server.pool(), member.id, p, "member").await;
    sqlx::query(
        "delete from oidc_project_grants where project_id = $1 and identity_id in \
         (select id from user_identities where user_id = $2)",
    )
    .bind(p)
    .bind(member.id)
    .execute(server.pool())
    .await
    .expect("remove grant");
    let (stranger, _) = signed_in(&server, "stranger", false).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    for user in [member.id, stranger.id] {
        let mut body = vm_body(&world);
        body["spec"]["member_key_user_ids"] = json!([user]);
        let r = post_json(&server, &base, body, Some(&token)).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
        assert!(
            r.text.contains("not a member of this project"),
            "{}",
            r.text
        );
    }
    let n: i64 = sqlx::query_scalar("select count(*) from virtual_machines")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(n, 0);
}
