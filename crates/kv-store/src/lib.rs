//! # MemKvStore Documentation
//!
//! MemKvStore use SSTable as backend. The SSTable (Sorted String Table) is a persistent data structure
//! used for storing key-value pairs in a sorted manner. This document describes the binary format of
//! the SSTable.
//!
//! ## Overall Structure
//!
//! The SSTable consists of the following sections:
//!
//! ┌─────────────────────────────────────────────────────────────────────────────────────────────────┐
//! │ MemKVStore                                                                                      │
//! │┌ ─ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ┐│
//! │  Magic Number │ Schema Version │ Block Chunk   ...  │  Block Chunk    Block Meta │ Meta Offset  │
//! ││     u32      │       u8       │    bytes    │      │     bytes     │   bytes    │     u32     ││
//! │ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ │
//! └─────────────────────────────────────────────────────────────────────────────────────────────────┘
//!
//! 1. Magic Number (4 bytes): A fixed value "LORO" to identify the file format.
//! 2. Schema Version (1 byte): The version of the MemKVStore schema.
//! 3. Block Chunks: A series of data blocks containing key-value pairs.
//! 4. Block Meta: Metadata for all blocks, including block offset, the first key of the block, `is_large` flag, and last key
//!    if not large.
//! 5. Meta Offset (4 bytes): The offset of the Block Meta section from the beginning of the file.
//!
//! ## Block Types
//!
//! There are two types of blocks: Normal Blocks and Large Value Blocks.
//!
//! ### Normal Block
//!
//! Normal blocks store multiple key-value pairs with compressed keys.
//!
//! ┌────────────────────────────────────────────────────────────────────────────────────────────┐
//! │Block                                                                                       │
//! │┌ ─ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─ ─┌ ─ ─ ─┌ ─ ─ ─ ┬ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ─     │
//! │ Key Value Chunk  ...  │Key Value Chunk  offset │ ...  │ offset  kv len │Block Checksum│    │
//! ││     bytes     │      │     bytes     │  u16   │      │  u16  │  u16   │     u32           │
//! │ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ┘    │
//! └────────────────────────────────────────────────────────────────────────────────────────────┘
//!
//! Each Key Value Chunk is encoded as follows:
//!
//! ┌─────────────────────────────────────────────────────┐
//! │  Key Value Chunk                                    │
//! │┌ ─ ─ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─┬ ─ ─ ─ ┐│
//! │ common prefix len key suffix len│key suffix│ value ││
//! ││       u8        │     u16      │  bytes   │ bytes ││
//! │ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ┘─ ─ ─ ─┘│
//! └─────────────────────────────────────────────────────┘
//!
//! Because the key of the first chunk is equal to the first key of the block,
//! the first chunk can be simplified as:
//! ┌────────────────────┐
//! │  Key Value Chunk   │
//! │┌ ─ ─ ─ ─ ─┬ ─ ─ ─ ┐│
//! ││key suffix│ value ││
//! ││  bytes   │ bytes ││
//! │ ─ ─ ─ ─ ─ ┘─ ─ ─ ─┘│
//! └────────────────────┘
//!
//! Encoding:
//! 1. Compress key-value pairs data as Key Value Chunk.
//! 2. Write offsets for each key-value pair.
//! 3. Write the number of key-value pairs.
//! 4. By default, **Compress** the entire block using LZ4. If you set `compression_type` to `None`, it will not compress the block.
//!     - For now, there are two compression type: `None` and `LZ4`.
//! 5. Calculate and append xxhash_32 checksum.
//!
//! Decoding:
//! 1. Verify the xxhash_32 checksum.
//! 2. By default, **Decompress** the block using LZ4. If you set `compression_type` to `None`, it will not decompress the block.
//! 3. Read the number of key-value pairs.
//! 4. Read offsets for each key-value pair.
//! 5. Parse individual key-value chunks.
//!
//! ### Large Value Block
//!
//! Large Value Blocks store a single key-value pair with a large value.
//!
//! ┌──────────────────────────┐
//! │Large Block               │
//! │┌ ─ ─ ─ ┬ ─ ─ ─ ─ ─ ─ ─ ─ │
//! │  value   Block Checksum ││
//! ││ bytes │      u32        │
//! │ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘│
//! └──────────────────────────┘
//!
//! Encoding:
//! 1. Write the value bytes.
//! 2. Calculate and append xxhash_32 checksum.
//!
//! Decoding:
//! 1. Verify the xxhash_32 checksum.
//! 2. Read the value bytes.
//!
//! We need not encode the length of value, because we can get the whole Block by offset in meta.
//!
//! ## Block Meta
//!
//! The Block Meta section contains metadata for all blocks in the SSTable.
//!
//! ┌────────────────────────────────────────────────────────────┐
//! │ All Block Meta                                             │
//! │┌ ─ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─┌ ─ ─ ─┌ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ │
//! │  block number │ Block Meta │ ...  │ Block Meta │ checksum ││
//! ││     u32      │   bytes    │      │   bytes    │   u32     │
//! │ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ┘─ ─ ─ ┘─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ┘│
//! └────────────────────────────────────────────────────────────┘
//!
//! Each Block Meta entry is encoded as follows:
//!
//! ┌──────────────────────────────────────────────────────────────────────────────────────────┐
//! │ Block Meta                                                                               │
//! │┌ ─ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─ ─ ─ ┬ ─ ─ ─ ─ ─ ─ ─┌ ─ ─ ─ ─ ─ ─ ─ ┬ ─ ─ ─ ─ ─ ─ ┐ │
//! │  block offset │ first key len   first key    block type  │ last key len     last key     │
//! ││     u32      │      u16      │   bytes   │      u8      │  u16(option)  │bytes(option)│ │
//! │ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─  │
//! └──────────────────────────────────────────────────────────────────────────────────────────┘
//!
//! Encoding:
//! 1. Write the number of blocks.
//! 2. For each block, write its metadata (offset, first key, block type, and last key if not large).
//!     - block type: the first bit for is_large, the next 7 bits for compression_type.
//! 3. Calculate and append xxhash_32 checksum.
//!
//! Decoding:
//! 1. Read the number of blocks.
//! 2. For each block, read its metadata.
//! 3. Verify the xxhash_32 checksum.
//!
//!
//! Note: In this crate, the empty value is regarded as deleted. **only** [MemStoreIterator] will filter empty value.
//! Other iterators will still return empty value.
//!
//! ## Memory & Block-Cache Invariants
//!
//! - **Zero SSTable-buffer pinning**: `SharedBlockCache` outlives individual [`sstable::SsTable`]s
//!   (and may be delegated to a process-wide parent cache). Decoded [`block::Block`]s and
//!   `BlockMeta` keys must never hold zero-copy `Bytes::slice` views into an `SsTable` backing
//!   buffer; internal block reads decode from borrowed `&[u8]` slices via `SsTable::with_raw_block`
//!   so replaced or disk-spilled (`FileKvStore`) tables release their in-memory buffers immediately.
//! - **Table-scoped cache lifecycle**: Each `SsTable` owns a `TableCacheScope` with a unique
//!   monotonic `table_id` (including across `Clone`) and tracks cached block indices so `Drop` and
//!   `set_block_cache` evict its entries without scanning the shared cache.
//! - **Non-blocking cache I/O**: `SharedBlockCache` wraps its inner `quick_cache` in `Arc` and
//!   releases its `RwLock` before running disk reads or LZ4 decompression.
#![allow(clippy::uninlined_format_args)]
pub mod block;
pub mod compress;
#[cfg(not(target_arch = "wasm32"))]
pub mod file_store;
pub mod iter;
pub mod mem_store;
#[cfg(feature = "low-memory")]
mod snapshot_source;
pub mod sstable;
#[cfg(feature = "low-memory")]
pub use snapshot_source::{SnapshotSlice, SnapshotSource, SnapshotWriter};
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(not(target_arch = "wasm32"))]
pub use file_store::FileKvStore;
pub use iter::{KvIterator, MergeIterator};
pub use mem_store::{MemKvConfig, MemKvStore, MemStoreIterator};
pub use sstable::SharedBlockCache;
