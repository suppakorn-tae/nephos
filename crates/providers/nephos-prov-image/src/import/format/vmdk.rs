//! Checks the self-contained stream-optimized VMDK profile used in OVAs.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt};

use super::ovf::Disk;

const SECTOR: u64 = 512;
const GD_AT_END: u64 = u64::MAX;

pub(super) async fn validate(
    reader: &mut (impl AsyncRead + Unpin),
    disk: &Disk,
    size: u64,
) -> io::Result<bool> {
    let mut header = [0; SECTOR as usize];
    reader.read_exact(&mut header).await?;
    if !size.is_multiple_of(SECTOR) || !sparse_header(&header, disk.capacity) {
        return Ok(false);
    }
    let sectors = size / SECTOR;
    let grain_size = field(&header, 20);
    let descriptor_start = field(&header, 28);
    let descriptor_size = field(&header, 36);
    let directory = field(&header, 56);
    let overhead = field(&header, 64);
    let Some(descriptor_end) = descriptor_start.checked_add(descriptor_size) else {
        return Ok(false);
    };
    if !grain_size.is_power_of_two()
        || descriptor_start == 0
        || !(1..=128).contains(&descriptor_size)
        || descriptor_end > overhead
        || overhead > sectors
        || (directory != GD_AT_END && !(descriptor_end..overhead).contains(&directory))
    {
        return Ok(false);
    }
    if !skip(reader, (descriptor_start - 1) * SECTOR).await? {
        return Ok(false);
    }
    let mut descriptor = vec![0; (descriptor_size * SECTOR) as usize];
    reader.read_exact(&mut descriptor).await?;
    if !embedded_descriptor(&descriptor, disk) {
        return Ok(false);
    }

    if directory == GD_AT_END {
        let Some(footer) = sectors.checked_sub(3).filter(|pos| *pos >= overhead) else {
            return Ok(false);
        };
        if !skip(reader, (footer - descriptor_end) * SECTOR).await? {
            return Ok(false);
        }
        let mut marker = [0; SECTOR as usize];
        let mut footer_header = [0; SECTOR as usize];
        let mut eos = [0; SECTOR as usize];
        reader.read_exact(&mut marker).await?;
        reader.read_exact(&mut footer_header).await?;
        reader.read_exact(&mut eos).await?;
        return Ok(
            marker[..16] == [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0]
                && footer_header[..56] == header[..56]
                && footer_header[64..79] == header[64..79]
                && (overhead..footer).contains(&field(&footer_header, 56))
                && eos == [0; SECTOR as usize],
        );
    }

    skip(reader, (sectors - descriptor_end) * SECTOR).await
}

fn sparse_header(header: &[u8; SECTOR as usize], capacity: u64) -> bool {
    let flags = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    header[..4] == *b"KDMV"
        && matches!(header[4..8], [1 | 3, 0, 0, 0])
        && flags & 0x30000 == 0x30000 // Compressed grains with markers.
        && field(header, 12).checked_mul(SECTOR) == Some(capacity)
        && header[44..48] == [0, 2, 0, 0] // 512 entries per grain table.
        && header[77..79] == [1, 0] // Deflate.
}

fn embedded_descriptor(bytes: &[u8], disk: &Disk) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let text = text.trim_end_matches('\0');
    if text
        .bytes()
        .any(|byte| byte.is_ascii_control() && !b"\r\n\t".contains(&byte))
    {
        return false;
    }
    let expected_extent = format!("RW {} SPARSE \"{}\"", disk.capacity / SECTOR, disk.name);
    let (mut version, mut create_type, mut no_parent, mut extent) = (false, false, false, false);
    for line in text.lines().map(str::trim_ascii) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with("RW ") && !extent {
            extent = line == expected_extent;
            if !extent {
                return false;
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return false;
        };
        let value = value.trim_ascii();
        match key.trim_ascii() {
            "version" if !version && value == "1" => version = true,
            "createType" if !create_type && value == "\"streamOptimized\"" => create_type = true,
            "parentCID" if !no_parent && value == "ffffffff" => no_parent = true,
            "CID" if value.len() == 8 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) => {}
            key if key.starts_with("ddb.") && !value.contains('\0') => {}
            _ => return false,
        }
    }
    version && create_type && no_parent && extent
}

fn field(header: &[u8; SECTOR as usize], offset: usize) -> u64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&header[offset..offset + 8]);
    u64::from_le_bytes(bytes)
}

async fn skip(reader: &mut (impl AsyncRead + Unpin), size: u64) -> io::Result<bool> {
    Ok(tokio::io::copy(&mut reader.take(size), &mut tokio::io::sink()).await? == size)
}
