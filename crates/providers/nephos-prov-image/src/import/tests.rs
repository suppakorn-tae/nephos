//! Project imports persist test-boot failures with the existing provider fakes.

use super::*;
use crate::download::tests::Fake;
use crate::testboot::tests::{failing_test_boot, fast_config, passing_test_boot};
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

#[test]
fn source_extensions_preserve_the_import_contract() {
    let origin = Url::parse("https://example.com").unwrap();
    let sha = "ab".repeat(32);
    let id = Uuid::now_v7();
    for (extension, target) in [
        ("qcow2", "qcow2"),
        ("raw", "raw"),
        ("IMG", "raw"),
        ("ova", "ova"),
    ] {
        let url = format!("https://example.com/image.{extension}");
        assert!(
            Source::parse(&url, &sha, &origin)
                .unwrap()
                .filename(id)
                .ends_with(target)
        );
    }
    assert!(Source::parse("https://example.com/image.iso", &sha, &origin).is_err());
    assert!(Source::parse("https://example.com/image.ovf", &sha, &origin).is_err());
    assert!(Source::parse("https://other.example.com/image.raw", &sha, &origin).is_err());
}

const DESCRIPTOR: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Envelope xmlns="http://schemas.dmtf.org/ovf/envelope/1"
          xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1"
          xmlns:vmw="http://www.vmware.com/schema/ovf"
          xmlns:rasd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_ResourceAllocationSettingData">
    <References><File ovf:id="file1" ovf:href="root.raw" ovf:size="1024"/></References>
    <DiskSection>
        <Info>Virtual disk</Info>
        <Disk ovf:diskId="root" ovf:fileRef="file1" ovf:capacity="1024"
              ovf:format="https://example.com/formats/raw"/>
    </DiskSection>
    <VirtualSystem ovf:id="image">
        <Info>Virtual Machine</Info>
        <VirtualHardwareSection>
            <Info>Virtual hardware</Info>
            <Item>
                <rasd:ElementName>SCSI controller</rasd:ElementName>
                <rasd:InstanceID>1</rasd:InstanceID>
                <rasd:ResourceType>6</rasd:ResourceType>
            </Item>
            <Item>
                <rasd:AddressOnParent>0</rasd:AddressOnParent>
                <rasd:ElementName>Boot disk</rasd:ElementName>
                <rasd:HostResource>ovf:/disk/root</rasd:HostResource>
                <rasd:InstanceID>2</rasd:InstanceID>
                <rasd:Parent>1</rasd:Parent>
                <rasd:ResourceType>17</rasd:ResourceType>
            </Item>
            <vmw:Config ovf:required="false" vmw:key="firmware" vmw:value="bios"/>
        </VirtualHardwareSection>
    </VirtualSystem>
</Envelope>
"#;

fn raw_disk() -> [u8; 1024] {
    let mut image = [0; 1024];
    image[450] = 0x83;
    image[454] = 1;
    image[458] = 1;
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    image
}

fn tar_fixture(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    for (name, bytes) in entries {
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        header.set_size(bytes.len() as u64);
        archive.append_data(&mut header, name, *bytes).unwrap();
    }
    archive.into_inner().unwrap()
}

fn ova(descriptor: &str) -> Vec<u8> {
    tar_fixture(&[
        ("image.ovf", descriptor.as_bytes()),
        ("root.raw", &raw_disk()),
    ])
}

fn invalid_formats() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let html = b"<!DOCTYPE\nhtml><html><body>Error</body></html>";
    let valid = ova(DESCRIPTOR);
    let mut invalid_tar_checksum = valid.clone();
    invalid_tar_checksum[40] ^= 1;
    vec![
        ("HTML as raw", "raw", html.to_vec()),
        ("HTML as OVA", "ova", html.to_vec()),
        ("ZIP as img", "img", b"PK\x03\x04zip".to_vec()),
        (
            "ordinary tar",
            "ova",
            tar_fixture(&[("readme.txt", b"notes")]),
        ),
        (
            "plain-text OVF",
            "ova",
            tar_fixture(&[("notes.ovf", b"notes")]),
        ),
        (
            "malformed XML",
            "ova",
            tar_fixture(&[(
                "notes.ovf",
                DESCRIPTOR
                    .replacen(
                        "<Envelope ",
                        "<Envelope \"http://schemas.dmtf.org/ovf/envelope/1\" ",
                        1,
                    )
                    .as_bytes(),
            )]),
        ),
        (
            "wrong namespace",
            "ova",
            ova(&DESCRIPTOR.replace("ovf/envelope/1", "ovf/wrong/1")),
        ),
        (
            "missing VirtualSystem id",
            "ova",
            ova(&DESCRIPTOR.replace(" ovf:id=\"image\"", "")),
        ),
        (
            "invalid CIM property",
            "ova",
            ova(&DESCRIPTOR.replace("<rasd:ResourceType>17</rasd:ResourceType>",
                "<rasd:ResourceType>17</rasd:ResourceType><rasd:VirtualQuantity>text</rasd:VirtualQuantity>")),
        ),
        (
            "missing CIM element name",
            "ova",
            ova(&DESCRIPTOR.replace("<rasd:ElementName>Boot disk</rasd:ElementName>", "")),
        ),
        (
            "unknown section",
            "ova",
            ova(&DESCRIPTOR.replace("VirtualHardwareSection", "UnknownSection")),
        ),
        (
            "dangling disk reference",
            "ova",
            ova(&DESCRIPTOR.replace("ovf:/disk/root", "ovf:/disk/missing")),
        ),
        (
            "dangling file reference",
            "ova",
            ova(&DESCRIPTOR.replace("ovf:fileRef=\"file1\"", "ovf:fileRef=\"missing\"")),
        ),
        (
            "UEFI appliance",
            "ova",
            ova(&DESCRIPTOR.replace("vmw:value=\"bios\"", "vmw:value=\"efi\"")),
        ),
        (
            "multiple descriptors",
            "ova",
            tar_fixture(&[
                ("image.ovf", DESCRIPTOR.as_bytes()),
                ("root.raw", &raw_disk()),
                ("notes.ovf", DESCRIPTOR.as_bytes()),
            ]),
        ),
        ("direct OVF as OVA", "ova", DESCRIPTOR.as_bytes().to_vec()),
        ("direct OVF as raw", "raw", DESCRIPTOR.as_bytes().to_vec()),
        ("OVA as raw", "raw", valid.clone()),
        ("OVA as qcow2", "qcow2", valid.clone()),
        ("raw as OVA", "ova", raw_disk().to_vec()),
        (
            "missing disk member",
            "ova",
            tar_fixture(&[("image.ovf", DESCRIPTOR.as_bytes())]),
        ),
        (
            "truncated archive",
            "ova",
            valid[..valid.len() - 513].to_vec(),
        ),
        ("bad tar checksum", "ova", invalid_tar_checksum),
        (
            "external entity",
            "ova",
            ova(&DESCRIPTOR.replacen(
                "<Envelope",
                "<!DOCTYPE Envelope SYSTEM 'https://example.com/entity'><Envelope",
                1,
            )),
        ),
    ]
}

#[tokio::test]
async fn image_formats_require_their_declared_structure() {
    assert!(ovf::files(DESCRIPTOR.as_bytes()).is_some());
    let manifest = format!(
        "SHA256(image.ovf)= {}\nSHA256(root.raw)= {}\n",
        sha256(DESCRIPTOR.as_bytes()),
        sha256(&raw_disk()),
    );
    let with_manifest = tar_fixture(&[
        ("image.ovf", DESCRIPTOR.as_bytes()),
        ("root.raw", &raw_disk()),
        ("image.mf", manifest.as_bytes()),
    ]);
    assert!(
        format::validate("ova", with_manifest.as_slice())
            .await
            .is_ok()
    );
    // Put a structural error beyond the previous prefix limit.
    let comment = format!("<!-- {} -->", "x".repeat(5000));
    let large = DESCRIPTOR.replace("<References>", &format!("{comment}<References>"));
    assert!(
        format::validate("ova", ova(&large).as_slice())
            .await
            .is_ok()
    );
    let broken = large.replace("</Envelope>", "</Wrong>");
    assert!(matches!(
        format::validate("ova", ova(&broken).as_slice()).await,
        Err(Error::InvalidSource)
    ));
    assert!(format::validate("raw", raw_disk().as_slice()).await.is_ok());
    let mut qcow2 = [0; 2048];
    qcow2[..8].copy_from_slice(b"QFI\xfb\0\0\0\x02");
    qcow2[23] = 9; // 512-byte clusters.
    qcow2[24..32].copy_from_slice(&1024_u64.to_be_bytes());
    qcow2[39] = 1; // One L1 entry.
    qcow2[40..48].copy_from_slice(&1536_u64.to_be_bytes());
    qcow2[48..56].copy_from_slice(&512_u64.to_be_bytes());
    qcow2[59] = 1; // One refcount table cluster.
    assert!(format::validate("qcow2", qcow2.as_slice()).await.is_ok());
    for (case, extension, bytes) in invalid_formats() {
        let format = if extension == "img" { "raw" } else { extension };
        assert!(
            matches!(
                format::validate(format, bytes.as_slice()).await,
                Err(Error::InvalidSource)
            ),
            "{case}"
        );
    }
}

#[tokio::test]
async fn invalid_sources_have_no_download_side_effects_and_valid_ova_reuses_its_target() {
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
    let images = Fake::default();
    for (case, extension, bytes) in
        invalid_formats()
            .into_iter()
            .chain([("wrong checksum", "ova", ova(DESCRIPTOR))])
    {
        let checksum = if case == "wrong checksum" {
            "ab".repeat(32)
        } else {
            sha256(&bytes)
        };
        let (source, server) = served_source(extension, bytes, &checksum).await;
        let result = download_source(pool, &images, build, &source, "nas").await;
        server.await.unwrap();
        assert!(
            matches!(result, Err(Error::InvalidSource)),
            "{case}: {result:?}"
        );
        assert_eq!(images.state(|state| state.downloads), 0, "{case}");
    }
    let unmodified: bool = sqlx::query_scalar(
        "select import_download_node is null and import_download_storage is null
             and nas_volid is null from image_builds where id = $1",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(unmodified);

    let bytes = ova(DESCRIPTOR);
    let checksum = sha256(&bytes);
    let (source, server) = served_source("ova", bytes, &checksum).await;
    let expected = ("node-1".to_owned(), "nas".to_owned());
    assert_eq!(
        download_source(pool, &images, build, &source, "nas")
            .await
            .unwrap(),
        expected
    );
    server.await.unwrap();
    assert_eq!(images.state(|state| state.downloads), 1);
    let volume: String = sqlx::query_scalar("select nas_volid from image_builds where id = $1")
        .bind(build)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(volume, format!("nas:import/nephos-{build}.ova"));

    // Simulate a replacement lease after the original worker pinned the
    // verified target. The origin is now offline and the configured storage changed.
    assert_eq!(
        download_source(pool, &images, build, &source, "alternate")
            .await
            .unwrap(),
        expected
    );
    assert_eq!(images.state(|state| state.downloads), 1);
    let shared = SharedStorage {
        node: expected.0,
        storage: expected.1,
        vmid_min: nephos_ipam::DEFAULT_VMID_MIN,
        task_timeout: Duration::from_secs(1),
    };
    test_template(
        pool,
        &images,
        &passing_test_boot(),
        &shared,
        fast_config(),
        build,
    )
    .await
    .unwrap();
    let label: String =
        sqlx::query_scalar("select test_result::text from image_builds where id = $1")
            .bind(build)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(label, "full");
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

async fn served_source(
    extension: &str,
    bytes: Vec<u8>,
    checksum: &str,
) -> (Source, tokio::task::JoinHandle<()>) {
    let origin = Url::parse("https://example.com").unwrap();
    let mut source = Source::parse(
        &format!("https://example.com/image.{extension}"),
        checksum,
        &origin,
    )
    .unwrap();
    // Exercise the real HTTP reader without using an external origin.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    source.url = Url::parse(&format!(
        "http://{}/image.{extension}",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let server = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), serve_source(listener, bytes))
            .await
            .unwrap();
    });
    (source, server)
}

async fn serve_source(listener: tokio::net::TcpListener, bytes: Vec<u8>) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        assert!(!line.to_ascii_lowercase().starts_with("range:"));
    }
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
    socket.write_all(&bytes).await.unwrap();
}
