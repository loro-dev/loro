use super::block::{impl_kv_double_ended_iter, BlockIter, NormalBlock};
use super::mem_store::EntryCheck;
use crate::{
    block::{Block, BlockBuilder},
    compress::CompressionType,
};
use bytes::{Buf, BufMut, Bytes};
use ensure_cov::*;
use loro_common::{LoroError, LoroResult};
use std::{
    fmt::Debug,
    ops::Bound,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, RwLock,
    },
};

pub(crate) const XXH_SEED: u32 = u32::from_le_bytes(*b"LORO");
const MAGIC_BYTES: [u8; 4] = *b"LORO";
const CURRENT_SCHEMA_VERSION: u8 = 0;
pub const SIZE_OF_U8: usize = std::mem::size_of::<u8>();
pub const SIZE_OF_U16: usize = std::mem::size_of::<u16>();
pub const SIZE_OF_U32: usize = std::mem::size_of::<u32>();
/// Upper bound, in decompressed bytes, for each table's block cache. This keeps hot reads
/// cheap while guaranteeing that neither a long-lived document nor a one-shot import/export
/// walk can retain its entire store decompressed.
const BLOCK_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BLOCK_NUM: u32 = 10_000_000;

#[cold]
#[inline(never)]
pub(crate) fn invalid_bytes() -> LoroError {
    LoroError::DecodeError("Invalid bytes".into())
}

/// Outcome of a bounded point lookup (`get_bounded`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundedGet {
    Missing,
    ExceedsLimit,
    Found(Bytes),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyStatus {
    Live,
    Tombstone,
}

impl KeyStatus {
    #[inline]
    pub(crate) fn from_non_empty(non_empty: bool) -> Self {
        if non_empty {
            Self::Live
        } else {
            Self::Tombstone
        }
    }

    #[inline]
    pub(crate) fn is_live(self) -> bool {
        matches!(self, Self::Live)
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_BLOCK_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_BLOCK_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_test_block_reads() {
    TEST_BLOCK_READS.with(|n| n.set(0));
    TEST_BLOCK_DECODES.with(|n| n.set(0));
}

#[cfg(test)]
pub(crate) fn test_block_reads() -> usize {
    TEST_BLOCK_READS.with(|n| n.get())
}

#[cfg(test)]
pub(crate) fn test_block_decodes() -> usize {
    TEST_BLOCK_DECODES.with(|n| n.get())
}

/// ```log
/// ┌──────────────────────────────────────────────────────────────────────────────────────────┐
/// │ Block Meta                                                                               │
/// │┌ ─ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─ ─ ─ ┬ ─ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─ ─ ─ ─ ┐ │
/// │  block offset │ first key len   first key    block type  │ last key len     last key     │
/// ││     u32      │      u16      │   bytes   │      u8      │  u16(option)  │bytes(option)│ │
/// │ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─  │
/// └──────────────────────────────────────────────────────────────────────────────────────────┘
/// ```
#[derive(Debug, Clone)]
pub(crate) enum BlockKeyRange {
    Large(Bytes),
    Normal { first: Bytes, last: Bytes },
}

impl BlockKeyRange {
    #[inline]
    pub(crate) fn is_large(&self) -> bool {
        matches!(self, Self::Large(_))
    }

    #[inline]
    pub(crate) fn first_key(&self) -> &Bytes {
        match self {
            Self::Large(key) | Self::Normal { first: key, .. } => key,
        }
    }

    #[inline]
    pub(crate) fn last_key(&self) -> &Bytes {
        match self {
            Self::Large(key) | Self::Normal { last: key, .. } => key,
        }
    }

    #[inline]
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Large(key) => key.len(),
            Self::Normal { first, last } => first.len() + last.len(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BlockMeta {
    pub(crate) offset: usize,
    pub(crate) compression_type: CompressionType,
    pub(crate) keys: BlockKeyRange,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<BlockMeta>() <= 80);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(std::mem::size_of::<BlockMeta>() <= 48);

impl BlockMeta {
    #[inline]
    pub(crate) fn is_large(&self) -> bool {
        self.keys.is_large()
    }

    #[inline]
    pub(crate) fn first_key(&self) -> &Bytes {
        self.keys.first_key()
    }

    #[inline]
    pub(crate) fn last_key(&self) -> &Bytes {
        self.keys.last_key()
    }

    /// ┌────────────────────────────────────────────────────────────┐
    /// │ All Block Meta                                             │
    /// │┌ ─ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─┌ ─ ─ ─┌ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ │
    /// │  block length │ Block Meta │ ...  │ Block Meta │ checksum ││
    /// ││     u32      │   bytes    │      │   bytes    │   u32     │
    /// │ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ┘─ ─ ─ ┘─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ┘│
    /// └────────────────────────────────────────────────────────────┘
    fn encode_meta(meta: &[BlockMeta], buf: &mut Vec<u8>) {
        // the number of blocks
        let mut estimated_size = SIZE_OF_U32;
        for m in meta {
            // offset + first key length + first key + is_large/compression
            estimated_size += SIZE_OF_U32 + SIZE_OF_U16 + m.first_key().len() + SIZE_OF_U8;
            if let BlockKeyRange::Normal { last, .. } = &m.keys {
                estimated_size += SIZE_OF_U16 + last.len();
            }
        }
        // checksum
        estimated_size += SIZE_OF_U32;

        buf.reserve(estimated_size);
        let ori_length = buf.len();
        buf.put_u32_le(meta.len() as u32);
        for m in meta {
            buf.put_u32_le(m.offset as u32);
            let first = m.first_key();
            buf.put_u16_le(first.len() as u16);
            buf.put_slice(first);
            let large_and_compress = ((m.is_large() as u8) << 7) | m.compression_type as u8;
            buf.put_u8(large_and_compress);
            if let BlockKeyRange::Normal { last, .. } = &m.keys {
                buf.put_u16_le(last.len() as u16);
                buf.put_slice(last);
            }
        }
        let checksum = xxhash_rust::xxh32::xxh32(&buf[ori_length + 4..], XXH_SEED);
        buf.put_u32_le(checksum);
    }

    fn decode_meta(mut data: Bytes) -> LoroResult<Arc<[BlockMeta]>> {
        if data.len() < SIZE_OF_U32 + SIZE_OF_U32 {
            return Err(invalid_bytes());
        }
        let num = data.get_u32_le();
        if num > MAX_BLOCK_NUM {
            return Err(invalid_bytes());
        }
        let meta_payload_len = data
            .len()
            .checked_sub(SIZE_OF_U32)
            .ok_or_else(invalid_bytes)?;
        let min_meta_entry_len = SIZE_OF_U32 + SIZE_OF_U16 + SIZE_OF_U8;
        if (num as usize)
            .checked_mul(min_meta_entry_len)
            .is_none_or(|min_len| min_len > meta_payload_len)
        {
            return Err(invalid_bytes());
        }
        let checksum = xxhash_rust::xxh32::xxh32(&data[..data.len() - SIZE_OF_U32], XXH_SEED);
        let mut ans = Vec::with_capacity(num as usize);
        for _ in 0..num {
            if data.len() < SIZE_OF_U32 + SIZE_OF_U16 {
                return Err(invalid_bytes());
            }
            let offset = data.get_u32_le() as usize;
            let first_key_len = data.get_u16_le() as usize;
            if data.len() < first_key_len + SIZE_OF_U8 {
                return Err(invalid_bytes());
            }
            // Metadata outlives the table during export and spilling. Do not pin
            // the entire input allocation with these tiny keys.
            let first_key = Bytes::copy_from_slice(&data[..first_key_len]);
            data.advance(first_key_len);
            let is_large_and_compression_type = data.get_u8();
            let is_large = is_large_and_compression_type & 0b1000_0000 != 0;
            let compression_type = (is_large_and_compression_type & 0b0111_1111).try_into()?;
            let keys = if is_large {
                BlockKeyRange::Large(first_key)
            } else {
                if data.len() < SIZE_OF_U16 {
                    return Err(invalid_bytes());
                }
                let last_key_len = data.get_u16_le() as usize;
                if data.len() < last_key_len {
                    return Err(invalid_bytes());
                }
                let last_key = Bytes::copy_from_slice(&data[..last_key_len]);
                data.advance(last_key_len);
                BlockKeyRange::Normal {
                    first: first_key,
                    last: last_key,
                }
            };
            ans.push(BlockMeta {
                offset,
                compression_type,
                keys,
            });
        }
        if data.len() < SIZE_OF_U32 {
            return Err(invalid_bytes());
        }
        let checksum_read = data.get_u32_le();
        if checksum != checksum_read {
            return Err(LoroError::DecodeChecksumMismatchError);
        }
        Ok(Arc::from(ans))
    }
}

#[derive(Debug)]
struct BloomFilter {
    bits: Box<[u64]>,
    bit_len: usize,
}

impl BloomFilter {
    const BITS_PER_KEY: usize = 10;
    const NUM_HASHES: usize = 7;

    fn from_hashes(hashes: &[u64]) -> Self {
        let word_len = hashes
            .len()
            .saturating_mul(Self::BITS_PER_KEY)
            .max(64)
            .div_ceil(64);
        let bit_len = word_len * 64;
        let mut bits = vec![0u64; word_len].into_boxed_slice();
        for &h in hashes {
            let h1 = (h as u32) as usize;
            let h2 = ((h >> 32) as u32 | 1) as usize;
            for i in 0..Self::NUM_HASHES {
                let bit = h1.wrapping_add(i.wrapping_mul(h2)) % bit_len;
                bits[bit / 64] |= 1u64 << (bit % 64);
            }
        }
        Self { bits, bit_len }
    }

    #[inline]
    fn hash_key(key: &[u8]) -> u64 {
        let h1 = xxhash_rust::xxh32::xxh32(key, XXH_SEED) as u64;
        let h2 = xxhash_rust::xxh32::xxh32(key, XXH_SEED.wrapping_add(0x9E37_79B9)) as u64;
        h1 | (h2 << 32)
    }

    #[inline]
    fn may_contain(&self, key: &[u8]) -> bool {
        let h = Self::hash_key(key);
        let h1 = (h as u32) as usize;
        let h2 = ((h >> 32) as u32 | 1) as usize;
        for i in 0..Self::NUM_HASHES {
            let bit = h1.wrapping_add(i.wrapping_mul(h2)) % self.bit_len;
            if (self.bits[bit / 64] & (1u64 << (bit % 64))) == 0 {
                return false;
            }
        }
        true
    }

    fn heap_bytes(&self) -> usize {
        self.bits.len() * std::mem::size_of::<u64>()
    }
}

pub(crate) struct SsTableBuilder {
    output: TableOutput,
    block_builder: BlockBuilder,
    first_key: Bytes,
    last_key: Bytes,
    data: Vec<u8>,
    meta: Vec<BlockMeta>,
    block_size: usize,
    compression_type: CompressionType,
    include_none: bool,
    bloom_hashes: Option<Vec<u64>>,
}

#[derive(Debug)]
enum TableOutput {
    Contiguous,
    SegmentedFresh(Box<ExportSegments>),
    SegmentedFromBase(Box<ExportSegments>, crate::SnapshotSlice),
}

impl TableOutput {
    fn segments_mut(&mut self) -> Option<&mut ExportSegments> {
        match self {
            TableOutput::Contiguous => None,
            TableOutput::SegmentedFresh(out) | TableOutput::SegmentedFromBase(out, _) => Some(out),
        }
    }
}

/// For incremental export, preserve long runs of unchanged blocks as
/// ranges of the immutable base `SnapshotSlice`. `data` only holds newly
/// encoded bytes.
#[derive(Debug, Default)]
struct ExportSegments {
    len: usize,
    parts: Vec<crate::snapshot_source::Segment>,
}

const SSTABLE_HEADER_SIZE: usize = MAGIC_BYTES.len() + SIZE_OF_U8;

fn shrink_excess_capacity(buf: &mut Vec<u8>) {
    if buf.capacity() - buf.len() > 128 * 1024 {
        buf.shrink_to_fit();
    }
}

impl ExportSegments {
    fn flush(&mut self, data: &mut Vec<u8>) {
        if !data.is_empty() {
            self.len += data.len();
            self.parts
                .push(crate::snapshot_source::Segment::Owned(Bytes::from(
                    std::mem::take(data),
                )));
        }
    }

    fn extend(&mut self, range: std::ops::Range<usize>) {
        self.len += range.len();
        if let Some(crate::snapshot_source::Segment::Reused(prev)) = self.parts.last_mut() {
            if prev.end == range.start {
                prev.end = range.end;
                return;
            }
        }
        self.parts
            .push(crate::snapshot_source::Segment::Reused(range));
    }
}

impl SsTableBuilder {
    fn data_len(&self) -> usize {
        match &self.output {
            TableOutput::Contiguous => self.data.len(),
            TableOutput::SegmentedFresh(out) | TableOutput::SegmentedFromBase(out, _) => {
                out.len + self.data.len()
            }
        }
    }

    fn has_base_source(&self) -> bool {
        matches!(self.output, TableOutput::SegmentedFromBase(_, _))
    }

    pub(crate) fn new_segmented(
        block_size: usize,
        compression_type: CompressionType,
        include_none: bool,
        source: Option<crate::SnapshotSlice>,
    ) -> Self {
        let mut builder = Self::with_capacity(block_size, compression_type, include_none, 0);
        builder.output = match source {
            Some(base) => TableOutput::SegmentedFromBase(Box::default(), base),
            None => TableOutput::SegmentedFresh(Box::default()),
        };
        builder
    }

    fn finish_footer(&mut self) -> usize {
        self.finish_current_block();
        let meta_offset = self.data_len() as u32;
        BlockMeta::encode_meta(&self.meta, &mut self.data);
        self.data.put_u32_le(meta_offset);
        meta_offset as usize
    }

    fn complete_segments(&mut self) -> (Option<crate::SnapshotSlice>, Box<ExportSegments>, usize) {
        let meta_offset = self.finish_footer();
        let (base, mut output) = match std::mem::replace(&mut self.output, TableOutput::Contiguous)
        {
            TableOutput::SegmentedFresh(output) => (None, output),
            TableOutput::SegmentedFromBase(output, base) => (Some(base), output),
            TableOutput::Contiguous => {
                panic!("complete_segments called on non-segmented SsTableBuilder")
            }
        };
        output.flush(&mut self.data);
        (base, output, meta_offset)
    }

    pub(crate) fn finish_segments(mut self) -> Vec<crate::SnapshotSlice> {
        if self.is_empty() {
            return vec![];
        }
        let (base, output, _) = self.complete_segments();
        crate::SnapshotSlice::into_parts(base.as_ref(), output.parts)
    }

    pub(crate) fn finish_paged(
        mut self,
        write: crate::SnapshotWriter,
        cache: SharedBlockCache,
    ) -> SsTable {
        let (base, output, meta_offset) = self.complete_segments();
        let source = crate::SnapshotSlice::persist(base.as_ref(), output.parts, write);
        SsTable::from_parts(
            SsTableBacking::External(source),
            self.meta.into(),
            meta_offset,
            cache,
            None,
            SmallBlocks::from_include_none(self.include_none),
        )
    }

    pub(crate) fn finish_bytes(mut self) -> Bytes {
        assert!(
            matches!(self.output, TableOutput::Contiguous),
            "finish_bytes called on segmented SsTableBuilder"
        );
        self.finish_footer();
        shrink_excess_capacity(&mut self.data);
        Bytes::from(self.data)
    }

    fn reuse_block(&mut self, table: &SsTable, idx: usize) -> bool {
        if !self.has_base_source() {
            return false;
        }
        assert!(
            self.bloom_hashes.is_none(),
            "block reuse cannot maintain a Bloom filter"
        );
        self.finish_current_block();
        let meta = &table.meta[idx];
        let offset = self.data_len();
        let range = table.block_range(idx);
        let TableOutput::SegmentedFromBase(output, _) = &mut self.output else {
            unreachable!();
        };
        output.flush(&mut self.data);
        output.extend(range);
        self.meta.push(BlockMeta {
            offset,
            compression_type: meta.compression_type,
            keys: meta.keys.clone(),
        });
        true
    }

    pub fn new(block_size: usize, compression_type: CompressionType, include_none: bool) -> Self {
        Self::with_capacity(block_size, compression_type, include_none, 0)
    }

    pub fn new_with_bloom(
        block_size: usize,
        compression_type: CompressionType,
        include_none: bool,
    ) -> Self {
        let mut builder = Self::with_capacity(block_size, compression_type, include_none, 0);
        builder.bloom_hashes = Some(Vec::new());
        builder
    }

    pub fn with_capacity(
        block_size: usize,
        compression_type: CompressionType,
        include_none: bool,
        data_capacity: usize,
    ) -> Self {
        let mut data = Vec::with_capacity(data_capacity.max(SSTABLE_HEADER_SIZE));
        data.put_u32_le(u32::from_le_bytes(MAGIC_BYTES));
        data.put_u8(CURRENT_SCHEMA_VERSION);
        Self {
            output: TableOutput::Contiguous,
            block_builder: BlockBuilder::new(block_size),
            first_key: Bytes::new(),
            last_key: Bytes::new(),
            data,
            meta: Vec::new(),
            block_size,
            compression_type,
            include_none,
            bloom_hashes: None,
        }
    }

    pub(crate) fn reserve_bytes(&mut self, hint: usize) {
        self.data.reserve_exact(hint)
    }

    pub fn add(&mut self, key: Bytes, value: Bytes) {
        if key.is_empty() {
            return;
        }

        if !self.include_none && value.is_empty() {
            return;
        }

        if let Some(hashes) = self.bloom_hashes.as_mut() {
            hashes.push(BloomFilter::hash_key(&key));
        }

        // A large block owns exactly one value. Reuse its Bytes until
        // compression completes instead of first copying into BlockBuilder.
        if BlockBuilder::is_large_value(self.block_size, value.len()) {
            self.finish_current_block();
            // Isolate large frames. This lets compression use its output as
            // scratch, and avoids growing a multi-megabyte Vec for the
            // checksum or later small blocks.
            let separate = value.len() >= crate::compress::DIRECT_COMPRESS_MIN_LEN;
            if separate {
                if let Some(parts) = self.output.segments_mut() {
                    parts.flush(&mut self.data);
                }
            }
            self.first_key = key.clone();
            self.add_new_block_inner(&Block::Large(crate::block::LargeValueBlock {
                key,
                value_bytes: value,
                encoded_bytes: Default::default(),
            }));
            if separate {
                if let Some(parts) = self.output.segments_mut() {
                    shrink_excess_capacity(&mut self.data);
                    parts.flush(&mut self.data);
                }
            }
            return;
        }
        if self.first_key.is_empty() {
            self.first_key = key.clone();
        }

        if self.block_builder.add(&key, &value) {
            self.last_key = key;
            return;
        }

        self.finish_current_block();
        assert!(self.block_builder.add(&key, &value));
        self.first_key = key.clone();
        self.last_key = key;
    }

    pub fn is_empty(&self) -> bool {
        self.meta.is_empty() && self.block_builder.is_empty()
    }

    pub(crate) fn finish_current_block(&mut self) {
        if self.block_builder.is_empty() {
            return;
        }
        let builder =
            std::mem::replace(&mut self.block_builder, BlockBuilder::new(self.block_size));
        let block = builder.build();
        self.add_new_block_inner(&block);
    }

    pub(crate) fn copy_block_from_table(&mut self, table: &SsTable, block_idx: usize) {
        let meta = &table.meta[block_idx];
        let compression_compatible = meta.compression_type == self.compression_type
            || (self.compression_type == CompressionType::LZ4
                && meta.compression_type == CompressionType::None);
        // Large blocks carry a single non-empty entry and cannot be coalesced.
        if compression_compatible && meta.is_large() {
            if self.reuse_block(table, block_idx) {
                return;
            }
            table.with_raw_block(block_idx, |raw| self.add_raw_block(meta, raw));
            return;
        }
        // After the first completed merge the output has already filtered all
        // tombstones. Re-reading those immutable ranges just to recheck them
        // would decompress the whole small-key history on each later flush.
        if table.small_blocks == SmallBlocks::VerifiedLive
            && compression_compatible
            && self.reuse_block(table, block_idx)
        {
            return;
        }
        table.with_raw_block(block_idx, |raw| {
            let block = table.decode_block_from_raw(block_idx, raw);
            // An incremental export needn't pack every small block from the
            // base. Repacking can otherwise copy most of a sparse document.
            // Still strip tombstones whenever the result must omit them.
            if self.has_base_source()
                && compression_compatible
                && (self.include_none || !block.has_empty_value())
                && self.reuse_block(table, block_idx)
            {
                return;
            }
            if !self.should_repack_block(&block) && meta.compression_type == self.compression_type {
                self.add_raw_block(meta, raw);
            } else {
                self.add_new_block(Arc::new(block));
            }
        });
    }

    fn should_repack_block(&self, block: &Block) -> bool {
        self.block_builder.estimated_size() + block.data().len() + block.len() * 8 < self.block_size
            || (!self.include_none && block.has_empty_value())
    }

    fn add_new_block(&mut self, block: Arc<Block>) {
        if self.should_repack_block(&block) {
            // data is small or has tombstones to strip, push one by one
            for (k, v) in BlockIter::new(block) {
                self.add(k, v);
            }
        } else {
            assert!(
                self.bloom_hashes.is_none(),
                "raw block copy cannot maintain a Bloom filter"
            );
            self.finish_current_block();
            self.first_key = block.first_key();
            self.last_key = block.last_key();
            self.add_new_block_inner(&block);
        }
    }

    fn add_raw_block(&mut self, meta: &BlockMeta, raw_block_and_check: &[u8]) {
        assert!(
            self.bloom_hashes.is_none(),
            "raw block copy cannot maintain a Bloom filter"
        );
        self.finish_current_block();
        let offset = self.data_len();
        self.data.extend_from_slice(raw_block_and_check);
        self.meta.push(BlockMeta {
            offset,
            compression_type: meta.compression_type,
            keys: meta.keys.clone(),
        });
    }

    fn add_new_block_inner(&mut self, block: &Block) {
        assert!(self.block_builder.is_empty());
        let offset = self.data_len();
        let real_compression_type = block.encode(&mut self.data, self.compression_type);
        // Detach boundary keys once per block so metadata never pins external buffers.
        let first_key = Bytes::copy_from_slice(&std::mem::take(&mut self.first_key));
        let keys = if block.is_large() {
            self.last_key = Bytes::new();
            BlockKeyRange::Large(first_key)
        } else {
            BlockKeyRange::Normal {
                first: first_key,
                last: Bytes::copy_from_slice(&std::mem::take(&mut self.last_key)),
            }
        };
        let meta = BlockMeta {
            offset,
            compression_type: real_compression_type,
            keys,
        };
        self.meta.push(meta);
    }

    /// ```log
    /// ┌─────────────────────────────────────────────────────────────────────────────────────────────────┐
    /// │ SsTable                                                                                         │
    /// │┌ ─ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ┐│
    /// │  Magic Number │ Schema Version │ Block Chunk   ...  │  Block Chunk    Block Meta │ meta offset  │
    /// ││     u32      │       u8       │    bytes    │      │     bytes     │   bytes    │     u32     ││
    /// │ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ │
    /// └─────────────────────────────────────────────────────────────────────────────────────────────────┘
    /// ```
    #[cfg(test)]
    pub fn build(self) -> SsTable {
        self.build_with_cache(SharedBlockCache::default_per_doc())
    }

    pub fn build_with_cache(mut self, block_cache: SharedBlockCache) -> SsTable {
        assert!(
            matches!(self.output, TableOutput::Contiguous),
            "build_with_cache called on segmented SsTableBuilder"
        );
        let meta_offset = self.finish_footer();
        shrink_excess_capacity(&mut self.data);
        let meta: Arc<[BlockMeta]> = Arc::from(self.meta);
        let bloom = self
            .bloom_hashes
            .filter(|hashes| !hashes.is_empty())
            .map(|hashes| Arc::new(BloomFilter::from_hashes(&hashes)));
        SsTable::from_parts(
            SsTableBacking::Memory(Bytes::from(self.data)),
            meta,
            meta_offset,
            block_cache,
            bloom,
            SmallBlocks::from_include_none(self.include_none),
        )
    }
}

static NEXT_SSTABLE_ID: AtomicU64 = AtomicU64::new(1);

fn next_table_id() -> u64 {
    NEXT_SSTABLE_ID.fetch_add(1, Ordering::Relaxed)
}

fn calc_meta_bytes(meta: &[BlockMeta]) -> usize {
    meta.iter()
        .map(|m| std::mem::size_of::<BlockMeta>() + m.keys.heap_bytes())
        .sum()
}

#[derive(Debug)]
enum CachedBlockSet {
    Inline(AtomicU64),
    Heap(Box<[AtomicU64]>),
}

impl CachedBlockSet {
    fn new(num_blocks: usize) -> Self {
        if num_blocks <= 64 {
            Self::Inline(AtomicU64::new(0))
        } else {
            let words = num_blocks.div_ceil(64);
            Self::Heap(
                (0..words)
                    .map(|_| AtomicU64::new(0))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            )
        }
    }

    #[inline]
    fn words(&self) -> &[AtomicU64] {
        match self {
            Self::Inline(word) => std::slice::from_ref(word),
            Self::Heap(words) => words,
        }
    }

    #[inline]
    fn mark(&self, block_idx: usize) {
        self.words()[block_idx >> 6].fetch_or(1u64 << (block_idx & 63), Ordering::Relaxed);
    }

    #[inline]
    fn has_any(&self) -> bool {
        self.words().iter().any(|w| w.load(Ordering::Relaxed) != 0)
    }

    fn clear(&self) {
        for word in self.words() {
            word.store(0, Ordering::Relaxed);
        }
    }

    fn drain_marked(&self, mut f: impl FnMut(usize)) {
        for (word_idx, word) in self.words().iter().enumerate() {
            let mut bits = word.swap(0, Ordering::Relaxed);
            let base = word_idx << 6;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                f(base + tz);
                bits &= bits - 1;
            }
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::Inline(_) => 0,
            Self::Heap(words) => words.len() * std::mem::size_of::<AtomicU64>(),
        }
    }
}

#[derive(Debug)]
struct TableCacheScope {
    table_id: u64,
    num_blocks: usize,
    block_cache: SharedBlockCache,
    cached_blocks: CachedBlockSet,
}

impl TableCacheScope {
    fn new(num_blocks: usize, block_cache: SharedBlockCache) -> Self {
        Self {
            table_id: next_table_id(),
            num_blocks,
            block_cache,
            cached_blocks: CachedBlockSet::new(num_blocks),
        }
    }

    fn clone_with_cache(&self, block_cache: SharedBlockCache) -> Self {
        Self::new(self.num_blocks, block_cache)
    }

    fn set_cache(&mut self, block_cache: SharedBlockCache) {
        if Arc::ptr_eq(&self.block_cache.inner, &block_cache.inner) {
            return;
        }
        self.block_cache
            .evict_table_blocks(self.table_id, &self.cached_blocks);
        self.block_cache = block_cache;
    }

    fn read_cached(
        &self,
        block_idx: usize,
        is_large: bool,
        decode: impl FnOnce() -> Arc<Block>,
    ) -> Arc<Block> {
        self.block_cache.get_or_insert_tracked(
            self.table_id,
            block_idx,
            self.num_blocks,
            is_large,
            decode,
            || self.cached_blocks.mark(block_idx),
        )
    }

    fn try_read_cached<E>(
        &self,
        block_idx: usize,
        is_large: bool,
        decode: impl FnOnce() -> Result<Arc<Block>, E>,
    ) -> Result<Arc<Block>, E> {
        self.block_cache.try_get_or_insert_tracked(
            self.table_id,
            block_idx,
            self.num_blocks,
            is_large,
            decode,
            || self.cached_blocks.mark(block_idx),
        )
    }

    fn heap_bytes(&self) -> usize {
        self.cached_blocks.heap_bytes()
    }
}

impl Drop for TableCacheScope {
    fn drop(&mut self) {
        self.block_cache
            .evict_table_blocks(self.table_id, &self.cached_blocks);
    }
}

type BlockCache = quick_cache::sync::Cache<(u64, usize), Arc<Block>, BlockDataWeighter>;

#[derive(Clone, Copy, Debug, Default)]
struct BlockDataWeighter;

impl quick_cache::Weighter<(u64, usize), Arc<Block>> for BlockDataWeighter {
    fn weight(&self, _key: &(u64, usize), block: &Arc<Block>) -> u64 {
        // Zero-weight entries are never evicted; clamp so empty blocks cannot pin themselves.
        (block.data().len() as u64).max(1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CachePolicy {
    Standard,
    /// Single-pass traversal cache: skips single-key large blocks so they cannot
    /// evict multi-key blocks that the traversal may revisit, and biases
    /// quick_cache toward recency over long-term frequency.
    OnePass,
}

#[derive(Debug)]
struct SharedCacheState {
    default_max_bytes: usize,
    explicit_max_bytes: Option<usize>,
    parent: Option<Arc<SharedBlockCacheInner>>,
    /// Wrapped in `Arc` so readers release the `RwLock` guard before running disk I/O
    /// (`SpillFile::read_slice`) or LZ4 decompression inside `quick_cache::get_or_insert_with`.
    cache: Option<Arc<BlockCache>>,
}

impl SharedCacheState {
    #[inline]
    fn effective_max_bytes(&self) -> usize {
        self.explicit_max_bytes.unwrap_or(self.default_max_bytes)
    }

    #[inline]
    fn is_delegating(&self) -> bool {
        self.parent.is_some() && self.explicit_max_bytes.is_none()
    }
}

#[derive(Debug)]
struct SharedBlockCacheInner {
    policy: CachePolicy,
    state: RwLock<SharedCacheState>,
}

/// A lazily-allocated, byte-bounded block cache that can be shared across all SSTables
/// owned by a document (including both `ChangeStore` and `DocState` stores), or
/// optionally delegated to a process-wide parent cache.
#[derive(Clone, Debug)]
pub struct SharedBlockCache {
    inner: Arc<SharedBlockCacheInner>,
}

impl Default for SharedBlockCache {
    fn default() -> Self {
        Self::default_per_doc()
    }
}

impl SharedBlockCache {
    fn new_with_options(
        default_max_bytes: usize,
        explicit_max_bytes: Option<usize>,
        policy: CachePolicy,
    ) -> Self {
        Self {
            inner: Arc::new(SharedBlockCacheInner {
                policy,
                state: RwLock::new(SharedCacheState {
                    default_max_bytes,
                    explicit_max_bytes,
                    parent: None,
                    cache: None,
                }),
            }),
        }
    }

    /// Creates a new shared block cache bounded to at most `max_bytes` decompressed block bytes.
    /// When `max_bytes == 0`, block reads decode on demand without caching.
    pub fn new(max_bytes: usize) -> Self {
        Self::new_with_options(
            BLOCK_CACHE_MAX_BYTES as usize,
            Some(max_bytes),
            CachePolicy::Standard,
        )
    }

    /// A short-lived cache for one consistent traversal of the state.
    /// A large block has a single key, so keeping it would only evict
    /// multi-key blocks that this traversal may need again.
    pub fn for_snapshot_read(max_bytes: usize) -> Self {
        Self::new_with_options(max_bytes, Some(max_bytes), CachePolicy::OnePass)
    }

    /// Creates a shared block cache with the default 4 MiB per-document budget.
    pub fn default_per_doc() -> Self {
        Self::new_with_options(BLOCK_CACHE_MAX_BYTES as usize, None, CachePolicy::Standard)
    }

    pub fn max_bytes(&self) -> usize {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .effective_max_bytes()
    }

    pub fn used_bytes(&self) -> usize {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .cache
            .as_ref()
            .map_or(0, |c| c.weight() as usize)
    }

    pub fn clear(&self) {
        let mut state = self.inner.state.write().unwrap_or_else(|e| e.into_inner());
        state.cache = None;
    }

    pub fn set_max_bytes(&self, max_bytes: usize) {
        let mut state = self.inner.state.write().unwrap_or_else(|e| e.into_inner());
        let old = state.effective_max_bytes();
        if state.explicit_max_bytes.is_some() {
            state.explicit_max_bytes = Some(max_bytes);
        } else {
            state.default_max_bytes = max_bytes;
        }
        if max_bytes == 0 || old != max_bytes {
            state.cache = None;
        }
    }

    /// Sets or clears an explicit per-document max cache byte cap.
    ///
    /// When `Some(bytes)`, this cache enforces its own local budget instead of delegating to
    /// an attached parent cache (any blocks previously cached in a shared parent remain there
    /// until their owning `SsTable` is dropped or the parent evicts/clears them). When `None`,
    /// it reverts to its default sizing and delegates to the parent cache if one is attached.
    pub fn set_explicit_max_bytes(&self, max_bytes: Option<usize>) {
        let mut state = self.inner.state.write().unwrap_or_else(|e| e.into_inner());
        let old_effective = state.effective_max_bytes();
        let old_explicit = state.explicit_max_bytes;
        if old_explicit == max_bytes {
            return;
        }
        state.explicit_max_bytes = max_bytes;
        let new_effective = state.effective_max_bytes();
        if new_effective == 0
            || old_effective != new_effective
            || old_explicit.is_some() != max_bytes.is_some()
            || state.is_delegating()
        {
            state.cache = None;
        }
    }

    /// Attaches or detaches a shared parent block cache used whenever no explicit per-document
    /// limit overrides it.
    ///
    /// Detaching or replacing a shared multi-tenant parent does not retroactively evict blocks
    /// already inserted into the old parent; callers tearing down a global pool should call
    /// [`Self::clear`] on the old parent if immediate reclamation is required.
    pub fn set_parent(&self, parent: Option<&SharedBlockCache>) {
        let parent_arc = parent
            .filter(|p| !Arc::ptr_eq(&self.inner, &p.inner))
            .map(|p| p.inner.clone());
        let mut state = self.inner.state.write().unwrap_or_else(|e| e.into_inner());
        state.parent = parent_arc;
        if state.is_delegating() {
            state.cache = None;
        }
    }

    #[inline]
    pub fn is_delegating_to_parent(&self) -> bool {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_delegating()
    }

    /// Returns bytes cached locally in this cache, returning `0` when delegating to a parent.
    pub fn local_used_bytes(&self) -> usize {
        let state = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
        if state.is_delegating() {
            0
        } else {
            state.cache.as_ref().map_or(0, |c| c.weight() as usize)
        }
    }

    pub fn get_or_insert_with(
        &self,
        table_id: u64,
        block_idx: usize,
        table_blocks_hint: usize,
        decode: impl FnOnce() -> Arc<Block>,
    ) -> Arc<Block> {
        self.get_or_insert_tracked(table_id, block_idx, table_blocks_hint, false, decode, || {})
    }

    fn get_or_insert_tracked(
        &self,
        table_id: u64,
        block_idx: usize,
        table_blocks_hint: usize,
        is_large: bool,
        decode: impl FnOnce() -> Arc<Block>,
        on_cached: impl FnOnce(),
    ) -> Arc<Block> {
        self.try_get_or_insert_tracked(
            table_id,
            block_idx,
            table_blocks_hint,
            is_large,
            || Ok::<_, std::convert::Infallible>(decode()),
            on_cached,
        )
        .unwrap()
    }

    fn try_get_or_insert_tracked<E>(
        &self,
        table_id: u64,
        block_idx: usize,
        table_blocks_hint: usize,
        is_large: bool,
        decode: impl FnOnce() -> Result<Arc<Block>, E>,
        on_cached: impl FnOnce(),
    ) -> Result<Arc<Block>, E> {
        let delegated_parent = {
            let state = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            if state.is_delegating() {
                state.parent.clone()
            } else {
                None
            }
        };
        if let Some(parent) = delegated_parent {
            return Self::try_get_or_insert_on_inner(
                &parent,
                table_id,
                block_idx,
                table_blocks_hint,
                is_large,
                decode,
                on_cached,
            );
        }
        Self::try_get_or_insert_on_inner(
            &self.inner,
            table_id,
            block_idx,
            table_blocks_hint,
            is_large,
            decode,
            on_cached,
        )
    }

    fn evict_table_blocks(&self, table_id: u64, cached_blocks: &CachedBlockSet) {
        if !cached_blocks.has_any() {
            return;
        }
        let (local_cache, parent) = {
            let state = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            (state.cache.clone(), state.parent.clone())
        };
        let parent_cache = parent.and_then(|p| {
            p.state
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .cache
                .clone()
        });
        if local_cache.is_none() && parent_cache.is_none() {
            cached_blocks.clear();
            return;
        }
        cached_blocks.drain_marked(|block_idx| {
            let key = (table_id, block_idx);
            if let Some(cache) = &local_cache {
                cache.remove(&key);
            }
            if let Some(cache) = &parent_cache {
                cache.remove(&key);
            }
        });
    }

    fn try_get_or_insert_on_inner<E>(
        inner: &SharedBlockCacheInner,
        table_id: u64,
        block_idx: usize,
        table_blocks_hint: usize,
        is_large: bool,
        decode: impl FnOnce() -> Result<Arc<Block>, E>,
        on_cached: impl FnOnce(),
    ) -> Result<Arc<Block>, E> {
        if is_large && inner.policy == CachePolicy::OnePass {
            return decode();
        }
        let existing = {
            let state = inner.state.read().unwrap_or_else(|e| e.into_inner());
            if state.effective_max_bytes() == 0 {
                return decode();
            }
            state.cache.clone()
        };
        let cache = match existing {
            Some(cache) => cache,
            None => {
                let mut state = inner.state.write().unwrap_or_else(|e| e.into_inner());
                let max_bytes = state.effective_max_bytes();
                if max_bytes == 0 {
                    state.cache = None;
                    drop(state);
                    return decode();
                }
                state
                    .cache
                    .get_or_insert_with(|| {
                        let max_blocks = (max_bytes / crate::MemKvStore::DEFAULT_BLOCK_SIZE).max(1);
                        let estimated_blocks = table_blocks_hint.clamp(1, max_blocks);
                        if inner.policy == CachePolicy::OnePass {
                            // Reuse is local to the current traversal. Reserving
                            // most space for long-term frequency means even
                            // consecutive reads can miss on the same block.
                            let options = quick_cache::OptionsBuilder::new()
                                .shards(1)
                                .estimated_items_capacity(estimated_blocks)
                                .weight_capacity(max_bytes as u64)
                                .hot_allocation(0.05)
                                .build()
                                .unwrap();
                            return Arc::new(BlockCache::with_options(
                                options,
                                BlockDataWeighter,
                                quick_cache::DefaultHashBuilder::default(),
                                quick_cache::sync::DefaultLifecycle::default(),
                            ));
                        }
                        Arc::new(BlockCache::with_weighter(
                            estimated_blocks,
                            max_bytes as u64,
                            BlockDataWeighter,
                        ))
                    })
                    .clone()
            }
        };
        cache.get_or_insert_with(&(table_id, block_idx), || {
            let block = decode()?;
            on_cached();
            Ok(block)
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
static NEXT_SPILL_FILE_ID: AtomicU64 = AtomicU64::new(1);

/// A spilled table's blocks were checksummed when the table was built or
/// imported; the file can still be changed or corrupted on disk afterwards.
/// Reads re-verify each block and fail fast rather than return wrong data
/// (`context/memory-budget.md`, "Spill IO errors").
#[cfg(not(target_arch = "wasm32"))]
const SPILLED_BLOCK_CORRUPT: &str =
    "spilled SSTable block failed its checksum: the spill file was modified or the disk is corrupt";

fn block_checksum_ok(raw_block_and_check: &[u8]) -> bool {
    let Some(body_len) = raw_block_and_check.len().checked_sub(SIZE_OF_U32) else {
        return false;
    };
    let expected = u32::from_le_bytes(raw_block_and_check[body_len..].try_into().unwrap());
    expected == xxhash_rust::xxh32::xxh32(&raw_block_and_check[..body_len], XXH_SEED)
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
struct SpillFile {
    file: std::fs::File,
    path: std::path::PathBuf,
    len: usize,
    #[cfg(not(unix))]
    io_lock: std::sync::Mutex<()>,
}

#[cfg(not(target_arch = "wasm32"))]
impl SpillFile {
    fn create_and_write(dir: &std::path::Path, bytes: &[u8]) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let pid = std::process::id();
        loop {
            let seq = NEXT_SPILL_FILE_ID.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("loro-kv-{pid}-{seq}.sst"));
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(mut file) => {
                    if let Err(err) = (|| -> std::io::Result<()> {
                        use std::io::Write;
                        file.write_all(bytes)?;
                        file.flush()
                    })() {
                        drop(file);
                        let _ = std::fs::remove_file(&path);
                        return Err(err);
                    }
                    return Ok(Self {
                        file,
                        path,
                        len: bytes.len(),
                        #[cfg(not(unix))]
                        io_lock: std::sync::Mutex::new(()),
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }

    fn read_slice(&self, offset: usize, len: usize) -> std::io::Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(&mut buf, offset as u64)?;
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let _guard = self.io_lock.lock().unwrap();
            (&self.file).seek(SeekFrom::Start(offset as u64))?;
            (&self.file).read_exact(&mut buf)?;
        }
        Ok(buf)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for SpillFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug, Clone)]
enum SsTableBacking {
    Memory(Bytes),
    External(crate::SnapshotSlice),
    #[cfg(not(target_arch = "wasm32"))]
    File(Arc<SpillFile>),
}

/// Whether every non-large block in an `SsTable` is proven free of tombstones.
/// Only a locally completed build with `include_none == false` may construct
/// `VerifiedLive`; all imported tables start as `Unverified`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SmallBlocks {
    Unverified,
    VerifiedLive,
}

impl SmallBlocks {
    #[inline]
    fn from_include_none(include_none: bool) -> Self {
        if include_none {
            Self::Unverified
        } else {
            Self::VerifiedLive
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum BlockValidation {
    None,
    ChecksumsOnly,
    Full(Option<EntryCheck>),
}

#[derive(Debug)]
pub struct SsTable {
    backing: SsTableBacking,
    pub(crate) first_key: Bytes,
    pub(crate) last_key: Bytes,
    pub(crate) meta: Arc<[BlockMeta]>,
    meta_bytes: usize,
    pub(crate) meta_offset: usize,
    small_blocks: SmallBlocks,
    cache_scope: TableCacheScope,
    /// Optional in-memory Bloom filter (not serialized on wire) for fast negative
    /// point lookups on incremental L0/delta SSTables.
    bloom: Option<Arc<BloomFilter>>,
}

impl Clone for SsTable {
    fn clone(&self) -> Self {
        self.clone_with_cache(SharedBlockCache::new(
            self.cache_scope.block_cache.max_bytes(),
        ))
    }
}

impl SsTable {
    fn block_range_in(
        meta: &[BlockMeta],
        meta_offset: usize,
        idx: usize,
    ) -> std::ops::Range<usize> {
        let start = meta[idx].offset;
        let end = meta.get(idx + 1).map_or(meta_offset, |m| m.offset);
        start..end
    }

    fn block_range(&self, idx: usize) -> std::ops::Range<usize> {
        Self::block_range_in(&self.meta, self.meta_offset, idx)
    }

    fn from_parts(
        backing: SsTableBacking,
        meta: Arc<[BlockMeta]>,
        meta_offset: usize,
        block_cache: SharedBlockCache,
        bloom: Option<Arc<BloomFilter>>,
        small_blocks: SmallBlocks,
    ) -> Self {
        let first_key = meta
            .first()
            .map(|m| m.first_key().clone())
            .unwrap_or_default();
        let last_key = meta
            .last()
            .map(|m| m.last_key().clone())
            .unwrap_or_default();
        let meta_bytes = calc_meta_bytes(&meta);
        let cache_scope = TableCacheScope::new(meta.len(), block_cache);
        Self {
            backing,
            first_key,
            last_key,
            meta,
            meta_bytes,
            meta_offset,
            small_blocks,
            cache_scope,
            bloom,
        }
    }

    pub(crate) fn clone_with_cache(&self, block_cache: SharedBlockCache) -> Self {
        Self {
            backing: self.backing.clone(),
            first_key: self.first_key.clone(),
            last_key: self.last_key.clone(),
            meta: self.meta.clone(),
            meta_bytes: self.meta_bytes,
            meta_offset: self.meta_offset,
            small_blocks: self.small_blocks,
            cache_scope: self.cache_scope.clone_with_cache(block_cache),
            bloom: self.bloom.clone(),
        }
    }

    pub fn export_all(&self) -> Bytes {
        match &self.backing {
            SsTableBacking::Memory(data) => data.clone(),
            SsTableBacking::External(bytes) => bytes.load_all(),
            #[cfg(not(target_arch = "wasm32"))]
            SsTableBacking::File(file) => {
                let bytes = Bytes::from(
                    file.read_slice(0, file.len)
                        .expect("spilled SSTable file should be readable"),
                );
                Self::validate_contiguous_blocks(
                    &bytes,
                    &self.meta,
                    self.meta_offset,
                    BlockValidation::ChecksumsOnly,
                )
                .expect(SPILLED_BLOCK_CORRUPT);
                bytes
            }
        }
    }

    pub fn set_block_cache(&mut self, block_cache: SharedBlockCache) {
        self.cache_scope.set_cache(block_cache);
    }

    pub fn estimated_memory_bytes(&self) -> usize {
        let backing_bytes = match &self.backing {
            SsTableBacking::Memory(data) => data.len(),
            SsTableBacking::External(bytes) => bytes.len(),
            #[cfg(not(target_arch = "wasm32"))]
            SsTableBacking::File(_) => std::mem::size_of::<SpillFile>(),
        };
        let bloom_bytes = self
            .bloom
            .as_ref()
            .map_or(0, |b| b.heap_bytes() + std::mem::size_of::<BloomFilter>());
        backing_bytes
            + self.meta_bytes
            + self.cache_scope.heap_bytes()
            + bloom_bytes
            + std::mem::size_of::<Self>()
    }

    pub fn spilled_disk_bytes(&self) -> usize {
        match &self.backing {
            SsTableBacking::Memory(_) | SsTableBacking::External(_) => 0,
            #[cfg(not(target_arch = "wasm32"))]
            SsTableBacking::File(file) => file.len,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn spill_to_dir(&mut self, dir: &std::path::Path) -> std::io::Result<()> {
        let SsTableBacking::Memory(data) = &self.backing else {
            return Ok(());
        };
        if data.is_empty() {
            return Ok(());
        }
        let file = Arc::new(SpillFile::create_and_write(dir, data)?);
        self.backing = SsTableBacking::File(file);
        Ok(())
    }

    pub fn iter(&self) -> SsTableIter<'_> {
        SsTableIter::new(self)
    }

    /// Import an SsTable, verifying every block's checksum. This is the safe
    /// default for callers that don't have an outer integrity guarantee.
    ///
    /// `validate_blocks` also checks frame structure, block metadata and key
    /// ordering before infallible lazy reads. The cheap structural
    /// `validate_block_ranges` check always runs regardless.
    ///
    /// # Errors
    /// - [LoroError::DecodeChecksumMismatchError]
    /// - [LoroError::DecodeError]
    ///    - "Invalid magic number"
    ///    - "Invalid schema version"
    pub fn import_all(bytes: Bytes, validate_blocks: bool) -> LoroResult<Self> {
        let validation = if validate_blocks {
            BlockValidation::Full(None)
        } else {
            BlockValidation::ChecksumsOnly
        };
        Self::import_all_with(bytes, validation, SharedBlockCache::default_per_doc())
    }

    /// Import without per-block checksum verification (and without eager block
    /// validation).
    ///
    /// Only use this for trusted bytes produced by this crate, or after the
    /// embedded block checksums have already been validated. An outer envelope
    /// checksum alone is insufficient because it can be recomputed over malformed
    /// inner blocks.
    pub fn import_all_unchecked(bytes: Bytes) -> LoroResult<Self> {
        Self::import_all_with(
            bytes,
            BlockValidation::None,
            SharedBlockCache::default_per_doc(),
        )
    }

    fn validate_contiguous_blocks(
        bytes: &[u8],
        meta: &[BlockMeta],
        meta_offset: usize,
        validation: BlockValidation,
    ) -> LoroResult<()> {
        if matches!(validation, BlockValidation::None) {
            return Ok(());
        }
        for i in 0..meta.len() {
            let range = Self::block_range_in(meta, meta_offset, i);
            let Some(raw) = bytes.get(range) else {
                return Err(invalid_bytes());
            };
            if !block_checksum_ok(raw) {
                return Err(LoroError::DecodeChecksumMismatchError);
            }
            if let BlockValidation::Full(check) = validation {
                Self::validate_block(meta, i, raw, check)?;
            }
        }
        Ok(())
    }

    pub(crate) fn import_all_with(
        bytes: Bytes,
        validation: BlockValidation,
        block_cache: SharedBlockCache,
    ) -> LoroResult<Self> {
        let (meta, meta_offset) = Self::parse_index(
            bytes.len(),
            &bytes[..bytes.len().min(SSTABLE_HEADER_SIZE)],
            |i| (&bytes[i..]).get_u32_le() as usize,
            |range| bytes.slice(range),
        )?;
        Self::validate_contiguous_blocks(&bytes, &meta, meta_offset, validation)?;
        Ok(Self::from_parts(
            SsTableBacking::Memory(bytes),
            meta,
            meta_offset,
            block_cache,
            None,
            SmallBlocks::Unverified,
        ))
    }

    fn parse_index(
        data_len: usize,
        bytes: &[u8],
        read_offset: impl FnOnce(usize) -> usize,
        read_meta: impl FnOnce(std::ops::Range<usize>) -> Bytes,
    ) -> LoroResult<(Arc<[BlockMeta]>, usize)> {
        // magic number + schema version + meta offset
        if data_len < SSTABLE_HEADER_SIZE + SIZE_OF_U32 {
            return Err(LoroError::DecodeError("Invalid sstable bytes".into()));
        }
        let magic_number = u32::from_le_bytes((&bytes[..SIZE_OF_U32]).try_into().unwrap());
        if magic_number != u32::from_le_bytes(MAGIC_BYTES) {
            return Err(LoroError::DecodeError("Invalid magic number".into()));
        }
        let schema_version = bytes[SIZE_OF_U32];
        match schema_version {
            CURRENT_SCHEMA_VERSION => {}
            _ => {
                return Err(LoroError::DecodeError(
                    format!(
                        "Invalid schema version {schema_version}, current support max version is {CURRENT_SCHEMA_VERSION}"
                    )
                    .into(),
                ))
            }
        }

        let meta_offset = read_offset(data_len - SIZE_OF_U32);
        if meta_offset >= data_len - SIZE_OF_U32 {
            return Err(invalid_bytes());
        }
        let raw_meta = read_meta(meta_offset..data_len - SIZE_OF_U32);
        let meta = BlockMeta::decode_meta(raw_meta)?;
        Self::validate_block_ranges(&meta, meta_offset)?;
        Ok((meta, meta_offset))
    }

    pub(crate) fn from_snapshot_slice(
        bytes: crate::SnapshotSlice,
        cache: SharedBlockCache,
        check: Option<EntryCheck>,
    ) -> LoroResult<Self> {
        let mut prefix_buf = [0u8; SSTABLE_HEADER_SIZE];
        let prefix_len = bytes.len().min(SSTABLE_HEADER_SIZE);
        bytes.read_exact(0, &mut prefix_buf[..prefix_len]);
        let (meta, meta_offset) = Self::parse_index(
            bytes.len(),
            &prefix_buf[..prefix_len],
            |i| bytes.read_u32_le(i) as usize,
            |range| bytes.load(range),
        )?;
        // Check every inner checksum and block structure before installing the
        // table, matching `import_all_with(..., BlockValidation::Full(check), ...)`.
        if let Some(raw) = bytes.contiguous() {
            Self::validate_contiguous_blocks(
                raw,
                &meta,
                meta_offset,
                BlockValidation::Full(check),
            )?;
        } else {
            let mut scratch = vec![0; bytes.len().min(crate::SnapshotSlice::DEFAULT_CHUNK_SIZE)];
            // Fetch whole adjacent blocks together. In WASM two host calls per
            // small block (body and checksum) can dominate opening a snapshot.
            // The index has already been checked for ordered, non-overlapping
            // ranges. A block larger than the window still uses streaming XXH32.
            let mut window = 0..0;
            for (i, block) in meta.iter().enumerate() {
                let range = Self::block_range_in(&meta, meta_offset, i);
                if range.len() > scratch.len() {
                    let body_end = range.end - SIZE_OF_U32;
                    if bytes.checksum(range.start..body_end, XXH_SEED, &mut scratch)
                        != bytes.read_u32_le(body_end)
                    {
                        return Err(LoroError::DecodeChecksumMismatchError);
                    }
                    if block.is_large() && block.compression_type.is_none() {
                        // A raw single-value block only needs its first byte.
                        let mut first = [0u8; 1];
                        bytes.read_exact(range.start, &mut first);
                        Self::validate_large(&meta, i, Some(first[0]), check)?;
                    } else {
                        Self::validate_block(&meta, i, &bytes.load(range), check)?;
                    }
                    window = 0..0;
                } else {
                    if range.end > window.end {
                        window =
                            range.start..range.start.saturating_add(scratch.len()).min(meta_offset);
                        bytes.read_exact(window.start, &mut scratch[..window.len()]);
                    }
                    let raw = &scratch[range.start - window.start..range.end - window.start];
                    if !block_checksum_ok(raw) {
                        return Err(LoroError::DecodeChecksumMismatchError);
                    }
                    Self::validate_block(&meta, i, raw, check)?;
                }
            }
        }
        Ok(Self::from_parts(
            SsTableBacking::External(bytes),
            meta,
            meta_offset,
            cache,
            None,
            SmallBlocks::Unverified,
        ))
    }

    fn validate_block_ranges(meta: &[BlockMeta], meta_offset: usize) -> LoroResult<()> {
        if meta.is_empty() {
            return Err(invalid_bytes());
        }

        for i in 0..meta.len() {
            let range = Self::block_range_in(meta, meta_offset, i);
            if range.start < SSTABLE_HEADER_SIZE
                || range.end > meta_offset
                || range.start >= range.end
                || range.len() < SIZE_OF_U32
            {
                return Err(invalid_bytes());
            }
        }

        Ok(())
    }

    fn validate_block(
        meta: &[BlockMeta],
        i: usize,
        raw: &[u8],
        check: Option<EntryCheck>,
    ) -> LoroResult<()> {
        let m = &meta[i];
        let payload = &raw[..raw.len() - SIZE_OF_U32];
        if m.is_large() {
            let tag = match m.compression_type {
                CompressionType::None => payload.first().copied(),
                CompressionType::LZ4 => match crate::compress::lz4_frame_tag(payload) {
                    Some(tag) => tag,
                    None => Block::try_decode_slice(
                        raw,
                        true,
                        m.first_key().clone(),
                        m.compression_type,
                    )?
                    .data()
                    .first()
                    .copied(),
                },
            };
            return Self::validate_large(meta, i, tag, check);
        }
        let last = NormalBlock::validate_slice(payload, m.first_key(), m.compression_type, check)?;
        Self::validate_last_key(meta, i, &last)
    }

    fn validate_large(
        meta: &[BlockMeta],
        i: usize,
        tag: Option<u8>,
        check: Option<EntryCheck>,
    ) -> LoroResult<()> {
        let key = meta[i].first_key();
        if let Some(check) = check {
            check(key, tag)?;
        }
        Self::validate_last_key(meta, i, key)
    }

    fn validate_last_key(meta: &[BlockMeta], i: usize, last: &[u8]) -> LoroResult<()> {
        let m = &meta[i];
        if m.first_key().is_empty()
            || m.last_key().as_ref() != last
            || meta
                .get(i + 1)
                .is_some_and(|next| last >= next.first_key().as_ref())
        {
            return Err(invalid_bytes());
        }
        Ok(())
    }

    pub fn find_block_idx(&self, key: &[u8]) -> usize {
        self.meta
            .partition_point(|meta| meta.first_key().as_ref() <= key)
            .saturating_sub(1)
    }

    pub fn find_back_block_idx(&self, key: &[u8]) -> usize {
        self.meta
            .partition_point(|meta| meta.last_key().as_ref() <= key)
            .min(self.meta.len() - 1)
    }

    fn with_raw_block<R>(&self, block_idx: usize, f: impl FnOnce(&[u8]) -> R) -> R {
        #[cfg(test)]
        TEST_BLOCK_READS.with(|n| n.set(n.get() + 1));
        let range = self.block_range(block_idx);
        match &self.backing {
            SsTableBacking::Memory(data) => f(&data[range]),
            SsTableBacking::External(bytes) => f(&bytes.load(range)),
            #[cfg(not(target_arch = "wasm32"))]
            SsTableBacking::File(file) => {
                let raw = file
                    .read_slice(range.start, range.len())
                    .expect("spilled SSTable block should be readable");
                assert!(block_checksum_ok(&raw), "{SPILLED_BLOCK_CORRUPT}");
                f(&raw)
            }
        }
    }

    fn decode_block_from_raw(&self, block_idx: usize, raw: &[u8]) -> Block {
        #[cfg(test)]
        TEST_BLOCK_DECODES.with(|n| n.set(n.get() + 1));
        // The caller is responsible for validating SSTable integrity before lazy block reads.
        Block::try_decode_slice(
            raw,
            self.meta[block_idx].is_large(),
            self.meta[block_idx].first_key().clone(),
            self.meta[block_idx].compression_type,
        )
        .expect("validated SSTable block should decode")
    }

    pub(crate) fn read_block(&self, block_idx: usize) -> Arc<Block> {
        if let SsTableBacking::External(bytes) = &self.backing {
            let meta = &self.meta[block_idx];
            if meta.is_large() {
                let range = self.block_range(block_idx);
                let payload = bytes.slice(range.start..range.end - SIZE_OF_U32);
                let value = match meta.compression_type {
                    CompressionType::None => Some(payload.load_all()),
                    CompressionType::LZ4 => crate::compress::large_external_value(&payload),
                };
                if let Some(value_bytes) = value {
                    #[cfg(test)]
                    {
                        TEST_BLOCK_READS.with(|n| n.set(n.get() + 1));
                        TEST_BLOCK_DECODES.with(|n| n.set(n.get() + 1));
                    }
                    return Arc::new(Block::Large(crate::block::LargeValueBlock {
                        value_bytes,
                        encoded_bytes: Default::default(),
                        key: meta.first_key().clone(),
                    }));
                }
            }
        }
        self.with_raw_block(block_idx, |raw| {
            Arc::new(self.decode_block_from_raw(block_idx, raw))
        })
    }

    pub(crate) fn read_block_cached(&self, block_idx: usize) -> Arc<Block> {
        let is_large = self.meta[block_idx].is_large();
        self.cache_scope
            .read_cached(block_idx, is_large, || self.read_block(block_idx))
    }

    pub fn contains_key(&self, key: &[u8]) -> bool {
        self.key_status(key).is_some()
    }

    fn large_block_status(&self, block_idx: usize) -> KeyStatus {
        debug_assert!(self.meta[block_idx].is_large());
        let compression = self.meta[block_idx].compression_type;
        if compression == CompressionType::None {
            #[cfg(not(target_arch = "wasm32"))]
            let is_file = matches!(self.backing, SsTableBacking::File(_));
            #[cfg(target_arch = "wasm32")]
            let is_file = false;
            if !is_file {
                // Memory and External tables already verified checksums on import.
                // Checking length avoids copying multi-MiB uncompressed external values.
                return KeyStatus::from_non_empty(self.block_range(block_idx).len() > SIZE_OF_U32);
            }
        }
        let fast = self.with_raw_block(block_idx, |raw| {
            let payload_len = raw.len().checked_sub(SIZE_OF_U32)?;
            match compression {
                CompressionType::None => Some(payload_len > 0),
                CompressionType::LZ4 => {
                    crate::compress::lz4_frame_is_non_empty_fast(&raw[..payload_len])
                }
            }
        });
        let non_empty = match fast {
            Some(non_empty) => non_empty,
            None => !self.read_block_cached(block_idx).has_empty_value(),
        };
        KeyStatus::from_non_empty(non_empty)
    }

    fn find_block_for_key(&self, key: &[u8]) -> Option<usize> {
        if self.first_key > key || self.last_key < key {
            return None;
        }
        if let Some(bloom) = &self.bloom {
            if !bloom.may_contain(key) {
                return None;
            }
        }
        Some(self.find_block_idx(key))
    }

    /// Returns `None` if `key` is absent from this table, `Some(KeyStatus::Live)` if present with
    /// a non-empty value, and `Some(KeyStatus::Tombstone)` if present with an empty value.
    /// Avoids decompressing `LargeValueBlock` payloads while still validating LZ4 frame structure.
    pub(crate) fn key_status(&self, key: &[u8]) -> Option<KeyStatus> {
        let idx = self.find_block_for_key(key)?;
        if self.meta[idx].is_large() {
            return (self.meta[idx].first_key().as_ref() == key)
                .then(|| self.large_block_status(idx));
        }
        let block = self.read_block_cached(idx);
        let block_iter = BlockIter::new_seek_to_key(block, key);
        block_iter.peek_next_curr_key().and_then(|k| {
            if k == key {
                let non_empty = block_iter
                    .peek_next_curr_value()
                    .is_some_and(|v| !v.is_empty());
                Some(KeyStatus::from_non_empty(non_empty))
            } else {
                None
            }
        })
    }

    /// Scans `(key, status)` pairs in `[start, end]` in sorted key order without
    /// decompressing `LargeValueBlock` payloads.
    pub(crate) fn scan_keys_with_status(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Vec<(Bytes, KeyStatus)> {
        if self.meta.is_empty() {
            return Vec::new();
        }
        match start {
            Bound::Included(s) if self.last_key.as_ref() < s => return Vec::new(),
            Bound::Excluded(s) if self.last_key.as_ref() <= s => return Vec::new(),
            _ => {}
        }
        match end {
            Bound::Included(e) if self.first_key.as_ref() > e => return Vec::new(),
            Bound::Excluded(e) if self.first_key.as_ref() >= e => return Vec::new(),
            _ => {}
        }

        let start_idx = match start {
            Bound::Included(s) | Bound::Excluded(s) => self.find_block_idx(s),
            Bound::Unbounded => 0,
        };
        let end_idx = match end {
            Bound::Included(e) | Bound::Excluded(e) => self.find_back_block_idx(e),
            Bound::Unbounded => self.meta.len() - 1,
        };
        if start_idx > end_idx {
            return Vec::new();
        }

        let lo_ok = |key: &[u8]| match start {
            Bound::Included(s) => key >= s,
            Bound::Excluded(s) => key > s,
            Bound::Unbounded => true,
        };
        let hi_ok = |key: &[u8]| match end {
            Bound::Included(e) => key <= e,
            Bound::Excluded(e) => key < e,
            Bound::Unbounded => true,
        };

        let mut out = Vec::new();
        for idx in start_idx..=end_idx {
            let meta = &self.meta[idx];
            if !hi_ok(meta.first_key()) {
                break;
            }
            if !lo_ok(meta.last_key()) {
                continue;
            }
            if meta.is_large() {
                if lo_ok(meta.first_key()) && hi_ok(meta.first_key()) {
                    out.push((meta.first_key().clone(), self.large_block_status(idx)));
                }
            } else {
                let block = self.read_block_cached(idx);
                let mut iter = match start {
                    Bound::Included(s) | Bound::Excluded(s) if idx == start_idx => {
                        BlockIter::new_seek_to_key(block, s)
                    }
                    _ => BlockIter::new(block),
                };
                while let Some(k) = iter.peek_next_curr_key() {
                    if !hi_ok(&k) {
                        break;
                    }
                    if lo_ok(&k) {
                        let non_empty = iter.peek_next_curr_value().is_some_and(|v| !v.is_empty());
                        out.push((k, KeyStatus::from_non_empty(non_empty)));
                    }
                    iter.next();
                }
            }
        }
        out
    }

    #[allow(unused)]
    pub fn get(&self, key: &[u8]) -> Option<Bytes> {
        let idx = self.find_block_for_key(key)?;
        let block = self.read_block_cached(idx);
        let block_iter = BlockIter::new_seek_to_key(block, key);
        block_iter.peek_next_curr_key().and_then(|k| {
            if k == key {
                block_iter.peek_next_curr_value()
            } else {
                None
            }
        })
    }

    /// Bounded point lookup that avoids loading or caching oversized single-key
    /// large blocks when their encoded payload already proves `value.len() > max_bytes`.
    pub fn get_bounded(&self, key: &[u8], max_bytes: usize) -> BoundedGet {
        let Some(idx) = self.find_block_for_key(key) else {
            return BoundedGet::Missing;
        };
        let meta = &self.meta[idx];
        if meta.is_large() {
            if meta.first_key().as_ref() != key {
                return BoundedGet::Missing;
            }
            let raw_payload = self.block_range(idx).len().saturating_sub(SIZE_OF_U32);
            let raw_cap = match meta.compression_type {
                CompressionType::None => max_bytes,
                // LZ4 worst-case expansion on incompressible payloads is ~0.4% + framing.
                CompressionType::LZ4 => max_bytes.saturating_add(max_bytes / 128 + 64),
            };
            if raw_payload > raw_cap {
                return BoundedGet::ExceedsLimit;
            }
            let Ok(block) = self.cache_scope.try_read_cached(idx, true, || {
                let block = self.read_block(idx);
                if block.data().len() > max_bytes {
                    return Err(());
                }
                Ok(block)
            }) else {
                return BoundedGet::ExceedsLimit;
            };
            let val = block.data();
            return if val.len() > max_bytes {
                BoundedGet::ExceedsLimit
            } else {
                BoundedGet::Found(val)
            };
        }
        let block = self.read_block_cached(idx);
        let block_iter = BlockIter::new_seek_to_key(block, key);
        match block_iter.peek_next_curr_key() {
            Some(k) if k == key => match block_iter.peek_next_curr_value() {
                Some(v) if v.len() > max_bytes => BoundedGet::ExceedsLimit,
                Some(v) => BoundedGet::Found(v),
                None => BoundedGet::Missing,
            },
            _ => BoundedGet::Missing,
        }
    }

    pub(crate) fn external_source(&self) -> Option<&crate::SnapshotSlice> {
        match &self.backing {
            SsTableBacking::External(source) => Some(source),
            _ => None,
        }
    }

    pub(crate) fn segmented_source(&self, min_memory_bytes: usize) -> Option<crate::SnapshotSlice> {
        match &self.backing {
            SsTableBacking::External(source) => Some(source.clone()),
            SsTableBacking::Memory(data) if data.len() >= min_memory_bytes => {
                Some(data.clone().into())
            }
            _ => None,
        }
    }

    pub(crate) fn is_external(&self) -> bool {
        matches!(self.backing, SsTableBacking::External(_))
    }

    pub fn data_size(&self) -> usize {
        match &self.backing {
            SsTableBacking::Memory(data) => data.len(),
            SsTableBacking::External(bytes) => bytes.len(),
            #[cfg(not(target_arch = "wasm32"))]
            SsTableBacking::File(file) => file.len,
        }
    }

    pub fn meta_len(&self) -> usize {
        self.meta.len()
    }
}

#[derive(Clone)]
pub struct SsTableIter<'a> {
    table: &'a SsTable,
    state: SsTableIterState,
    cache_reads: bool,
}

impl Debug for SsTableIter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SsTableIter")
            .field("state", &self.state)
            .finish()
    }
}

impl<'a> SsTableIter<'a> {
    fn new(table: &'a SsTable) -> Self {
        Self::new_scan(table, Bound::Unbounded, Bound::Unbounded)
    }

    pub fn new_scan(table: &'a SsTable, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Self {
        Self::new_scan_with_cache(table, start, end, true)
    }

    pub fn new_scan_uncached(table: &'a SsTable, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Self {
        Self::new_scan_with_cache(table, start, end, false)
    }

    fn new_scan_with_cache(
        table: &'a SsTable,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        cache_reads: bool,
    ) -> Self {
        if table.meta.is_empty() {
            return SsTableIter {
                table,
                state: SsTableIterState::Exhausted,
                cache_reads,
            };
        }
        let read_block = |idx| {
            if cache_reads {
                table.read_block_cached(idx)
            } else {
                table.read_block(idx)
            }
        };
        let (table_idx, start_key, excluded) = match start {
            Bound::Included(key) | Bound::Excluded(key) => {
                let is_excluded = matches!(start, Bound::Excluded(_));
                notify_cov(if is_excluded {
                    "kv-store::SstableIter::new_scan::start excluded"
                } else {
                    "kv-store::SstableIter::new_scan::start included"
                });
                (
                    table.find_block_idx(key),
                    Some(key),
                    is_excluded.then_some(key),
                )
            }
            Bound::Unbounded => {
                notify_cov("kv-store::SstableIter::new_scan::start unbounded");
                (0, None, None)
            }
        };
        let (end_idx, end_key, end_excluded) = match end {
            Bound::Included(key) | Bound::Excluded(key) => {
                let is_excluded = matches!(end, Bound::Excluded(_));
                notify_cov(if is_excluded {
                    "kv-store::SstableIter::new_scan::end excluded"
                } else {
                    "kv-store::SstableIter::new_scan::end included"
                });
                (
                    table.find_back_block_idx(key),
                    Some(key),
                    is_excluded.then_some(key),
                )
            }
            Bound::Unbounded => {
                notify_cov("kv-store::SstableIter::new_scan::end unbounded");
                let end_idx = table.meta.len() - 1;
                if end_idx == table_idx {
                    notify_cov("kv-store::SstableIter::new_scan::unbounded equal");
                }
                (end_idx, None, None)
            }
        };

        if end_idx < table_idx {
            return SsTableIter {
                table,
                state: SsTableIterState::Exhausted,
                cache_reads,
            };
        }

        let mut iter = match start_key {
            Some(key) => BlockIter::new_seek_to_key(read_block(table_idx), key),
            None => BlockIter::new(read_block(table_idx)),
        };
        let state = if end_idx == table_idx {
            if let Some(key) = end_key {
                iter.back_to_key(key);
                if !iter.has_next_back() {
                    iter.next();
                }
            }
            SsTableIterState::Single(iter)
        } else {
            let back = match end_key {
                Some(key) => BlockIter::new_back_to_key(read_block(end_idx), key),
                None => BlockIter::new(read_block(end_idx)),
            };
            SsTableIterState::Double {
                front_idx: table_idx,
                front: iter,
                back_idx: end_idx,
                back,
            }
        };

        let mut ans = SsTableIter {
            table,
            state,
            cache_reads,
        };
        // the current iter may be empty, but has next iter. we need to skip the empty iter
        ans.skip_empty_side::<false>();
        ans.skip_empty_side::<true>();

        if let Some(key) = excluded {
            if ans.has_next() && ans.peek_next_key().unwrap() == key {
                ans.next();
            }
        }
        if let Some(key) = end_excluded {
            if ans.has_next_back() && ans.peek_next_back_key().unwrap() == key {
                ans.next_back();
            }
        }
        ans
    }

    fn has_side<const BACK: bool>(&self) -> bool {
        match &self.state {
            SsTableIterState::Exhausted => false,
            SsTableIterState::Single(iter) => iter.has_side::<BACK>(),
            SsTableIterState::Double { .. } => true,
        }
    }

    fn skip_empty_side<const BACK: bool>(&mut self) {
        while self.has_side::<BACK>()
            && self
                .state
                .side::<BACK>()
                .is_some_and(|iter| !iter.has_side::<BACK>())
        {
            self.step_side::<BACK>();
        }
    }

    fn advance_block_side<const BACK: bool>(&mut self) {
        match &mut self.state {
            SsTableIterState::Exhausted => {}
            SsTableIterState::Single(_) => {
                self.state = SsTableIterState::Exhausted;
            }
            SsTableIterState::Double {
                front_idx,
                front,
                back_idx,
                back,
            } => {
                debug_assert!(*front_idx < *back_idx);
                if BACK {
                    *back_idx -= 1;
                } else {
                    *front_idx += 1;
                }
                if *front_idx == *back_idx {
                    let iter = if BACK { front.clone() } else { back.clone() };
                    self.state = SsTableIterState::Single(iter);
                } else {
                    let idx = if BACK { *back_idx } else { *front_idx };
                    debug_assert!(idx < self.table.meta.len());
                    let block = if self.cache_reads {
                        self.table.read_block_cached(idx)
                    } else {
                        self.table.read_block(idx)
                    };
                    let target = if BACK { back } else { front };
                    *target = BlockIter::new(block);
                    self.skip_empty_side::<BACK>();
                }
            }
        }
    }

    fn step_side<const BACK: bool>(&mut self) {
        let Some(iter) = self.state.side_mut::<BACK>() else {
            return;
        };
        iter.step::<BACK>();
        if !iter.has_side::<BACK>() {
            self.advance_block_side::<BACK>();
        }
    }

    fn has_next(&self) -> bool {
        self.has_side::<false>()
    }

    fn has_next_back(&self) -> bool {
        self.has_side::<true>()
    }

    pub fn peek_next_key(&self) -> Option<Bytes> {
        self.state
            .side::<false>()
            .and_then(BlockIter::peek_key_side::<false>)
    }

    pub fn peek_next_value(&self) -> Option<Bytes> {
        self.state
            .side::<false>()
            .and_then(BlockIter::peek_value_side::<false>)
    }

    pub fn peek_next_back_key(&self) -> Option<Bytes> {
        self.state
            .side::<true>()
            .and_then(BlockIter::peek_key_side::<true>)
    }

    pub fn peek_next_back_value(&self) -> Option<Bytes> {
        self.state
            .side::<true>()
            .and_then(BlockIter::peek_value_side::<true>)
    }

    pub fn next(&mut self) {
        self.step_side::<false>();
    }

    pub fn next_block(&mut self) {
        self.advance_block_side::<false>();
    }

    pub fn next_back(&mut self) {
        self.step_side::<true>();
    }

    pub fn peek_next_block(&self) -> Option<&Arc<Block>> {
        self.has_next()
            .then(|| self.state.side::<false>().map(BlockIter::peek_block))
            .flatten()
    }
}

impl_kv_double_ended_iter!(
    SsTableIter<'_>,
    peek_next_key,
    peek_next_value,
    peek_next_back_key,
    peek_next_back_value
);

pub(crate) fn get_common_prefix_len_and_strip<'a, T: AsRef<[u8]> + ?Sized>(
    this: &'a T,
    last: &T,
) -> (u8, &'a [u8]) {
    let mut common_prefix_len = 0;
    for (i, (a, b)) in this.as_ref().iter().zip(last.as_ref().iter()).enumerate() {
        if a != b || i == 255 {
            common_prefix_len = i;
            break;
        }
    }

    let suffix = &this.as_ref()[common_prefix_len..];
    (common_prefix_len as u8, suffix)
}

#[derive(Clone, Debug)]
enum SsTableIterState {
    Exhausted,
    Single(BlockIter),
    /// Invariant: `front_idx < back_idx`.
    Double {
        front_idx: usize,
        front: BlockIter,
        back_idx: usize,
        back: BlockIter,
    },
}

impl SsTableIterState {
    fn side<const BACK: bool>(&self) -> Option<&BlockIter> {
        match self {
            Self::Exhausted => None,
            Self::Single(iter) => Some(iter),
            Self::Double { front, back, .. } => Some(if BACK { back } else { front }),
        }
    }

    fn side_mut<const BACK: bool>(&mut self) -> Option<&mut BlockIter> {
        match self {
            Self::Exhausted => None,
            Self::Single(iter) => Some(iter),
            Self::Double { front, back, .. } => Some(if BACK { back } else { front }),
        }
    }
}
#[cfg(test)]
mod test {
    use super::*;
    use crate::test_support::{
        assert_bidi_iter, make_block, make_table, make_table_with, tracked_bytes, Dir,
    };

    const FIRST_BLOCK_OFFSET: usize = SIZE_OF_U32 + SIZE_OF_U8;

    #[test]
    fn imported_metadata_does_not_retain_input_buffer() {
        let table = make_table_with(
            &[(b"a", b"value"), (b"z", b"value")],
            4096,
            CompressionType::None,
            false,
        );
        let (bytes, dropped) = tracked_bytes(table.export_all().to_vec());
        let table = SsTable::import_all(bytes, false).unwrap();
        let metadata = table.meta.clone();
        drop(table);
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(metadata[0].first_key().as_ref(), b"a");
        assert_eq!(metadata[0].last_key().as_ref(), b"z");
    }

    fn malformed_sstable_bytes(block_bytes: &[u8], meta: &[BlockMeta]) -> Bytes {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MAGIC_BYTES);
        bytes.push(CURRENT_SCHEMA_VERSION);
        bytes.extend_from_slice(block_bytes);
        let meta_offset = bytes.len();
        BlockMeta::encode_meta(meta, &mut bytes);
        bytes.extend_from_slice(&(meta_offset as u32).to_le_bytes());
        bytes.into()
    }

    fn normal_block_bytes(pairs: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        make_block(pairs).encode(&mut bytes, CompressionType::None);
        bytes
    }

    fn normal_meta(offset: usize, first_key: &'static [u8], last_key: &'static [u8]) -> BlockMeta {
        BlockMeta {
            offset,
            compression_type: CompressionType::None,
            keys: BlockKeyRange::Normal {
                first: Bytes::from_static(first_key),
                last: Bytes::from_static(last_key),
            },
        }
    }

    fn large_block_bytes(value: &[u8]) -> Vec<u8> {
        let mut bytes = value.to_vec();
        let checksum = xxhash_rust::xxh32::xxh32(value, XXH_SEED);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        bytes
    }

    #[test]
    fn block_double_end_iter() {
        let block = make_block(&[
            (b"key1", b"value1"),
            (b"key2", b"value2"),
            (b"key3", b"value3"),
        ]);
        let iter = BlockIter::new(block);
        println!("{iter:?}");
        assert_bidi_iter(
            iter,
            &[
                (Dir::F, b"key1", b"value1"),
                (Dir::B, b"key3", b"value3"),
                (Dir::F, b"key2", b"value2"),
            ],
        );
    }

    #[test]
    fn block_range_iter() {
        let pairs: &[(&[u8], &[u8])] = &[
            (b"key1", b"value1"),
            (b"key2", b"value2"),
            (b"key3", b"value3"),
        ];
        assert_bidi_iter(
            BlockIter::new_scan(
                make_block(pairs),
                Bound::Included(b"key0"),
                Bound::Included(b"key4"),
            ),
            &[
                (Dir::F, b"key1", b"value1"),
                (Dir::B, b"key3", b"value3"),
                (Dir::F, b"key2", b"value2"),
            ],
        );

        assert_bidi_iter(
            BlockIter::new_scan(
                make_block(pairs),
                Bound::Included(b"key1"),
                Bound::Included(b"key3"),
            ),
            &[
                (Dir::F, b"key1", b"value1"),
                (Dir::B, b"key3", b"value3"),
                (Dir::F, b"key2", b"value2"),
            ],
        );

        assert_bidi_iter(
            BlockIter::new_scan(
                make_block(&[
                    (b"key0", b"value0"),
                    (b"key2", b"value2"),
                    (b"key3", b"value3"),
                ]),
                Bound::Included(b"key1"),
                Bound::Included(b"key3"),
            ),
            &[(Dir::F, b"key2", b"value2"), (Dir::B, b"key3", b"value3")],
        );
    }

    #[test]
    fn block_scan() {
        assert_bidi_iter(
            BlockIter::new_scan(
                make_block(&[
                    (b"key1", b"value1"),
                    (b"key2", b"value2"),
                    (b"key3", b"value3"),
                ]),
                Bound::Excluded(b"key1"),
                Bound::Unbounded,
            ),
            &[(Dir::F, b"key2", b"value2"), (Dir::B, b"key3", b"value3")],
        );
    }

    #[test]
    fn block_scan2() {
        assert_bidi_iter(
            BlockIter::new_scan(
                make_block(&[
                    (b"key1", b"value1"),
                    (b"key2", b"value2"),
                    (b"key3", b"value3"),
                ]),
                Bound::Unbounded,
                Bound::Excluded(b"key3"),
            ),
            &[(Dir::F, b"key1", b"value1"), (Dir::B, b"key2", b"value2")],
        );
    }

    #[test]
    fn block_double_end_iter_with_delete() {
        assert_bidi_iter(
            BlockIter::new(make_block(&[
                (b"key1", b"value1"),
                (b"key2", b"value2"),
                (b"key4", b""),
                (b"key3", b"value3"),
            ])),
            &[
                (Dir::F, b"key1", b"value1"),
                (Dir::B, b"key3", b"value3"),
                (Dir::F, b"key2", b"value2"),
                (Dir::B, b"key4", b""),
            ],
        );
    }

    #[test]
    fn sstable_iter() {
        let table = make_table(
            &[
                (b"key1", b"value1"),
                (b"key2", b"value2"),
                (b"key3", b"value3"),
            ],
            CompressionType::LZ4,
        );
        assert_bidi_iter(
            table.iter(),
            &[
                (Dir::F, b"key1", b"value1"),
                (Dir::B, b"key3", b"value3"),
                (Dir::F, b"key2", b"value2"),
            ],
        );
    }

    #[test]
    fn sstable_builder_reserves_capacity_hint() {
        let builder = SsTableBuilder::with_capacity(10, CompressionType::LZ4, true, 4096);
        assert!(builder.data.capacity() >= 4096);

        let builder = SsTableBuilder::with_capacity(10, CompressionType::LZ4, true, 0);
        assert!(builder.data.capacity() >= MAGIC_BYTES.len() + SIZE_OF_U8);
    }

    #[test]
    fn sstable_iter_with_delete() {
        let table = make_table(
            &[
                (b"key1", b"value1"),
                (b"key4", b""),
                (b"key2", b"value2"),
                (b"key5", b""),
                (b"key3", b"value3"),
            ],
            CompressionType::LZ4,
        );
        assert_bidi_iter(
            table.iter(),
            &[
                (Dir::F, b"key1", b"value1"),
                (Dir::B, b"key3", b"value3"),
                (Dir::F, b"key4", b""),
                (Dir::B, b"key5", b""),
                (Dir::F, b"key2", b"value2"),
            ],
        );
    }

    #[test]
    fn sstable_scan() {
        let table = make_table(
            &[
                (b"key1", b"value1"),
                (b"key4", b""),
                (b"key2", b"value2"),
                (b"key5", b""),
                (b"key3", b"value3"),
            ],
            CompressionType::LZ4,
        );
        assert!(table.contains_key(b"key1"));
        assert_bidi_iter(
            SsTableIter::new_scan(&table, Bound::Excluded(b"key1"), Bound::Unbounded),
            &[
                (Dir::B, b"key3", b"value3"),
                (Dir::F, b"key4", b""),
                (Dir::B, b"key5", b""),
                (Dir::F, b"key2", b"value2"),
            ],
        );
    }

    #[test]
    fn sstable_import_checksum() {
        // Create an SSTable in memory
        let original_table = make_table(
            &[
                (b"key1", b"value1"),
                (b"key2", b"value2"),
                (b"key3", b"value3"),
            ],
            CompressionType::LZ4,
        );
        let mut buffer = original_table.export_all().to_vec();
        buffer[11] = 123;
        assert!(SsTable::import_all(buffer.into(), true).is_err());
    }

    #[test]
    fn sstable_import_rejects_empty_meta() {
        assert!(SsTable::import_all(malformed_sstable_bytes(&[], &[]), false).is_err());
    }

    #[test]
    fn sstable_import_rejects_invalid_block_ranges() {
        let meta = [normal_meta(FIRST_BLOCK_OFFSET, b"key", b"key")];
        assert!(SsTable::import_all(malformed_sstable_bytes(&[0, 1, 2], &meta), false).is_err());

        let meta = [normal_meta(FIRST_BLOCK_OFFSET + 8, b"key", b"key")];
        assert!(SsTable::import_all(malformed_sstable_bytes(&[0, 1, 2, 3], &meta), false).is_err());
    }

    #[test]
    fn sstable_import_rejects_undecodable_block_payload() {
        let meta = [normal_meta(FIRST_BLOCK_OFFSET, b"key", b"key")];
        let checksum_only = xxhash_rust::xxh32::xxh32(&[], XXH_SEED).to_le_bytes();
        assert!(SsTable::import_all(malformed_sstable_bytes(&checksum_only, &meta), true).is_err());
    }

    #[test]
    fn sstable_import_rejects_meta_last_key_that_mismatches_block() {
        let meta = [normal_meta(FIRST_BLOCK_OFFSET, b"key", b"a")];

        assert!(SsTable::import_all(
            malformed_sstable_bytes(&normal_block_bytes(&[(b"key", b"value")]), &meta),
            true
        )
        .is_err());
    }

    #[test]
    fn sstable_import_rejects_unsorted_block_key_ranges() {
        let first_block = normal_block_bytes(&[(b"b", b"value")]);
        let second_block = normal_block_bytes(&[(b"a", b"value")]);
        let second_offset = FIRST_BLOCK_OFFSET + first_block.len();
        let meta = [
            normal_meta(FIRST_BLOCK_OFFSET, b"b", b"b"),
            normal_meta(second_offset, b"a", b"a"),
        ];
        let mut block_bytes = first_block;
        block_bytes.extend_from_slice(&second_block);

        assert!(SsTable::import_all(malformed_sstable_bytes(&block_bytes, &meta), true).is_err());
    }

    #[test]
    fn sstable_import_rejects_unsorted_keys_inside_block() {
        let block_bytes = normal_block_bytes(&[(b"a", b"1"), (b"c", b"2"), (b"b", b"3")]);
        let meta = [normal_meta(FIRST_BLOCK_OFFSET, b"a", b"b")];

        assert!(SsTable::import_all(malformed_sstable_bytes(&block_bytes, &meta), true).is_err());
    }

    #[test]
    fn sstable_import_rejects_empty_large_block_key() {
        let meta = [BlockMeta {
            offset: FIRST_BLOCK_OFFSET,
            compression_type: CompressionType::None,
            keys: BlockKeyRange::Large(Bytes::new()),
        }];

        assert!(SsTable::import_all(
            malformed_sstable_bytes(&large_block_bytes(b"value"), &meta),
            true
        )
        .is_err());
    }

    #[test]
    fn sstable_import_fast_path_skips_block_validation() {
        let meta = [normal_meta(FIRST_BLOCK_OFFSET, b"key", b"a")];

        let bytes = malformed_sstable_bytes(&normal_block_bytes(&[(b"key", b"value")]), &meta);
        assert!(SsTable::import_all(bytes, false).is_ok());
    }

    #[test]
    fn sstable_import_block_checksum_only_skipped_when_unchecked() {
        // The public `import_all` always verifies per-block checksums (with or
        // without the heavier `validate_blocks` decode). Only the explicit
        // `import_all_unchecked` fast path skips them, and its caller is then
        // responsible for accepting only trusted or previously validated bytes.
        let mut block_bytes = normal_block_bytes(&[(b"key", b"value")]);
        *block_bytes.last_mut().unwrap() ^= 0xff;
        let meta = [normal_meta(FIRST_BLOCK_OFFSET, b"key", b"key")];

        let bytes = malformed_sstable_bytes(&block_bytes, &meta);
        // Full validation catches the corrupted checksum.
        assert!(SsTable::import_all(bytes.clone(), true).is_err());
        // The cheap per-block checksum (always on for the public API) catches it too.
        assert!(SsTable::import_all(bytes.clone(), false).is_err());
        // Only the explicit unchecked fast path skips the check.
        assert!(SsTable::import_all_unchecked(bytes).is_ok());
    }

    #[test]
    fn cached_blocks_do_not_retain_sstable_buffer_and_evict_on_drop_or_swap() {
        // Build >64 blocks (plus a large block) so the Heap `CachedBlockSet` path
        // and both `Block::Normal` and `Block::Large` decode paths are exercised.
        let mut builder = SsTableBuilder::new(128, CompressionType::LZ4, false);
        for i in 0..80_u32 {
            let key = format!("k-{i:04}");
            let val = format!("value-{i:04}-{}", "x".repeat(96));
            builder.add(Bytes::from(key), Bytes::from(val));
        }
        builder.add(
            Bytes::from_static(b"z-large"),
            Bytes::from(vec![b'L'; 1024]),
        );
        let raw_table = builder.build().export_all().to_vec();

        let parent_cache = SharedBlockCache::new(4 * 1024 * 1024);
        let doc_cache = SharedBlockCache::default_per_doc();
        doc_cache.set_parent(Some(&parent_cache));

        let (owned, dropped) = tracked_bytes(raw_table);
        let table =
            SsTable::import_all_with(owned, BlockValidation::ChecksumsOnly, doc_cache.clone())
                .unwrap();
        assert!(
            table.meta_len() > 64,
            "expected >64 blocks, got {}",
            table.meta_len()
        );

        // Read both a normal block and a large block into the shared parent cache,
        // and also hold onto a decoded `Arc<Block>` past table drop.
        assert!(table.get(b"k-0070").is_some());
        assert_eq!(table.get(b"z-large").unwrap().len(), 1024);
        let held_block = table.read_block_cached(0);
        let table_cached_bytes = parent_cache.used_bytes();
        assert!(table_cached_bytes > 0);

        // Cloning assigns an independent table ID; attaching the clone to `doc_cache`,
        // warming a block, and swapping its cache evicts only the clone's block.
        let mut cloned = table.clone_with_cache(doc_cache);
        assert!(cloned.get(b"k-0010").is_some());
        assert!(parent_cache.used_bytes() > table_cached_bytes);
        cloned.set_block_cache(SharedBlockCache::new(0));
        assert_eq!(parent_cache.used_bytes(), table_cached_bytes);
        drop(cloned);
        assert_eq!(parent_cache.used_bytes(), table_cached_bytes);

        drop(table);

        // Even while `held_block` stays alive, the SSTable backing buffer must be
        // freed immediately, and `parent_cache` must have zero zombie entries left.
        assert!(
            dropped.load(Ordering::SeqCst),
            "decoded/cached Block retained the SSTable input buffer after table drop"
        );
        assert_eq!(
            parent_cache.used_bytes(),
            0,
            "dropping SsTable should evict its blocks from SharedBlockCache"
        );
        assert!(!held_block.is_empty());
    }

    #[test]
    fn sstable_reversed_range_and_block_iter_finish_stay_exhausted() {
        let mut builder = SsTableBuilder::new(64, CompressionType::None, false);
        for i in 0..20u8 {
            builder.add(Bytes::from(format!("k{i:02}")), Bytes::from(vec![b'x'; 24]));
        }
        let table = builder.build();
        assert!(table.meta_len() > 2);

        let mut iter =
            SsTableIter::new_scan(&table, Bound::Included(b"k19"), Bound::Included(b"k00"));
        assert_eq!(iter.peek_next_key(), None);
        assert_eq!(iter.peek_next_back_key(), None);
        iter.next();
        assert_eq!(iter.peek_next_key(), None);
        iter.next_back();
        assert_eq!(iter.peek_next_back_key(), None);

        let mut block_iter = BlockIter::new(table.read_block(0));
        block_iter.finish();
        block_iter.next();
        assert_eq!(block_iter.peek_next_curr_key(), None);
        block_iter.next_back();
        assert_eq!(block_iter.peek_back_curr_key(), None);
    }

    #[test]
    fn shared_block_cache_preserves_custom_default_after_clearing_explicit_cap() {
        let cache = SharedBlockCache::default_per_doc();
        cache.set_max_bytes(512 * 1024);
        assert_eq!(cache.max_bytes(), 512 * 1024);
        cache.set_explicit_max_bytes(Some(128 * 1024));
        assert_eq!(cache.max_bytes(), 128 * 1024);
        cache.set_explicit_max_bytes(None);
        assert_eq!(cache.max_bytes(), 512 * 1024);
    }
}
