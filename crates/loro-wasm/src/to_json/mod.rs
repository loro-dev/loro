mod budget;
mod fast_json;
mod js_fallback;

use js_sys::{Array, Object};
use loro_internal::{
    loro_common::{ContainerID, LoroValue},
    HandlerTrait, LoroDoc as InnerLoroDoc,
};
use wasm_bindgen::JsValue;

use crate::JsResult;

/// Convert the document state directly into a JS JSON value without allocating an
/// intermediate whole-document deep `LoroValue` tree. Runs strictly iteratively
/// using a heap worklist so arbitrarily nested documents cannot overflow the stack.
///
/// Fast path: streams UTF-8 JSON into a single memory-budgeted buffer and parses it
/// in one `JSON.parse` boundary crossing. Falls back to the two-phase JS-object
/// builder whenever a `Binary` value, non-finite floating-point number, or
/// memory-budget cap is encountered.
pub(crate) fn doc_to_json_js_value(doc: &InnerLoroDoc) -> JsResult<JsValue> {
    doc.touch_access_tick();
    if let Some(json) = fast_json::try_doc_to_json_string(doc)? {
        return js_sys::JSON::parse(&json);
    }

    let snapshot = js_fallback::collect_doc_snapshot(doc)?;
    js_fallback::materialize_doc_snapshot(snapshot)
}

/// Convert an attached container directly into a JS JSON value using shared-key /
/// zero-copy `ColdPostcard` snapshots and memory-budget-capped JSON streaming,
/// preserving the exact `DocState::deep_value_of` key enumeration order for
/// independent container `toJSON()` entry points.
pub(crate) fn container_to_json_js_value(
    doc: &InnerLoroDoc,
    id: &ContainerID,
) -> JsResult<JsValue> {
    doc.touch_access_tick();
    if let Some(json) = fast_json::try_container_to_json_string(doc, id)? {
        return js_sys::JSON::parse(&json);
    }

    let snapshot = js_fallback::collect_container_snapshot(doc, id)?;
    js_fallback::materialize_container_snapshot(snapshot)
}

/// Convert any container handler (attached or detached) directly into a JS JSON value.
pub(crate) fn handler_to_json_js_value<H: HandlerTrait>(handler: &H) -> JsResult<JsValue> {
    if let Some(doc) = handler.doc() {
        container_to_json_js_value(&doc, &handler.id())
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
            return Ok(js_fallback::scalar_to_js_or_none(other).unwrap_or(JsValue::NULL));
        }
    }

    if let Some(json) = fast_json::try_plain_value_to_json_string(&value) {
        return js_sys::JSON::parse(&json);
    }
    js_fallback::materialize_plain_value(&value)
}
