use std::{
    fmt::Debug,
    ops::{Bound, Range},
    sync::Arc,
};

use bytes::{Buf, Bytes};
use loro_common::LoroResult;
use once_cell::sync::OnceCell;

use crate::{
    compress::{decompress_slice, decompress_with_limit, CompressionType},
    sstable::{get_common_prefix_len_and_strip, SIZE_OF_U32, XXH_SEED},
};

use super::mem_store::EntryCheck;
use super::sstable::{invalid_bytes, SIZE_OF_U16, SIZE_OF_U8};

pub(crate) const MAX_NORMAL_BLOCK_DATA_LEN: usize = u16::MAX as usize;
const MAX_NORMAL_BLOCK_ENTRIES: usize = u16::MAX as usize;
// Data, one u16 offset per entry and the trailing entry count.
const MAX_NORMAL_BLOCK_DECODED_LEN: usize =
    MAX_NORMAL_BLOCK_DATA_LEN + SIZE_OF_U16 * (MAX_NORMAL_BLOCK_ENTRIES + 1);

#[derive(Debug, Clone)]
pub struct LargeValueBlock {
    // without checksum
    pub value_bytes: Bytes,
    /// Left empty (`OnceCell::new()`) on internal slice decodes and [`BlockBuilder::build`] so
    /// cached blocks never retain slices of an `SsTable` buffer; populated with a detached copy
    /// only by the legacy public [`Block::decode`] constructor.
    pub encoded_bytes: OnceCell<(Bytes, CompressionType)>,
    pub key: Bytes,
}

fn compress_and_append_checksum(
    w: &mut Vec<u8>,
    raw: &[u8],
    mut compression_type: CompressionType,
    fallback_cov: &'static str,
) -> CompressionType {
    let origin_len = w.len();
    crate::compress::compress_with_trailer_cap(w, raw, compression_type, SIZE_OF_U32);
    if !compression_type.is_none() && w.len() - origin_len > raw.len() {
        w.truncate(origin_len);
        crate::compress::compress_with_trailer_cap(w, raw, CompressionType::None, SIZE_OF_U32);
        ensure_cov::notify_cov(fallback_cov);
        compression_type = CompressionType::None;
    }
    let checksum = xxhash_rust::xxh32::xxh32(&w[origin_len..], XXH_SEED);
    w.extend_from_slice(&checksum.to_le_bytes());
    compression_type
}

impl LargeValueBlock {
    /// ┌──────────────────────────┐
    /// │Large Block               │
    /// │┌ ─ ─ ─ ┬ ─ ─ ─ ─ ─ ─ ─ ─ │
    /// │  value   Block Checksum ││
    /// ││ bytes │      u32        │
    /// │ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘│
    /// └──────────────────────────┘
    fn encode(&self, w: &mut Vec<u8>, compression_type: CompressionType) -> CompressionType {
        if let Some((bytes, encoded_compression_type)) = self.encoded_bytes.get() {
            if encoded_compression_type == &compression_type {
                w.extend_from_slice(bytes);
                return compression_type;
            }
        }
        compress_and_append_checksum(
            w,
            &self.value_bytes,
            compression_type,
            "kv_store::block::LargeValueBlock::encode::compress_fallback",
        )
    }

    fn decode_slice(
        raw_block_and_check: &[u8],
        key: Bytes,
        compression_type: CompressionType,
    ) -> LoroResult<Self> {
        let Some(compressed_len) = raw_block_and_check.len().checked_sub(SIZE_OF_U32) else {
            return Err(invalid_bytes());
        };
        let mut value_bytes = vec![];
        decompress_slice(
            &mut value_bytes,
            &raw_block_and_check[..compressed_len],
            compression_type,
        )?;
        Ok(LargeValueBlock {
            value_bytes: Bytes::from(value_bytes.into_boxed_slice()),
            encoded_bytes: OnceCell::new(),
            key,
        })
    }
}

#[derive(Debug, Clone)]
pub struct NormalBlock {
    pub data: Bytes,
    /// Left empty (`OnceCell::new()`) on internal slice decodes and [`BlockBuilder::build`] so
    /// cached blocks never retain slices of an `SsTable` buffer; populated with a detached copy
    /// only by the legacy public [`Block::decode`] constructor.
    pub encoded_data: OnceCell<(Bytes, CompressionType)>,
    pub first_key: Bytes,
    pub offsets: Vec<u16>,
}

impl NormalBlock {
    /// ┌────────────────────────────────────────────────────────────────────────────────────────┐
    /// │Block                                                                                   │
    /// │┌ ─ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─ ─┌ ─ ─ ─┌ ─ ─ ─ ┬ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ─ │
    /// │ Key Value Chunk  ...  │Key Value Chunk  offset │ ...  │ offset  kv len │Block Checksum││
    /// ││     bytes     │      │     bytes     │  u16   │      │  u16  │  u16   │     u32       │
    /// │ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ┘│
    /// └────────────────────────────────────────────────────────────────────────────────────────┘
    ///
    /// The block body may be compressed then we calculate its checksum (the checksum is not compressed).
    fn encode(&self, w: &mut Vec<u8>, compression_type: CompressionType) -> CompressionType {
        if let Some((encoded_data, encoded_compression_type)) = self.encoded_data.get() {
            if encoded_compression_type == &compression_type {
                w.extend_from_slice(encoded_data);
                return compression_type;
            }
        }

        let mut buf = self.data.to_vec();
        for offset in &self.offsets {
            buf.extend_from_slice(&offset.to_le_bytes());
        }
        buf.extend_from_slice(&(self.offsets.len() as u16).to_le_bytes());
        compress_and_append_checksum(
            w,
            &buf,
            compression_type,
            "kv_store::block::NormalBlock::encode::compress_fallback",
        )
    }

    fn decode_slice(
        raw_block_and_check: &[u8],
        first_key: Bytes,
        compression_type: CompressionType,
    ) -> LoroResult<NormalBlock> {
        let compressed_len = raw_block_and_check
            .len()
            .checked_sub(SIZE_OF_U32)
            .ok_or_else(invalid_bytes)?;
        let mut data = vec![];
        decompress_with_limit(
            &mut data,
            &raw_block_and_check[..compressed_len],
            compression_type,
            MAX_NORMAL_BLOCK_DECODED_LEN,
        )?;
        let (data_end, _) = Self::validate_decoded_data(&data, &first_key, None)?;
        let offsets = data[data_end..data.len() - SIZE_OF_U16]
            .chunks_exact(SIZE_OF_U16)
            .map(|mut chunk| chunk.get_u16_le())
            .collect();
        data.truncate(data_end);
        Ok(NormalBlock {
            data: Bytes::from(data.into_boxed_slice()),
            encoded_data: OnceCell::new(),
            offsets,
            first_key,
        })
    }

    /// Borrow uncompressed blocks and read offsets in place. Validation
    /// needs the final key for the index check, never a resident block.
    pub(crate) fn validate_slice(
        payload: &[u8],
        first_key: &[u8],
        compression_type: CompressionType,
        check: Option<EntryCheck>,
    ) -> LoroResult<Vec<u8>> {
        let mut decoded = Vec::new();
        let data = if compression_type.is_none() {
            payload
        } else {
            decompress_with_limit(
                &mut decoded,
                payload,
                compression_type,
                MAX_NORMAL_BLOCK_DECODED_LEN,
            )?;
            &decoded
        };
        Ok(Self::validate_decoded_data(data, first_key, check)?.1)
    }

    fn validate_decoded_data(
        data: &[u8],
        first_key: &[u8],
        check: Option<EntryCheck>,
    ) -> LoroResult<(usize, Vec<u8>)> {
        if data.len() < SIZE_OF_U16 {
            return Err(invalid_bytes());
        }

        let offsets_len = (&data[data.len() - SIZE_OF_U16..]).get_u16_le() as usize;
        if offsets_len == 0 {
            return Err(invalid_bytes());
        }

        let offsets_bytes_len = SIZE_OF_U16
            .checked_mul(offsets_len + 1)
            .ok_or_else(invalid_bytes)?;
        if data.len() < offsets_bytes_len {
            return Err(invalid_bytes());
        }

        let data_end = data.len() - offsets_bytes_len;
        if data_end > u16::MAX as usize {
            return Err(invalid_bytes());
        }

        let offsets = &data[data_end..data.len() - SIZE_OF_U16];
        let data = &data[..data_end];
        let mut offsets = offsets
            .chunks_exact(SIZE_OF_U16)
            .map(|mut b| b.get_u16_le() as usize);
        if offsets.next() != Some(0) {
            return Err(invalid_bytes());
        }
        let mut prev_key = Vec::with_capacity(first_key.len());
        let mut curr_key = Vec::with_capacity(first_key.len());
        let mut offset = 0;
        for (idx, offset_end) in offsets.chain(std::iter::once(data_end)).enumerate() {
            if offset > offset_end || offset_end > data_end {
                return Err(invalid_bytes());
            }

            let mut value_start = offset;
            curr_key.clear();
            if idx == 0 {
                curr_key.extend_from_slice(first_key);
            } else {
                let header_end = offset
                    .checked_add(SIZE_OF_U8 + SIZE_OF_U16)
                    .ok_or_else(invalid_bytes)?;
                if header_end > offset_end {
                    return Err(invalid_bytes());
                }

                let common_prefix_len = data[offset] as usize;
                if common_prefix_len > first_key.len() {
                    return Err(invalid_bytes());
                }

                let key_suffix_len =
                    u16::from_le_bytes(data[offset + SIZE_OF_U8..header_end].try_into().unwrap())
                        as usize;
                let key_end = header_end
                    .checked_add(key_suffix_len)
                    .ok_or_else(invalid_bytes)?;
                if key_end > offset_end {
                    return Err(invalid_bytes());
                }

                value_start = key_end;
                curr_key.reserve(common_prefix_len + key_suffix_len);
                curr_key.extend_from_slice(&first_key[..common_prefix_len]);
                curr_key.extend_from_slice(&data[header_end..key_end]);
            }

            if curr_key.is_empty() || (idx > 0 && prev_key.as_slice() >= curr_key.as_slice()) {
                return Err(invalid_bytes());
            }

            if let Some(check) = check {
                check(&curr_key, data[value_start..offset_end].first().copied())?;
            }
            offset = offset_end;
            std::mem::swap(&mut prev_key, &mut curr_key);
        }

        Ok((data_end, prev_key))
    }

    /// Returns `(common_prefix_len, key_suffix_range, value_range)` for validated entry `idx`.
    fn entry_parts(&self, idx: usize) -> (usize, Range<usize>, Range<usize>) {
        let offset = self.offsets[idx] as usize;
        let end = self
            .offsets
            .get(idx + 1)
            .map_or(self.data.len(), |&next| next as usize);
        if idx == 0 {
            return (self.first_key.len(), 0..0, offset..end);
        }
        let header_end = offset + SIZE_OF_U8 + SIZE_OF_U16;
        let common_prefix_len = self.data[offset] as usize;
        let key_suffix_len = u16::from_le_bytes(
            self.data[offset + SIZE_OF_U8..header_end]
                .try_into()
                .unwrap(),
        ) as usize;
        let key_end = header_end + key_suffix_len;
        (common_prefix_len, header_end..key_end, key_end..end)
    }

    fn decode_entry(&self, idx: usize) -> (Bytes, Range<usize>) {
        let (common_prefix_len, suffix_range, value_range) = self.entry_parts(idx);
        if idx == 0 {
            return (self.first_key.clone(), value_range);
        }
        let mut key = Vec::with_capacity(common_prefix_len + suffix_range.len());
        key.extend_from_slice(&self.first_key[..common_prefix_len]);
        key.extend_from_slice(&self.data[suffix_range]);
        (key.into(), value_range)
    }

    #[inline]
    fn cmp_key_at(&self, idx: usize, target: &[u8]) -> std::cmp::Ordering {
        let (common_prefix_len, suffix_range, _) = self.entry_parts(idx);
        let prefix = &self.first_key[..common_prefix_len];
        if idx == 0 {
            return prefix.cmp(target);
        }
        let cmp_len = common_prefix_len.min(target.len());
        match prefix[..cmp_len].cmp(&target[..cmp_len]) {
            std::cmp::Ordering::Equal => {
                if target.len() < common_prefix_len {
                    std::cmp::Ordering::Greater
                } else {
                    self.data[suffix_range].cmp(&target[common_prefix_len..])
                }
            }
            ord => ord,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Block {
    Normal(NormalBlock),
    Large(LargeValueBlock),
}

impl Block {
    pub fn is_large(&self) -> bool {
        matches!(self, Block::Large(_))
    }

    pub fn data(&self) -> Bytes {
        match self {
            Block::Normal(block) => block.data.clone(),
            Block::Large(block) => block.value_bytes.clone(),
        }
    }

    pub fn first_key(&self) -> Bytes {
        match self {
            Block::Normal(block) => block.first_key.clone(),
            Block::Large(block) => block.key.clone(),
        }
    }

    pub fn last_key(&self) -> Bytes {
        match self {
            Block::Normal(block) => block.decode_entry(block.offsets.len() - 1).0,
            Block::Large(block) => block.key.clone(),
        }
    }

    pub fn encode(&self, w: &mut Vec<u8>, compression_type: CompressionType) -> CompressionType {
        match self {
            Block::Normal(block) => block.encode(w, compression_type),
            Block::Large(block) => block.encode(w, compression_type),
        }
    }

    pub(crate) fn try_decode_slice(
        raw_block_and_check: &[u8],
        is_large: bool,
        key: Bytes,
        compression_type: CompressionType,
    ) -> LoroResult<Self> {
        if key.is_empty() {
            return Err(invalid_bytes());
        }

        if is_large {
            return LargeValueBlock::decode_slice(raw_block_and_check, key, compression_type)
                .map(Block::Large);
        }
        NormalBlock::decode_slice(raw_block_and_check, key, compression_type).map(Block::Normal)
    }

    pub fn decode(
        raw_block_and_check: Bytes,
        is_large: bool,
        key: Bytes,
        compression_type: CompressionType,
    ) -> Self {
        let owned = Bytes::copy_from_slice(&raw_block_and_check);
        let block = Self::try_decode_slice(&owned, is_large, key, compression_type)
            .expect("validated SSTable block should decode");
        match &block {
            Block::Normal(b) => {
                let _ = b.encoded_data.set((owned, compression_type));
            }
            Block::Large(b) => {
                let _ = b.encoded_bytes.set((owned, compression_type));
            }
        }
        block
    }

    /// Returns the value of the entry whose key equals `key`.
    pub(crate) fn get_value(&self, key: &[u8]) -> Option<Bytes> {
        match self {
            Block::Normal(block) => {
                let mut left = 0;
                let mut right = block.offsets.len();
                while left < right {
                    let mid = left + (right - left) / 2;
                    if block.cmp_key_at(mid, key) == std::cmp::Ordering::Less {
                        left = mid + 1;
                    } else {
                        right = mid;
                    }
                }
                if left >= block.offsets.len()
                    || block.cmp_key_at(left, key) != std::cmp::Ordering::Equal
                {
                    return None;
                }
                let (_, _, value_range) = block.entry_parts(left);
                Some(block.data.slice(value_range))
            }
            Block::Large(block) => {
                if block.key.as_ref() == key {
                    Some(block.value_bytes.clone())
                } else {
                    None
                }
            }
        }
    }

    pub(crate) fn has_empty_value(&self) -> bool {
        match self {
            Block::Large(block) => block.value_bytes.is_empty(),
            Block::Normal(block) => {
                (0..block.offsets.len()).any(|idx| block.entry_parts(idx).2.is_empty())
            }
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Block::Normal(block) => block.offsets.len(),
            Block::Large(_) => 1,
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Block::Normal(block) => block.offsets.is_empty(),
            Block::Large(_) => false,
        }
    }
}

#[derive(Debug)]
enum BlockBuilderState {
    Empty,
    Normal {
        first_key: Bytes,
        data: Vec<u8>,
        offsets: Vec<u16>,
    },
    Large {
        key: Bytes,
        value: Vec<u8>,
    },
}

#[derive(Debug)]
pub struct BlockBuilder {
    state: BlockBuilderState,
    block_size: usize,
}

impl BlockBuilder {
    pub fn new(block_size: usize) -> Self {
        Self {
            state: BlockBuilderState::Empty,
            block_size,
        }
    }

    pub fn estimated_size(&self) -> usize {
        match &self.state {
            BlockBuilderState::Empty => SIZE_OF_U16 + SIZE_OF_U32,
            BlockBuilderState::Large { value, .. } => value.len(),
            BlockBuilderState::Normal { data, offsets, .. } => {
                // key-value pairs number
                SIZE_OF_U16
                    // offsets
                    + offsets.len() * SIZE_OF_U16
                    // key-value pairs data
                    + data.len()
                    // checksum
                    + SIZE_OF_U32
            }
        }
    }

    #[inline]
    pub(crate) fn is_large_value(block_size: usize, value_len: usize) -> bool {
        value_len > block_size || value_len > MAX_NORMAL_BLOCK_DATA_LEN
    }

    pub fn is_empty(&self) -> bool {
        matches!(self.state, BlockBuilderState::Empty)
    }

    /// Add a key-value pair to the block.
    /// Returns true if the key-value pair is added successfully, false the block is full.
    ///
    /// ┌─────────────────────────────────────────────────────┐
    /// │  Key Value Chunk                                    │
    /// │┌ ─ ─ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─┬ ─ ─ ─ ┐│
    /// │ common prefix len key suffix len│key suffix│ value ││
    /// ││       u8        │     u16      │  bytes   │ bytes ││
    /// │ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ┘ ─ ─ ─ ┘│
    /// └─────────────────────────────────────────────────────┘
    ///
    pub fn add(&mut self, key: &[u8], value: &[u8]) -> bool {
        if key.is_empty() {
            return false;
        }

        let estimated_size = self.estimated_size();
        match &mut self.state {
            BlockBuilderState::Empty => {
                if Self::is_large_value(self.block_size, value.len()) {
                    self.state = BlockBuilderState::Large {
                        key: Bytes::copy_from_slice(key),
                        value: value.to_vec(),
                    };
                } else {
                    let mut data = Vec::with_capacity(value.len());
                    data.extend_from_slice(value);
                    self.state = BlockBuilderState::Normal {
                        first_key: Bytes::copy_from_slice(key),
                        data,
                        offsets: vec![0],
                    };
                }
                true
            }
            BlockBuilderState::Large { .. } => false,
            BlockBuilderState::Normal {
                first_key,
                data,
                offsets,
            } => {
                if offsets.len() >= MAX_NORMAL_BLOCK_ENTRIES {
                    return false;
                }

                let (common, suffix) = get_common_prefix_len_and_strip(key, first_key);
                let key_len = suffix.len();
                let Some(next_data_len) = data
                    .len()
                    .checked_add(SIZE_OF_U8 + SIZE_OF_U16)
                    .and_then(|len| len.checked_add(key_len))
                    .and_then(|len| len.checked_add(value.len()))
                else {
                    return false;
                };
                if next_data_len > MAX_NORMAL_BLOCK_DATA_LEN {
                    return false;
                }

                // whether the block is full
                let Some(next_estimated_size) = estimated_size
                    .checked_add(key_len)
                    .and_then(|len| len.checked_add(value.len()))
                    .and_then(|len| len.checked_add(SIZE_OF_U8 + SIZE_OF_U16))
                else {
                    return false;
                };
                if next_estimated_size > self.block_size {
                    return false;
                }

                offsets.push(data.len() as u16);
                data.push(common);
                data.extend_from_slice(&(key_len as u16).to_le_bytes());
                data.extend_from_slice(suffix);
                data.extend_from_slice(value);
                true
            }
        }
    }

    pub fn build(self) -> Block {
        match self.state {
            BlockBuilderState::Empty => panic!("cannot build an empty Block"),
            BlockBuilderState::Large { key, value } => Block::Large(LargeValueBlock {
                value_bytes: Bytes::from(value),
                key,
                encoded_bytes: OnceCell::new(),
            }),
            BlockBuilderState::Normal {
                first_key,
                data,
                offsets,
            } => Block::Normal(NormalBlock {
                data: Bytes::from(data),
                offsets,
                first_key,
                encoded_data: OnceCell::new(),
            }),
        }
    }
}

/// Block iterator
///
/// If the key is empty, it means the iterator is invalid.
#[derive(Clone)]
pub struct BlockIter {
    block: Arc<Block>,
    next_key: Bytes,
    next_value_range: Range<usize>,
    prev_key: Bytes,
    prev_value_range: Range<usize>,
    next_idx: usize,
    prev_idx: isize,
}

impl Debug for BlockIter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockIter")
            .field("is_large", &self.block.is_large())
            .field("next_key", &self.next_key)
            .field("next_value_range", &self.next_value_range)
            .field("prev_key", &self.prev_key)
            .field("prev_value_range", &self.prev_value_range)
            .field("next_idx", &self.next_idx)
            .field("prev_idx", &self.prev_idx)
            .field("first_key", &self.block.first_key())
            .finish()
    }
}

impl BlockIter {
    fn init(block: Arc<Block>) -> (Self, isize) {
        let prev_idx = block.len() as isize - 1;
        let iter = Self {
            block,
            next_key: Bytes::new(),
            next_value_range: 0..0,
            prev_key: Bytes::new(),
            prev_value_range: 0..0,
            next_idx: 0,
            prev_idx,
        };
        (iter, prev_idx)
    }

    pub fn new(block: Arc<Block>) -> Self {
        let (mut iter, prev_idx) = Self::init(block);
        iter.move_to_idx::<false>(0);
        iter.move_to_idx::<true>(prev_idx);
        iter
    }

    pub fn new_seek_to_key(block: Arc<Block>, key: &[u8]) -> Self {
        let (mut iter, prev_idx) = Self::init(block);
        iter.seek_to_key(key);
        iter.move_to_idx::<true>(prev_idx);
        iter
    }

    pub fn new_back_to_key(block: Arc<Block>, key: &[u8]) -> Self {
        let (mut iter, _) = Self::init(block);
        iter.move_to_idx::<false>(0);
        iter.back_to_key(key);
        iter
    }

    pub fn new_scan(block: Arc<Block>, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Self {
        let mut iter = match start {
            Bound::Included(key) => Self::new_seek_to_key(block, key),
            Bound::Excluded(key) => {
                let mut iter = Self::new_seek_to_key(block, key);
                while iter.has_next() && iter.peek_next_curr_key().unwrap() == key {
                    iter.next();
                }
                iter
            }
            Bound::Unbounded => Self::new(block),
        };
        match end {
            Bound::Included(key) => iter.back_to_key(key),
            Bound::Excluded(key) => {
                iter.back_to_key(key);
                while iter.has_next_back() && iter.peek_back_curr_key().unwrap() == key {
                    iter.next_back();
                }
            }
            Bound::Unbounded => {}
        }
        iter
    }

    fn side<const BACK: bool>(&self) -> (&Bytes, &Range<usize>) {
        if BACK {
            (&self.prev_key, &self.prev_value_range)
        } else {
            (&self.next_key, &self.next_value_range)
        }
    }

    fn clear_side<const BACK: bool>(&mut self) {
        let (key, range) = if BACK {
            (&mut self.prev_key, &mut self.prev_value_range)
        } else {
            (&mut self.next_key, &mut self.next_value_range)
        };
        key.clear();
        *range = 0..0;
    }

    pub(crate) fn has_side<const BACK: bool>(&self) -> bool {
        !self.side::<BACK>().0.is_empty() && self.next_idx as isize <= self.prev_idx
    }

    pub(crate) fn peek_key_side<const BACK: bool>(&self) -> Option<Bytes> {
        self.has_side::<BACK>()
            .then(|| self.side::<BACK>().0.clone())
    }

    pub(crate) fn peek_value_side<const BACK: bool>(&self) -> Option<Bytes> {
        self.has_side::<BACK>()
            .then(|| self.block.data().slice(self.side::<BACK>().1.clone()))
    }

    pub(crate) fn step<const BACK: bool>(&mut self) {
        let idx = if BACK {
            self.prev_idx -= 1;
            self.prev_idx
        } else {
            self.next_idx += 1;
            self.next_idx as isize
        };
        if (self.next_idx as isize) > self.prev_idx || (BACK && idx < 0) {
            self.clear_side::<BACK>();
        } else {
            self.move_to_idx::<BACK>(idx);
        }
    }

    fn seek_key_side<const BACK: bool>(&mut self, key: &[u8]) {
        let target = match self.block.as_ref() {
            Block::Normal(block) => {
                let mut left = if BACK { self.next_idx } else { 0 };
                let mut right = block.offsets.len();
                while left < right {
                    let mid = left + (right - left) / 2;
                    let ord = block.cmp_key_at(mid, key);
                    let go_right = if BACK {
                        ord != std::cmp::Ordering::Greater
                    } else {
                        ord == std::cmp::Ordering::Less
                    };
                    if go_right {
                        left = mid + 1;
                    } else {
                        right = mid;
                    }
                }
                left as isize - isize::from(BACK)
            }
            Block::Large(block) => match (BACK, key.cmp(block.key.as_ref())) {
                (false, std::cmp::Ordering::Greater) => 1,
                (true, std::cmp::Ordering::Less) => -1,
                _ => 0,
            },
        };
        self.move_to_idx::<BACK>(target);
    }

    fn entry_at(&self, idx: usize) -> Option<(Bytes, Range<usize>)> {
        match self.block.as_ref() {
            Block::Normal(block) => (idx < block.offsets.len()).then(|| block.decode_entry(idx)),
            Block::Large(block) => {
                (idx == 0).then(|| (block.key.clone(), 0..block.value_bytes.len()))
            }
        }
    }

    fn move_to_idx<const BACK: bool>(&mut self, idx: isize) {
        if BACK {
            self.prev_idx = idx;
        } else {
            self.next_idx = idx as usize;
        }
        let Some((k, r)) = usize::try_from(idx).ok().and_then(|i| self.entry_at(i)) else {
            return self.clear_side::<BACK>();
        };
        if BACK {
            (self.prev_key, self.prev_value_range) = (k, r);
        } else {
            (self.next_key, self.next_value_range) = (k, r);
        }
    }

    pub fn peek_next_curr_key(&self) -> Option<Bytes> {
        self.peek_key_side::<false>()
    }
    pub fn peek_next_curr_value(&self) -> Option<Bytes> {
        self.peek_value_side::<false>()
    }
    pub fn has_next(&self) -> bool {
        self.has_side::<false>()
    }
    pub fn peek_back_curr_key(&self) -> Option<Bytes> {
        self.peek_key_side::<true>()
    }
    pub fn peek_back_curr_value(&self) -> Option<Bytes> {
        self.peek_value_side::<true>()
    }
    pub fn has_next_back(&self) -> bool {
        self.has_side::<true>()
    }
    pub fn next(&mut self) {
        self.step::<false>();
    }
    pub fn next_back(&mut self) {
        self.step::<true>();
    }
    pub fn seek_to_key(&mut self, key: &[u8]) {
        self.seek_key_side::<false>(key);
    }
    /// MUST be called after seek_to_key()
    pub fn back_to_key(&mut self, key: &[u8]) {
        self.seek_key_side::<true>(key);
    }

    pub fn peek_block(&self) -> &Arc<Block> {
        &self.block
    }

    pub fn finish(&mut self) {
        self.clear_side::<false>();
        self.clear_side::<true>();
        // Cross the cursors so subsequent step() calls cannot resurrect the iterator.
        self.next_idx = self.block.len();
        self.prev_idx = -1;
    }
}

macro_rules! impl_kv_double_ended_iter {
    ($ty:ty, $pnk:ident, $pnv:ident, $pbk:ident, $pbv:ident) => {
        impl $crate::iter::KvIterator for $ty {
            fn peek_next_key(&self) -> Option<::bytes::Bytes> {
                self.$pnk()
            }
            fn peek_next_value(&self) -> Option<::bytes::Bytes> {
                self.$pnv()
            }
            fn next_(&mut self) {
                self.next();
            }
            fn has_next(&self) -> bool {
                self.has_next()
            }
            fn peek_next_back_key(&self) -> Option<::bytes::Bytes> {
                self.$pbk()
            }
            fn peek_next_back_value(&self) -> Option<::bytes::Bytes> {
                self.$pbv()
            }
            fn next_back_(&mut self) {
                self.next_back();
            }
            fn has_next_back(&self) -> bool {
                self.has_next_back()
            }
        }

        impl Iterator for $ty {
            type Item = (::bytes::Bytes, ::bytes::Bytes);
            fn next(&mut self) -> Option<Self::Item> {
                let item = (self.$pnk()?, self.$pnv()?);
                self.next();
                Some(item)
            }
        }

        impl DoubleEndedIterator for $ty {
            fn next_back(&mut self) -> Option<Self::Item> {
                let item = (self.$pbk()?, self.$pbv()?);
                self.next_back();
                Some(item)
            }
        }
    };
}
pub(crate) use impl_kv_double_ended_iter;

impl_kv_double_ended_iter!(
    BlockIter,
    peek_next_curr_key,
    peek_next_curr_value,
    peek_back_curr_key,
    peek_back_curr_value
);

#[cfg(test)]
mod tests {
    use super::*;

    fn lz4(data: &[u8]) -> Bytes {
        let mut out = Vec::new();
        crate::compress::compress(&mut out, data, CompressionType::LZ4);
        out.into()
    }

    #[test]
    fn decompression_stops_at_the_limit() {
        let frame = lz4(&vec![0; 16 << 20]);
        assert!(frame.len() < 128 << 10, "{}", frame.len());
        let mut out = Vec::new();
        assert!(decompress_with_limit(&mut out, &frame, CompressionType::LZ4, 1000).is_err());
        assert!(out.len() <= 1001, "{}", out.len());

        let mut out = Vec::new();
        decompress_with_limit(&mut out, &lz4(&[7; 1000]), CompressionType::LZ4, 1000).unwrap();
        assert_eq!(out, [7; 1000]);

        let mut out = Vec::new();
        let raw = Bytes::from(vec![7; 1001]);
        assert!(decompress_with_limit(&mut out, &raw, CompressionType::None, 1000).is_err());
    }

    #[test]
    fn normal_block_larger_than_the_format_allows_is_rejected() {
        let mut raw = lz4(&vec![0; MAX_NORMAL_BLOCK_DECODED_LEN + 1]).to_vec();
        raw.extend_from_slice(&[0; SIZE_OF_U32]);
        let key = Bytes::from_static(b"k");
        assert!(Block::try_decode_slice(&raw, false, key, CompressionType::LZ4).is_err());
    }

    #[test]
    fn full_normal_block_round_trips_through_lz4() {
        let mut builder = BlockBuilder::new(usize::MAX);
        let mut i = 0u32;
        while builder.add(&i.to_be_bytes(), &[1; 16]) {
            i += 1;
        }
        let block = builder.build();
        let mut encoded = Vec::new();
        let compression_type = block.encode(&mut encoded, CompressionType::LZ4);
        assert_eq!(compression_type, CompressionType::LZ4);
        let decoded =
            Block::try_decode_slice(&encoded, false, block.first_key(), compression_type).unwrap();
        assert_eq!(decoded.data(), block.data());
        assert_eq!(decoded.len(), block.len());
    }

    #[test]
    fn large_value_block_round_trips_through_lz4() {
        let value = vec![1; 4 << 20];
        let mut builder = BlockBuilder::new(4096);
        assert!(builder.add(b"k", &value));
        let block = builder.build();
        assert!(block.is_large());
        let mut encoded = Vec::new();
        let compression_type = block.encode(&mut encoded, CompressionType::LZ4);
        assert_eq!(compression_type, CompressionType::LZ4);
        let decoded =
            Block::try_decode_slice(&encoded, true, block.first_key(), compression_type).unwrap();
        assert_eq!(decoded.data(), value);
    }
}
