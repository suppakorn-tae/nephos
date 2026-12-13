//! Exercises accepted image uploads, mid-stream refusal and partial-file cleanup.

use std::{convert::Infallible, io};

use axum::body::Bytes;
use futures::{StreamExt, stream};

use super::*;
use crate::images::upload::receive_upload;

#[tokio::test]
async fn completed_upload_is_stored_in_the_project_build_and_queued_once() {
    let Some(server) = TestServer::start().await else {
        assert!(
            std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none(),
            "could not start the configured test database"
        );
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
    let mut disk = vec![0; 2 * 1024 * 1024 + 512];
    disk[450] = 0x83;
    disk[454] = 1;
    disk[458] = 1;
    disk[510..512].copy_from_slice(&[0x55, 0xaa]);
    *disk.last_mut().unwrap() = 0x42;
    let post = |token: &str, bytes: &[u8]| {
        let chunks = bytes
            .chunks(16 * 1024)
            .map(Bytes::copy_from_slice)
            .collect::<Vec<_>>();
        Request::post(&upload)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::COOKIE, format!("{COOKIE}={token}"))
            .body(Body::from_stream(
                stream::iter(chunks).map(Ok::<_, Infallible>),
            ))
            .unwrap()
    };
    assert_eq!(
        server.send(post(&outsider, &disk)).await.status,
        StatusCode::NOT_FOUND
    );
    let (response, retry) = tokio::join!(
        server.send(post(&token, &disk)),
        server.send(post(&token, &disk))
    );
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    assert_eq!(retry.status, StatusCode::ACCEPTED, "{}", retry.text);
    let image = response.json();
    assert_eq!(retry.json(), image);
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

#[tokio::test]
async fn over_limit_stops_reading_mid_stream_and_removes_partial_file() {
    let directory = tempfile::tempdir().unwrap();
    let stream = stream::iter([
        Ok::<_, Infallible>(Bytes::from_static(b"1234")),
        Ok(Bytes::from_static(b"5")),
    ])
    .chain(stream::poll_fn(|_| panic!("polled past the size ceiling")));
    let response = receive_upload("raw", Body::from_stream(stream), 4, directory.path())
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
    let response = receive_upload("raw", Body::from_stream(stream), 32, directory.path())
        .await
        .err()
        .expect("400 response");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(directory.path().read_dir().unwrap().next().is_none());
}
