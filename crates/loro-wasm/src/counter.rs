use loro_internal::{handler::counter::CounterHandler, HandlerTrait};
use wasm_bindgen::prelude::*;

use crate::{JsCounterStr, JsLoroTreeOrUndefined, JsResult};

/// The handler of a counter container.
#[derive(Clone)]
#[wasm_bindgen]
pub struct LoroCounter {
    pub(crate) handler: CounterHandler,
}

impl_wasm_container_common!(
    LoroCounter,
    handler = CounterHandler,
    kind = "Counter" => JsCounterStr,
    attached = JsLoroTreeOrUndefined,
    subscribe = emit_ts,
);

#[wasm_bindgen]
impl LoroCounter {
    /// Increment the counter by the given value.
    pub fn increment(&self, value: f64) -> JsResult<()> {
        self.handler.increment(value)?;
        Ok(())
    }

    /// Decrement the counter by the given value.
    pub fn decrement(&self, value: f64) -> JsResult<()> {
        self.handler.decrement(value)?;
        Ok(())
    }

    /// Get the value of the counter.
    #[wasm_bindgen(js_name = "value", getter)]
    pub fn get_value(&self) -> JsResult<f64> {
        self.handler
            .get_value()
            .into_double()
            .map_err(|_| JsValue::from_str("Counter value is not a number"))
    }

    /// Get the value of the counter.
    #[wasm_bindgen(js_name = "getShallowValue")]
    pub fn get_shallow_value(&self) -> JsResult<f64> {
        self.get_value()
    }

    pub fn toJSON(&self) -> JsResult<f64> {
        self.get_value()
    }
}
