//! Verifies upload validation, persistence and transfer retries.

use std::{
    fs::File,
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{Router, body::Body, http::StatusCode, routing::get};
use flate2::{Compression, write::ZlibEncoder};
use futures::{TryStreamExt, stream};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio_util::io::ReaderStream;

use super::*;
use crate::testutil::mock_pve;

#[tokio::test]
async fn sparse_ova_enforces_the_vmdk_extent_budget_before_transfer() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("image.ova");
    let (extra_entry, extra_grain) = sparse_vmdk_ova(&path);
    let size = std::fs::metadata(&path).unwrap().len();
    let receive = || async {
        let file = tokio::fs::File::open(&path).await.unwrap();
        let stream = ReaderStream::with_capacity(file, 64 * 1024).map_err(Error::from);
        StagedUpload::receive("ova", stream, size, directory.path()).await
    };
    // Exactly 1,048,576 retained extents, including the grain directory and tables.
    assert_eq!(receive().await.unwrap().size(), size as i64);
    {
        let mut file = File::options().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(extra_entry)).unwrap();
        file.write_all(&extra_grain.to_le_bytes()).unwrap();
    }
    // The same image now needs one more entry, with no change in file size.
    assert!(matches!(receive().await, Err(Error::InvalidSource)));

    let Some((_test, db)) = fresh_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let pool = db.pool();
    let build = seed_project_build(pool, None).await;
    let mut digest = Sha256::new();
    let mut file = File::open(&path).unwrap();
    let mut buffer = [0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).unwrap();
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    let origin = Url::parse("https://example.com").unwrap();
    let mut source = Source::parse(
        "https://example.com/image.ova",
        &hex::encode(digest.finalize()),
        &origin,
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    source.url = Url::parse(&format!(
        "http://{}/image.ova",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let router = Router::new().route(
        "/image.ova",
        get(move || {
            let path = path.clone();
            async move {
                let file = tokio::fs::File::open(path).await.unwrap();
                Body::from_stream(ReaderStream::with_capacity(file, 64 * 1024))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = calls.clone();
    let pve = mock_pve(Router::new().fallback(move || {
        requests.fetch_add(1, Ordering::Relaxed);
        async { StatusCode::INTERNAL_SERVER_ERROR }
    }))
    .await;
    let result = download_source(pool, &PveImageOps::new(pve), build, &source, "nas", None).await;
    server.abort();
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert!(matches!(result, Err(Error::InvalidSource)), "{result:?}");
}

fn sparse_vmdk_ova(path: &Path) -> (u64, u32) {
    const SECTOR: u64 = 512;
    const TABLE_ENTRIES: u64 = 512;
    const TABLE_SECTORS: u64 = TABLE_ENTRIES * 4 / SECTOR;
    const CAPACITY: u64 = (32 << 30) / SECTOR;
    const BUDGET: u64 = 1 << 20;
    const TABLES: u64 = (BUDGET - 1).div_ceil(TABLE_ENTRIES + 1);
    const GRAINS: u64 = BUDGET - 1 - TABLES;
    const DIRECTORY: u64 = 2;
    const TABLE_START: u64 = DIRECTORY + CAPACITY.div_ceil(TABLE_ENTRIES).div_ceil(SECTOR / 4);
    const GRAIN_START: u64 = TABLE_START + TABLES * TABLE_SECTORS;
    const DISK_SIZE: u64 = (GRAIN_START + GRAINS + 1) * SECTOR;

    let descriptor = vmdk_descriptor()
        .replace("65536", &DISK_SIZE.to_string())
        .replace("1048576", &(CAPACITY * SECTOR).to_string());
    let mut archive = tar::Builder::new(BufWriter::new(File::create(path).unwrap()));
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o644);
    header.set_size(descriptor.len() as u64);
    archive
        .append_data(&mut header, "image.ovf", descriptor.as_bytes())
        .unwrap();
    let disk_start = archive.get_mut().stream_position().unwrap() + SECTOR;
    let mut disk = archive.append_writer(&mut header, "root.vmdk").unwrap();

    let mut metadata = stream_optimized_disk();
    metadata.resize((GRAIN_START * SECTOR) as usize, 0);
    metadata[SECTOR as usize..].fill(0);
    metadata[8] &= !2; // No redundant grain directory.
    for (offset, value) in [
        (12, CAPACITY),
        (20, 1),
        (36, 1),
        (48, 0),
        (56, DIRECTORY),
        (64, GRAIN_START),
    ] {
        metadata[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    write!(
        &mut metadata[SECTOR as usize..2 * SECTOR as usize],
        "version=1\nCID=123abcd\nparentCID=ffffffff\ncreateType=\"streamOptimized\"\nRW {CAPACITY} SPARSE \"root.vmdk\"\n"
    )
    .unwrap();
    for (index, entry) in metadata[(DIRECTORY * SECTOR) as usize..]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .take(TABLES as usize)
        .enumerate()
    {
        *entry = ((TABLE_START + index as u64 * TABLE_SECTORS) as u32).to_le_bytes();
    }
    for (index, entry) in metadata[(TABLE_START * SECTOR) as usize..]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .take(GRAINS as usize)
        .enumerate()
    {
        *entry = ((GRAIN_START + index as u64) as u32).to_le_bytes();
    }
    disk.write_all(&metadata).unwrap();
    let mut grain = [0; SECTOR as usize];
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&grain).unwrap();
    let payload = encoder.finish().unwrap();
    grain[8..12].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    grain[12..12 + payload.len()].copy_from_slice(&payload);
    for index in 0..=GRAINS {
        grain[..8].copy_from_slice(&index.to_le_bytes());
        disk.write_all(&grain).unwrap();
    }
    disk.finish().unwrap();
    archive.into_inner().unwrap().flush().unwrap();
    (
        disk_start + TABLE_START * SECTOR + GRAINS * 4,
        (GRAIN_START + GRAINS) as u32,
    )
}

#[tokio::test]
async fn stored_upload_resumes_transfer_and_is_unlinked_with_its_build() {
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
    let bytes = raw_disk();
    let directory = tempfile::tempdir().unwrap();
    let upload = StagedUpload::receive(
        "raw",
        stream::iter([Ok(bytes)]),
        bytes.len() as u64,
        directory.path(),
    )
    .await
    .unwrap();
    let (size, checksum) = (upload.size(), upload.stored_checksum());
    let mut tx = pool.begin().await.unwrap();
    let oid = upload.store(&mut tx).await.unwrap();
    sqlx::query(
        "update image_builds set import_url = null, import_upload_format = 'raw',
          reason = 'upload', import_upload_oid = $2, size_bytes = $3, checksum = $4 where id = $1",
    )
    .bind(build)
    .bind(oid)
    .bind(size)
    .bind(checksum)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let row = sqlx::query_as::<_, PendingImport>(
        "select import_url, import_upload_format, import_upload_oid, size_bytes,
                checksum, nas_volid from image_builds where id = $1",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .unwrap();
    let source = row.source(None).unwrap();
    let images = Fake::default();
    images.state(|state| state.project_image_directory = Some(directory.path().to_owned()));
    for _ in 0..2 {
        download_source(
            pool,
            &images,
            build,
            &*source,
            "nas",
            Some(directory.path()),
        )
        .await
        .unwrap();
    }
    assert_eq!(images.state(|state| state.downloads), 1);
    assert_eq!(
        tokio::fs::read(directory.path().join(source.filename(build)))
            .await
            .unwrap(),
        bytes,
    );
    sqlx::query("delete from projects where name = 'images'")
        .execute(pool)
        .await
        .unwrap();
    let exists: bool =
        sqlx::query_scalar("select exists(select 1 from pg_largeobject_metadata where oid = $1)")
            .bind(oid)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(!exists);
}
