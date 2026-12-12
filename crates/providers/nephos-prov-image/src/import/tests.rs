//! Project imports persist test-boot failures with the existing provider fakes.

use super::*;
use crate::download::tests::Fake;
use crate::testboot::tests::{failing_test_boot, fast_config};
use crate::testutil::fresh_db;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

async fn seed_project_build(pool: &PgPool, volume: Option<&str>) -> Uuid {
    sqlx::query_scalar(
        "with p as (insert into projects (name) values ('images') returning id),
         r as (insert into image_releases (project_id, distro, release, display_name)
               select id, 'custom', 'custom-image', 'Custom image' from p returning id)
         insert into image_builds (release_id, serial, reason, nas_volid, import_url)
         select id, '1', 'manual', $1, 'https://example.com/image.qcow2' from r
         returning id",
    )
    .bind(volume)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn project_import_marks_a_test_boot_error_failed() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let build = seed_project_build(pool, Some("nas:import/image.qcow2")).await;
    let images = Fake::default();
    let shared = SharedStorage {
        node: "node-1".into(),
        storage: "nas".into(),
        vmid_min: nephos_ipam::DEFAULT_VMID_MIN,
        task_timeout: Duration::from_secs(1),
    };
    let result = test_template(
        pool,
        &images,
        &failing_test_boot(),
        &shared,
        fast_config(),
        build,
    )
    .await;
    assert!(matches!(result, Err(Error::TestBoot(_))));
    let (label, tested): (String, bool) = sqlx::query_as(
        "select test_result::text, tested_at is not null from image_builds where id = $1",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((label.as_str(), tested), ("failed", true));
    assert_eq!(images.state(|state| state.creates), 1);
}

#[tokio::test]
async fn format_mismatches_are_rejected_before_any_download() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let build = seed_project_build(pool, None).await;
    sqlx::query(
        "with h as (insert into hosts (name, pve_node, cpu_threads, memory_mib)
                    values ('node-1', 'node-1', 4, 8192) returning id)
         insert into host_storages (host_id, pve_storage) select id, 'nas' from h",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut ordinary_tar = vec![0; 2048];
    ordinary_tar[..10].copy_from_slice(b"readme.txt");
    ordinary_tar[100..108].copy_from_slice(b"0000644\0");
    ordinary_tar[108..116].copy_from_slice(b"0000000\0");
    ordinary_tar[116..124].copy_from_slice(b"0000000\0");
    ordinary_tar[124..136].copy_from_slice(b"00000000003\0");
    ordinary_tar[136..148].copy_from_slice(b"00000000000\0");
    ordinary_tar[148..156].fill(b' ');
    ordinary_tar[156] = b'0';
    ordinary_tar[257..265].copy_from_slice(b"ustar\0\x30\x30");
    let sum: u32 = ordinary_tar[..512].iter().copied().map(u32::from).sum();
    ordinary_tar[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    ordinary_tar[512..515].copy_from_slice(b"txt");
    let origin = Url::parse("https://example.com").unwrap();
    let images = Fake::default();
    for (extension, bytes) in [
        ("raw", b"PK\x03\x04zip".to_vec()),
        ("img", b"PK\x05\x06zip".to_vec()),
        ("raw", b"  <!doctype HTML><body>error".to_vec()),
        ("img", b"\xef\xbb\xbf\n<HTML>error".to_vec()),
        ("ova", ordinary_tar),
    ] {
        let mut source = Source::parse(
            &format!("https://example.com/image.{extension}"),
            &"ab".repeat(32),
            &origin,
        )
        .unwrap();
        // The source's HTTPS admission is tested separately. Serve the probe
        // bytes over loopback so the test never contacts an external host.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        source.url = Url::parse(&format!(
            "http://{}/image.{extension}",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let server = tokio::spawn(serve_probe(listener, bytes));
        let result = download_source(pool, &images, build, &source, "nas").await;
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(result, Err(Error::InvalidSource)),
            "{extension}: {result:?}"
        );
        assert_eq!(images.state(|state| state.downloads), 0, "{extension}");
    }
}

async fn serve_probe(listener: tokio::net::TcpListener, bytes: Vec<u8>) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    let mut range = false;
    loop {
        line.clear();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        range |= line.trim_end() == "range: bytes=0-511";
    }
    assert!(range);
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
    socket.write_all(&bytes).await.unwrap();
}
