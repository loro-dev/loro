//! The original Counter reader accepts exactly eight bytes. Keep that
//! value in each state wrapper and move any extra precision into optional
//! op-store metadata, like `fr` and `sf`. Change blocks have 12-byte keys.
//! Never put the metadata into a live store or a FastUpdates stream.

use super::fast_snapshot::Snapshot;
use crate::{
    counter_sum::CounterSum,
    kv_store::{KvStore, MemKvConfig, MemKvStore},
    op::{FutureInnerContent, InnerContent},
    state::container_store::{ContainerStore, ContainerWrapper},
    utils::kv_wrapper::KvWrapper,
    OpLog,
};
use bytes::Bytes;
use loro_common::{ContainerID, ContainerType, FxHashMap, LoroEncodeError, LoroError, LoroResult};

pub(crate) const KEY: &[u8] = b"cs";
const CORRUPT: LoroError = LoroError::DecodeDataCorruptionError;

fn counters(kv: &KvWrapper) -> impl Iterator<Item = (Bytes, Bytes)> + '_ {
    use std::ops::Bound::{Excluded, Included};

    // A value range iterator can decompress an adjacent large Map even
    // when this range is empty. Inspect the key index first on cold loads.
    let tag = ContainerType::Counter.to_u8();
    [tag, tag | 0x80]
        .into_iter()
        .flat_map(move |kind| kv.scan_keys(Included(&[kind]), Excluded(&[kind + 1])))
        .filter_map(move |key| kv.get(&key).map(|data| (key, data)))
}

/// Shallow and historical exports already prepared a filtered op store.
/// On the common full-snapshot path avoid an export/import round trip.
enum History<'a> {
    Live(&'a OpLog),
    Prepared(Bytes),
}

impl History<'_> {
    fn with_records(self, records: Vec<u8>) -> Result<Box<dyn KvStore>, LoroEncodeError> {
        let mut ops: Box<dyn KvStore> = match self {
            Self::Live(log) => log.change_store().snapshot_copy(log.vv(), log.frontiers()),
            Self::Prepared(bytes) => {
                let mut kv = MemKvStore::new(MemKvConfig::default().should_encode_none(false));
                kv.import_all(bytes).map_err(LoroEncodeError::internal)?;
                Box::new(kv)
            }
        };
        let start = ops.get(b"sf").unwrap_or_default();
        let end = ops.get(b"fr").unwrap_or_default();
        let mut meta = postcard::to_stdvec(&(1u8, &start[..], &end[..])).unwrap();
        meta.extend(records);
        ops.set(KEY, meta.into());
        Ok(ops)
    }
}

/// Only clone a store if we need to shorten a wrapper. In particular,
/// exporting a snapshot must not discard precision in the live KV.
fn prepare_section(
    kv: &KvWrapper,
    is_root: bool,
    records: &mut Option<Vec<u8>>,
) -> Result<Option<KvWrapper>, LoroEncodeError> {
    let mut copy = None;
    for (key, data) in counters(kv) {
        let records = records.get_or_insert_with(Vec::new);
        let end = ContainerWrapper::payload_offset(&data)? + 8;
        if data.len() > end {
            postcard::to_io(&(is_root, &key[..], &data[end..]), &mut *records).unwrap();
            copy.get_or_insert_with(|| kv.clone())
                .insert(&key, data.slice(..end));
        }
    }
    Ok(copy)
}

pub(super) fn encode_live<T>(
    log: &OpLog,
    state: &KvWrapper,
    encode_state: impl FnOnce(&KvWrapper) -> T,
    encode_copy: impl FnOnce(&mut dyn KvStore) -> T,
    encode_log: impl FnOnce(&OpLog) -> T,
) -> Result<Snapshot<T>, LoroEncodeError> {
    let mut records = None;
    let copy = prepare_section(state, false, &mut records)?;
    let state_bytes = encode_state(copy.as_ref().unwrap_or(state));
    drop(copy);
    let oplog_bytes = match records {
        Some(records) => encode_copy(History::Live(log).with_records(records)?.as_mut()),
        None => encode_log(log),
    };
    Ok(Snapshot {
        oplog_bytes,
        state_bytes: Some(state_bytes),
        shallow_root_state_bytes: Bytes::new(),
    })
}

pub(super) fn encode(
    oplog_bytes: Bytes,
    state: Option<&KvWrapper>,
    root: Option<(&KvWrapper, Option<Bytes>)>,
) -> Result<Snapshot, LoroEncodeError> {
    let mut records = None;
    let mut section = |kv: &KvWrapper, cached: Option<Bytes>, is_root: bool| {
        Ok::<_, LoroEncodeError>(match prepare_section(kv, is_root, &mut records)? {
            Some(kv) => kv.export(),
            None => cached.unwrap_or_else(|| kv.export()),
        })
    };
    let shallow_root_state_bytes = match root {
        Some((kv, cached)) => section(kv, cached, true)?,
        None => Bytes::new(),
    };
    let state_bytes = state.map(|kv| section(kv, None, false)).transpose()?;
    Ok(Snapshot {
        oplog_bytes: match records {
            Some(records) => History::Prepared(oplog_bytes)
                .with_records(records)?
                .export_all(),
            None => oplog_bytes,
        },
        state_bytes,
        shallow_root_state_bytes,
    })
}

pub(super) enum Counters {
    Legacy,
    Current(Vec<(Bytes, Bytes)>),
}

/// Restore a root before overlaying it. Unchanged children can be omitted
/// from the overlay even when their displayed value hides a remainder.
pub(super) fn decode(oplog: &OpLog, mut root: Bytes) -> LoroResult<(Counters, Bytes)> {
    let Some((data, start, end)) = oplog.change_store().take_counter_snapshot() else {
        return Ok((Counters::Legacy, root));
    };
    let ((format, stored_start, stored_end), mut rest) =
        postcard::take_from_bytes::<(u8, &[u8], &[u8])>(&data).map_err(|_| CORRUPT)?;
    if format != 1 {
        return Err(CORRUPT);
    }
    // An old writer can preserve a metadata key while advancing the log.
    // Its current doubles then need the same migration as a legacy snapshot.
    if start != stored_start {
        return Ok((Counters::Legacy, root));
    }
    let mut root_kv = None;
    let mut live = Vec::new();
    while !rest.is_empty() {
        let ((is_root, key, tail), next) =
            postcard::take_from_bytes::<(bool, &[u8], &[u8])>(rest).map_err(|_| CORRUPT)?;
        rest = next;
        if tail.is_empty()
            || tail.len() > 336
            || ContainerID::try_from_bytes(key)?.container_type() != ContainerType::Counter
        {
            return Err(CORRUPT);
        }
        if is_root {
            if root_kv.is_none() {
                let kv = KvWrapper::new_mem();
                kv.import(root.clone()).map_err(|_| CORRUPT)?;
                root_kv = Some(kv);
            }
            restore_entry(root_kv.as_ref().unwrap(), key, tail)?;
        } else {
            live.push((data.slice_ref(key), data.slice_ref(tail)));
        }
    }
    if let Some(kv) = root_kv {
        root = kv.export();
    }
    Ok((
        if end == stored_end {
            Counters::Current(live)
        } else {
            Counters::Legacy
        },
        root,
    ))
}

fn restore_entry(kv: &KvWrapper, key: &[u8], tail: &[u8]) -> LoroResult<()> {
    let data = kv.get(key).ok_or(CORRUPT)?;
    let offset = ContainerWrapper::payload_offset(&data)?;
    let value = f64::from_le_bytes(data[offset..].try_into().map_err(|_| CORRUPT)?);
    CounterSum::decode(value, tail)?;
    let mut full = data.to_vec();
    full.extend_from_slice(tail);
    kv.insert(key, full.into());
    Ok(())
}

impl Counters {
    pub(super) fn restore(self, oplog: &OpLog, store: &ContainerStore) -> LoroResult<()> {
        let kv = store.kv();
        if let Self::Current(entries) = self {
            for (key, tail) in entries {
                restore_entry(kv, &key, &tail)?;
            }
            return Ok(());
        }

        // Old snapshots may have rounded at every addition. Recover exactly
        // from history when present. Below an old shallow cut only its stored
        // value survives, so add the retained suffix to that checkpoint.
        let mut sums = FxHashMap::default();
        for (key, data) in counters(kv) {
            let cid = ContainerID::try_from_bytes(&key)?;
            let idx = oplog.arena.register_container(&cid);
            let offset = ContainerWrapper::payload_offset(&data)?;
            let base = store
                .shallow_root_store()
                .and_then(|root| root.store.lock().kv().get(&key));
            // A retained root may already have had its valid tail restored
            // even when the overlay is stale.
            if !matches!(data.len() - offset, 0 | 8) && base.as_ref() != Some(&data) {
                return Err(CORRUPT);
            }
            let mut sum = CounterSum::default();
            if let Some(base) = base {
                let bytes = &base[ContainerWrapper::payload_offset(&base)?..];
                if !bytes.is_empty() {
                    let value =
                        f64::from_le_bytes(bytes.get(..8).ok_or(CORRUPT)?.try_into().unwrap());
                    sum = CounterSum::decode(value, &bytes[8..])?;
                }
            }
            sums.insert(idx, (key, data.slice(..offset), sum));
        }
        if sums.is_empty() {
            return Ok(());
        }
        let mut base = oplog.shallow_since_vv().to_vv();
        for id in oplog.shallow_since_frontiers().iter() {
            base.extend_to_include_last_id(id);
        }
        for span in oplog.vv().sub_iter(&base) {
            for op in oplog.iter_ops(span) {
                let op = op.op();
                if let InnerContent::Future(FutureInnerContent::Counter(x)) = &op.content {
                    if let Some((_, _, sum)) = sums.get_mut(&op.container) {
                        sum.add(*x, false);
                    }
                }
            }
        }
        oplog.check_history_parsable()?;
        for (key, header, sum) in sums.into_values() {
            let mut data = header.to_vec();
            sum.encode(&mut data);
            kv.insert(&key, data.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        tests::{
            blob_utils::{assemble_snapshot_blob, snapshot_sections},
            peer,
        },
        HandlerTrait, LoroDoc,
    };

    const BIG: f64 = (1u64 << 53) as f64;

    fn add(doc: &LoroDoc, value: f64) {
        doc.get_counter("n").increment(value).unwrap();
        doc.commit_then_renew();
    }

    fn state_store(bytes: Bytes) -> KvWrapper {
        let kv = KvWrapper::new_mem();
        kv.import(bytes).unwrap();
        kv
    }

    // KvWrapper checks state container IDs. The op log has its own key space.
    fn oplog_store(bytes: Bytes) -> crate::kv_store::MemKvStore {
        let mut kv = crate::kv_store::MemKvStore::new(Default::default());
        kv.import_all(bytes).unwrap();
        kv
    }

    fn source() -> LoroDoc {
        let doc = peer(1);
        add(&doc, BIG);
        add(&doc, 1.);
        doc
    }

    #[cfg(feature = "low-memory")]
    #[test]
    fn segmented_counter_snapshots_preserve_precision_and_checkout() {
        let doc = peer(1);
        add(&doc, BIG);
        let earlier = doc.state_frontiers();
        add(&doc, 1.);
        for detached in [false, true] {
            if detached {
                doc.checkout(&earlier).unwrap();
            }
            let before = doc.state_frontiers();
            let bytes = doc.export_snapshot_parts(None).unwrap().concat();
            assert_eq!(doc.state_frontiers(), before);
            assert_eq!(doc.is_detached(), detached);
            assert_eq!(
                bytes,
                doc.export(crate::encoding::ExportMode::Snapshot).unwrap()
            );
            let copy = peer(2);
            copy.import(&bytes).unwrap();
            add(&copy, -BIG);
            assert_eq!(copy.get_counter("n").get_value().into_double().unwrap(), 1.);
        }
    }

    #[test]
    fn eight_byte_wrapper_and_legacy_recovery() {
        let doc = source();
        let mut snapshot = snapshot_sections(&doc);
        let state = state_store(snapshot.state_bytes.take().unwrap());
        let (key, data) = counters(&state).next().unwrap();
        let offset = ContainerWrapper::payload_offset(&data).unwrap();
        assert_eq!(&data[offset..], &BIG.to_le_bytes());

        let mut ops = oplog_store(snapshot.oplog_bytes);
        let old_metadata = ops.get(KEY).unwrap();
        ops.remove(KEY);
        snapshot.oplog_bytes = ops.export_all();
        snapshot.state_bytes = Some(state.export());
        let copy = peer(2);
        copy.import(&assemble_snapshot_blob(&snapshot)).unwrap();
        add(&copy, -BIG);
        assert_eq!(copy.get_counter("n").get_value().into_double().unwrap(), 1.);

        // An old writer preserved the unrecognized key, advanced the log,
        // and rounded away the 1. The old key is stale even if its bytes
        // are well-formed. Reconstruct the whole value from retained ops.
        add(&doc, -BIG);
        let mut stale = snapshot_sections(&doc);
        let state = state_store(stale.state_bytes.take().unwrap());
        let mut rounded = data[..offset].to_vec();
        rounded.extend_from_slice(&0f64.to_le_bytes());
        state.insert(&key, rounded.into());
        stale.state_bytes = Some(state.export());
        let mut ops = oplog_store(stale.oplog_bytes);
        ops.set(KEY, old_metadata);
        stale.oplog_bytes = ops.export_all();
        let restored = peer(3);
        restored.import(&assemble_snapshot_blob(&stale)).unwrap();
        assert_eq!(
            restored.get_counter("n").get_value().into_double().unwrap(),
            1.
        );
    }

    #[test]
    fn malformed_metadata_is_atomic_and_retryable() {
        let doc = source();
        let valid = assemble_snapshot_blob(&snapshot_sections(&doc));
        for kind in 0..4 {
            let mut snapshot = snapshot_sections(&doc);
            let mut ops = oplog_store(snapshot.oplog_bytes);
            let mut data = ops.get(KEY).unwrap().to_vec();
            let (_, records) = postcard::take_from_bytes::<(u8, &[u8], &[u8])>(&data).unwrap();
            let offset = data.len() - records.len();
            match kind {
                0 => data[0] = 99, // unsupported format
                1 => {
                    data.pop();
                } // truncated record
                2 => data.extend_from_within(offset..), // duplicate record
                _ => *data.last_mut().unwrap() ^= 1, // disagrees with the wrapper
            }
            ops.set(KEY, data.into());
            snapshot.oplog_bytes = ops.export_all();
            let target = peer(2);
            assert!(target.import(&assemble_snapshot_blob(&snapshot)).is_err());
            assert!(target.oplog_frontiers().is_empty());
            target.import(&valid).unwrap();
            add(&target, -BIG);
            assert_eq!(
                target.get_counter("n").get_value().into_double().unwrap(),
                1.
            );
        }
    }
}
