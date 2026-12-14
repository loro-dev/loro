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

/// All attached reads use the same strategy order. Only independent
/// container reads must preserve `DocState::deep_value_of` key order.
pub(crate) fn to_json_js_value(
    doc: &InnerLoroDoc,
    container: Option<&ContainerID>,
    cache: &ReadCache,
) -> JsResult<JsValue> {
    doc.touch_access_tick();
    match cache.read(doc, container)? {
        read_cache::CacheReadOutcome::Hit(value) => return Ok(value),
        read_cache::CacheReadOutcome::FallbackLazy(reader, roots) => {
            let (value, visited) = js_fallback::walk_lazy_captured(&reader, roots)?;
            cache.observe(visited);
            return Ok(value);
        }
        read_cache::CacheReadOutcome::SmallDoc => {}
        read_cache::CacheReadOutcome::Bypassed => {
            if let Some((value, visited)) = js_fallback::try_lazy(doc, container)? {
                cache.observe(visited);
                return Ok(value);
            }
        }
    }
    // Small graphs normally need only one JSON.parse. Binary values,
    // non-finite numbers or the memory cap require the JS object builder.
    if let Some((json, visited)) = budget::try_to_json_string(doc, container)? {
        cache.observe(visited);
        return js_sys::JSON::parse(&json);
    }
    let (value, visited) = js_fallback::materialize(doc, container)?;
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
