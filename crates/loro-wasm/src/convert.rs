use js_sys::{Array, Map, Object, Reflect, Uint8Array};
use loro_common::{ContainerID, IdLp, LoroListValue, LoroMapValue, LoroValue};
use loro_delta::{
    array_vec,
    delta_trait::{DeltaAttr, DeltaValue},
    DeltaRope, DeltaRopeBuilder,
};
use loro_internal::delta::{ResolvedMapDelta, ResolvedMapValue};
use loro_internal::encoding::{
    ImportBatchDetail, ImportBlobMetadata, ImportBlobOutcome, ImportStatus,
};
use loro_internal::event::{Diff, ListDeltaMeta, ListDiff, TextDiff, TextMeta};
use loro_internal::handler::{Handler, TextDelta, ValueOrHandler};
use loro_internal::json::JsonSchema;
use loro_internal::version::VersionRange;
use loro_internal::StringSlice;
use loro_internal::{Counter, CounterSpan, FxHashMap, IdSpan, ListDiffItem};
use serde::Serialize;
use wasm_bindgen::{prelude::wasm_bindgen, JsCast, JsValue};

use crate::{
    frontiers_to_ids, js_set, Container, Cursor, JsContainer, JsIdSpan, JsImportBlobMetadata,
    JsJsonSchema, JsJsonSchemaOrString, JsResult, LoroCounter, LoroList, LoroMap, LoroMovableList,
    LoroText, LoroTree, VersionVector,
};
use wasm_bindgen::__rt::{IntoJsResult, RcRef, WasmRefCell};
use wasm_bindgen::convert::RefFromWasmAbi;

fn js_wbg_ptr(js: &JsValue) -> JsResult<u32> {
    let Ok(ptr) = Reflect::get(js, &JsValue::from_str("__wbg_ptr")) else {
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
    let kind_method = Reflect::get(js, &JsValue::from_str("kind"));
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
    let peer = Reflect::get(&value, &JsValue::from_str("peer"))?
        .as_string()
        .ok_or_else(|| JsValue::from_str("peer must be a string"))?
        .parse::<u64>()
        .map_err(|_| JsValue::from_str("peer must be a number"))?;
    let counter = Reflect::get(&value, &JsValue::from_str("counter"))?
        .as_f64()
        .ok_or_else(|| JsValue::from_str("counter must be a number"))? as Counter;
    let length = Reflect::get(&value, &JsValue::from_str("length"))?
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
        Diff::Counter(v) => js_obj! {
            "type" => "counter",
            "increment" => *v,
        },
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
    let diff_type = Reflect::get(&obj, &"type".into())?
        .as_string()
        .ok_or("type must be string")?;

    match diff_type.as_str() {
        "text" => Ok(Diff::Text(js_value_to_text_diff(&Reflect::get(
            &obj,
            &"diff".into(),
        )?)?)),
        "map" => Ok(Diff::Map(js_to_map_delta(&Reflect::get(
            &obj,
            &"updated".into(),
        )?)?)),
        "counter" => Ok(Diff::Counter(
            Reflect::get(&obj, &"increment".into())?
                .as_f64()
                .ok_or("increment must be number")?,
        )),
        "tree" => Ok(Diff::Tree(
            (&Reflect::get(&obj, &"diff".into())?).try_into()?,
        )),
        "list" => Ok(Diff::List(js_value_to_list_diff(&Reflect::get(
            &obj,
            &"diff".into(),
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

impl From<ImportBlobMetadata> for JsImportBlobMetadata {
    fn from(meta: ImportBlobMetadata) -> Self {
        match import_blob_metadata_to_js(meta) {
            Ok(value) => value,
            Err(err) => wasm_bindgen::throw_val(err),
        }
    }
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
                $(Handler::$variant(h) => $wrapper { handler: h }.into(),)*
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
export function singlePeerImportStatus(peer, start, end) {
    const success = new ImportStatusMap();
    setImportStatus(success, peer, { start, end });
    return { success, pending: null };
}
")]
extern "C" {
    #[wasm_bindgen(js_name = singlePeerImportStatus)]
    fn single_peer_import_status(peer: &str, start: Counter, end: Counter) -> JsValue;
}

pub(crate) fn import_status_to_js_value(status: ImportStatus) -> JsResult<JsValue> {
    if status.pending.is_none() {
        let mut successes = status.success.iter();
        if let (Some((peer, &(start, end))), None) = (successes.next(), successes.next()) {
            let mut digits = [0; 20];
            let mut value = *peer;
            let mut offset = digits.len();
            loop {
                offset -= 1;
                digits[offset] = b'0' + (value % 10) as u8;
                value /= 10;
                if value == 0 {
                    break;
                }
            }
            let peer = std::str::from_utf8(&digits[offset..])
                .map_err(|err| JsValue::from_str(&err.to_string()))?;
            return Ok(single_peer_import_status(peer, start, end));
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
    for (k, v) in v.iter() {
        Map::set(
            &map,
            &JsValue::from_str(&k.to_string()),
            &JsValue::from(CounterSpan {
                start: v.0,
                end: v.1,
            }),
        );
    }
    map.into()
}

fn parse_delta_array<V: DeltaValue, A: DeltaAttr>(
    js: &JsValue,
    mut on_retain: impl FnMut(&Object) -> JsResult<A>,
    mut on_insert: impl FnMut(&Object) -> JsResult<(V, A)>,
) -> JsResult<DeltaRope<V, A>> {
    let arr = js
        .dyn_ref::<Array>()
        .ok_or_else(|| JsValue::from_str("Expected an array"))?;
    let mut builder = DeltaRopeBuilder::new();

    for i in 0..arr.length() {
        let item = arr.get(i);
        let obj = item
            .dyn_ref::<Object>()
            .ok_or_else(|| JsValue::from_str("Expected an object"))?;

        if let Some(retain) = Reflect::get(obj, &JsValue::from_str("retain"))?.as_f64() {
            builder = builder.retain(retain as usize, on_retain(obj)?);
        } else if let Some(delete) = Reflect::get(obj, &JsValue::from_str("delete"))?.as_f64() {
            builder = builder.delete(delete as usize);
        } else {
            let (value, attr) = on_insert(obj)?;
            builder = builder.insert(value, attr);
        }
    }

    Ok(builder.build())
}

fn read_text_meta(obj: &Object) -> JsResult<TextMeta> {
    let js_meta = Reflect::get(obj, &JsValue::from_str("attributes"))?;
    Ok(TextMeta::try_from(&js_meta).unwrap_or_default())
}

pub(crate) fn js_value_to_text_diff(js: &JsValue) -> Result<TextDiff, JsValue> {
    parse_delta_array(js, read_text_meta, |obj| {
        let insert = Reflect::get(obj, &JsValue::from_str("insert"))?
            .as_string()
            .ok_or_else(|| JsValue::from_str("Invalid delta item"))?;
        Ok((StringSlice::from(insert), read_text_meta(obj)?))
    })
}

fn js_value_to_value_or_handler(value: &JsValue) -> JsResult<ValueOrHandler> {
    if value.is_object() && !value.is_null() {
        if let Ok(kind) = Reflect::get(value, &JsValue::from_str("kind")) {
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
    let mut delta = ResolvedMapDelta::new();

    let entries = Object::entries(obj);
    for i in 0..entries.length() {
        let entry = entries.get(i);
        let entry_arr = entry
            .dyn_into::<Array>()
            .map_err(|_| JsValue::from_str("Invalid map delta entry"))?;
        let key = entry_arr
            .get(0)
            .as_string()
            .ok_or_else(|| JsValue::from_str("Map delta keys must be strings"))?;
        let value = entry_arr.get(1);

        if value.is_undefined() {
            delta = delta.with_entry(key.into(), ResolvedMapValue::new_unset());
            continue;
        }

        let resolved = js_value_to_value_or_handler(&value)?;
        delta = delta.with_entry(
            key.into(),
            ResolvedMapValue {
                idlp: IdLp::new(0, 0),
                value: Some(resolved),
            },
        );
    }

    Ok(delta)
}

pub(crate) fn js_value_to_list_diff(js: &JsValue) -> Result<ListDiff, JsValue> {
    parse_delta_array(
        js,
        |_| Ok(ListDeltaMeta::default()),
        |obj| {
            let Ok(insert) = Reflect::get(obj, &JsValue::from_str("insert")) else {
                return Err(JsValue::from_str("Invalid delta item"));
            };
            let insert_arr = insert
                .dyn_ref::<Array>()
                .ok_or_else(|| JsValue::from_str("insert must be an array"))?;
            let mut values = array_vec::ArrayVec::<ValueOrHandler, 8>::new();
            for j in 0..insert_arr.length() {
                let value = js_value_to_value_or_handler(&insert_arr.get(j))?;
                values.push(value).map_err(|_| {
                    JsValue::from_str("Insert array exceeds maximum supported length")
                })?;
            }
            Ok((values, ListDeltaMeta::default()))
        },
    )
}

fn js_entries_to_loro_map(
    entries: Array,
    invalid_entry: &str,
    key_err: &str,
) -> JsResult<LoroValue> {
    let mut map = FxHashMap::default();
    for i in 0..entries.length() {
        let entry = entries
            .get(i)
            .dyn_into::<Array>()
            .map_err(|_| JsValue::from_str(invalid_entry))?;
        let key = entry
            .get(0)
            .as_string()
            .ok_or_else(|| JsValue::from_str(key_err))?;
        let value = entry.get(1);
        map.insert(key, js_value_to_loro_value(&value)?);
    }
    Ok(LoroValue::Map(LoroMapValue::from(map)))
}

pub(crate) fn js_value_to_loro_value(js: &JsValue) -> JsResult<LoroValue> {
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
        if let Some(cid) = ContainerID::try_from_loro_value_string(&s) {
            return Ok(LoroValue::Container(cid));
        } else {
            return Ok(LoroValue::String(s.into()));
        }
    } else if js.is_array() {
        let arr = Array::from(js);
        let mut vec = Vec::with_capacity(arr.length() as usize);
        for i in 0..arr.length() {
            vec.push(js_value_to_loro_value(&arr.get(i))?);
        }
        return Ok(LoroValue::List(LoroListValue::from(vec)));
    } else if js.is_object() {
        if js.is_instance_of::<Uint8Array>() {
            let typed_array = js.unchecked_ref::<Uint8Array>();
            return Ok(LoroValue::Binary(typed_array.to_vec().into()));
        }

        if let Some(map) = js.dyn_ref::<Map>() {
            return js_entries_to_loro_map(
                Array::from(&map.entries().into()),
                "Invalid map entry",
                "Map keys must be strings",
            );
        }

        let obj = Object::from(JsValue::from(js));
        if Object::get_own_property_symbols(&obj).length() > 0 {
            return Err(JsValue::from_str(
                "Object keys must be strings; symbol properties are not supported",
            ));
        }
        return js_entries_to_loro_map(
            Object::entries(&obj),
            "Invalid object entry",
            "Object keys must be strings",
        );
    }

    Err(JsValue::from_str("Unsupported value type"))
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
        serde_wasm_bindgen::from_value(js_value)
            .map_err(|e| JsValue::from_str(&format!("Failed to parse JsonSchema: {e}")))
    }
}

/// Convert Loro's internal JsonSchema to JavaScript JsonSchema
pub(crate) fn loro_json_schema_to_js_json_schema(
    json_schema: JsonSchema,
) -> JsResult<JsJsonSchema> {
    let s = serde_wasm_bindgen::Serializer::new()
        .serialize_maps_as_objects(true)
        .serialize_missing_as_null(true);
    let value = json_schema
        .serialize(&s)
        .map_err(std::convert::Into::<JsValue>::into)?;
    Ok(value.into())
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
