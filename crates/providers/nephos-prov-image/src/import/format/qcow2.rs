//! Checks QCOW2 metadata tables and their on-disk reference counts.

use std::{collections::BTreeMap, io};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, SeekFrom};

const OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;
const COPIED: u64 = 1 << 63;
const COMPRESSED: u64 = 1 << 62;
const MAX_L1_ENTRIES: u64 = 32 * 1024 * 1024 / 8;
const MAX_REFCOUNT_BYTES: u64 = 8 * 1024 * 1024;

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
        for (&offset, &(references, copied)) in &l2 {
            valid(copied.is_none_or(|copied| copied == (references == 1)))?;
            valid(metadata.insert(offset / self.cluster, references).is_none())?;
        }
        for offset in l2.into_keys() {
            self.l2(offset, l2_entry_size, version, &metadata).await?;
        }
        self.check_counts(&metadata, &table, refcount_bits).await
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
                let (count, copied) = l2.entry(offset).or_default();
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

    async fn l2(
        &mut self,
        offset: u64,
        entry_size: u64,
        version: u64,
        metadata: &BTreeMap<u64, u64>,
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
                valid(
                    value & COPIED == 0
                        && data_offset < 1 << 56
                        && data_offset >= self.cluster
                        && data_offset < self.len
                        && (end - 512) < self.len
                        && metadata
                            .range(data_offset / self.cluster..end.div_ceil(self.cluster))
                            .next()
                            .is_none(),
                )?;
            } else {
                let data_offset = value & OFFSET_MASK;
                let zero = u64::from(version == 3 && entry_size == 8);
                valid(value & !(OFFSET_MASK | COPIED | zero) == 0)?;
                if data_offset != 0 {
                    valid(
                        self.fits_cluster(data_offset)
                            && !metadata.contains_key(&(data_offset / self.cluster)),
                    )?;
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
        metadata: &BTreeMap<u64, u64>,
        table: &[u8],
        bits: u64,
    ) -> io::Result<()> {
        let entries = self.cluster * 8 / bits;
        let mut block = vec![0; self.cluster as usize];
        let mut loaded = None;
        for (&cluster, &expected) in metadata {
            let index = cluster / entries;
            if loaded != Some(index) {
                valid(index < table.len() as u64 / 8)?;
                let pos = index as usize * 8;
                let offset = be(&table[pos..pos + 8]);
                valid(offset != 0)?;
                self.read_at(offset, &mut block).await?;
                loaded = Some(index);
            }
            let bit = (cluster % entries) * bits;
            let byte = (bit / 8) as usize;
            let count = if bits < 8 {
                (u64::from(block[byte]) >> (bit % 8)) & ((1 << bits) - 1)
            } else {
                be(&block[byte..byte + (bits / 8) as usize])
            };
            valid(count == expected)?;
        }
        Ok(())
    }

    fn reserve(&self, metadata: &mut BTreeMap<u64, u64>, offset: u64, size: u64) -> io::Result<()> {
        valid(
            offset >= self.cluster
                && offset.is_multiple_of(self.cluster)
                && size <= self.len.saturating_sub(offset),
        )?;
        let first = offset / self.cluster;
        for cluster in first..first + size.div_ceil(self.cluster) {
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
