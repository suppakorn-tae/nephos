//! Checks QCOW2 metadata tables and their on-disk reference counts.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    io,
};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, SeekFrom};

#[cfg(all(test, target_os = "linux"))]
mod tests;

const OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;
const COPIED: u64 = 1 << 63;
const COMPRESSED: u64 = 1 << 62;
const COMPRESSION_TYPE: u64 = 1 << 3;
const MAX_L1_ENTRIES: u64 = 32 * 1024 * 1024 / 8;
const MAX_REFCOUNT_BYTES: u64 = 8 * 1024 * 1024;
// Bound each reference map independently of the source length or virtual size.
// A 32 GiB image with 64 KiB clusters needs at most half this many host clusters.
const MAX_CLUSTER_ENTRIES: usize = 1 << 20;

pub(super) async fn validate(
    reader: &mut (impl AsyncRead + AsyncSeek + Unpin),
    start: u64,
    len: u64,
    capacity: Option<u64>,
) -> io::Result<bool> {
    let mut disk = Disk {
        reader,
        start,
        len,
        cluster: 0,
    };
    match disk.check(capacity).await {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(false),
        Err(error) => Err(error),
    }
}

struct Disk<R> {
    reader: R,
    start: u64,
    len: u64,
    cluster: u64,
}

impl<R: AsyncRead + AsyncSeek + Unpin> Disk<R> {
    async fn check(&mut self, capacity: Option<u64>) -> io::Result<()> {
        let mut header = [0; 104];
        self.read_at(0, &mut header[..72]).await?;
        let version = be(&header[4..8]);
        let cluster_bits = be(&header[20..24]);
        let virtual_size = be(&header[24..32]);
        valid(
            header[..4] == *b"QFI\xfb"
                && matches!(version, 2 | 3)
                && header[8..20] == [0; 12]
                && (9..=21).contains(&cluster_bits)
                && virtual_size != 0
                && capacity.is_none_or(|expected| expected == virtual_size),
        )?;
        self.cluster = 1 << cluster_bits;
        let mut l2_entry_size = 8;
        let mut refcount_bits = 16;
        if version == 3 {
            self.read_at(72, &mut header[72..]).await?;
            let flags = be(&header[72..80]);
            let order = be(&header[96..100]);
            let header_size = be(&header[100..104]);
            // Dirty, corrupt and external-data images cannot be imported as-is.
            valid(
                flags & !0x18 == 0
                    && order <= 6
                    && (104..=self.cluster).contains(&header_size)
                    && header_size.is_multiple_of(8),
            )?;
            let mut compression = [0];
            if header_size > 104 {
                self.read_at(104, &mut compression).await?;
            }
            valid(compression[0] == u8::from(flags & COMPRESSION_TYPE != 0))?;
            refcount_bits = 1 << order;
            if flags & 16 != 0 {
                valid(cluster_bits >= 14)?;
                l2_entry_size = 16;
            }
        }

        let l1_entries = be(&header[36..40]);
        valid(l1_entries >= virtual_size.div_ceil(self.cluster * (self.cluster / l2_entry_size)))?;
        let mut metadata = BTreeMap::from([(0, 1)]);
        let mut l2 = BTreeMap::new();
        self.l1(
            &mut metadata,
            &mut l2,
            be(&header[40..48]),
            l1_entries,
            true,
        )
        .await?;
        self.snapshots(
            &mut metadata,
            &mut l2,
            be(&header[64..72]),
            be(&header[60..64]),
        )
        .await?;
        if header[95] & 1 != 0 {
            self.bitmaps(&mut metadata, be(&header[100..104])).await?;
        }

        let refcount_offset = be(&header[48..56]);
        let refcount_bytes = be(&header[56..60]) * self.cluster;
        valid((1..=MAX_REFCOUNT_BYTES).contains(&refcount_bytes))?;
        self.reserve(&mut metadata, refcount_offset, refcount_bytes)?;
        let mut table = vec![0; refcount_bytes as usize];
        self.read_at(refcount_offset, &mut table).await?;
        for &entry in table.as_chunks::<8>().0 {
            let offset = u64::from_be_bytes(entry);
            if offset != 0 {
                self.reserve(&mut metadata, offset, self.cluster)?;
            }
        }
        valid(metadata.len() + l2.len() <= MAX_CLUSTER_ENTRIES)?;
        for (&offset, &(references, copied)) in &l2 {
            valid(copied.is_none_or(|copied| copied == (references == 1)))?;
            valid(metadata.insert(offset / self.cluster, references).is_none())?;
        }
        let mut data = BTreeMap::new();
        for (offset, table) in l2 {
            self.l2(offset, l2_entry_size, version, &metadata, &mut data, table)
                .await?;
        }
        valid(metadata.len() + data.len() <= MAX_CLUSTER_ENTRIES)?;
        for (cluster, (references, copied)) in data {
            valid(copied.is_none_or(|copied| copied == (references == 1)))?;
            metadata.insert(cluster, references);
        }
        self.check_counts(metadata, &table, refcount_bits).await
    }

    async fn l1(
        &mut self,
        metadata: &mut BTreeMap<u64, u64>,
        l2: &mut BTreeMap<u64, (u64, Option<bool>)>,
        offset: u64,
        entries: u64,
        active: bool,
    ) -> io::Result<()> {
        valid((1..=MAX_L1_ENTRIES).contains(&entries))?;
        self.reserve(metadata, offset, entries * 8)?;
        let mut buffer = vec![0; self.cluster as usize];
        for position in (0..entries * 8).step_by(buffer.len()) {
            let chunk_len = (entries * 8 - position).min(self.cluster) as usize;
            let chunk = &mut buffer[..chunk_len];
            self.read_at(offset + position, chunk).await?;
            for &entry in chunk.as_chunks::<8>().0 {
                let entry = u64::from_be_bytes(entry);
                if entry == 0 {
                    continue;
                }
                let offset = entry & OFFSET_MASK;
                valid(entry & !(OFFSET_MASK | COPIED) == 0 && self.fits_cluster(offset))?;
                let (count, copied) = track(l2, offset)?;
                *count += 1;
                if active {
                    *copied = Some(entry & COPIED != 0);
                }
            }
        }
        Ok(())
    }

    async fn snapshots(
        &mut self,
        metadata: &mut BTreeMap<u64, u64>,
        l2: &mut BTreeMap<u64, (u64, Option<bool>)>,
        offset: u64,
        count: u64,
    ) -> io::Result<()> {
        if count == 0 {
            return Ok(());
        }
        valid(count <= 65_536 && offset >= self.cluster && offset.is_multiple_of(self.cluster))?;
        let mut end = offset;
        for _ in 0..count {
            let mut entry = [0; 40];
            self.read_at(end.next_multiple_of(8), &mut entry).await?;
            end = end.next_multiple_of(8)
                + 40
                + be(&entry[12..14])
                + be(&entry[14..16])
                + be(&entry[36..40]);
            valid(end <= self.len)?;
            self.l1(metadata, l2, be(&entry[..8]), be(&entry[8..12]), false)
                .await?;
        }
        self.reserve(metadata, offset, end - offset)
    }

    // Persistent dirty bitmaps own metadata and data clusters of their own.
    async fn bitmaps(&mut self, metadata: &mut BTreeMap<u64, u64>, mut pos: u64) -> io::Result<()> {
        let mut extension = [0; 8];
        loop {
            valid(pos + 8 <= self.cluster)?;
            self.read_at(pos, &mut extension).await?;
            let kind = be(&extension[..4]);
            let size = be(&extension[4..]);
            pos += 8;
            valid(kind != 0 && pos + size <= self.cluster)?;
            if kind == 0x2385_2875 {
                valid(size == 24)?;
                break;
            }
            pos += size.next_multiple_of(8);
        }
        let mut directory = [0; 24];
        self.read_at(pos, &mut directory).await?;
        let count = be(&directory[..4]);
        valid((1..=65_535).contains(&count))?;
        let mut pos = be(&directory[16..24]);
        let size = be(&directory[8..16]);
        self.reserve(metadata, pos, size)?;
        let end = pos + size;
        let mut entry = [0; 24];
        let mut block = vec![0; self.cluster as usize];
        for _ in 0..count {
            valid(end - pos >= 24)?;
            self.read_at(pos, &mut entry).await?;
            let table = be(&entry[..8]);
            let bytes = be(&entry[8..12]) * 8;
            valid(bytes != 0)?;
            self.reserve(metadata, table, bytes)?;
            for offset in (0..bytes).step_by(block.len()) {
                let chunk = &mut block[..(bytes - offset).min(self.cluster) as usize];
                self.read_at(table + offset, chunk).await?;
                for &word in chunk.as_chunks::<8>().0 {
                    let cluster = u64::from_be_bytes(word);
                    if cluster > 1 {
                        valid(cluster & !OFFSET_MASK == 0)?;
                        self.reserve(metadata, cluster, self.cluster)?;
                    }
                }
            }
            pos += (24 + be(&entry[18..20]) + be(&entry[20..24])).next_multiple_of(8);
            valid(pos <= end)?;
        }
        valid(pos == end)
    }

    async fn l2(
        &mut self,
        offset: u64,
        entry_size: u64,
        version: u64,
        metadata: &BTreeMap<u64, u64>,
        data: &mut BTreeMap<u64, (u64, Option<bool>)>,
        (references, active): (u64, Option<bool>),
    ) -> io::Result<()> {
        let mut table = vec![0; self.cluster as usize];
        self.read_at(offset, &mut table).await?;
        for entry in table.chunks_exact(entry_size as usize) {
            let value = be(&entry[..8]);
            if value & COMPRESSED != 0 {
                let shift = 70 - self.cluster.ilog2();
                let data_offset = value & ((1 << shift) - 1);
                let sectors = ((value & (COMPRESSED - 1)) >> shift) + 1;
                let end = (data_offset / 512 + sectors) * 512;
                let clusters = data_offset / self.cluster..end.div_ceil(self.cluster);
                valid(
                    value & COPIED == 0
                        && data_offset < 1 << 56
                        && data_offset >= self.cluster
                        && data_offset < self.len
                        && (end - 512) < self.len
                        && metadata.range(clusters.clone()).next().is_none(),
                )?;
                for cluster in clusters {
                    track(data, cluster)?.0 += references;
                }
            } else {
                let data_offset = value & OFFSET_MASK;
                let zero = u64::from(version == 3 && entry_size == 8);
                valid(value & !(OFFSET_MASK | COPIED | zero) == 0)?;
                if data_offset != 0 {
                    let cluster = data_offset / self.cluster;
                    valid(self.fits_cluster(data_offset) && !metadata.contains_key(&cluster))?;
                    let (count, copied) = track(data, cluster)?;
                    *count += references;
                    if active.is_some() {
                        let flag = value & COPIED != 0;
                        valid(copied.is_none_or(|copied| copied == flag))?;
                        *copied = Some(flag);
                    }
                } else {
                    valid(value & COPIED == 0)?;
                }
                if entry_size == 16 {
                    let bitmap = be(&entry[8..]);
                    let allocated = bitmap as u32;
                    valid(
                        allocated & (bitmap >> 32) as u32 == 0
                            && (data_offset != 0 || allocated == 0),
                    )?;
                }
            }
        }
        Ok(())
    }

    async fn check_counts(
        &mut self,
        references: BTreeMap<u64, u64>,
        table: &[u8],
        bits: u64,
    ) -> io::Result<()> {
        let entries = self.cluster * 8 / bits;
        let mut block = vec![0; self.cluster as usize];
        let mut expected = references.into_iter();
        // Walk nonzero counts in host-cluster order. A missing, extra or
        // mismatched count makes this sequence differ from the references.
        for (index, &entry) in table.as_chunks::<8>().0.iter().enumerate() {
            let offset = u64::from_be_bytes(entry);
            if offset == 0 {
                continue;
            }
            self.read_at(offset, &mut block).await?;
            for slot in 0..entries {
                let bit = slot * bits;
                let byte = (bit / 8) as usize;
                let count = if bits < 8 {
                    (u64::from(block[byte]) >> (bit % 8)) & ((1 << bits) - 1)
                } else {
                    be(&block[byte..byte + (bits / 8) as usize])
                };
                if count != 0 {
                    valid(expected.next() == Some((index as u64 * entries + slot, count)))?;
                }
            }
        }
        valid(expected.next().is_none())
    }

    fn reserve(&self, metadata: &mut BTreeMap<u64, u64>, offset: u64, size: u64) -> io::Result<()> {
        valid(
            offset >= self.cluster
                && offset.is_multiple_of(self.cluster)
                && size <= self.len.saturating_sub(offset),
        )?;
        let first = offset / self.cluster;
        let count = size.div_ceil(self.cluster);
        valid(count <= (MAX_CLUSTER_ENTRIES - metadata.len()) as u64)?;
        for cluster in first..first + count {
            valid(metadata.insert(cluster, 1).is_none())?;
        }
        Ok(())
    }

    fn fits_cluster(&self, offset: u64) -> bool {
        offset >= self.cluster
            && offset.is_multiple_of(self.cluster)
            && self.cluster <= self.len.saturating_sub(offset)
    }

    async fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        valid(bytes.len() as u64 <= self.len.saturating_sub(offset))?;
        let position = self
            .start
            .checked_add(offset)
            .ok_or(io::ErrorKind::InvalidData)?;
        self.reader.seek(SeekFrom::Start(position)).await?;
        self.reader.read_exact(bytes).await?;
        Ok(())
    }
}

fn track<V: Default>(map: &mut BTreeMap<u64, V>, key: u64) -> io::Result<&mut V> {
    let has_room = map.len() < MAX_CLUSTER_ENTRIES;
    let entry = map.entry(key);
    valid(has_room || matches!(entry, Entry::Occupied(_)))?;
    Ok(entry.or_default())
}

fn be(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |value, &byte| (value << 8) | u64::from(byte))
}

fn valid(ok: bool) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}
