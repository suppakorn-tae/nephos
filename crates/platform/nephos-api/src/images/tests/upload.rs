//! Exercises accepted image uploads, mid-stream refusal and partial-file cleanup.

use std::time::Duration;
use std::{convert::Infallible, io};

use axum::body::Bytes;
use futures::{StreamExt, stream};

use super::*;
use crate::images::upload::receive_upload;

#[tokio::test]
async fn completed_upload_is_stored_in_the_project_build_and_queued_once() {
    let Some(server) = upload_server(Some(4 * 1024 * 1024)).await else {
        return;
    };
    let (owner, token) = signed_in(&server, "image-owner", false).await;
    let (_, outsider) = signed_in(&server, "image-outsider", false).await;
    let project =
        nephos_store::projects::create_project(server.pool(), "images", None, owner.id, None)
            .await
            .unwrap();
    let path = format!("/api/projects/{}/images", project.id);
    let upload = format!("{path}/upload?name=uploaded-image&format=img");
    // A partitioned raw disk larger than Axum's default buffered-body limit.
    let mut disk = raw_disk(2 * 1024 * 1024 + 512);
    *disk.last_mut().unwrap() = 0x42;
    let post = |token: &str, bytes: &[u8]| {
        let chunks = bytes
            .chunks(16 * 1024)
            .map(Bytes::copy_from_slice)
            .collect::<Vec<_>>();
        upload_request(
            &upload,
            token,
            Body::from_stream(stream::iter(chunks).map(Ok::<_, Infallible>)),
        )
    };
    assert_eq!(
        server.send(post(&outsider, &disk)).await.status,
        StatusCode::NOT_FOUND
    );
    let (response, retry) = tokio::join!(
        server.send(post(&token, &disk)),
        server.send(post(&token, &disk))
    );
    let (response, retry) = if response.status == StatusCode::ACCEPTED {
        (response, retry)
    } else {
        (retry, response)
    };
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    let image = response.json();
    if retry.status == StatusCode::ACCEPTED {
        assert_eq!(retry.json(), image);
    } else {
        assert_eq!(retry.status, StatusCode::CONFLICT, "{}", retry.text);
    }
    assert_eq!(server.send(post(&token, &disk)).await.json(), image);
    assert_eq!(image["test_result"], "pending");
    let build: Uuid = image["build_id"].as_str().unwrap().parse().unwrap();
    let (reason, format, size, bytes, oid): (_, _, _, _, sqlx::postgres::types::Oid) = sqlx::query_as::<_, (String, String, i64, Vec<u8>, _)>(
        "select reason::text, import_upload_format, size_bytes, lo_get(import_upload_oid), import_upload_oid from image_builds where id = $1"
    )
    .bind(build)
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(
        (reason.as_str(), format.as_str(), size),
        ("upload", "raw", disk.len() as i64)
    );
    assert_eq!(bytes, disk);
    let jobs: Vec<String> =
        sqlx::query_scalar("select dedupe_key from jobs where job_type = 'image_import'")
            .fetch_all(server.pool())
            .await
            .unwrap();
    assert_eq!(jobs, [format!("image_import:{build}")]);
    assert_eq!(
        get_json(&server, &path, Some(&token)).await.json(),
        json!([image.clone()])
    );
    let detail = format!("{path}/{}", image["id"].as_str().unwrap());
    assert_eq!(get_json(&server, &detail, Some(&token)).await.json(), image);
    assert_eq!(
        get_json(&server, &detail, Some(&outsider)).await.status,
        StatusCode::NOT_FOUND
    );

    let mut changed = disk.clone();
    *changed.last_mut().unwrap() = 1;
    assert_eq!(
        server.send(post(&token, &changed)).await.status,
        StatusCode::CONFLICT
    );

    for _ in 0..2 {
        assert!(
            nephos_prov_image::import::mark_failed(
                &mut server.pool().acquire().await.unwrap(),
                build
            )
            .await
            .unwrap()
        );
    }
    let exists: bool =
        sqlx::query_scalar("select exists(select 1 from pg_largeobject_metadata where oid = $1)")
            .bind(oid)
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert!(!exists);
    let failed = get_json(&server, &detail, Some(&token)).await.json();
    assert_eq!(failed["test_result"], "failed");
    assert_eq!(server.send(post(&token, &disk)).await.json(), failed);
}

async fn upload_server(budget: Option<i64>) -> Option<TestServer> {
    let Some(mut server) = TestServer::start().await else {
        assert!(
            std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none(),
            "could not start the configured test database"
        );
        return None;
    };
    server.state.image_import.upload_budget = budget;
    server.app = crate::router(server.state.clone());
    Some(server)
}

fn raw_disk(size: usize) -> Vec<u8> {
    let mut disk = vec![0; size];
    disk[450] = 0x83;
    disk[454] = 1;
    disk[458] = 1;
    disk[510..512].copy_from_slice(&[0x55, 0xaa]);
    disk
}

fn upload_request(path: &str, token: &str, body: Body) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::COOKIE, format!("{COOKIE}={token}"))
        .body(body)
        .unwrap()
}

#[tokio::test]
async fn upload_rechecks_write_access_after_the_body_starts_streaming() {
    let Some(server) = upload_server(Some(1024)).await else {
        return;
    };
    let (owner, owner_token) = signed_in(&server, "image-owner", false).await;
    let (member, token) = signed_in(&server, "image-member", false).await;
    let project =
        nephos_store::projects::create_project(server.pool(), "images", None, owner.id, None)
            .await
            .unwrap();
    nephos_store::projects::add_member(server.pool(), project.id, member.id, "member", owner.id)
        .await
        .unwrap();
    let url = format!(
        "/api/projects/{}/images/upload?name=image&format=raw",
        project.id
    );
    let (started, first_chunk) = tokio::sync::oneshot::channel();
    let (resume, can_resume) = tokio::sync::oneshot::channel();
    let mut disk = raw_disk(1024);
    let second = disk.split_off(512);
    let body = Body::from_stream(
        stream::once(async {
            started.send(()).unwrap();
            Ok::<_, Infallible>(Bytes::from(disk))
        })
        .chain(stream::once(async {
            can_resume.await.unwrap();
            Ok::<_, Infallible>(Bytes::from(second))
        })),
    );
    let request = server.send(upload_request(&url, &token, body));
    let downgrade = async {
        tokio::time::timeout(std::time::Duration::from_secs(5), first_chunk)
            .await
            .unwrap()
            .unwrap();
        let busy = Body::from_stream(stream::poll_fn::<Result<Bytes, Infallible>, _>(|_| {
            panic!("polled a competing upload while the staging slot was held")
        }));
        let busy = server.send(upload_request(&url, &owner_token, busy)).await;
        assert_eq!(busy.status, StatusCode::CONFLICT, "{}", busy.text);
        nephos_store::projects::change_member_role(server.pool(), project.id, member.id, "viewer")
            .await
            .unwrap();
        resume.send(()).unwrap();
    };
    let (response, ()) = tokio::join!(request, downgrade);
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{}", response.text);
    let any: bool = sqlx::query_scalar(
        "select exists(select 1 from image_builds)
        or exists(select 1 from jobs where job_type = 'image_import')
        or exists(select 1 from pg_largeobject_metadata)",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert!(!any);
}

#[tokio::test]
async fn upload_budget_accounts_for_pending_builds_and_recovers_after_settlement() {
    let Some(mut server) = upload_server(None).await else {
        return;
    };
    let (owner, token) = signed_in(&server, "image-owner", false).await;
    let project =
        nephos_store::projects::create_project(server.pool(), "images", None, owner.id, None)
            .await
            .unwrap();
    let upload = |name| {
        upload_request(
            &format!(
                "/api/projects/{}/images/upload?name={name}&format=raw",
                project.id
            ),
            &token,
            Body::from(raw_disk(1024)),
        )
    };
    assert_eq!(
        server.send(upload("first")).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    server.state.image_import.upload_budget = Some(1024);
    server.app = crate::router(server.state.clone());
    let first = server.send(upload("first")).await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.text);
    assert_eq!(server.send(upload("first")).await.json(), first.json());
    let other = server.send(upload("other")).await;
    assert_eq!(other.status, StatusCode::CONFLICT, "{}", other.text);
    let build = first.json()["build_id"].as_str().unwrap().parse().unwrap();
    assert!(
        nephos_prov_image::import::mark_failed(&mut server.pool().acquire().await.unwrap(), build)
            .await
            .unwrap()
    );
    assert_eq!(
        server.send(upload("other")).await.status,
        StatusCode::ACCEPTED
    );
}

#[tokio::test]
async fn over_limit_stops_reading_mid_stream_and_removes_partial_file() {
    let directory = tempfile::tempdir().unwrap();
    let stream = stream::iter([
        Ok::<_, Infallible>(Bytes::from_static(b"1234")),
        Ok(Bytes::from_static(b"5")),
    ])
    .chain(stream::poll_fn(|_| panic!("polled past the size ceiling")));
    let response = receive_upload(
        "raw",
        Body::from_stream(stream),
        4,
        directory.path(),
        Duration::from_secs(5),
    )
    .await
    .err()
    .expect("413 response");
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(directory.path().read_dir().unwrap().next().is_none());
}

#[tokio::test]
async fn failed_body_removes_partial_file() {
    let directory = tempfile::tempdir().unwrap();
    let stream = stream::iter([
        Ok(Bytes::from_static(b"partial image")),
        Err(io::Error::from(io::ErrorKind::ConnectionReset)),
    ]);
    let response = receive_upload(
        "raw",
        Body::from_stream(stream),
        32,
        directory.path(),
        Duration::from_secs(5),
    )
    .await
    .err()
    .expect("400 response");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(directory.path().read_dir().unwrap().next().is_none());
}

#[tokio::test]
async fn stalled_body_times_out_and_removes_partial_file() {
    let directory = tempfile::tempdir().unwrap();
    let stream = stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"partial image")) })
        .chain(stream::pending());
    let response = receive_upload(
        "raw",
        Body::from_stream(stream),
        32,
        directory.path(),
        Duration::from_millis(100),
    )
    .await
    .err()
    .expect("408 response");
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert!(directory.path().read_dir().unwrap().next().is_none());
}
