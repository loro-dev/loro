#[ctor::ctor]
fn init() {
    dev_utils::setup_test_log();
}

mod full_tracker_reuse;
mod import_atomicity;
mod import_undo_log;
mod lazy_history;
mod multi_head_shallow_snapshot;
mod op_count;
mod replay_base;
mod text_arena_growth;

use crate::{op::ListSlice, LoroValue};

/// Creates an auto-commit doc with the given peer ID.
#[allow(dead_code)]
pub(crate) fn peer(id: u64) -> crate::LoroDoc {
    let doc = crate::LoroDoc::new_auto_commit();
    doc.set_peer_id(id).unwrap();
    doc
}

/// Creates a manual-commit doc with the given peer ID (for `.txn()` tests).
#[allow(dead_code)]
pub(crate) fn manual_peer(id: u64) -> crate::LoroDoc {
    let doc = crate::LoroDoc::new();
    doc.set_peer_id(id).unwrap();
    doc
}

/// Deterministic 64-bit LCG (matching `replay_base.rs`).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Lcg(pub u64);

#[allow(dead_code)]
impl Lcg {
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    pub fn below(&mut self, n: usize) -> usize {
        ((self.next_u64() >> 33) as usize) % n
    }
}

/// Deterministic xorshift64 PRNG.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct XorshiftRng(pub u64);

#[allow(dead_code)]
impl XorshiftRng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    pub fn gen_range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next() as usize) % upper
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct TempDir(pub std::path::PathBuf);

#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
impl TempDir {
    pub fn new(prefix: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Self(std::env::temp_dir().join(format!(
            "loro-{prefix}-{}-{nanos}-{seq}",
            std::process::id()
        )))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[allow(dead_code)]
pub(crate) mod blob_utils {
    use bytes::BufMut;

    use crate::{
        cursor::PosType,
        encoding::{
            fast_snapshot::{_decode_snapshot, _encode_snapshot, Snapshot, EMPTY_MARK},
            json_schema::json::{JsonOpContent, JsonSchema, ListOp},
            parse_header_and_body, BlobBytes, EncodeMode, MAGIC_BYTES, XXH_SEED,
        },
        loro::ExportMode,
        version::{Frontiers, VersionVector},
        LoroDoc, LoroValue,
    };

    #[derive(Clone, Copy, Debug)]
    pub(crate) enum SnapshotKvSection {
        OpLog,
        State,
    }

    pub(crate) fn refresh_snapshot_checksum(snapshot: &mut [u8]) {
        let checksum = xxhash_rust::xxh32::xxh32(&snapshot[20..], XXH_SEED);
        snapshot[16..20].copy_from_slice(&checksum.to_le_bytes());
    }

    pub(crate) fn recheck_fast_blob(mut bytes: Vec<u8>) -> Vec<u8> {
        refresh_snapshot_checksum(&mut bytes);
        bytes
    }

    pub(crate) fn encode_import_blob(mode: EncodeMode, body: &[u8]) -> Vec<u8> {
        let mut ans = Vec::with_capacity(22 + body.len());
        ans.extend_from_slice(&MAGIC_BYTES);
        ans.extend_from_slice(&[0; 16]);
        ans.extend_from_slice(&mode.to_bytes());
        ans.extend_from_slice(body);
        recheck_fast_blob(ans)
    }

    pub(crate) fn encode_fast_snapshot_import(oplog_bytes: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.put_u32_le(oplog_bytes.len() as u32);
        body.extend_from_slice(oplog_bytes);
        body.put_u32_le(EMPTY_MARK.len() as u32);
        body.extend_from_slice(EMPTY_MARK);
        body.put_u32_le(0);
        encode_import_blob(EncodeMode::FastSnapshot, &body)
    }

    pub(crate) fn shallow_sections(blob: &[u8]) -> Snapshot {
        let parsed = parse_header_and_body(blob, true).unwrap();
        _decode_snapshot(BlobBytes::Slice(parsed.body)).unwrap()
    }

    pub(crate) fn snapshot_sections(doc: &LoroDoc) -> Snapshot {
        shallow_sections(&doc.export(ExportMode::Snapshot).unwrap())
    }

    pub(crate) fn assemble_snapshot_blob(sections: &Snapshot) -> Vec<u8> {
        let mut body = Vec::new();
        _encode_snapshot(sections, &mut body);
        encode_import_blob(EncodeMode::FastSnapshot, &body)
    }

    pub(crate) fn replace_fast_snapshot_state_bytes(
        mut snapshot: Vec<u8>,
        state_bytes: &[u8],
    ) -> Vec<u8> {
        let oplog_len = u32::from_le_bytes(snapshot[22..26].try_into().unwrap()) as usize;
        let state_len_pos = 26 + oplog_len;
        let old_state_len = u32::from_le_bytes(
            snapshot[state_len_pos..state_len_pos + 4]
                .try_into()
                .unwrap(),
        ) as usize;
        let state_start = state_len_pos + 4;
        snapshot[state_len_pos..state_start]
            .copy_from_slice(&(state_bytes.len() as u32).to_le_bytes());
        snapshot.splice(
            state_start..state_start + old_state_len,
            state_bytes.iter().copied(),
        );
        recheck_fast_blob(snapshot)
    }

    pub(crate) fn corrupt_snapshot_state_bytes(snapshot: &mut [u8]) {
        let oplog_len = u32::from_le_bytes(snapshot[22..26].try_into().unwrap()) as usize;
        let state_len_pos = 26 + oplog_len;
        let state_len = u32::from_le_bytes(
            snapshot[state_len_pos..state_len_pos + 4]
                .try_into()
                .unwrap(),
        ) as usize;
        assert!(state_len > 0);
        snapshot[state_len_pos + 4] ^= 0xff;
        refresh_snapshot_checksum(snapshot);
    }

    pub(crate) fn corrupt_snapshot_sstable_block(snapshot: &mut [u8], section: SnapshotKvSection) {
        let oplog_len = u32::from_le_bytes(snapshot[22..26].try_into().unwrap()) as usize;
        let oplog_start = 26;
        let state_len_pos = oplog_start + oplog_len;
        let state_len = u32::from_le_bytes(
            snapshot[state_len_pos..state_len_pos + 4]
                .try_into()
                .unwrap(),
        ) as usize;
        let state_start = state_len_pos + 4;
        let (section_start, section_len) = match section {
            SnapshotKvSection::OpLog => (oplog_start, oplog_len),
            SnapshotKvSection::State => (state_start, state_len),
        };
        assert!(section_len > 9);
        snapshot[section_start + 5] ^= 0xff;
        refresh_snapshot_checksum(snapshot);
    }

    pub(crate) fn make_json_list_update_with_four_ops(peer_id: u64) -> (LoroDoc, JsonSchema) {
        let doc = super::manual_peer(peer_id);
        let map = doc.get_map("map");
        let list = doc.get_list("list");
        let text = doc.get_text("text");

        let mut txn = doc.txn().unwrap();
        map.insert_with_txn(&mut txn, "prefix", "map-value".into())
            .unwrap();
        list.insert_with_txn(&mut txn, 0, "seed".into()).unwrap();
        text.insert_with_txn(&mut txn, 0, "text-value", PosType::Unicode)
            .unwrap();
        list.insert_with_txn(&mut txn, 1, "tail".into()).unwrap();
        txn.commit().unwrap();

        let json = doc
            .export_json_updates(&Default::default(), &doc.oplog_vv(), false)
            .unwrap();
        assert_eq!(json.changes.len(), 1);
        assert_eq!(json.changes[0].ops.len(), 4);
        (doc, json)
    }

    pub(crate) fn move_last_list_insert_far_out_of_bounds(json: &mut JsonSchema) {
        let last_change = json.changes.last_mut().unwrap();
        let last_op = last_change.ops.last_mut().unwrap();
        match &mut last_op.content {
            JsonOpContent::List(ListOp::Insert { pos, .. }) => {
                *pos = 1_000;
            }
            other => panic!("expected list insert op, got {other:?}"),
        }
    }

    pub(crate) fn assert_doc_unchanged(
        doc: &LoroDoc,
        vv: &VersionVector,
        frontiers: &Frontiers,
        state: &LoroValue,
    ) {
        assert_eq!(&doc.oplog_vv(), vv);
        assert_eq!(&doc.oplog_frontiers(), frontiers);
        assert_eq!(&doc.get_deep_value(), state);
    }
}

/// Two-way sync of two docs.
pub(crate) fn exchange(a: &crate::LoroDoc, b: &crate::LoroDoc) {
    let ua = a
        .export(crate::loro::ExportMode::updates(&b.oplog_vv()))
        .unwrap();
    let ub = b
        .export(crate::loro::ExportMode::updates(&a.oplog_vv()))
        .unwrap();
    a.import(&ub).unwrap();
    b.import(&ua).unwrap();
}

pub const PROPTEST_FACTOR_10: usize = 1;
pub const PROPTEST_FACTOR_1: usize = 0;

#[test]
fn size_of() {
    use crate::change::Change;
    use crate::{
        container::{map::MapSet, ContainerID},
        id::ID,
        op::{Op, RawOpContent},
        span::IdSpan,
        InternalString,
    };

    println!("Change {}", std::mem::size_of::<Change>());
    println!("Op {}", std::mem::size_of::<Op>());
    println!("InsertContent {}", std::mem::size_of::<RawOpContent>());
    println!("MapSet {}", std::mem::size_of::<MapSet>());
    println!("ListSlice {}", std::mem::size_of::<ListSlice>());
    println!("LoroValue {}", std::mem::size_of::<LoroValue>());
    println!("ID {}", std::mem::size_of::<ID>());
    println!("Vec {}", std::mem::size_of::<Vec<ID>>());
    println!("IdSpan {}", std::mem::size_of::<IdSpan>());
    println!("ContainerID {}", std::mem::size_of::<ContainerID>());
    println!("InternalString {}", std::mem::size_of::<InternalString>());
}
mod undo_atomicity;

mod replay_order;
