//! Project imports persist test-boot failures with the existing provider fakes.
mod oversize;
mod recovery;
mod regressions;
mod uploads;

use std::io::Cursor;

use super::*;
use crate::download::tests::Fake;
use crate::testboot::tests::{fast_config, interrupted_test_boot, passing_test_boot};
use crate::testutil::fresh_db;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

async fn seed_project_build(pool: &PgPool, volume: Option<&str>) -> Uuid {
    sqlx::query_scalar(
        "with p as (insert into projects (name) values ('images') returning id),
         r as (insert into image_releases (project_id, distro, release, display_name)
               select id, 'custom', 'custom-image', 'Custom image' from p returning id)
         insert into image_builds (release_id, serial, reason, nas_volid, import_url, import_download_node, import_download_storage)
         select id, '1', 'manual', $1, 'https://example.com/image.qcow2', case when $1::text is not null then 'node-1' end, case when $1::text is not null then 'nas' end from r
         returning id",
    )
    .bind(volume)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn replacement_lease_cleans_up_the_persisted_test_clone_for_a_deleting_project() {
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
    let vms = interrupted_test_boot();
    let config = fast_config();
    let vmid = {
        let boot = test_template(pool, &images, &vms, &shared, config.clone(), build);
        tokio::pin!(boot);
        tokio::select! {
            result = &mut boot => panic!("clone did not wait: {result:?}"),
            () = async {
                while !vms.clone_started() {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        // Start deletion after the clone request, then drop the worker lease.
        sqlx::query_scalar::<_, i32>(
            "with deleting as (update projects set deleting_at = now() where name = 'images')
             select import_test_vmid from image_builds where id = $1 and test_result = 'pending'",
        )
        .bind(build)
        .fetch_one(pool)
        .await
        .unwrap()
    };

    assert!(
        !mark_failed(&mut pool.acquire().await.unwrap(), build)
            .await
            .unwrap()
    );
    sqlx::query("update vmids set allocated_at = now() - interval '1 day' where vmid = $1")
        .bind(vmid)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(nephos_ipam::reap_orphan_vmid(pool, 0).await.unwrap(), 0);

    assert!(matches!(
        resume_test_boot(pool, &vms, &config, build).await,
        Err(Error::TestBoot(crate::testboot::Error::Pve(
            pve_client::Error::Locked { .. }
        )))
    ));
    assert!(!vms.clone_deleted());
    vms.finish_clone();

    let result = resume_test_boot(pool, &vms, &config, build).await;
    assert!(matches!(result, Err(Error::InterruptedTestBoot)));
    assert!(vms.clone_deleted());
    assert!(resume_test_boot(pool, &vms, &config, build).await.is_ok());
    let calls = vms.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("clone "))
            .count(),
        1
    );
    assert!(calls.contains(&format!("recover {vmid}")));
    assert!(calls.contains(&format!("delete {vmid}")));

    let (label, released): (String, bool) = sqlx::query_as(
        "select test_result::text, tested_at is not null and import_test_vmid is null
             and not exists (select 1 from vmids where vmid = $2) from image_builds where id = $1",
    )
    .bind(build)
    .bind(vmid)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((label.as_str(), released), ("failed", true));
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

fn vmdk_descriptor() -> String {
    DESCRIPTOR
        .replace("root.raw", "root.vmdk")
        .replace("size=\"1024\"", "size=\"65536\"")
        .replace("capacity=\"1024\"", "capacity=\"1048576\"")
        .replace("/formats/raw", "/formats/vmdk#streamOptimized")
}

fn stream_optimized_disk() -> Vec<u8> {
    // Empty 1 MiB extent, with the header and grain directories at the front.
    const SECTOR: usize = 512;
    let mut disk = vec![0; 128 * SECTOR];
    disk[..4].copy_from_slice(b"KDMV");
    disk[4..8].copy_from_slice(&3_u32.to_le_bytes());
    disk[8..12].copy_from_slice(&0x0003_0003_u32.to_le_bytes());
    for (offset, value) in [
        (12, 2048_u64),
        (20, 128),
        (28, 1),
        (36, 20),
        (48, 21),
        (56, 26),
        (64, 128),
    ] {
        disk[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    disk[44..48].copy_from_slice(&512_u32.to_le_bytes());
    disk[73..79].copy_from_slice(b"\n \r\n\x01\0");
    let descriptor = b"# Disk DescriptorFile\nversion=1\nCID=123abcd\nparentCID=ffffffff\ncreateType=\"streamOptimized\"\nRW 2048 SPARSE \"root.vmdk\"\n";
    disk[SECTOR..SECTOR + descriptor.len()].copy_from_slice(descriptor);
    disk[21 * SECTOR..21 * SECTOR + 4].copy_from_slice(&22_u32.to_le_bytes());
    disk[26 * SECTOR..26 * SECTOR + 4].copy_from_slice(&27_u32.to_le_bytes());
    disk
}

fn stream_optimized_disk_with_footer() -> Vec<u8> {
    const SECTOR: usize = 512;
    let mut disk = stream_optimized_disk();
    disk.resize(133 * SECTOR, 0);
    disk[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
    for (sector, kind) in [(128, 2_u32), (130, 3)] {
        disk[sector * SECTOR] = 1;
        disk[sector * SECTOR + 12..sector * SECTOR + 16].copy_from_slice(&kind.to_le_bytes());
    }
    disk.copy_within(..SECTOR, 131 * SECTOR);
    disk[131 * SECTOR + 56..131 * SECTOR + 64].copy_from_slice(&129_u64.to_le_bytes());
    disk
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

fn qcow2_ova(disk: &[u8]) -> Vec<u8> {
    let descriptor = DESCRIPTOR
        .replace("root.raw", "root.qcow2")
        .replace("size=\"1024\"", &format!("size=\"{}\"", disk.len()))
        .replace("/formats/raw", "/formats/qcow2");
    tar_fixture(&[("image.ovf", descriptor.as_bytes()), ("root.qcow2", disk)])
}

fn invalid_formats() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let html = b"<!DOCTYPE\nhtml><html><body>Error</body></html>";
    let valid = ova(DESCRIPTOR);
    let mut invalid_tar_checksum = valid.clone();
    invalid_tar_checksum[40] ^= 1;
    let mut short_l1 = qcow2_fixture();
    short_l1[24..32].copy_from_slice(&65536_u64.to_be_bytes());
    let mut missing_refcount_block = qcow2_fixture();
    missing_refcount_block[512..520].fill(0);
    let mut aliased_refcount_block = qcow2_fixture();
    aliased_refcount_block[520..528].copy_from_slice(&1024_u64.to_be_bytes());
    let mut missing_l1_refcount = qcow2_fixture();
    missing_l1_refcount[1030..1032].fill(0);
    let mut missing_data_refcount = qcow2_with_data();
    missing_data_refcount[1034..1036].fill(0);
    let mut leaked_cluster = qcow2_with_data();
    leaked_cluster[2048..2056].fill(0);
    let vmdk_archive = |disk: &[u8]| {
        tar_fixture(&[
            ("image.ovf", vmdk_descriptor().as_bytes()),
            ("root.vmdk", disk),
        ])
    };
    let mut bad_directory = stream_optimized_disk();
    bad_directory[26 * 512..26 * 512 + 4].copy_from_slice(&127_u32.to_le_bytes());
    let mut bad_table = stream_optimized_disk();
    bad_table[27 * 512..27 * 512 + 4].copy_from_slice(&128_u32.to_le_bytes());
    vec![
        ("QCOW2 L1 cannot cover capacity", "qcow2", short_l1.to_vec()),
        ("QCOW2 missing refcount block", "qcow2", missing_refcount_block.to_vec()),
        ("QCOW2 refcount blocks alias", "qcow2", aliased_refcount_block.to_vec()),
        ("QCOW2 missing L1 refcount", "qcow2", missing_l1_refcount.to_vec()),
        ("QCOW2 missing data refcount", "qcow2", missing_data_refcount),
        ("QCOW2 leaked data cluster", "qcow2", leaked_cluster),
        ("OVA disk missing L1 refcount", "ova", qcow2_ova(&missing_l1_refcount)),
        ("VMDK grain table lies outside metadata", "ova", vmdk_archive(&bad_directory)),
        ("VMDK grain lies outside extent", "ova", vmdk_archive(&bad_table)),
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
            "unknown hardware bound",
            "ova",
            ova(&DESCRIPTOR.replacen("<Item>", r#"<Item ovf:bound="unexpected">"#, 1)),
        ),
        (
            "minimum hardware range marker",
            "ova",
            ova(&DESCRIPTOR.replacen("<Item>", r#"<Item ovf:bound="min">"#, 1)),
        ),
        (
            "maximum hardware range marker",
            "ova",
            ova(&DESCRIPTOR.replacen("<Item>", r#"<Item ovf:bound="max">"#, 1)),
        ),
        (
            "disk contents are not raw",
            "ova",
            tar_fixture(&[("image.ovf", DESCRIPTOR.as_bytes()), ("root.raw", &[0; 1024])]),
        ),
        (
            "disk contents are not VMDK",
            "ova",
            tar_fixture(&[
                ("image.ovf", vmdk_descriptor().as_bytes()),
                ("root.vmdk", &[0; 65536]),
            ]),
        ),
        (
            "descriptor format disagrees with disk",
            "ova",
            ova(&DESCRIPTOR.replace("/formats/raw", "/formats/qcow2")),
        ),
        (
            "invalid manifest",
            "ova",
            ova_with_metadata("image.mf", b"invalid manifest"),
        ),
        (
            "incorrect disk digest",
            "ova",
            ova_with_metadata("image.mf", manifest(&[0; 1024]).as_bytes()),
        ),
        (
            "missing disk digest",
            "ova",
            ova_with_metadata("image.mf", format!("SHA256(image.ovf)= {}\n", sha256(DESCRIPTOR.as_bytes())).as_bytes()),
        ),
        (
            "unsupported signed archive metadata",
            "ova",
            tar_fixture(&[
                ("image.ovf", DESCRIPTOR.as_bytes()),
                ("image.mf", manifest(&raw_disk()).as_bytes()),
                ("image.cert", b"invalid certificate"),
                ("root.raw", &raw_disk()),
            ]),
        ),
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
    assert!(ovf::disk(DESCRIPTOR.as_bytes()).is_some());
    let normal = DESCRIPTOR.replace("<Item>", r#"<Item ovf:bound="normal">"#);
    assert!(ovf::disk(normal.as_bytes()).is_some());
    for entries in [
        [
            ("image.mf", manifest(&raw_disk()).into_bytes()),
            ("root.raw", raw_disk().to_vec()),
        ],
        [
            ("root.raw", raw_disk().to_vec()),
            ("image.mf", manifest(&raw_disk()).into_bytes()),
        ],
    ] {
        let archive = tar_fixture(&[
            ("image.ovf", DESCRIPTOR.as_bytes()),
            (entries[0].0, &entries[0].1),
            (entries[1].0, &entries[1].1),
        ]);
        assert!(format::validate("ova", Cursor::new(archive)).await.is_ok());
    }
    use sha1::{Digest, Sha1};
    let sha1 = |bytes: &[u8]| hex::encode(Sha1::digest(bytes));
    let legacy_manifest = format!(
        "SHA1(image.ovf) = {}\nSHA1(root.raw) = {}\n",
        sha1(DESCRIPTOR.as_bytes()),
        sha1(&raw_disk()),
    );
    let archive = ova_with_metadata("image.mf", legacy_manifest.as_bytes());
    assert!(format::validate("ova", Cursor::new(archive)).await.is_ok());
    for vmdk in [stream_optimized_disk(), stream_optimized_disk_with_footer()] {
        let descriptor = vmdk_descriptor().replace("65536", &vmdk.len().to_string());
        let archive = tar_fixture(&[("image.ovf", descriptor.as_bytes()), ("root.vmdk", &vmdk)]);
        assert!(format::validate("ova", Cursor::new(archive)).await.is_ok());
    }
    // Put a structural error beyond the previous prefix limit.
    let comment = format!("<!-- {} -->", "x".repeat(5000));
    let large = DESCRIPTOR.replace("<References>", &format!("{comment}<References>"));
    assert!(
        format::validate("ova", Cursor::new(ova(&large)))
            .await
            .is_ok()
    );
    let broken = large.replace("</Envelope>", "</Wrong>");
    assert!(matches!(
        format::validate("ova", Cursor::new(ova(&broken))).await,
        Err(Error::InvalidSource)
    ));
    assert!(
        format::validate("raw", Cursor::new(raw_disk()))
            .await
            .is_ok()
    );
    let qcow2 = qcow2_fixture();
    assert!(format::validate("qcow2", Cursor::new(qcow2)).await.is_ok());
    assert!(
        format::validate("qcow2", Cursor::new(qcow2_with_data()))
            .await
            .is_ok()
    );
    assert!(
        format::validate("ova", Cursor::new(qcow2_ova(&qcow2)))
            .await
            .is_ok()
    );
    for (case, extension, bytes) in invalid_formats() {
        let format = if extension == "img" { "raw" } else { extension };
        assert!(
            matches!(
                format::validate(format, Cursor::new(bytes)).await,
                Err(Error::InvalidSource)
            ),
            "{case}"
        );
    }
}

fn qcow2_fixture() -> [u8; 2048] {
    let mut qcow2 = [0; 2048];
    qcow2[..8].copy_from_slice(b"QFI\xfb\0\0\0\x02");
    qcow2[23] = 9; // 512-byte clusters.
    qcow2[24..32].copy_from_slice(&1024_u64.to_be_bytes());
    qcow2[39] = 1; // One L1 entry.
    qcow2[40..48].copy_from_slice(&1536_u64.to_be_bytes());
    qcow2[48..56].copy_from_slice(&512_u64.to_be_bytes());
    qcow2[59] = 1; // One refcount table cluster.
    qcow2[512..520].copy_from_slice(&1024_u64.to_be_bytes());
    // The header, refcount table, refcount block and L1 each own one cluster.
    qcow2[1024..1032].copy_from_slice(&[0, 1, 0, 1, 0, 1, 0, 1]);
    qcow2
}

fn qcow2_with_data() -> Vec<u8> {
    let mut qcow2 = qcow2_fixture().to_vec();
    qcow2.resize(3072, 0);
    qcow2[1536..1544].copy_from_slice(&(2048_u64 | 1 << 63).to_be_bytes());
    qcow2[2048..2056].copy_from_slice(&(2560_u64 | 1 << 63).to_be_bytes());
    qcow2[1032..1036].copy_from_slice(&[0, 1, 0, 1]);
    qcow2[2560] = 45;
    qcow2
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
    let directory = tempfile::tempdir().unwrap();
    let mount = Some(directory.path());
    images.state(|state| state.project_image_directory = Some(directory.path().to_owned()));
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
        let result = download_source(pool, &images, build, &source, "nas", mount).await;
        server.await.unwrap();
        assert!(
            matches!(result, Err(Error::InvalidSource)),
            "{case}: {result:?}"
        );
        assert_eq!(
            images.state(|s| (s.downloads, s.project_transfer_checks)),
            (0, 0),
            "{case}"
        );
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
    images.state(|state| state.hold_project_copy = true);
    assert!(matches!(
        download_source(pool, &images, build, &source, "nas", mount).await,
        Err(Error::TransferPending(PveError::TaskTimeout { .. }))
    ));
    server.await.unwrap();
    assert_eq!(images.state(|state| state.downloads), 1);
    assert!(
        !mark_failed(&mut pool.acquire().await.unwrap(), build)
            .await
            .unwrap()
    );
    let pending: bool = sqlx::query_scalar(
        "select test_result = 'pending' and nas_volid is null from image_builds where id = $1",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(pending);

    assert!(matches!(
        download_source(pool, &images, build, &source, "alternate", mount).await,
        Err(Error::CopyPending)
    ));
    // The copy worker vanished before finishing. Its reserved filename remains.
    images.state(|state| state.hold_project_copy = false);
    tokio::fs::write(directory.path().join(source.filename(build)), b"partial")
        .await
        .unwrap();
    let (source, repair_server) = served_source("ova", ova(DESCRIPTOR), &checksum).await;
    assert_eq!(
        download_source(pool, &images, build, &source, "alternate", mount)
            .await
            .unwrap(),
        expected
    );
    repair_server.await.unwrap();
    let volume: String = sqlx::query_scalar("select nas_volid from image_builds where id = $1")
        .bind(build)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(volume, format!("nas:import/nephos-{build}.ova"));

    // Simulate a replacement lease after the original worker pinned the
    // verified target. The origin is now offline and the configured storage changed.
    assert_eq!(
        download_source(pool, &images, build, &source, "alternate", mount)
            .await
            .unwrap(),
        expected
    );
    assert_eq!(images.state(|state| state.downloads), 2);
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

fn ova_with_metadata(name: &str, bytes: &[u8]) -> Vec<u8> {
    tar_fixture(&[
        ("image.ovf", DESCRIPTOR.as_bytes()),
        ("root.raw", &raw_disk()),
        (name, bytes),
    ])
}

fn manifest(disk: &[u8]) -> String {
    format!(
        "SHA256(image.ovf)= {}\nSHA256(root.raw)= {}\n",
        sha256(DESCRIPTOR.as_bytes()),
        sha256(disk),
    )
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

#[tokio::test]
async fn source_staging_does_not_follow_redirects() {
    use tokio::net::TcpListener;
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let destination = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let allowed = Url::parse("https://example.com").unwrap();
    let mut source = Source::parse(
        "https://example.com/disk.raw",
        &sha256(&raw_disk()),
        &allowed,
    )
    .unwrap();
    source.url = Url::parse(&format!("http://{}/disk.raw", origin.local_addr().unwrap())).unwrap();
    let location = destination.local_addr().unwrap();
    let serve = async {
        let (socket, _) = origin.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
        }
        socket.get_mut().write_all(
            format!("HTTP/1.1 302 Found\r\nLocation: http://{location}/disk.raw\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
        ).await.unwrap();
    };
    let stage = async {
        tokio::select! {
        _ = destination.accept() => panic!("source staging followed the redirect"),
        ((), result) = async { tokio::join!(serve, source.stage()) } => {
            assert!(matches!(result, Err(Error::InvalidSource)));
        }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), stage)
        .await
        .unwrap();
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
