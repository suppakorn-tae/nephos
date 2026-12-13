//! Proves that staging aborts an oversized chunked source before upload.

use super::*;
use tokio::{fs::File, io::AsyncReadExt, net::TcpListener};

#[tokio::test]
async fn oversized_chunked_source_never_reaches_proxmox() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let build = seed_project_build(pool, None).await;
    let pve = Fake::default();
    let (source, listener) = oversized_origin().await;
    let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            serve_oversize(listener),
            download_source(pool, &pve, build, &source, "nas", None)
        )
    })
    .await
    .unwrap();

    assert!(matches!(result, Err(Error::InvalidSource)), "{result:?}");
    assert_eq!(
        pve.state(|s| (s.downloads, s.project_transfer_checks)),
        (0, 0)
    );
}

#[tokio::test]
async fn staging_does_not_write_the_chunk_that_exceeds_the_limit() {
    let (source, listener) = oversized_origin().await;
    let mut file = File::from_std(tempfile::tempfile().unwrap());
    let stage = async {
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(source.url.clone())
            .send()
            .await
            .unwrap();
        source.stage_body(response, &mut file).await
    };
    let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve_oversize(listener), stage)
    })
    .await
    .unwrap();

    assert!(matches!(result, Err(Error::InvalidSource)), "{result:?}");
    file.flush().await.unwrap();
    assert_eq!(file.metadata().await.unwrap().len(), source.max_bytes);
}

async fn oversized_origin() -> (Source, TcpListener) {
    let disk = raw_disk();
    let origin = Url::parse("https://example.com").unwrap();
    let mut source =
        Source::parse("https://example.com/disk.raw", &sha256(&disk), &origin).unwrap();
    source.max_bytes = disk.len() as u64;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    source.url = Url::parse(&format!(
        "http://{}/disk.raw",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    (source, listener)
}

async fn serve_oversize(listener: TcpListener) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    while line != "\r\n" {
        line.clear();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
    }
    socket
        .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n400\r\n")
        .await
        .unwrap();
    socket.write_all(&raw_disk()).await.unwrap();
    socket.write_all(b"\r\n1\r\nx\r\n").await.unwrap();
    // The worker closes the incomplete response as soon as it hits the limit.
    assert_eq!(socket.read(&mut [0; 1]).await.unwrap(), 0);
}
