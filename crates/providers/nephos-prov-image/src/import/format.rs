//! Validates a staged project image before it is sent to Proxmox.

use std::io;

mod manifest;
mod vmdk;

use futures::TryStreamExt;
use tokio_util::io::{ReaderStream, StreamReader};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, SeekFrom};

use super::{
    Error,
    ovf::{self, DiskFormat},
};
use manifest::Digests;

const TAR_BLOCK: usize = 512;
const MAX_DESCRIPTOR: u64 = 1024 * 1024;

pub(super) async fn validate(
    extension: &str,
    mut reader: impl AsyncRead + AsyncSeek + Unpin,
) -> Result<(), Error> {
    let valid = match extension {
        "ova" => validate_ova(&mut reader).await,
        "raw" => validate_raw(&mut reader, None).await,
        "qcow2" => validate_qcow2(&mut reader, None).await,
        _ => Ok(false),
    };
    match valid {
        Ok(true) => Ok(()),
        Ok(false) => Err(Error::InvalidSource),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
            ) =>
        {
            Err(Error::InvalidSource)
        }
        Err(error) => Err(Error::Stage(error)),
    }
}

async fn validate_ova(reader: &mut (impl AsyncRead + AsyncSeek + Unpin)) -> io::Result<bool> {
    // A USTAR descriptor comes first. The manifest may precede or follow the disk.
    let mut block = [0; TAR_BLOCK];
    reader.read_exact(&mut block).await?;
    let Some((name, size)) = tar_member(&block) else {
        return Ok(false);
    };
    let Some(stem) = name
        .strip_suffix(".ovf")
        .filter(|stem| ovf::identifier(stem))
    else {
        return Ok(false);
    };
    if size == 0 || size > MAX_DESCRIPTOR {
        return Ok(false);
    }
    let (descriptor_name, manifest_name) = (name.to_owned(), format!("{stem}.mf"));
    let mut descriptor = vec![0; size as usize];
    reader.read_exact(&mut descriptor).await?;
    let Some(disk) = ovf::disk(&descriptor) else {
        return Ok(false);
    };
    if !zeroes(reader, tar_padding(size)).await? {
        return Ok(false);
    }

    reader.read_exact(&mut block).await?;
    let mut manifest = read_manifest(reader, &mut block, &manifest_name).await?;
    let Some((name, size)) = tar_member(&block) else {
        return Ok(false);
    };
    if name != disk.name || size == 0 || disk.size.is_some_and(|expected| expected != size) {
        return Ok(false);
    }
    let disk_start = reader.stream_position().await?;
    let mut digests = Digests::default();
    let mut member = reader.take(size);
    let mut payload = StreamReader::new(ReaderStream::new(&mut member).map_ok(|bytes| {
        digests.update(&bytes);
        bytes
    }));
    let valid = match disk.format {
        DiskFormat::Raw => validate_raw(&mut payload, Some(disk.capacity)).await?,
        DiskFormat::Qcow2 => validate_qcow2(&mut payload, Some(disk.capacity)).await?,
        DiskFormat::StreamOptimized => {
            tokio::io::copy(&mut payload, &mut tokio::io::sink()).await? == size
        }
    };
    if !valid || member.limit() != 0 {
        return Ok(false);
    }
    if matches!(disk.format, DiskFormat::StreamOptimized) {
        let disk_end = reader.stream_position().await?;
        if !vmdk::validate(reader, &disk, disk_start, size).await? {
            return Ok(false);
        }
        reader.seek(SeekFrom::Start(disk_end)).await?;
    }
    if !zeroes(reader, tar_padding(size)).await? {
        return Ok(false);
    }

    reader.read_exact(&mut block).await?;
    if manifest.is_none() {
        manifest = read_manifest(reader, &mut block, &manifest_name).await?;
    }
    if let Some(manifest) = manifest {
        let mut descriptor_digests = Digests::default();
        descriptor_digests.update(&descriptor);
        if !manifest::verify(
            &manifest,
            (&descriptor_name, descriptor_digests),
            (&disk.name, digests),
        ) {
            return Ok(false);
        }
    }
    // This profile has no certificate verification. Any certificate or other
    // extra member fails the end-of-archive check.
    Ok(block == [0; TAR_BLOCK]
        && zeroes(reader, TAR_BLOCK as u64).await?
        && zeroes(reader, u64::MAX).await?)
}

async fn read_manifest(
    reader: &mut (impl AsyncRead + Unpin),
    block: &mut [u8; TAR_BLOCK],
    manifest: &str,
) -> io::Result<Option<Vec<u8>>> {
    const MAX_MANIFEST: u64 = 4096;
    let Some((name, size)) = tar_member(block) else {
        return Ok(None);
    };
    if name != manifest {
        return Ok(None);
    }
    if size == 0 || size > MAX_MANIFEST {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    let mut bytes = vec![0; size as usize];
    reader.read_exact(&mut bytes).await?;
    if !zeroes(reader, tar_padding(size)).await? {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    reader.read_exact(block).await?;
    Ok(Some(bytes))
}

fn tar_member(block: &[u8; TAR_BLOCK]) -> Option<(&str, u64)> {
    let header = tar::Header::from_byte_slice(block);
    let ustar = header.as_ustar()?;
    if !header.entry_type().is_file() || ustar.prefix[0] != 0 || ustar.linkname[0] != 0 {
        return None;
    }
    let checksum: u32 = block[..148]
        .iter()
        .chain(&block[156..])
        .copied()
        .map(u32::from)
        .sum();
    if header.cksum().ok()? != checksum + 8 * u32::from(b' ') {
        return None;
    }
    let name = std::str::from_utf8(ustar.name.split(|byte| *byte == 0).next()?).ok()?;
    if !ovf::identifier(name) {
        return None;
    }
    let size = std::str::from_utf8(&ustar.size)
        .ok()?
        .trim_matches(['\0', ' ']);
    if !size.bytes().all(|byte| matches!(byte, b'0'..=b'7')) {
        return None;
    }
    Some((name, u64::from_str_radix(size, 8).ok()?))
}

fn tar_padding(size: u64) -> u64 {
    (TAR_BLOCK as u64 - size % TAR_BLOCK as u64) % TAR_BLOCK as u64
}

async fn zeroes(reader: &mut (impl AsyncRead + Unpin), count: u64) -> io::Result<bool> {
    let mut bytes = [0; 8192];
    let mut reader = reader.take(count);
    loop {
        let read = reader.read(&mut bytes).await?;
        if read == 0 {
            return Ok(if count == u64::MAX {
                (count - reader.limit()).is_multiple_of(TAR_BLOCK as u64)
            } else {
                reader.limit() == 0
            });
        }
        if bytes[..read].iter().any(|byte| *byte != 0) {
            return Ok(false);
        }
    }
}

async fn validate_raw(
    reader: &mut (impl AsyncRead + Unpin),
    capacity: Option<u64>,
) -> io::Result<bool> {
    // Raw has no container signature. Require a partitioned disk, so text,
    // archives and arbitrary unrecognized bytes have no default format.
    let mut sectors = [0; 1024];
    reader.read_exact(&mut sectors).await?;
    if sectors[510..512] != [0x55, 0xaa] {
        return Ok(false);
    }
    let len = tokio::io::copy(reader, &mut tokio::io::sink()).await? + sectors.len() as u64;
    let end_sector = len / 512;
    let mut partitions = sectors[446..510]
        .as_chunks::<16>()
        .0
        .iter()
        .filter(|entry| entry[4] != 0)
        .peekable();
    if partitions.peek().is_none() {
        return Ok(false);
    }
    Ok(capacity.is_none_or(|capacity| capacity == len)
        && len.is_multiple_of(512)
        && partitions.all(|entry| {
            let start = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]);
            let count = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]);
            matches!(entry[0], 0 | 0x80)
                && start > 0
                && count > 0
                && u64::from(start) + u64::from(count) <= end_sector
                && (entry[4] != 0xee || start == 1 && sectors[512..520] == *b"EFI PART")
        }))
}

async fn validate_qcow2(
    reader: &mut (impl AsyncRead + Unpin),
    capacity: Option<u64>,
) -> io::Result<bool> {
    let mut prefix = [0; 72];
    reader.read_exact(&mut prefix).await?;
    let Some((cluster_size, minimum_size)) = qcow2_header(&prefix, capacity) else {
        return Ok(false);
    };
    let mut header_size = prefix.len() as u64;
    let mut l2_entry_bytes = 8;
    if prefix[7] == 3 {
        let mut v3 = [0; 32];
        reader.read_exact(&mut v3).await?;
        header_size += v3.len() as u64;
        let length = u64::from(u32::from_be_bytes([v3[28], v3[29], v3[30], v3[31]]));
        // The external data file flag would make the image depend on a second file.
        if v3[7] & 4 != 0 || !(header_size..=cluster_size).contains(&length) {
            return Ok(false);
        }
        if v3[7] & 16 != 0 {
            l2_entry_bytes = 16;
        }
    }
    let l1_entries = u64::from(u32::from_be_bytes([
        prefix[36], prefix[37], prefix[38], prefix[39],
    ]));
    let virtual_size = u64::from_be_bytes([
        prefix[24], prefix[25], prefix[26], prefix[27], prefix[28], prefix[29], prefix[30],
        prefix[31],
    ]);
    let l1_coverage = cluster_size * (cluster_size / l2_entry_bytes);
    if l1_entries < virtual_size.div_ceil(l1_coverage) {
        return Ok(false);
    }
    let len = header_size + tokio::io::copy(reader, &mut tokio::io::sink()).await?;
    Ok(len >= minimum_size)
}

fn qcow2_header(prefix: &[u8; 72], capacity: Option<u64>) -> Option<(u64, u64)> {
    let cluster_bits = u32::from_be_bytes(prefix[20..24].try_into().ok()?);
    let virtual_size = u64::from_be_bytes(prefix[24..32].try_into().ok()?);
    if prefix[..4] != *b"QFI\xfb"
        || !matches!(prefix[4..8], [0, 0, 0, 2 | 3])
        || prefix[8..16] != [0; 8] // No external backing file.
        || !(9..=21).contains(&cluster_bits)
        || virtual_size == 0
        || capacity.is_some_and(|capacity| capacity != virtual_size)
    {
        return None;
    }
    let cluster = 1_u64 << cluster_bits;
    let l1_size = u64::from(u32::from_be_bytes(prefix[36..40].try_into().ok()?)) * 8;
    let l1_offset = u64::from_be_bytes(prefix[40..48].try_into().ok()?);
    let refcount_offset = u64::from_be_bytes(prefix[48..56].try_into().ok()?);
    let refcount_size = u64::from(u32::from_be_bytes(prefix[56..60].try_into().ok()?)) * cluster;
    if [l1_offset, refcount_offset]
        .iter()
        .any(|offset| *offset < cluster || !offset.is_multiple_of(cluster))
        || l1_size == 0
        || refcount_size == 0
    {
        return None;
    }
    let minimum_size = l1_offset
        .checked_add(l1_size)?
        .max(refcount_offset.checked_add(refcount_size)?);
    Some((cluster, minimum_size))
}
