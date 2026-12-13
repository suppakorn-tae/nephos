//! Validates a project image stream before Proxmox can download it.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt};

use super::{Error, ovf};

const TAR_BLOCK: usize = 512;
const MAX_DESCRIPTOR: u64 = 1024 * 1024;

pub(super) async fn validate(
    extension: &str,
    mut reader: impl AsyncRead + Unpin,
) -> Result<(), Error> {
    let valid = match extension {
        "ova" => validate_ova(&mut reader).await,
        "raw" => validate_raw(&mut reader).await,
        "qcow2" => validate_qcow2(&mut reader).await,
        _ => Ok(false),
    };
    match valid {
        Ok(true) => Ok(()),
        Ok(false) => Err(Error::InvalidSource),
        Err(error) => match error
            .into_inner()
            .and_then(|inner| inner.downcast::<reqwest::Error>().ok())
        {
            Some(error) => Err(Error::from(*error)),
            None => Err(Error::InvalidSource),
        },
    }
}

async fn validate_ova(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<bool> {
    // DSP0243 requires the regular USTAR descriptor first and the files in
    // References order. The manifest and certificate can precede or follow them.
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
    let (manifest, certificate) = (format!("{stem}.mf"), format!("{stem}.cert"));
    let mut descriptor = vec![0; size as usize];
    reader.read_exact(&mut descriptor).await?;
    let Some(files) = ovf::files(&descriptor) else {
        return Ok(false);
    };
    if files
        .iter()
        .any(|file| file.name == manifest || file.name == certificate)
        || !zeroes(reader, tar_padding(size)).await?
    {
        return Ok(false);
    }

    reader.read_exact(&mut block).await?;
    let metadata_at_start = skip_metadata(reader, &mut block, &manifest, &certificate).await?;

    for file in files {
        let Some((name, size)) = tar_member(&block) else {
            return Ok(false);
        };
        if name != file.name
            || size == 0
            || file.size.is_some_and(|expected| expected != size)
            || !skip_member(reader, size).await?
        {
            return Ok(false);
        }
        reader.read_exact(&mut block).await?;
    }
    if !metadata_at_start {
        skip_metadata(reader, &mut block, &manifest, &certificate).await?;
    }
    // Reject extra members, duplicate descriptors, truncated archives and any
    // nonzero bytes after the two end-of-archive blocks.
    Ok(block == [0; TAR_BLOCK]
        && zeroes(reader, TAR_BLOCK as u64).await?
        && zeroes(reader, u64::MAX).await?)
}

async fn skip_metadata(
    reader: &mut (impl AsyncRead + Unpin),
    block: &mut [u8; TAR_BLOCK],
    manifest: &str,
    certificate: &str,
) -> io::Result<bool> {
    let mut found_manifest = false;
    for metadata in [manifest, certificate] {
        let Some((name, size)) = tar_member(block) else {
            break;
        };
        if name != metadata {
            break;
        }
        if size == 0 || !skip_member(reader, size).await? {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        found_manifest = true;
        reader.read_exact(block).await?;
    }
    Ok(found_manifest)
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

async fn skip_member(reader: &mut (impl AsyncRead + Unpin), size: u64) -> io::Result<bool> {
    Ok(
        tokio::io::copy(&mut reader.take(size), &mut tokio::io::sink()).await? == size
            && zeroes(reader, tar_padding(size)).await?,
    )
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

async fn validate_raw(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<bool> {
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
    Ok(len.is_multiple_of(512)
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

async fn validate_qcow2(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<bool> {
    let mut prefix = [0; 72];
    reader.read_exact(&mut prefix).await?;
    let Some((cluster_size, minimum_size)) = qcow2_header(&prefix) else {
        return Ok(false);
    };
    let mut header_size = prefix.len() as u64;
    if prefix[7] == 3 {
        let mut v3 = [0; 32];
        reader.read_exact(&mut v3).await?;
        header_size += v3.len() as u64;
        let length = u64::from(u32::from_be_bytes([v3[28], v3[29], v3[30], v3[31]]));
        // The external data file flag would make the image depend on a second file.
        if v3[7] & 4 != 0 || !(header_size..=cluster_size).contains(&length) {
            return Ok(false);
        }
    }
    let len = header_size + tokio::io::copy(reader, &mut tokio::io::sink()).await?;
    Ok(len >= minimum_size)
}

fn qcow2_header(prefix: &[u8; 72]) -> Option<(u64, u64)> {
    let cluster_bits = u32::from_be_bytes(prefix[20..24].try_into().ok()?);
    let virtual_size = u64::from_be_bytes(prefix[24..32].try_into().ok()?);
    if prefix[..4] != *b"QFI\xfb"
        || !matches!(prefix[4..8], [0, 0, 0, 2 | 3])
        || prefix[8..16] != [0; 8] // No external backing file.
        || !(9..=21).contains(&cluster_bits)
        || virtual_size == 0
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
