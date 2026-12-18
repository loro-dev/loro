mod budget;
mod js_fallback;
mod read_cache;
mod walker;

pub(crate) use js_fallback::KeyCache;
pub(crate) use read_cache::ReadCache;

use js_sys::{Array, Object};
use loro_internal::{
    container::idx::ContainerIdx,
    loro_common::{self, ContainerID, InternalString, LoroError, LoroValue},
    ContainerShallowValue, DocState, HandlerTrait, LoroDoc as InnerLoroDoc,
};
use wasm_bindgen::JsValue;

use crate::JsResult;

pub(super) enum ScalarRef<'a> {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Str(&'a str),
    Binary(&'a [u8]),
    Container(&'a ContainerID),
}

impl<'a> ScalarRef<'a> {
    #[inline]
    pub(super) fn from_loro_value(value: &'a LoroValue) -> Option<Self> {
        Some(match value {
            LoroValue::Null => Self::Null,
            LoroValue::Bool(b) => Self::Bool(*b),
            LoroValue::I64(i) => Self::I64(*i),
            LoroValue::Double(f) => Self::F64(*f),
            LoroValue::String(s) => Self::Str(s),
            LoroValue::Binary(b) => Self::Binary(b.as_slice()),
            LoroValue::Container(id) => Self::Container(id),
            LoroValue::List(_) | LoroValue::Map(_) => return None,
        })
    }
}

#[inline]
pub(super) fn map_entry_child_cid(
    parent_id: &ContainerID,
    key: &str,
    v: &LoroValue,
) -> Option<ContainerID> {
    if let Some(child_kind) = loro_common::parse_mergeable_marker(parent_id, key, v) {
        Some(ContainerID::new_mergeable(parent_id, key, child_kind))
    } else if let LoroValue::Container(child_cid) = v {
        Some(child_cid.clone())
    } else {
        None
    }
}

#[inline]
pub(super) fn map_has_child<'a, K: AsRef<str> + 'a>(
    parent_id: &ContainerID,
    mut iter: impl Iterator<Item = (&'a K, &'a LoroValue)>,
) -> bool {
    iter.any(|(k, v)| {
        matches!(v, LoroValue::Container(_))
            || loro_common::parse_mergeable_marker(parent_id, k.as_ref(), v).is_some()
    })
}

/// Whether a map with child containers needs `reserve(1)` to reproduce the
/// rehash key order of `DocState::deep_value_of`.
#[inline]
pub(super) fn map_needs_deep_rehash(
    deep: bool,
    has_child: bool,
    len: usize,
    capacity: usize,
) -> bool {
    deep && has_child && len == capacity
}

pub(super) type VisibleRootEntry = (
    InternalString,
    ContainerIdx,
    ContainerID,
    Option<ContainerShallowValue>,
);

pub(super) fn sorted_visible_roots(
    state: &mut DocState,
) -> Result<Vec<VisibleRootEntry>, LoroError> {
    let mut roots = state.visible_root_containers()?;
    loro_common::compact_sort::sort_by(&mut roots, |a, b| a.0.as_str().cmp(b.0.as_str()));
    Ok(roots)
}

/// Container count at which automatic `ReadCache` promotion kicks in.
///
/// Kept in one place so the small-container fast path (`<= READ_CACHE_MIN_CONTAINERS - 1`)
/// and `ReadCache` qualification (`>= READ_CACHE_MIN_CONTAINERS`) cannot drift apart.
pub(super) const READ_CACHE_MIN_CONTAINERS: usize = 128;
pub(super) const MIN_FAST_PATH_BYTES: usize = 256;

/// Upper bounds for an uncached single-container fast read when the parent
/// document's encoded KV state is large enough to trigger `SnapshotReader`.
#[derive(Clone, Copy, Debug)]
pub(super) struct SmallReadLimits {
    pub(super) max_containers: usize,
    pub(super) max_bytes: usize,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum ResolvedSmallLimits {
    /// Store is below the `SnapshotReader` threshold (`< 1 MiB`), so no lazy
    /// snapshot reader exists to fall back to; run without small-read caps so
    /// medium containers still take the single `JSON.parse` path.
    NotLargeStore,
    /// Store is `>= 1 MiB` and global memory headroom is sufficient.
    Bounded(SmallReadLimits),
    /// Store is `>= 1 MiB` and global memory headroom is below `MIN_FAST_PATH_BYTES`.
    BudgetExhausted,
}

impl SmallReadLimits {
    pub(super) const DEFAULT: Self = Self {
        max_containers: READ_CACHE_MIN_CONTAINERS - 1,
        max_bytes: 256 * 1024,
    };

    pub(super) fn resolve(self, state: &DocState, global_cap: usize) -> ResolvedSmallLimits {
        if !state.is_large_snapshot_read() {
            return ResolvedSmallLimits::NotLargeStore;
        }
        let max_bytes = self.max_bytes.min(global_cap);
        if max_bytes < MIN_FAST_PATH_BYTES {
            ResolvedSmallLimits::BudgetExhausted
        } else {
            ResolvedSmallLimits::Bounded(Self {
                max_containers: self.max_containers,
                max_bytes,
            })
        }
    }
}

fn to_json_uncached(
    doc: &InnerLoroDoc,
    container: Option<&ContainerID>,
    try_lazy: bool,
) -> JsResult<(JsValue, usize)> {
    if container.is_some() && try_lazy {
        let small = Some(SmallReadLimits::DEFAULT);
        match budget::try_to_json_string(doc, container, small)? {
            budget::JsonFastPath::Done { json, visited } => {
                return Ok((js_sys::JSON::parse(&json)?, visited));
            }
            budget::JsonFastPath::NonJsonValue => {
                if let Some(res) = js_fallback::try_materialize(doc, container, small)? {
                    return Ok(res);
                }
            }
            budget::JsonFastPath::TooLarge => {}
        }
        if let Some(res) = js_fallback::try_lazy(doc, container)? {
            return Ok(res);
        }
    } else {
        if try_lazy {
            if let Some(res) = js_fallback::try_lazy(doc, container)? {
                return Ok(res);
            }
        }
        // Small graphs normally need only one JSON.parse. Binary values,
        // non-finite numbers or the memory cap require the JS object builder.
        if let budget::JsonFastPath::Done { json, visited } =
            budget::try_to_json_string(doc, container, None)?
        {
            return Ok((js_sys::JSON::parse(&json)?, visited));
        }
    }
    Ok(js_fallback::try_materialize(doc, container, None)?
        .expect("unbounded capture_eager always completes"))
}

/// All attached reads use the same strategy order. Only independent
/// container reads must preserve `DocState::deep_value_of` key order.
pub(crate) fn to_json_js_value(
    doc: &InnerLoroDoc,
    container: Option<&ContainerID>,
    cache: &ReadCache,
) -> JsResult<JsValue> {
    doc.touch_access_tick();
    let try_lazy = match cache.read(doc, container)? {
        read_cache::CacheReadOutcome::Hit(value) => return Ok(value),
        read_cache::CacheReadOutcome::Miss { try_lazy } => try_lazy,
    };
    let (value, visited) = to_json_uncached(doc, container, try_lazy)?;
    cache.observe(visited);
    Ok(value)
}

/// Convert any container handler (attached or detached) directly into a JS JSON value.
pub(crate) fn handler_to_json_js_value<H: HandlerTrait>(
    handler: &H,
    cache: &ReadCache,
) -> JsResult<JsValue> {
    if let Some(doc) = handler.doc() {
        to_json_js_value(&doc, Some(&handler.id()), cache)
    } else {
        loro_value_to_js_fast(handler.get_deep_value())
    }
}

/// Convert a `LoroValue` into a JS value, streaming nested `Map`/`List` values into a
/// single UTF-8 JSON buffer parsed once via `JSON.parse` when no `Binary` or non-finite
/// floating-point numbers are present. Falls back to an iterative own-property builder
/// otherwise, propagating any JS exception as `Err(JsValue)` rather than trapping.
pub(crate) fn loro_value_to_js_fast(value: LoroValue) -> JsResult<JsValue> {
    match &value {
        LoroValue::Map(m) if !m.is_empty() => {}
        LoroValue::List(l) if !l.is_empty() => {}
        LoroValue::Map(_) => return Ok(Object::new().into()),
        LoroValue::List(_) => return Ok(Array::new().into()),
        other => {
            return Ok(ScalarRef::from_loro_value(other)
                .map(js_fallback::scalar_ref_to_js)
                .unwrap_or(JsValue::NULL));
        }
    }

    if let Some(json) = budget::try_plain_value_to_json_string(&value) {
        return js_sys::JSON::parse(&json);
    }
    js_fallback::materialize_plain_value(&value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use loro_internal::{
        cursor::PosType, encoding::ExportMode, loro_common::ContainerType, TreeParentId,
    };

    fn make_list_of_maps(
        doc: &InnerLoroDoc,
        name: &str,
        count: usize,
        value: impl Fn(usize) -> LoroValue,
    ) {
        let list = doc.get_list(name);
        for i in 0..count {
            let m = list
                .insert_container(i, loro_internal::MapHandler::new_detached())
                .unwrap();
            m.insert("v", value(i)).unwrap();
        }
    }

    #[test]
    fn large_doc_small_container_fast_path_and_bounds() {
        let mut seed: u32 = 201;
        let noise: Vec<u8> = (0..1152 * 1024)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as u8
            })
            .collect();

        let src = InnerLoroDoc::new();
        src.start_auto_commit();
        src.get_map("blob")
            .insert("bin", LoroValue::Binary(noise.into()))
            .unwrap();
        src.get_text("huge_text")
            .insert(0, &"a".repeat(300 * 1024), PosType::Unicode)
            .unwrap();

        let tree = src.get_tree("t");
        let mut first_meta = None;
        for i in 0..200 {
            let id = tree.create(TreeParentId::Root).unwrap();
            let meta = tree.get_meta(id).unwrap();
            meta.insert("idx", i as i64).unwrap();
            if first_meta.is_none() {
                first_meta = Some(id.associated_meta_container());
            }
        }
        let leaf_id = first_meta.unwrap();

        let special = src.get_map("special");
        special
            .insert("bytes", LoroValue::Binary(vec![1u8, 2, 3].into()))
            .unwrap();
        special.insert("nan", f64::NAN).unwrap();

        // A 6,000-key cold map (~75 KiB JSON) is not at an exact FxHashMap capacity
        // boundary; open_cold must not overestimate a rehash table and eject it.
        let wide = src.get_map("wide_6000");
        for i in 0..6000 {
            wide.insert(&format!("k{i}"), i as i64).unwrap();
        }

        let fit = READ_CACHE_MIN_CONTAINERS - 2; // root + 126 children = 127
        let over = READ_CACHE_MIN_CONTAINERS - 1; // root + 127 children = 128
        make_list_of_maps(&src, "fit_127", fit, |i| (i as i64).into());
        make_list_of_maps(&src, "over_128", over, |i| (i as i64).into());
        make_list_of_maps(&src, "fit_127_bin", fit, |i| {
            LoroValue::Binary(vec![i as u8].into())
        });
        make_list_of_maps(&src, "over_128_bin", over, |i| {
            LoroValue::Binary(vec![i as u8].into())
        });
        src.commit_then_renew();
        let snap = src.export(ExportMode::Snapshot).unwrap();

        let doc = InnerLoroDoc::new();
        doc.import(&snap).unwrap();
        assert!(doc.app_state().lock().is_large_snapshot_read());
        assert!(src.app_state().lock().is_large_snapshot_read());
        let limits = Some(SmallReadLimits::DEFAULT);

        // Cold imported leaf map, exported resident leaf map, and leaf map with a dirty tree
        // all stay on the fast JSON path.
        for target in [&doc, &src] {
            let res = budget::try_to_json_string(target, Some(&leaf_id), limits).unwrap();
            assert!(matches!(res, budget::JsonFastPath::Done { visited: 1, .. }));
        }

        // Small non-JSON map returns NonJsonValue and succeeds on bounded eager capture.
        let special_id = ContainerID::new_root("special", ContainerType::Map);
        assert!(matches!(
            budget::try_to_json_string(&doc, Some(&special_id), limits).unwrap(),
            budget::JsonFastPath::NonJsonValue
        ));
        let (_, captured) = js_fallback::capture_eager(&doc, Some(&special_id), limits)
            .unwrap()
            .expect("small non-JSON container should fit in bounded capture");
        assert_eq!(captured.len(), 1);

        // Oversized containers (cold and resident) yield cleanly to SnapshotReader.
        let tree_id = ContainerID::new_root("t", ContainerType::Tree);
        let text_id = ContainerID::new_root("huge_text", ContainerType::Text);
        let blob_id = ContainerID::new_root("blob", ContainerType::Map);
        for (target, cid) in [
            (&doc, &tree_id), // cold tree
            (&src, &tree_id), // resident tree
            (&doc, &text_id), // cold >256 KiB text
            (&src, &text_id), // resident >256 KiB text
            (&doc, &blob_id), // >256 KiB binary map
        ] {
            assert!(matches!(
                budget::try_to_json_string(target, Some(cid), limits).unwrap(),
                budget::JsonFastPath::TooLarge
            ));
            assert!(js_fallback::capture_eager(target, Some(cid), limits)
                .unwrap()
                .is_none());
        }

        // Mutating the 200-node tree still keeps reading one leaf map on the fast path.
        doc.get_tree("t").create(TreeParentId::Root).unwrap();
        assert!(matches!(
            budget::try_to_json_string(&doc, Some(&leaf_id), limits).unwrap(),
            budget::JsonFastPath::Done { visited: 1, .. }
        ));

        // 6,000-key cold map (~75 KiB) stays on the JSON fast path instead of overestimating rehash.
        let wide_id = ContainerID::new_root("wide_6000", ContainerType::Map);
        assert!(matches!(
            budget::try_to_json_string(&doc, Some(&wide_id), limits).unwrap(),
            budget::JsonFastPath::Done { visited: 1, .. }
        ));

        // Exact READ_CACHE_MIN_CONTAINERS - 1 vs READ_CACHE_MIN_CONTAINERS boundary.
        let fit_id = ContainerID::new_root("fit_127", ContainerType::List);
        let over_id = ContainerID::new_root("over_128", ContainerType::List);
        let fit_bin_id = ContainerID::new_root("fit_127_bin", ContainerType::List);
        let over_bin_id = ContainerID::new_root("over_128_bin", ContainerType::List);
        assert!(matches!(
            budget::try_to_json_string(&doc, Some(&fit_id), limits).unwrap(),
            budget::JsonFastPath::Done { visited: 127, .. }
        ));
        assert!(matches!(
            budget::try_to_json_string(&doc, Some(&over_id), limits).unwrap(),
            budget::JsonFastPath::TooLarge
        ));
        assert_eq!(
            js_fallback::capture_eager(&doc, Some(&fit_bin_id), limits)
                .unwrap()
                .expect("127-container binary subtree should fit")
                .1
                .len(),
            READ_CACHE_MIN_CONTAINERS - 1
        );
        assert!(js_fallback::capture_eager(&doc, Some(&over_bin_id), limits)
            .unwrap()
            .is_none());
    }

    #[test]
    fn small_document_does_not_apply_small_container_cap() {
        let doc = InnerLoroDoc::new();
        doc.start_auto_commit();
        make_list_of_maps(&doc, "rows", 180, |i| (i as i64).into());
        doc.commit_then_renew();
        assert!(!doc.app_state().lock().is_large_snapshot_read());
        let list_id = ContainerID::new_root("rows", ContainerType::List);
        let res = budget::try_to_json_string(&doc, Some(&list_id), Some(SmallReadLimits::DEFAULT))
            .unwrap();
        assert!(matches!(
            res,
            budget::JsonFastPath::Done { visited: 181, .. }
        ));
    }
}
