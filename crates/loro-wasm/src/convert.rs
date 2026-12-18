use js_sys::{Array, BigInt, Map, Object, Reflect, Uint8Array};
use loro_common::encode_loro_binary_string;
use loro_common::{
    ContainerID, ContainerType, IdLp, LoroListValue, LoroMapValue, LoroValue, TreeID, ID,
};
use loro_delta::{
    array_vec,
    delta_trait::{DeltaAttr, DeltaValue},
    DeltaRope, DeltaRopeBuilder,
};
use loro_internal::delta::{ResolvedMapDelta, ResolvedMapValue};
use loro_internal::encoding::{
    ImportBatchDetail, ImportBlobMetadata, ImportBlobOutcome, ImportStatus, OwnedFutureValue,
    OwnedValue,
};
use loro_internal::event::{Diff, ListDeltaMeta, ListDiff, TextDiff, TextMeta};
use loro_internal::handler::{Handler, TextDelta, ValueOrHandler};
use loro_internal::op::{ListOp, ListSlice, RawOpContent, RemoteOp, TreeOp};
use loro_internal::version::VersionRange;
use loro_internal::{
    json::{
        FutureOp, JsonChange, JsonOp, JsonOpContent, JsonSchema, ListOp as JsonListOp,
        MapOp as JsonMapOp, MovableListOp as JsonMovableListOp, TextOp as JsonTextOp,
        TreeOp as JsonTreeOp,
    },
    IdSpan,
};
use loro_internal::{Counter, FxHashMap, ListDiffItem, StringSlice};
use wasm_bindgen::{prelude::wasm_bindgen, JsCast, JsValue};

use crate::{
    frontiers_to_ids, is_non_neg_int, js_set, Container, Cursor, JsContainer, JsImportBlobMetadata,
    JsResult, LoroCounter, LoroList, LoroMap, LoroMovableList, LoroText, LoroTree, MarkRange,
    VersionVector,
};
use crate::{JsIdSpan, JsJsonSchema, JsJsonSchemaOrString};
use wasm_bindgen::__rt::{IntoJsResult, RcRef, WasmRefCell};
use wasm_bindgen::convert::RefFromWasmAbi;

fn js_wbg_ptr(js: &JsValue) -> JsResult<u32> {
    let Ok(ptr) = crate::js_get_prop(js, "__wbg_ptr") else {
        return Err(JsValue::from_str("Cannot find pointer field"));
    };

    let ptr = ptr
        .as_f64()
        .ok_or_else(|| JsValue::from_str("__wbg_ptr must be a number"))?;
    if !ptr.is_finite() || ptr.fract() != 0.0 || ptr <= 0.0 || ptr > u32::MAX as f64 {
        return Err(JsValue::from_str("__wbg_ptr must be a valid non-zero u32"));
    }

    Ok(ptr as u32)
}

fn validate_wbg_ptr_alignment<T>(ptr: u32) -> Result<(), &'static str> {
    if !(ptr as usize).is_multiple_of(std::mem::align_of::<WasmRefCell<T>>()) {
        return Err("Invalid wasm-bindgen pointer alignment");
    }

    Ok(())
}

fn ref_from_checked_abi<T>(ptr: u32, type_name: &str) -> JsResult<RcRef<T>>
where
    T: RefFromWasmAbi<Abi = u32, Anchor = RcRef<T>>,
{
    if let Err(msg) = validate_wbg_ptr_alignment::<T>(ptr) {
        return Err(JsValue::from_str(&format!("{msg} for {type_name}")));
    }

    // SAFETY: `ptr` passed the only representation checks available on the
    // Rust side. The remaining invariant is wasm-bindgen's JS glue contract:
    // the pointer must come from an actual live `{type_name}` object.
    Ok(unsafe { T::ref_from_abi(ptr) })
}

fn js_wbg_object_kind(js: &JsValue) -> JsResult<(u32, String)> {
    if !js.is_object() {
        return Err(JsValue::from_str(&format!(
            "Value supplied is not an object, but {:?}",
            js
        )));
    }

    let ptr_u32 = js_wbg_ptr(js)?;
    let kind_method = crate::js_get_prop(js, "kind");
    let kind = match kind_method {
        Ok(kind_method) if kind_method.is_function() => {
            match js_sys::Function::from(kind_method).call0(js) {
                Ok(kind_string) if kind_string.is_string() => kind_string
                    .as_string()
                    .ok_or_else(|| JsValue::from_str("kind() did not return a string"))?,
                _ => return Err(JsValue::from_str("kind() did not return a string")),
            }
        }
        _ => return Err(JsValue::from_str("No kind method found or not a function")),
    };
    Ok((ptr_u32, kind))
}

/// Convert a `JsValue` to `T` by constructor's name.
///
/// more details can be found in https://github.com/rustwasm/wasm-bindgen/issues/2231#issuecomment-656293288
pub(crate) fn js_to_container(js: JsContainer) -> JsResult<Container> {
    let js: JsValue = js.into();
    let (ptr_u32, kind) = js_wbg_object_kind(&js)?;

    macro_rules! from_kind {
        ($(($kind_str:literal, $variant:ident, $wrapper:ident),)*) => {
            match kind.as_str() {
                $(
                    $kind_str => Container::$variant(
                        ref_from_checked_abi::<$wrapper>(ptr_u32, stringify!($wrapper))?.clone()
                    ),
                )*
                _ => {
                    return Err(JsValue::from_str(&format!(
                        "Value kind is {} but the valid container name is Map, List, Text or Tree",
                        kind
                    )));
                }
            }
        };
    }

    Ok(for_each_wasm_container!(from_kind))
}

pub(crate) fn js_to_id_span(js: JsIdSpan) -> JsResult<IdSpan> {
    let value: JsValue = js.into();
    let peer = crate::js_get_prop(&value, "peer")?
        .as_string()
        .ok_or_else(|| JsValue::from_str("peer must be a string"))?
        .parse::<u64>()
        .map_err(|_| JsValue::from_str("peer must be a number"))?;
    let counter = crate::js_get_prop(&value, "counter")?
        .as_f64()
        .ok_or_else(|| JsValue::from_str("counter must be a number"))? as Counter;
    let length = crate::js_get_prop(&value, "length")?
        .as_f64()
        .ok_or_else(|| JsValue::from_str("length must be a number"))? as Counter;
    Ok(IdSpan::new(peer, counter, counter + length))
}

pub(crate) fn js_to_version_vector(
    js: JsValue,
) -> JsResult<wasm_bindgen::__rt::RcRef<VersionVector>> {
    if !js.is_object() || js.is_null() || js.is_undefined() {
        return Err(JsValue::from_str(&format!(
            "Value supplied is not an object, but {:?}",
            js
        )));
    }

    let ptr_u32 = js_wbg_ptr(&js)?;
    ref_from_checked_abi::<VersionVector>(ptr_u32, "VersionVector")
}

// Keep the public {type, increment} shape. A live diff passed back to
// applyDiff can represent a sum that needs several binary64 operations.
// Weak keys avoid retaining either the event or the document.
thread_local! {
    static COUNTER_DIFFS: js_sys::WeakMap = js_sys::WeakMap::new();
}

pub(crate) fn resolved_diff_to_js(value: &Diff, for_json: bool) -> JsResult<JsValue> {
    let obj = match value {
        Diff::Tree(tree) => js_obj! {
            "type" => "tree",
            "diff" => JsValue::from(tree),
        },
        Diff::List(list) => {
            let arr = Array::new();
            let mut i = 0;
            for v in list.iter() {
                let (a, b) = delta_item_to_js(v.clone(), for_json)?;
                arr.set(i as u32, a);
                i += 1;
                if let Some(b) = b {
                    arr.set(i as u32, b);
                    i += 1;
                }
            }
            js_obj! {
                "type" => "list",
                "diff" => arr.into_js_result()?,
            }
        }
        Diff::Text(text) => js_obj! {
            "type" => "text",
            "diff" => loro_internal::wasm::text_diff_to_js_value(text),
        },
        Diff::Map(map) => js_obj! {
            "type" => "map",
            "updated" => map_delta_to_js(map, for_json)?,
        },
        Diff::Counter(sum) => {
            let obj = js_obj! {
                "type" => "counter",
                "increment" => sum.value(),
            };
            if let Some(bytes) = sum.diff_tail() {
                COUNTER_DIFFS.with(|cache| {
                    cache.set(&obj, &Uint8Array::from(bytes.as_slice()));
                });
            }
            obj
        }
        // Unknown diffs come from containers written by a newer version of
        // Loro; surface a readable error instead of trapping the instance.
        // (`Diff` is `#[non_exhaustive]`, so future variants land here too.)
        Diff::Unknown | _ => {
            return Err(JsValue::from_str(
                "Unknown diff: it may be produced by a newer version of loro-crdt",
            ));
        }
    };

    obj.into_js_result()
}

pub(crate) fn js_diff_to_inner_diff(js: JsValue) -> JsResult<Diff> {
    let obj = js.dyn_into::<Object>()?;
    let diff_type = crate::js_get_prop(&obj, "type")?
        .as_string()
        .ok_or("type must be string")?;

    match diff_type.as_str() {
        "text" => Ok(Diff::Text(js_value_to_text_diff(&crate::js_get_prop(
            &obj, "diff",
        )?)?)),
        "map" => Ok(Diff::Map(js_to_map_delta(&crate::js_get_prop(
            &obj, "updated",
        )?)?)),
        "counter" => {
            let value = crate::js_get_prop(&obj, "increment")?
                .as_f64()
                .ok_or("increment must be number")?;
            let tail = COUNTER_DIFFS.with(|cache| cache.get(&obj));
            // A caller may have edited the public number. In that case the
            // original tail no longer matches and the new number wins.
            let sum = tail
                .dyn_into::<Uint8Array>()
                .ok()
                .and_then(|bytes| {
                    loro_internal::event::CounterSum::decode(value, &bytes.to_vec()).ok()
                })
                .unwrap_or_else(|| value.into());
            Ok(Diff::Counter(sum))
        }
        "tree" => Ok(Diff::Tree((&crate::js_get_prop(&obj, "diff")?).try_into()?)),
        "list" => Ok(Diff::List(js_value_to_list_diff(&crate::js_get_prop(
            &obj, "diff",
        )?)?)),
        _ => Err(format!("Unknown diff type: {diff_type}").into()),
    }
}

fn delta_item_to_js(item: ListDiffItem, for_json: bool) -> JsResult<(JsValue, Option<JsValue>)> {
    match item {
        loro_internal::loro_delta::DeltaItem::Retain { len, attr: _ } => {
            Ok((js_obj! { "retain" => len as f64 }.into_js_result()?, None))
        }
        loro_internal::loro_delta::DeltaItem::Replace {
            value,
            attr: _,
            delete,
        } => {
            let mut first = None;
            let mut second: Option<JsValue> = None;
            if !value.is_empty() {
                let arr = Array::new_with_length(value.len() as u32);
                for (i, v) in value.into_iter().enumerate() {
                    let value = match v {
                        ValueOrHandler::Value(v) => convert(v)?,
                        ValueOrHandler::Handler(h) => handler_to_js_value(h, for_json)?,
                    };
                    arr.set(i as u32, value);
                }
                first = Some(js_obj! { "insert" => arr.into_js_result()? }.into_js_result()?);
            }
            if delete > 0 {
                let del = js_obj! { "delete" => delete as f64 }.into_js_result()?;
                if first.is_some() {
                    second = Some(del);
                } else {
                    first = Some(del);
                }
            }

            let first =
                first.ok_or_else(|| JsValue::from_str("Replace delta must insert or delete"))?;

            Ok((first, second))
        }
    }
}

pub(crate) fn js_to_cursor(js: JsValue) -> JsResult<Cursor> {
    let (ptr_u32, kind) = js_wbg_object_kind(&js)?;
    if kind.as_str() != "Cursor" {
        return Err(JsValue::from_str("Value is not a Cursor"));
    }

    Ok(ref_from_checked_abi::<Cursor>(ptr_u32, "Cursor")?.clone())
}

pub(crate) fn convert(value: LoroValue) -> JsResult<JsValue> {
    loro_common::try_loro_value_to_js_value(value)
}

pub(crate) fn for_each_js_entry(
    entries: &Array,
    entry_err: &str,
    key_err: &str,
    f: &mut dyn FnMut(String, JsValue) -> JsResult<()>,
) -> JsResult<()> {
    let len = js_array_len(entries)?;
    for i in 0..len {
        let entry_val = js_array_get(entries, i)?;
        let entry = expect_js_array(&entry_val, entry_err)?;
        let key = js_array_get(entry, 0)?
            .as_string()
            .ok_or_else(|| JsValue::from_str(key_err))?;
        let val = js_array_get(entry, 1)?;
        f(key, val)?;
    }
    Ok(())
}

pub(crate) fn import_blob_metadata_to_js(
    meta: ImportBlobMetadata,
) -> JsResult<JsImportBlobMetadata> {
    let ans = js_obj! {
        "partialStartVersionVector" => super::VersionVector(meta.partial_start_vv),
        "partialEndVersionVector" => super::VersionVector(meta.partial_end_vv),
        "startFrontiers" => frontiers_to_ids(&meta.start_frontiers)?,
        "startTimestamp" => meta.start_timestamp as f64,
        "endTimestamp" => meta.end_timestamp as f64,
        "mode" => meta.mode.to_string(),
        "changeNum" => meta.change_num as f64,
    };
    Ok(JsValue::from(ans).into())
}

fn map_delta_to_js(value: &ResolvedMapDelta, for_json: bool) -> JsResult<JsValue> {
    let obj = Object::new();
    for (key, value) in value.updated.iter() {
        let value = if let Some(value) = value.value.clone() {
            match value {
                ValueOrHandler::Value(v) => convert(v)?,
                // A container of a type unknown to this version (created by a newer
                // loro-crdt) has no JS handler. Leave its entry out and keep the other
                // keys of the event, which used to be dropped with it (#1151). In JSON
                // form it is written as its container id, like any other child.
                ValueOrHandler::Handler(Handler::Unknown(_)) if !for_json => continue,
                ValueOrHandler::Handler(h) => handler_to_js_value(h, for_json)?,
            }
        } else {
            JsValue::undefined()
        };

        js_set(&obj, key, &value)?;
    }

    obj.into_js_result()
}

pub(crate) fn handler_to_js_value(handler: Handler, for_json: bool) -> JsResult<JsValue> {
    if for_json {
        return Ok(JsValue::from_str(&handler.id().to_loro_value_string()));
    }

    macro_rules! from_handler {
        ($(($kind_str:literal, $variant:ident, $wrapper:ident),)*) => {
            match handler {
                $(Handler::$variant(h) => $wrapper::from_handler(h).into(),)*
                Handler::Unknown(_) => {
                    return Err(JsValue::from_str(
                        "You are attempting to access an unknown container, which may be created by a newer version of loro-crdt",
                    ));
                }
            }
        };
    }

    Ok(for_each_wasm_container!(from_handler))
}

#[wasm_bindgen(inline_js = "
const ImportStatusMap = Map;
const setImportStatus = Function.call.bind(Map.prototype.set);
export function setImportRange(map, peer, start, end) {
    // wasm-bindgen passes u64 as a BigInt. Keep the full ID for the string key.
    setImportStatus(map, `${peer}`, { start, end });
}
export function singlePeerImportStatus(peer, start, end) {
    const success = new ImportStatusMap();
    setImportRange(success, peer, start, end);
    return { success, pending: null };
}
export function isArrayChecked(value) { return Array.isArray(value); }
export function isUint8ArrayChecked(value) { return value instanceof Uint8Array; }
export function isMapChecked(value) { return value instanceof Map; }
export function arrayLen(arr) { return arr.length >>> 0; }
export function objectEntries(obj) { return Object.entries(obj); }
export function mapEntries(map) { return Array.from(map.entries()); }
export function hasOwnSymbols(obj) { return Object.getOwnPropertySymbols(obj).length > 0; }
")]
extern "C" {
    #[wasm_bindgen(js_name = singlePeerImportStatus)]
    fn single_peer_import_status(peer: u64, start: Counter, end: Counter) -> JsValue;
    #[wasm_bindgen(js_name = setImportRange)]
    fn set_import_range(map: &Map, peer: u64, start: Counter, end: Counter);
    #[wasm_bindgen(catch, js_name = isArrayChecked)]
    pub(crate) fn is_array_checked(value: &JsValue) -> JsResult<bool>;
    #[wasm_bindgen(catch, js_name = isUint8ArrayChecked)]
    pub(crate) fn is_uint8_array_checked(value: &JsValue) -> JsResult<bool>;
    #[wasm_bindgen(catch, js_name = isMapChecked)]
    pub(crate) fn is_map_checked(value: &JsValue) -> JsResult<bool>;
    #[wasm_bindgen(catch, js_name = arrayLen)]
    pub(crate) fn js_array_len(arr: &Array) -> JsResult<u32>;
    #[wasm_bindgen(catch, js_name = objectEntries)]
    pub(crate) fn object_entries_checked(obj: &Object) -> JsResult<Array>;
    #[wasm_bindgen(catch, js_name = mapEntries)]
    pub(crate) fn map_entries_checked(map: &Map) -> JsResult<Array>;
    #[wasm_bindgen(catch, js_name = hasOwnSymbols)]
    pub(crate) fn has_own_symbols(obj: &Object) -> JsResult<bool>;
}

pub(crate) fn read_uint8_array_checked(val: &JsValue) -> JsResult<Vec<u8>> {
    let (view, len) = crate::normalize_u8_view(val)?;
    crate::read_u8_view(&view, len).map_err(|e| JsValue::from_str(&e.to_string()))
}

pub(crate) fn js_array_get(arr: &Array, index: u32) -> JsResult<JsValue> {
    Reflect::get(arr, &JsValue::from(index))
}

pub(crate) fn expect_js_array<'a>(val: &'a JsValue, err: &str) -> JsResult<&'a Array> {
    if !is_array_checked(val)? {
        return Err(JsValue::from_str(err));
    }
    Ok(val.unchecked_ref::<Array>())
}

pub(crate) fn for_each_js_array_item(
    val: &JsValue,
    mut f: impl FnMut(JsValue) -> JsResult<()>,
) -> JsResult<bool> {
    if !is_array_checked(val)? {
        return Ok(false);
    }
    let arr = val.unchecked_ref::<Array>();
    for i in 0..js_array_len(arr)? {
        f(js_array_get(arr, i)?)?;
    }
    Ok(true)
}

pub(crate) fn import_status_to_js_value(status: ImportStatus) -> JsResult<JsValue> {
    if status.pending.is_none() {
        let mut successes = status.success.iter();
        if let (Some((peer, &(start, end))), None) = (successes.next(), successes.next()) {
            return Ok(single_peer_import_status(*peer, start, end));
        }
    }

    let pending = match status.pending {
        None => JsValue::null(),
        Some(pending) => id_span_vector_to_js_value(pending),
    };
    Ok(js_obj! {
        "success" => id_span_vector_to_js_value(status.success),
        "pending" => pending,
    }
    .into())
}

pub(crate) fn import_batch_detail_to_js_value(detail: ImportBatchDetail) -> JsResult<JsValue> {
    let blobs = Array::new();
    for blob in detail.blobs {
        let obj = match blob {
            ImportBlobOutcome::Imported(status) => js_obj! {
                "type" => "imported",
                "status" => import_status_to_js_value(status)?,
            },
            ImportBlobOutcome::Failed(err) => js_obj! {
                "type" => "failed",
                "error" => err.to_string(),
            },
            ImportBlobOutcome::RolledBack => js_obj! {
                "type" => "rolledBack",
            },
        };
        blobs.push(&obj);
    }

    let rollback_error = detail
        .rollback_error
        .map_or(JsValue::NULL, |err| JsValue::from_str(&err.to_string()));
    Ok(js_obj! {
        "blobs" => blobs,
        "status" => import_status_to_js_value(detail.status)?,
        "rollbackError" => rollback_error,
    }
    .into())
}

fn id_span_vector_to_js_value(v: VersionRange) -> JsValue {
    let map = Map::new();
    for (&peer, &(start, end)) in v.iter() {
        set_import_range(&map, peer, start, end);
    }
    map.into()
}

fn parse_delta_array<V: DeltaValue, A: DeltaAttr>(
    js: &JsValue,
    mut on_retain: impl FnMut(&Object) -> JsResult<A>,
    mut on_insert: impl FnMut(&Object) -> JsResult<(V, A)>,
) -> JsResult<DeltaRope<V, A>> {
    let arr = expect_js_array(js, "Expected an array")?;
    let mut builder = DeltaRopeBuilder::new();
    let len = js_array_len(arr)?;

    for i in 0..len {
        let item = js_array_get(arr, i)?;
        let obj = item
            .dyn_ref::<Object>()
            .ok_or_else(|| JsValue::from_str("Expected an object"))?;

        if let Some(retain) = crate::js_get_prop(obj, "retain")?.as_f64() {
            builder = builder.retain(retain as usize, on_retain(obj)?);
        } else if let Some(delete) = crate::js_get_prop(obj, "delete")?.as_f64() {
            builder = builder.delete(delete as usize);
        } else {
            let (value, attr) = on_insert(obj)?;
            builder = builder.insert(value, attr);
        }
    }

    Ok(builder.build())
}

fn read_text_meta(obj: &Object) -> JsResult<TextMeta> {
    let js_meta = crate::js_get_prop(obj, "attributes")?;
    if js_meta.is_null() || js_meta.is_undefined() {
        return Ok(TextMeta::default());
    }
    let Some(meta_obj) = js_meta.dyn_ref::<Object>() else {
        return Ok(TextMeta::default());
    };
    let entries = object_entries_checked(meta_obj)?;
    let mut meta = TextMeta::default();
    for_each_js_entry(
        &entries,
        "Expected an array",
        "Expected a string key",
        &mut |key, val| {
            meta.0.insert(key, js_value_to_loro_value(&val)?);
            Ok(())
        },
    )?;
    Ok(meta)
}

pub(crate) fn js_value_to_text_diff(js: &JsValue) -> Result<TextDiff, JsValue> {
    parse_delta_array(js, read_text_meta, |obj| {
        let insert = crate::js_get_prop(obj, "insert")?
            .as_string()
            .ok_or_else(|| JsValue::from_str("Invalid delta item"))?;
        Ok((StringSlice::from(insert), read_text_meta(obj)?))
    })
}

fn js_value_to_value_or_handler(value: &JsValue) -> JsResult<ValueOrHandler> {
    if value.is_object() && !value.is_null() {
        if let Ok(kind) = crate::js_get_prop(value, "kind") {
            if kind.is_function() {
                let container = js_to_container(value.clone().unchecked_into())?;
                return Ok(ValueOrHandler::Handler(container.to_handler()));
            }
        }
    }
    Ok(ValueOrHandler::Value(js_value_to_loro_value(value)?))
}

pub(crate) fn js_to_map_delta(js: &JsValue) -> Result<ResolvedMapDelta, JsValue> {
    let obj = js
        .dyn_ref::<Object>()
        .ok_or_else(|| JsValue::from_str("Expected an object"))?;
    let mut delta = Some(ResolvedMapDelta::new());

    let entries = object_entries_checked(obj)?;
    for_each_js_entry(
        &entries,
        "Invalid map delta entry",
        "Map delta keys must be strings",
        &mut |key, value| {
            let cur = delta.take().unwrap();
            delta = Some(if value.is_undefined() {
                cur.with_entry(key.into(), ResolvedMapValue::new_unset())
            } else {
                let resolved = js_value_to_value_or_handler(&value)?;
                cur.with_entry(
                    key.into(),
                    ResolvedMapValue {
                        idlp: IdLp::new(0, 0),
                        value: Some(resolved),
                    },
                )
            });
            Ok(())
        },
    )?;

    Ok(delta.unwrap())
}

pub(crate) fn js_value_to_list_diff(js: &JsValue) -> Result<ListDiff, JsValue> {
    parse_delta_array(
        js,
        |_| Ok(ListDeltaMeta::default()),
        |obj| {
            let Ok(insert) = crate::js_get_prop(obj, "insert") else {
                return Err(JsValue::from_str("Invalid delta item"));
            };
            let insert_arr = expect_js_array(&insert, "insert must be an array")?;
            let len = js_array_len(insert_arr)?;
            if len > 8 {
                return Err(JsValue::from_str(
                    "Insert array exceeds maximum supported length",
                ));
            }
            let mut values = array_vec::ArrayVec::<ValueOrHandler, 8>::new();
            for j in 0..len {
                let item = js_array_get(insert_arr, j)?;
                let value = js_value_to_value_or_handler(&item)?;
                values.push(value).map_err(|_| {
                    JsValue::from_str("Insert array exceeds maximum supported length")
                })?;
            }
            Ok((values, ListDeltaMeta::default()))
        },
    )
}

fn js_entries_to_loro_map<const PARSE_IDS: bool>(
    entries: Array,
    invalid_entry: &str,
    key_err: &str,
) -> JsResult<LoroValue> {
    let mut map = FxHashMap::default();
    for_each_js_entry(&entries, invalid_entry, key_err, &mut |key, value| {
        map.insert(key, read_value::<PARSE_IDS>(&value)?);
        Ok(())
    })?;
    Ok(LoroValue::Map(LoroMapValue::from(map)))
}

pub(crate) fn js_value_to_loro_value(js: &JsValue) -> JsResult<LoroValue> {
    read_value::<true>(js)
}

/// Metadata is plain user data, including strings that look like container ids.
pub(crate) fn undo_value(js: &JsValue) -> JsResult<LoroValue> {
    read_value::<false>(js)
}

fn read_value<const PARSE_IDS: bool>(js: &JsValue) -> JsResult<LoroValue> {
    if js.is_null() || js.is_undefined() {
        return Ok(LoroValue::Null);
    } else if let Some(b) = js.as_bool() {
        return Ok(LoroValue::Bool(b));
    } else if let Some(n) = js.as_f64() {
        if n.fract() == 0.0 && n >= -(2i64.pow(53) as f64) && n <= 2i64.pow(53) as f64 {
            return Ok(LoroValue::I64(n as i64));
        } else {
            return Ok(LoroValue::Double(n));
        }
    } else if let Some(s) = js.as_string() {
        if !PARSE_IDS {
            return Ok(LoroValue::String(s.into()));
        }
        if let Some(cid) = ContainerID::try_from_loro_value_string(&s) {
            return Ok(LoroValue::Container(cid));
        } else {
            return Ok(LoroValue::String(s.into()));
        }
    }
    let mut vec = Vec::new();
    if for_each_js_array_item(js, |item| {
        vec.push(read_value::<PARSE_IDS>(&item)?);
        Ok(())
    })? {
        return Ok(LoroValue::List(LoroListValue::from(vec)));
    } else if js.is_object() {
        if is_uint8_array_checked(js)? {
            return Ok(LoroValue::Binary(read_uint8_array_checked(js)?.into()));
        }

        if is_map_checked(js)? {
            let map = js.unchecked_ref::<Map>();
            return js_entries_to_loro_map::<PARSE_IDS>(
                map_entries_checked(map)?,
                "Invalid map entry",
                "Map keys must be strings",
            );
        }

        let obj = Object::from(JsValue::from(js));
        if has_own_symbols(&obj)? {
            return Err(JsValue::from_str(
                "Object keys must be strings; symbol properties are not supported",
            ));
        }
        return js_entries_to_loro_map::<PARSE_IDS>(
            object_entries_checked(&obj)?,
            "Invalid object entry",
            "Object keys must be strings",
        );
    }

    Err(JsValue::from_str("Unsupported value type"))
}

const MAX_JS_JSON_DEPTH: usize = 160;

fn push_json_entries(
    entries: Array,
    depth: usize,
    out: &mut Vec<u8>,
    stack: &mut Vec<JsonWork>,
) -> JsResult<()> {
    let len = js_array_len(&entries)?;
    let mut pairs = Vec::with_capacity((len as usize).min(1024));
    for_each_js_entry(
        &entries,
        "Invalid entry in JsonSchema object",
        "JsonSchema object keys must be strings",
        &mut |key, val| {
            pairs.push((key, val));
            Ok(())
        },
    )?;
    out.push(b'{');
    stack.push(JsonWork::Byte(b'}'));
    let next_depth = depth + 1;
    for (idx, (key, val)) in pairs.into_iter().enumerate().rev() {
        stack.push(JsonWork::Value {
            val,
            depth: next_depth,
        });
        stack.push(JsonWork::ObjectKey {
            key,
            need_comma: idx > 0,
        });
    }
    Ok(())
}

enum JsonWork {
    Value {
        val: JsValue,
        depth: usize,
    },
    ArrayNext {
        arr: Array,
        index: u32,
        len: u32,
        depth: usize,
    },
    Byte(u8),
    ObjectKey {
        key: String,
        need_comma: bool,
    },
}

pub(crate) fn js_value_to_json_string(root: &JsValue) -> JsResult<String> {
    const VALUE_SIZE: usize = std::mem::size_of::<serde_json::Value>();
    const STEP_BYTES: usize = if VALUE_SIZE > 16 { VALUE_SIZE } else { 16 };
    const MAX_JSON_ARRAY_LEN: usize = (isize::MAX as usize) / STEP_BYTES;
    let mut out = Vec::with_capacity(256);
    let mut stack = vec![JsonWork::Value {
        val: root.clone(),
        depth: 0,
    }];
    while let Some(item) = stack.pop() {
        match item {
            JsonWork::Byte(b) => out.push(b),
            JsonWork::ObjectKey { key, need_comma } => {
                if need_comma {
                    out.push(b',');
                }
                crate::json_write::write_json_str_vec(&mut out, &key);
                out.push(b':');
            }
            JsonWork::ArrayNext {
                arr,
                index,
                len,
                depth,
            } => {
                if index >= len {
                    out.push(b']');
                } else {
                    if index > 0 {
                        out.push(b',');
                    }
                    let val = js_array_get(&arr, index)?;
                    stack.push(JsonWork::ArrayNext {
                        arr,
                        index: index + 1,
                        len,
                        depth,
                    });
                    stack.push(JsonWork::Value { val, depth });
                }
            }
            JsonWork::Value { val, depth } => {
                if depth > MAX_JS_JSON_DEPTH {
                    return Err(JsValue::from_str("JsonSchema nesting depth exceeds limit"));
                }
                if val.is_null() || val.is_undefined() {
                    out.extend_from_slice(b"null");
                } else if let Some(b) = val.as_bool() {
                    out.extend_from_slice(if b { b"true" } else { b"false" });
                } else if let Some(n) = val.as_f64() {
                    if n == 0.0 {
                        out.push(b'0');
                    } else if n.is_finite() {
                        crate::json_write::write_json_f64_vec(&mut out, n).map_err(|()| {
                            JsValue::from_str("Failed to format number in JsonSchema")
                        })?;
                    } else {
                        out.extend_from_slice(b"null");
                    }
                } else if val.is_bigint() {
                    let s = val.unchecked_ref::<BigInt>().to_string(10)?;
                    let s = s.as_string().ok_or_else(|| {
                        JsValue::from_str("Failed to format BigInt in JsonSchema")
                    })?;
                    out.extend_from_slice(s.as_bytes());
                } else if let Some(s) = val.as_string() {
                    crate::json_write::write_json_str_vec(&mut out, &s);
                } else if is_uint8_array_checked(&val)? {
                    let bytes = read_uint8_array_checked(&val)?;
                    let encoded = encode_loro_binary_string(&bytes);
                    crate::json_write::write_json_str_vec(&mut out, &encoded);
                } else if is_array_checked(&val)? {
                    let arr = val.unchecked_into::<Array>();
                    let len = js_array_len(&arr)?;
                    if (len as usize) > MAX_JSON_ARRAY_LEN {
                        return Err(JsValue::from_str("JsonSchema array length exceeds limit"));
                    }
                    out.push(b'[');
                    stack.push(JsonWork::ArrayNext {
                        arr,
                        index: 0,
                        len,
                        depth: depth + 1,
                    });
                } else if is_map_checked(&val)? {
                    let map = val.unchecked_ref::<Map>();
                    push_json_entries(map_entries_checked(map)?, depth, &mut out, &mut stack)?;
                } else if val.is_object() {
                    let obj = val.unchecked_ref::<Object>();
                    if has_own_symbols(obj)? {
                        return Err(JsValue::from_str(
                            "Object keys must be strings; symbol properties are not supported",
                        ));
                    }
                    push_json_entries(object_entries_checked(obj)?, depth, &mut out, &mut stack)?;
                } else {
                    return Err(JsValue::from_str("Unsupported value type in JsonSchema"));
                }
            }
        }
    }
    String::from_utf8(out).map_err(|_| JsValue::from_str("Invalid UTF-8 in JsonSchema"))
}

/// Convert a JavaScript JsonSchema (or string) to Loro's internal JsonSchema
pub(crate) fn js_json_schema_to_loro_json_schema(
    json: JsJsonSchemaOrString,
) -> JsResult<JsonSchema> {
    let js_value: JsValue = json.into();

    if js_value.is_string() {
        let json_str = js_value
            .as_string()
            .ok_or_else(|| JsValue::from_str("JsonSchema must be a string"))?;
        JsonSchema::try_from(json_str.as_str())
            .map_err(|e| JsValue::from_str(&format!("Invalid JSON format: {e}")))
    } else {
        if js_value.is_object() && !js_value.is_null() {
            let changes = Reflect::get(&js_value, &JsValue::from_str("changes"))?;
            if is_array_checked(&changes)? {
                let arr = changes.unchecked_ref::<Array>();
                if js_array_len(arr)? > 0 {
                    let first = js_array_get(arr, 0)?;
                    if !first.is_object() || first.is_null() || is_array_checked(&first)? {
                        return Err(JsValue::from_str("Invalid change in JsonSchema"));
                    }
                }
            }
        }
        let json_str = js_value_to_json_string(&js_value)?;
        // `js_value_to_json_string` has already enforced `MAX_JS_JSON_DEPTH`
        // iteratively, so disabling `serde_json`'s 128-level limit here is safe
        // and lets `JsonSchema` / `LoroValue` apply its own 128-level nesting
        // limit (matching the previous `serde_wasm_bindgen` path).
        let mut de = serde_json::Deserializer::from_str(&json_str);
        de.disable_recursion_limit();
        let schema = <JsonSchema as serde::Deserialize>::deserialize(&mut de)
            .map_err(|e| JsValue::from_str(&format!("Failed to parse JsonSchema: {e}")))?;
        de.end()
            .map_err(|e| JsValue::from_str(&format!("Failed to parse JsonSchema: {e}")))?;
        Ok(schema)
    }
}

fn id_slice_to_js_strings<'a>(ids: impl Iterator<Item = &'a ID>) -> Array {
    let arr = Array::new();
    for id in ids {
        arr.push(&JsValue::from_str(&id.to_string()));
    }
    arr
}

fn json_values_to_js_array(vals: &[LoroValue], missing_as_null: bool) -> JsResult<Array> {
    let arr = Array::new_with_length(vals.len() as u32);
    for (i, v) in vals.iter().enumerate() {
        arr.set(
            i as u32,
            loro_value_to_serde_js(v, true, true, false, missing_as_null)?,
        );
    }
    Ok(arr)
}

fn json_list_insert_to_js(
    pos: u32,
    value: &[LoroValue],
    missing_as_null: bool,
) -> JsResult<Object> {
    Ok(js_obj! {
        "type" => "insert",
        "pos" => pos,
        "value" => json_values_to_js_array(value, missing_as_null)?,
    })
}

fn json_delete_to_js(pos: i32, len: i32, start_id: ID) -> JsResult<Object> {
    Ok(js_obj! {
        "type" => "delete",
        "pos" => pos,
        "len" => len,
        "start_id" => start_id.to_string(),
    })
}

fn json_tree_move_to_js(
    ty: &str,
    target: TreeID,
    parent: Option<TreeID>,
    fractional_index: String,
    missing_js: &JsValue,
) -> JsResult<Object> {
    Ok(js_obj! {
        "type" => ty,
        "target" => target.to_string(),
        "parent" => parent.map_or_else(|| missing_js.clone(), |p| JsValue::from_str(&p.to_string())),
        "fractional_index" => fractional_index,
    })
}

fn json_op_content_to_js(content: &JsonOpContent, missing_as_null: bool) -> JsResult<JsValue> {
    let missing_js = if missing_as_null {
        JsValue::NULL
    } else {
        JsValue::UNDEFINED
    };
    let obj = match content {
        JsonOpContent::List(list_op) => match list_op {
            JsonListOp::Insert { pos, value } => {
                json_list_insert_to_js(*pos, value, missing_as_null)?
            }
            JsonListOp::Delete { pos, len, start_id } => json_delete_to_js(*pos, *len, *start_id)?,
        },
        JsonOpContent::MovableList(ml_op) => match ml_op {
            JsonMovableListOp::Insert { pos, value } => {
                json_list_insert_to_js(*pos, value, missing_as_null)?
            }
            JsonMovableListOp::Delete { pos, len, start_id } => {
                json_delete_to_js(*pos, *len, *start_id)?
            }
            JsonMovableListOp::Move { from, to, elem_id } => js_obj! {
                "type" => "move",
                "from" => *from,
                "to" => *to,
                "elem_id" => elem_id.to_string(),
            },
            JsonMovableListOp::Set { elem_id, value } => js_obj! {
                "type" => "set",
                "elem_id" => elem_id.to_string(),
                "value" => loro_value_to_serde_js(value, true, true, false, missing_as_null)?,
            },
        },
        JsonOpContent::Map(map_op) => match map_op {
            JsonMapOp::Insert { key, value } => js_obj! {
                "type" => "insert",
                "key" => key.as_str(),
                "value" => loro_value_to_serde_js(value, true, true, false, missing_as_null)?,
            },
            JsonMapOp::Delete { key } => js_obj! {
                "type" => "delete",
                "key" => key.as_str(),
            },
        },
        JsonOpContent::Text(text_op) => match text_op {
            JsonTextOp::Insert { pos, text } => js_obj! {
                "type" => "insert",
                "pos" => *pos,
                "text" => text.as_str(),
            },
            JsonTextOp::Delete { pos, len, start_id } => json_delete_to_js(*pos, *len, *start_id)?,
            JsonTextOp::Mark {
                start,
                end,
                style_key,
                style_value,
                info,
            } => js_obj! {
                "type" => "mark",
                "start" => *start,
                "end" => *end,
                "style_key" => style_key.as_str(),
                "style_value" => loro_value_to_serde_js(style_value, true, true, false, missing_as_null)?,
                "info" => *info as f64,
            },
            JsonTextOp::MarkEnd => js_obj! {
                "type" => "mark_end",
            },
        },
        JsonOpContent::Tree(tree_op) => match tree_op {
            JsonTreeOp::Create {
                target,
                parent,
                fractional_index,
            } => json_tree_move_to_js(
                "create",
                *target,
                *parent,
                fractional_index.to_string(),
                &missing_js,
            )?,
            JsonTreeOp::Move {
                target,
                parent,
                fractional_index,
            } => json_tree_move_to_js(
                "move",
                *target,
                *parent,
                fractional_index.to_string(),
                &missing_js,
            )?,
            JsonTreeOp::Delete { target } => js_obj! {
                "type" => "delete",
                "target" => target.to_string(),
            },
        },
        JsonOpContent::Future(wrapper) => {
            let obj = Object::new();
            let (ty, owned) = match &wrapper.value {
                FutureOp::Counter(v) => ("counter", v),
                FutureOp::Unknown(v) => ("unknown", v),
            };
            crate::js_set(&obj, "type", &JsValue::from_str(ty))?;
            write_owned_value_fields(&obj, owned, true, false, missing_as_null)?;
            crate::js_set(&obj, "prop", &JsValue::from_f64(wrapper.prop as f64))?;
            obj
        }
    };
    Ok(obj.into())
}

fn json_op_to_js(op: &JsonOp, missing_as_null: bool) -> JsResult<JsValue> {
    Ok(js_obj! {
        "container" => op.container.to_string(),
        "content" => json_op_content_to_js(&op.content, missing_as_null)?,
        "counter" => op.counter,
    }
    .into())
}

pub(crate) fn json_changes_to_js(
    changes: &[JsonChange],
    missing_as_null: bool,
) -> JsResult<JsValue> {
    let arr = Array::new_with_length(changes.len() as u32);
    for (i, ch) in changes.iter().enumerate() {
        let deps = id_slice_to_js_strings(ch.deps.iter());
        let ops = Array::new_with_length(ch.ops.len() as u32);
        for (j, op) in ch.ops.iter().enumerate() {
            ops.set(j as u32, json_op_to_js(op, missing_as_null)?);
        }
        let msg = match &ch.msg {
            Some(m) => JsValue::from_str(m),
            None if missing_as_null => JsValue::NULL,
            None => JsValue::UNDEFINED,
        };
        let obj = js_obj! {
            "id" => ch.id.to_string(),
            "timestamp" => i64_to_safe_js_number(ch.timestamp)?,
            "deps" => deps,
            "lamport" => ch.lamport,
            "msg" => msg,
            "ops" => ops,
        };
        arr.set(i as u32, obj.into());
    }
    Ok(arr.into())
}

/// Convert Loro's internal JsonSchema to JavaScript JsonSchema
pub(crate) fn loro_json_schema_to_js_json_schema(
    json_schema: JsonSchema,
) -> JsResult<JsJsonSchema> {
    let start_version = Object::new();
    let mut start_ids: Vec<ID> = json_schema.start_version.iter().collect();
    loro_common::compact_sort::sort(&mut start_ids);
    for id in start_ids {
        crate::js_set(
            &start_version,
            &id.peer.to_string(),
            &JsValue::from_f64(id.counter as f64),
        )?;
    }

    let peers = match &json_schema.peers {
        Some(peers) => {
            let arr = Array::new_with_length(peers.len() as u32);
            for (i, p) in peers.iter().enumerate() {
                arr.set(i as u32, JsValue::from_str(&p.to_string()));
            }
            arr.into()
        }
        None => JsValue::NULL,
    };

    let changes = json_changes_to_js(&json_schema.changes, true)?;
    Ok(JsValue::from(js_obj! {
        "schema_version" => json_schema.schema_version as f64,
        "start_version" => start_version,
        "peers" => peers,
        "changes" => changes,
    })
    .into())
}

fn js_to_usize(val: &JsValue, field: &str) -> JsResult<usize> {
    let Some(n) = val.as_f64() else {
        return Err(JsValue::from_str(&format!(
            "Invalid `{field}`: expected non-negative integer"
        )));
    };
    if !is_non_neg_int(n, usize::MAX as f64) {
        return Err(JsValue::from_str(&format!(
            "Invalid `{field}`: expected non-negative integer"
        )));
    }
    Ok(n as usize)
}

fn js_to_range_usize(obj: &JsValue, field: &str) -> JsResult<usize> {
    let key = JsValue::from_str(field);
    let val = Reflect::get(obj, &key)?;
    if val.is_undefined() {
        if Reflect::has(obj, &key)? {
            return Err(JsValue::from_str(&format!(
                "invalid type: unit value for `{field}`, expected usize"
            )));
        }
        return Err(JsValue::from_str(&format!("missing field `{field}`")));
    }
    if val.is_bigint() {
        let s = val.unchecked_ref::<BigInt>().to_string(10)?;
        let s = s
            .as_string()
            .ok_or_else(|| JsValue::from_str("Invalid BigInt"))?;
        return s.parse::<usize>().map_err(|_| {
            JsValue::from_str(&format!("Invalid `{field}`: expected non-negative integer"))
        });
    }
    js_to_usize(&val, field)
}

pub(crate) fn js_to_mark_range(val: JsValue) -> JsResult<MarkRange> {
    if !val.is_object() || val.is_null() || is_array_checked(&val)? {
        return Err(JsValue::from_str(
            "Invalid mark range: expected { start: number, end: number }",
        ));
    }
    let start = js_to_range_usize(&val, "start")?;
    let end = js_to_range_usize(&val, "end")?;
    Ok(MarkRange { start, end })
}

fn js_to_delta_attributes(val: &JsValue) -> JsResult<Option<FxHashMap<String, LoroValue>>> {
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    if !val.is_object() || is_array_checked(val)? || is_uint8_array_checked(val)? {
        return Err(JsValue::from_str(
            "Invalid TextDelta attributes: expected an object",
        ));
    }
    match js_value_to_loro_value(val)? {
        LoroValue::Map(map) => Ok(Some(map.unwrap())),
        _ => Err(JsValue::from_str(
            "Invalid TextDelta attributes: expected an object",
        )),
    }
}

pub(crate) fn js_to_text_delta(val: JsValue) -> JsResult<Vec<TextDelta>> {
    let arr = expect_js_array(&val, "Expected an array of TextDelta")?;
    let len = js_array_len(arr)?;
    let mut out = Vec::with_capacity((len as usize).min(1024));
    let retain_key = JsValue::from_str("retain");
    let insert_key = JsValue::from_str("insert");
    let delete_key = JsValue::from_str("delete");
    let attrs_key = JsValue::from_str("attributes");
    for i in 0..len {
        let item = js_array_get(arr, i)?;
        if !item.is_object() || item.is_null() || is_array_checked(&item)? {
            return Err(JsValue::from_str("Expected an object in TextDelta"));
        }
        let retain = Reflect::get(&item, &retain_key)?;
        if !retain.is_undefined() {
            let retain = js_to_usize(&retain, "retain")?;
            let attributes = js_to_delta_attributes(&Reflect::get(&item, &attrs_key)?)?;
            out.push(TextDelta::Retain { retain, attributes });
            continue;
        }
        let insert = Reflect::get(&item, &insert_key)?;
        if !insert.is_undefined() {
            let insert = insert
                .as_string()
                .ok_or_else(|| JsValue::from_str("Invalid `insert`: expected string"))?;
            let attributes = js_to_delta_attributes(&Reflect::get(&item, &attrs_key)?)?;
            out.push(TextDelta::Insert { insert, attributes });
            continue;
        }
        let delete = Reflect::get(&item, &delete_key)?;
        if !delete.is_undefined() {
            let delete = js_to_usize(&delete, "delete")?;
            out.push(TextDelta::Delete { delete });
            continue;
        }
        return Err(JsValue::from_str(
            "Invalid TextDelta item: expected insert, retain, or delete",
        ));
    }
    Ok(out)
}

fn container_type_serde_to_js(ty: ContainerType) -> JsResult<JsValue> {
    Ok(match ty {
        ContainerType::Unknown(k) => js_obj! { "Unknown" => k as f64 }.into(),
        other => JsValue::from_str(crate::container_type_to_str(other)),
    })
}

fn container_id_serde_to_js(cid: &ContainerID) -> JsResult<JsValue> {
    Ok(match cid {
        ContainerID::Root {
            name,
            container_type,
        } => {
            let inner = js_obj! {
                "name" => name.as_str(),
                "container_type" => container_type_serde_to_js(*container_type)?,
            };
            js_obj! { "Root" => inner }.into()
        }
        ContainerID::Normal {
            peer,
            counter,
            container_type,
        } => {
            let inner = js_obj! {
                "peer" => JsValue::from(BigInt::from(*peer)),
                "counter" => *counter,
                "container_type" => container_type_serde_to_js(*container_type)?,
            };
            js_obj! { "Normal" => inner }.into()
        }
    })
}

fn peer_counter_serde_to_js(peer: u64, counter: Counter) -> JsResult<JsValue> {
    Ok(js_obj! {
        "peer" => JsValue::from(BigInt::from(peer)),
        "counter" => counter,
    }
    .into())
}

fn id_serde_to_js(id: ID) -> JsResult<JsValue> {
    peer_counter_serde_to_js(id.peer, id.counter)
}

fn tree_id_serde_to_js(id: TreeID) -> JsResult<JsValue> {
    peer_counter_serde_to_js(id.peer, id.counter)
}

fn idlp_serde_to_js(id: IdLp) -> JsResult<JsValue> {
    Ok(js_obj! {
        "lamport" => id.lamport,
        "peer" => JsValue::from(BigInt::from(id.peer)),
    }
    .into())
}

fn bytes_seq_to_js(bytes: &[u8]) -> JsValue {
    let arr = Array::new_with_length(bytes.len() as u32);
    for (i, &b) in bytes.iter().enumerate() {
        arr.set(i as u32, JsValue::from_f64(b as f64));
    }
    arr.into()
}

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

fn i64_to_safe_js_number(v: i64) -> JsResult<JsValue> {
    if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&v) {
        Ok(JsValue::from_f64(v as f64))
    } else {
        Err(JsValue::from_str(&format!(
            "{v} can't be represented as a JavaScript number"
        )))
    }
}

#[inline]
fn usize_to_js(v: usize, bigints: bool) -> JsValue {
    if bigints {
        JsValue::from(BigInt::from(v as u64))
    } else {
        JsValue::from_f64(v as f64)
    }
}

/// Serialize `LoroValue` to JS matching `serde_wasm_bindgen` options.
fn loro_value_to_serde_js(
    root: &LoroValue,
    json_schema_binary: bool,
    maps_as_objects: bool,
    bigints: bool,
    missing_as_null: bool,
) -> JsResult<JsValue> {
    enum Parent {
        Array(Array, u32),
        Map(Map, String),
        Object(Object, String),
    }
    let mut stack: Vec<(&LoroValue, Option<Parent>)> = vec![(root, None)];
    let mut result = JsValue::UNDEFINED;
    while let Some((val, parent)) = stack.pop() {
        let js = match val {
            LoroValue::Null => {
                if missing_as_null {
                    JsValue::NULL
                } else {
                    JsValue::UNDEFINED
                }
            }
            LoroValue::Bool(b) => JsValue::from_bool(*b),
            LoroValue::Double(d) => JsValue::from_f64(*d),
            LoroValue::I64(i) => {
                if bigints {
                    JsValue::from(BigInt::from(*i))
                } else {
                    i64_to_safe_js_number(*i)?
                }
            }
            LoroValue::String(s) => JsValue::from_str(s),
            LoroValue::Binary(b) => {
                if json_schema_binary {
                    JsValue::from_str(&encode_loro_binary_string(b))
                } else {
                    bytes_seq_to_js(b)
                }
            }
            LoroValue::Container(id) => JsValue::from_str(&format!("🦜:{id}")),
            LoroValue::List(list) => {
                let arr = Array::new_with_length(list.len() as u32);
                for (i, child) in list.iter().enumerate().rev() {
                    stack.push((child, Some(Parent::Array(arr.clone(), i as u32))));
                }
                arr.into()
            }
            LoroValue::Map(map) => {
                let start = stack.len();
                let out: JsValue = if maps_as_objects {
                    let obj = Object::new();
                    for (k, child) in map.iter() {
                        stack.push((child, Some(Parent::Object(obj.clone(), k.clone()))));
                    }
                    obj.into()
                } else {
                    let js_map = Map::new();
                    for (k, child) in map.iter() {
                        stack.push((child, Some(Parent::Map(js_map.clone(), k.clone()))));
                    }
                    js_map.into()
                };
                stack[start..].reverse();
                out
            }
        };
        match parent {
            Some(Parent::Array(arr, i)) => arr.set(i, js),
            Some(Parent::Map(map, k)) => {
                map.set(&JsValue::from_str(&k), &js);
            }
            Some(Parent::Object(obj, k)) => {
                crate::container_tree::stateSet(&obj.into(), &JsValue::from_str(&k), &js)?;
            }
            None => result = js,
        }
    }
    Ok(result)
}

fn loro_value_serde_to_js(root: &LoroValue) -> JsResult<JsValue> {
    loro_value_to_serde_js(root, false, false, true, false)
}

fn write_owned_value_fields(
    obj: &Object,
    value: &OwnedValue,
    maps_as_objects: bool,
    bigints: bool,
    missing_as_null: bool,
) -> JsResult<()> {
    let (tag, payload): (&str, Option<JsValue>) = match value {
        OwnedValue::Null => ("null", None),
        OwnedValue::True => ("true", None),
        OwnedValue::False => ("false", None),
        OwnedValue::DeleteOnce => ("delete_once", None),
        OwnedValue::DeleteSeq => ("delete_seq", None),
        OwnedValue::I64(v) => (
            "i64",
            Some(if bigints {
                JsValue::from(BigInt::from(*v))
            } else {
                i64_to_safe_js_number(*v)?
            }),
        ),
        OwnedValue::F64(v) => ("f64", Some(JsValue::from_f64(*v))),
        OwnedValue::Str(s) => ("str", Some(JsValue::from_str(s))),
        OwnedValue::Binary(b) => ("binary", Some(bytes_seq_to_js(b))),
        OwnedValue::ContainerIdx(idx) => ("container_idx", Some(usize_to_js(*idx, bigints))),
        OwnedValue::DeltaInt(v) => ("delta_int", Some(JsValue::from_f64(*v as f64))),
        OwnedValue::LoroValue(v) => (
            "loro_value",
            Some(loro_value_to_serde_js(
                v,
                true,
                maps_as_objects,
                bigints,
                missing_as_null,
            )?),
        ),
        OwnedValue::MarkStart(m) => (
            "mark_start",
            Some(
                js_obj! {
                    "len" => m.len,
                    "key" => m.key.as_str(),
                    "value" => loro_value_to_serde_js(&m.value, true, maps_as_objects, bigints, missing_as_null)?,
                    "info" => m.info as f64,
                }
                .into(),
            ),
        ),
        OwnedValue::TreeMove(t) => (
            "tree_move",
            Some(
                js_obj! {
                    "target_idx" => usize_to_js(t.target_idx, bigints),
                    "is_parent_null" => t.is_parent_null,
                    "parent_idx" => usize_to_js(t.parent_idx, bigints),
                    "position" => usize_to_js(t.position, bigints),
                }
                .into(),
            ),
        ),
        OwnedValue::RawTreeMove(t) => (
            "raw_tree_move",
            Some(
                js_obj! {
                    "subject_peer_idx" => usize_to_js(t.subject_peer_idx, bigints),
                    "subject_cnt" => t.subject_cnt,
                    "is_parent_null" => t.is_parent_null,
                    "parent_peer_idx" => usize_to_js(t.parent_peer_idx, bigints),
                    "parent_cnt" => t.parent_cnt,
                    "position_idx" => usize_to_js(t.position_idx, bigints),
                }
                .into(),
            ),
        ),
        OwnedValue::ListMove {
            from,
            from_idx,
            lamport,
        } => (
            "list_move",
            Some(
                js_obj! {
                    "from" => usize_to_js(*from, bigints),
                    "from_idx" => usize_to_js(*from_idx, bigints),
                    "lamport" => usize_to_js(*lamport, bigints),
                }
                .into(),
            ),
        ),
        OwnedValue::ListSet {
            peer_idx,
            lamport,
            value,
        } => (
            "list_set",
            Some(
                js_obj! {
                    "peer_idx" => usize_to_js(*peer_idx, bigints),
                    "lamport" => *lamport,
                    "value" => loro_value_to_serde_js(value, true, maps_as_objects, bigints, missing_as_null)?,
                }
                .into(),
            ),
        ),
        OwnedValue::Future(OwnedFutureValue::Unknown { kind, data }) => (
            "Unknown",
            Some(
                js_obj! {
                    "kind" => *kind as f64,
                    "data" => bytes_seq_to_js(data),
                }
                .into(),
            ),
        ),
    };
    crate::js_set(obj, "value_type", &JsValue::from_str(tag))?;
    if let Some(payload) = payload {
        crate::js_set(obj, "value", &payload)?;
    }
    Ok(())
}

fn owned_value_serde_to_js(value: &OwnedValue) -> JsResult<JsValue> {
    let obj = Object::new();
    write_owned_value_fields(&obj, value, false, true, false)?;
    Ok(obj.into())
}

pub(crate) fn remote_op_to_js(op: &RemoteOp<'_>) -> JsResult<JsValue> {
    let content: JsValue = match &op.content {
        RawOpContent::Map(map) => {
            let val = match &map.value {
                Some(v) => loro_value_serde_to_js(v)?,
                None => JsValue::UNDEFINED,
            };
            js_obj! {
                "Map" => js_obj! {
                    "key" => map.key.as_str(),
                    "value" => val,
                }
            }
            .into()
        }
        RawOpContent::List(list_op) => {
            let inner: JsValue = match list_op {
                ListOp::Insert { slice, pos } => {
                    let slice_js: JsValue = match slice {
                        ListSlice::RawData(vals) => {
                            let arr = Array::new_with_length(vals.len() as u32);
                            for (i, v) in vals.iter().enumerate() {
                                arr.set(i as u32, loro_value_serde_to_js(v)?);
                            }
                            js_obj! { "RawData" => arr }.into()
                        }
                        ListSlice::RawStr { str, unicode_len } => js_obj! {
                            "RawStr" => js_obj! {
                                "str" => str.as_ref(),
                                "unicode_len" => JsValue::from(BigInt::from(*unicode_len as u64)),
                            }
                        }
                        .into(),
                    };
                    js_obj! {
                        "Insert" => js_obj! {
                            "slice" => slice_js,
                            "pos" => JsValue::from(BigInt::from(*pos as u64)),
                        }
                    }
                    .into()
                }
                ListOp::Delete(del) => js_obj! {
                    "Delete" => js_obj! {
                        "id_start" => id_serde_to_js(del.id_start)?,
                        "span" => js_obj! {
                            "pos" => JsValue::from(BigInt::from(del.span.pos as i64)),
                            "signed_len" => JsValue::from(BigInt::from(del.span.signed_len as i64)),
                        },
                    }
                }
                .into(),
                ListOp::Move { from, to, elem_id } => js_obj! {
                    "Move" => js_obj! {
                        "from" => *from,
                        "to" => *to,
                        "elem_id" => idlp_serde_to_js(*elem_id)?,
                    }
                }
                .into(),
                ListOp::Set { elem_id, value } => js_obj! {
                    "Set" => js_obj! {
                        "elem_id" => idlp_serde_to_js(*elem_id)?,
                        "value" => loro_value_serde_to_js(value)?,
                    }
                }
                .into(),
                ListOp::StyleStart {
                    start,
                    end,
                    key,
                    info,
                    value,
                } => js_obj! {
                    "StyleStart" => js_obj! {
                        "start" => *start,
                        "end" => *end,
                        "key" => key.as_str(),
                        "info" => js_obj! { "data" => info.to_byte() as f64 },
                        "value" => loro_value_serde_to_js(value)?,
                    }
                }
                .into(),
                ListOp::StyleEnd => JsValue::from_str("StyleEnd"),
            };
            js_obj! { "List" => inner }.into()
        }
        RawOpContent::Tree(tree_op) => {
            let tree_move_body =
                |target: TreeID, parent: Option<TreeID>, position: &[u8]| -> JsResult<JsValue> {
                    Ok(js_obj! {
                        "target" => tree_id_serde_to_js(target)?,
                        "parent" => match parent {
                            Some(p) => tree_id_serde_to_js(p)?,
                            None => JsValue::UNDEFINED,
                        },
                        "position" => bytes_seq_to_js(position),
                    }
                    .into())
                };
            let inner: JsValue = match tree_op.as_ref() {
                TreeOp::Create {
                    target,
                    parent,
                    position,
                } => js_obj! { "Create" => tree_move_body(*target, *parent, position.as_bytes())? }
                    .into(),
                TreeOp::Move {
                    target,
                    parent,
                    position,
                } => js_obj! { "Move" => tree_move_body(*target, *parent, position.as_bytes())? }
                    .into(),
                TreeOp::Delete { target } => js_obj! {
                    "Delete" => js_obj! {
                        "target" => tree_id_serde_to_js(*target)?,
                    }
                }
                .into(),
            };
            js_obj! { "Tree" => inner }.into()
        }
        RawOpContent::Counter(v) => js_obj! { "Counter" => *v }.into(),
        RawOpContent::Unknown { prop, value } => js_obj! {
            "Unknown" => js_obj! {
                "prop" => *prop,
                "value" => owned_value_serde_to_js(value)?,
            }
        }
        .into(),
    };
    Ok(js_obj! {
        "counter" => op.counter,
        "container" => container_id_serde_to_js(&op.container)?,
        "content" => content,
    }
    .into())
}

pub(crate) fn text_delta_to_js_value(delta: Vec<TextDelta>) -> Result<JsValue, JsValue> {
    let arr = Array::new();
    let mut iter = delta.into_iter();
    let mut current = iter.next();

    while let Some(mut item) = current {
        let mut next_item = iter.next();

        // Try to merge with next items
        while let Some(next) = next_item.take() {
            match (&mut item, next) {
                (
                    TextDelta::Insert {
                        insert: i1,
                        attributes: a1,
                    },
                    TextDelta::Insert {
                        insert: i2,
                        attributes: a2,
                    },
                ) if a1 == &a2 => {
                    i1.push_str(&i2);
                    next_item = iter.next();
                }
                (
                    TextDelta::Retain {
                        retain: r1,
                        attributes: a1,
                    },
                    TextDelta::Retain {
                        retain: r2,
                        attributes: a2,
                    },
                ) if a1 == &a2 => {
                    *r1 += r2;
                    next_item = iter.next();
                }
                (TextDelta::Delete { delete: d1 }, TextDelta::Delete { delete: d2 }) => {
                    *d1 += d2;
                    next_item = iter.next();
                }
                (_, next) => {
                    next_item = Some(next);
                    break;
                }
            }
        }

        // Convert merged item to JS
        let obj = match item {
            TextDelta::Insert { insert, attributes } => {
                let obj = js_obj! { "insert" => insert };
                if let Some(attributes) = attributes {
                    set_style_attributes(&obj, attributes)?;
                }
                obj
            }
            TextDelta::Retain { retain, attributes } => {
                let obj = js_obj! { "retain" => retain };
                if let Some(attributes) = attributes {
                    set_style_attributes(&obj, attributes)?;
                }
                obj
            }
            TextDelta::Delete { delete } => js_obj! { "delete" => delete },
        };
        arr.push(&obj);

        current = next_item;
    }
    Ok(arr.into())
}

fn set_style_attributes(
    obj: &Object,
    attributes: FxHashMap<String, LoroValue>,
) -> Result<(), JsValue> {
    if !attributes.is_empty() {
        let attrs = Object::new();
        let mut is_empty = true;
        for (k, v) in attributes {
            if v.is_null() {
                // We should ignore attribute with null value, since it should be treated as deleted
                continue;
            }

            is_empty = false;
            js_set(&attrs, &k, &convert(v)?)?;
        }

        if !is_empty {
            js_set(obj, "attributes", &attrs.into())?;
        }
    }
    Ok(())
}

#[cfg(all(test, miri))]
mod miri_tests {
    use super::{validate_wbg_ptr_alignment, LoroText};

    #[test]
    fn checked_ref_from_abi_rejects_invalid_wasm_bindgen_pointer() {
        assert!(validate_wbg_ptr_alignment::<LoroText>(1).is_err());
    }
}
