//! Checks the self-contained stream-optimized VMDK profile used in OVAs.

use std::{collections::BTreeMap, io, ops::Range};

use flate2::{Decompress, FlushDecompress, Status};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, SeekFrom};

use super::ovf::Disk;

const SECTOR: u64 = 512;
const GD_AT_END: u64 = u64::MAX;
const TABLE_ENTRIES: u64 = 512;
const TABLE_SECTORS: u64 = TABLE_ENTRIES * 4 / SECTOR;
// Grain and metadata extents share a fixed budget, regardless of disk size.
const MAX_EXTENT_ENTRIES: usize = 1 << 20;
#[cfg(test)]
const EXTENT_BUDGET: usize = 32;
#[cfg(not(test))]
const EXTENT_BUDGET: usize = MAX_EXTENT_ENTRIES;

pub(super) async fn validate(
    reader: &mut (impl AsyncRead + AsyncSeek + Unpin),
    disk: &Disk,
    start: u64,
    size: u64,
) -> io::Result<bool> {
    let mut header = [0; SECTOR as usize];
    if size < SECTOR || !size.is_multiple_of(SECTOR) {
        return Ok(false);
    }
    read_at(reader, start, 0, &mut header).await?;
    if !sparse_header(&header, disk.capacity) {
        return Ok(false);
    }
    let sectors = size / SECTOR;
    let capacity = field(&header, 12);
    let grain_size = field(&header, 20);
    let descriptor_start = field(&header, 28);
    let descriptor_size = field(&header, 36);
    let directory = field(&header, 56);
    let overhead = field(&header, 64);
    let Some(descriptor_end) = descriptor_start.checked_add(descriptor_size) else {
        return Ok(false);
    };
    if !grain_size.is_power_of_two()
        || grain_size > 2 * 1024 * 1024
        || descriptor_start == 0
        || !(1..=128).contains(&descriptor_size)
        || descriptor_end > overhead
        || overhead > sectors
    {
        return Ok(false);
    }
    let mut descriptor = vec![0; (descriptor_size * SECTOR) as usize];
    read_at(reader, start, descriptor_start, &mut descriptor).await?;
    if !embedded_descriptor(&descriptor, disk) {
        return Ok(false);
    }

    let mut layout = Layout {
        start,
        grain_size,
        capacity,
        grains: capacity.div_ceil(grain_size),
        grains_start: overhead,
        metadata: descriptor_end..overhead,
        grain_end: sectors,
        markers: directory == GD_AT_END,
        zeroed_grains: header[4] >= 2 && header[8] & 4 != 0,
        occupied: BTreeMap::new(),
    };
    if layout.markers {
        let Some(footer) = sectors.checked_sub(3).filter(|pos| *pos > overhead) else {
            return Ok(false);
        };
        let mut footer_header = [0; SECTOR as usize];
        let mut eos = [0; SECTOR as usize];
        read_at(reader, start, footer + 1, &mut footer_header).await?;
        reader.read_exact(&mut eos).await?;
        if !marker(reader, start, footer, 1, 3).await?
            || footer_header[..56] != header[..56]
            || footer_header[64..79] != header[64..79]
            || eos != [0; SECTOR as usize]
        {
            return Ok(false);
        }
        layout.metadata = overhead..footer;
        layout.grain_end = footer;
        return layout.directory(reader, field(&footer_header, 56)).await;
    }
    if !layout.directory(reader, directory).await? {
        return Ok(false);
    }
    if header[8] & 2 != 0 {
        return layout.directory(reader, field(&header, 48)).await;
    }
    Ok(true)
}

struct Layout {
    start: u64,
    grain_size: u64,
    capacity: u64,
    grains: u64,
    grains_start: u64,
    metadata: Range<u64>,
    grain_end: u64,
    markers: bool,
    zeroed_grains: bool,
    occupied: BTreeMap<u64, (u64, bool)>,
}

impl Layout {
    async fn directory(
        &mut self,
        reader: &mut (impl AsyncRead + AsyncSeek + Unpin),
        sector: u64,
    ) -> io::Result<bool> {
        let entries = self.grains.div_ceil(TABLE_ENTRIES);
        let entries_per_sector = SECTOR / 4;
        let blocks = entries.div_ceil(entries_per_sector);
        if !self.region(reader, sector, blocks, 2).await? {
            return Ok(false);
        }
        if self.markers && sector + blocks != self.metadata.end {
            return Ok(false);
        }
        let mut directory = [0; SECTOR as usize];
        for block in 0..blocks {
            read_at(reader, self.start, sector + block, &mut directory).await?;
            let first = block * entries_per_sector;
            for (index, entry) in (first..entries).zip(directory.as_chunks::<4>().0) {
                let table = u64::from(u32::from_le_bytes(*entry));
                if table != 0 && !self.table(reader, table, index, sector).await? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    async fn table(
        &mut self,
        reader: &mut (impl AsyncRead + AsyncSeek + Unpin),
        sector: u64,
        index: u64,
        directory: u64,
    ) -> io::Result<bool> {
        if !self.region(reader, sector, TABLE_SECTORS, 1).await?
            || self.markers && sector + TABLE_SECTORS >= directory
        {
            return Ok(false);
        }
        let mut table = [0; (TABLE_SECTORS * SECTOR) as usize];
        read_at(reader, self.start, sector, &mut table).await?;
        let data_end = if self.markers {
            sector - 1
        } else {
            self.grain_end
        };
        for (index, entry) in (index * TABLE_ENTRIES..).zip(table.as_chunks::<4>().0) {
            let grain = u64::from(u32::from_le_bytes(*entry));
            if grain == 0 {
                continue;
            }
            if index >= self.grains {
                return Ok(false);
            }
            if grain == 1 && self.zeroed_grains {
                continue;
            }
            if !(self.grains_start..data_end).contains(&grain) {
                return Ok(false);
            }
            let mut header = [0; 12];
            read_at(reader, self.start, grain, &mut header).await?;
            let lba = u64::from_le_bytes(header[..8].try_into().map_err(io::Error::other)?);
            let bytes = u64::from(u32::from_le_bytes([
                header[8], header[9], header[10], header[11],
            ]));
            let end = grain + (bytes + 12).div_ceil(SECTOR);
            let grain_bytes = self.grain_size * SECTOR;
            if lba != index * self.grain_size
                || !(1..=2 * grain_bytes - 12).contains(&bytes)
                || end > data_end
                || !self.reserve(grain, end, true)
                || !inflate_grain(
                    reader,
                    bytes,
                    ((self.capacity - lba) * SECTOR).min(grain_bytes)..=grain_bytes,
                )
                .await?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn region(
        &mut self,
        reader: &mut (impl AsyncRead + AsyncSeek + Unpin),
        sector: u64,
        blocks: u64,
        marker_type: u32,
    ) -> io::Result<bool> {
        let Some(first) = sector.checked_sub(u64::from(self.markers)) else {
            return Ok(false);
        };
        let Some(end) = sector.checked_add(blocks) else {
            return Ok(false);
        };
        if first < self.metadata.start
            || end > self.metadata.end
            || !self.reserve(first, end, false)
        {
            return Ok(false);
        }
        if self.markers && !marker(reader, self.start, first, blocks, marker_type).await? {
            return Ok(false);
        }
        Ok(true)
    }

    fn reserve(&mut self, first: u64, end: u64, grain: bool) -> bool {
        if let Some((&prior, &(prior_end, prior_grain))) = self.occupied.range(..end).next_back()
            && prior_end > first
        {
            // The primary and redundant tables can reference the same grain.
            return grain && prior_grain && first == prior && end == prior_end;
        }
        if self.occupied.len() >= EXTENT_BUDGET {
            return false;
        }
        self.occupied.insert(first, (end, grain));
        true
    }
}

async fn inflate_grain(
    reader: &mut (impl AsyncRead + Unpin),
    mut bytes: u64,
    output_size: std::ops::RangeInclusive<u64>,
) -> io::Result<bool> {
    let mut decoder = Decompress::new(true);
    let mut input = [0; 8192];
    let mut output = [0; 8192];
    while bytes != 0 {
        let count = bytes.min(input.len() as u64) as usize;
        reader.read_exact(&mut input[..count]).await?;
        bytes -= count as u64;
        let mut pending = &input[..count];
        loop {
            let (before_in, before_out) = (decoder.total_in(), decoder.total_out());
            let Ok(status) = decoder.decompress(pending, &mut output, FlushDecompress::None) else {
                return Ok(false);
            };
            pending = &pending[(decoder.total_in() - before_in) as usize..];
            if decoder.total_out() > *output_size.end() {
                return Ok(false);
            }
            if status == Status::StreamEnd {
                return Ok(bytes == 0
                    && pending.is_empty()
                    && output_size.contains(&decoder.total_out()));
            }
            if pending.is_empty() && decoder.total_out() - before_out < output.len() as u64 {
                break;
            }
            if decoder.total_in() == before_in && decoder.total_out() == before_out {
                return Ok(false);
            }
        }
    }
    Ok(false)
}

async fn marker(
    reader: &mut (impl AsyncRead + AsyncSeek + Unpin),
    start: u64,
    sector: u64,
    blocks: u64,
    kind: u32,
) -> io::Result<bool> {
    let mut bytes = [0; SECTOR as usize];
    read_at(reader, start, sector, &mut bytes).await?;
    Ok(bytes[..8] == blocks.to_le_bytes()
        && bytes[8..12] == [0; 4]
        && bytes[12..16] == kind.to_le_bytes()
        && bytes[16..].iter().all(|&byte| byte == 0))
}

async fn read_at(
    reader: &mut (impl AsyncRead + AsyncSeek + Unpin),
    start: u64,
    sector: u64,
    bytes: &mut [u8],
) -> io::Result<()> {
    reader
        .seek(SeekFrom::Start(start + sector * SECTOR))
        .await?;
    reader.read_exact(bytes).await?;
    Ok(())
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
    let (mut version, mut create_type, mut no_parent, mut extent, mut cid) =
        (false, false, false, false, false);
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
            "CID"
                if !cid
                    && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && u32::from_str_radix(value, 16).is_ok() =>
            {
                cid = true
            }
            key if key.starts_with("ddb.") && !value.contains('\0') => {}
            _ => return false,
        }
    }
    version && create_type && no_parent && extent && cid
}

fn field(header: &[u8; SECTOR as usize], offset: usize) -> u64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&header[offset..offset + 8]);
    u64::from_le_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_extent_map_only_accepts_already_tracked_grains() {
        assert_eq!(MAX_EXTENT_ENTRIES, 1_048_576);
        let limit = EXTENT_BUDGET as u64;
        let mut layout = Layout {
            start: 0,
            grain_size: 1,
            capacity: limit + 1,
            grains: limit + 1,
            grains_start: 1,
            metadata: 0..1,
            grain_end: limit + 1,
            markers: false,
            zeroed_grains: false,
            occupied: (1..=limit)
                .map(|sector| (sector, (sector + 1, true)))
                .collect(),
        };
        assert!(layout.reserve(1, 2, true));
        assert!(!layout.reserve(limit + 1, limit + 2, true));
        assert!(!layout.reserve(0, 1, false));
        assert_eq!(layout.occupied.len(), EXTENT_BUDGET);
    }
}
