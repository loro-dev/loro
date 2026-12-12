#![allow(dead_code)]

use std::io::Write;
use std::ops::Bound;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use lz4_flex::frame::{FrameEncoder, FrameInfo};

use crate::block::{Block, BlockBuilder};
use crate::compress::CompressionType;
use crate::sstable::{SsTable, SsTableBuilder};
use crate::{MemKvConfig, MemKvStore};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct TempDir(pub(crate) PathBuf);

#[cfg(not(target_arch = "wasm32"))]
impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "loro-kv-store-{prefix}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn tracked_bytes(vec: Vec<u8>) -> (Bytes, Arc<AtomicBool>) {
    struct OwnedBytes(Vec<u8>, Arc<AtomicBool>);
    impl AsRef<[u8]> for OwnedBytes {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }
    impl Drop for OwnedBytes {
        fn drop(&mut self) {
            self.1.store(true, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(AtomicBool::new(false));
    (Bytes::from_owner(OwnedBytes(vec, dropped.clone())), dropped)
}

pub(crate) fn make_block(pairs: &[(&[u8], &[u8])]) -> Arc<Block> {
    let mut builder = BlockBuilder::new(4096);
    for (key, value) in pairs {
        assert!(builder.add(key, value));
    }
    Arc::new(builder.build())
}

pub(crate) fn make_table_with(
    pairs: &[(&[u8], &[u8])],
    block_size: usize,
    compression: CompressionType,
    include_none: bool,
) -> SsTable {
    let mut builder = SsTableBuilder::new(block_size, compression, include_none);
    for &(key, value) in pairs {
        builder.add(Bytes::copy_from_slice(key), Bytes::copy_from_slice(value));
    }
    builder.build()
}

pub(crate) fn make_table(pairs: &[(&[u8], &[u8])], compression: CompressionType) -> SsTable {
    make_table_with(pairs, 10, compression, true)
}

#[derive(Clone, Copy)]
pub(crate) enum Dir {
    F,
    B,
}

pub(crate) fn assert_bidi_iter<I>(mut iter: I, expected: &[(Dir, &[u8], &[u8])])
where
    I: DoubleEndedIterator<Item = (Bytes, Bytes)>,
{
    for (step, &(dir, exp_k, exp_v)) in expected.iter().enumerate() {
        let actual = match dir {
            Dir::F => Iterator::next(&mut iter),
            Dir::B => DoubleEndedIterator::next_back(&mut iter),
        };
        let (k, v) = actual.unwrap_or_else(|| {
            panic!("iterator ended early at step {step} (expected {exp_k:?})");
        });
        assert_eq!(k.as_ref(), exp_k, "key mismatch at step {step}");
        assert_eq!(v.as_ref(), exp_v, "value mismatch at step {step}");
    }
    assert!(Iterator::next(&mut iter).is_none());
    assert!(DoubleEndedIterator::next_back(&mut iter).is_none());
}

pub(crate) fn test_kv_config(block_size: usize, compress: CompressionType) -> MemKvConfig {
    MemKvConfig::default()
        .block_size(block_size)
        .compression_type(compress)
}

pub(crate) fn scan_all(store: &MemKvStore) -> Vec<(Bytes, Bytes)> {
    store.scan(Bound::Unbounded, Bound::Unbounded).collect()
}

pub(crate) fn scan_all_rev(store: &MemKvStore) -> Vec<(Bytes, Bytes)> {
    store
        .scan(Bound::Unbounded, Bound::Unbounded)
        .rev()
        .collect()
}

pub(crate) fn import_store(config: MemKvConfig, bytes: Bytes) -> MemKvStore {
    let mut store = MemKvStore::new(config);
    store.import_all(bytes).unwrap();
    store
}

pub(crate) fn roundtrip_store(source: &mut MemKvStore, config: MemKvConfig) -> MemKvStore {
    import_store(config, source.export_all())
}

pub(crate) fn encode_lz4_frame(info: FrameInfo, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = FrameEncoder::with_frame_info(info, &mut out);
    enc.write_all(data).unwrap();
    enc.finish().unwrap();
    out
}

pub(crate) fn raw_lz4_frame(
    content_size: Option<u64>,
    block_checksums: bool,
    blocks: &[(u32, &[u8])],
) -> Vec<u8> {
    const MAGIC: u32 = 0x184D_2204;
    const FLG_BASE: u8 = 0b0110_0000;
    const FLG_BLOCK_CHECKSUMS: u8 = 0b0001_0000;
    const FLG_CONTENT_SIZE: u8 = 0b0000_1000;
    const BD_64KB: u8 = 4 << 4;

    let flg = FLG_BASE
        | if block_checksums {
            FLG_BLOCK_CHECKSUMS
        } else {
            0
        }
        | if content_size.is_some() {
            FLG_CONTENT_SIZE
        } else {
            0
        };
    let mut frame = Vec::new();
    frame.extend_from_slice(&MAGIC.to_le_bytes());
    frame.push(flg);
    frame.push(BD_64KB);
    if let Some(size) = content_size {
        frame.extend_from_slice(&size.to_le_bytes());
    }
    let hc = (xxhash_rust::xxh32::xxh32(&frame[4..], 0) >> 8) as u8;
    frame.push(hc);
    for &(raw_size, payload) in blocks {
        frame.extend_from_slice(&raw_size.to_le_bytes());
        frame.extend_from_slice(payload);
        if block_checksums {
            frame.extend_from_slice(&xxhash_rust::xxh32::xxh32(payload, 0).to_le_bytes());
        }
    }
    frame.extend_from_slice(&0u32.to_le_bytes());
    frame
}
