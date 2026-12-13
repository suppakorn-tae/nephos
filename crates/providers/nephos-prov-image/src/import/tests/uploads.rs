//! Verifies a persisted upload is reusable by successive import attempts.

use futures::stream;

use super::*;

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
