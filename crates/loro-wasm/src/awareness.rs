#![allow(deprecated)]
use js_sys::{Array, Object, Reflect};
use loro_internal::awareness::{
    Awareness as InternalAwareness, EphemeralEventTrigger,
    EphemeralStore as InternalEphemeralStore, EphemeralStoreEvent,
};
use wasm_bindgen::prelude::*;

use crate::{
    js_peer_to_peer, observer, put_js_value_in_pending_queue, subscription_to_js_function_callback,
    JsIntoPeerID, JsResult, JsStrPeerID,
};

/// `Awareness` is a structure that tracks the ephemeral state of peers.
///
/// It can be used to synchronize cursor positions, selections, and the names of the peers.
///
/// The state of a specific peer is expected to be removed after a specified timeout. Use
/// `remove_outdated` to eliminate outdated states.
#[wasm_bindgen]
pub struct AwarenessWasm {
    inner: InternalAwareness,
}

wasm_ts_types! {
    /// Awareness states
    pub type JsAwarenessStates = "{[peer in PeerID]: unknown}";
    /// Awareness apply result
    pub type JsAwarenessApplyResult = "{ updated: PeerID[], added: PeerID[] }";
}

delegate_wasm!(AwarenessWasm {
    /// Encodes the state of all peers.
    fn encodeAll(&self) -> Vec<u8> => self.inner.encode_all();

    /// Get the PeerID of the local peer.
    fn peer(&self) -> JsStrPeerID => crate::peer_id_to_js(self.inner.peer());

    /// Get the number of peers.
    fn length(&self) -> i32 => self.inner.get_all_states().len() as i32;

    /// If the state is empty.
    fn isEmpty(&self) -> bool => self.inner.get_all_states().is_empty();

    /// Get all the peers
    fn peers(&self) -> Vec<JsStrPeerID> =>
        self.inner.get_all_states().keys().map(|id| crate::peer_id_to_js(*id)).collect();
});

#[wasm_bindgen]
impl AwarenessWasm {
    /// Creates a new `Awareness` instance.
    #[wasm_bindgen(constructor)]
    pub fn new(peer: JsIntoPeerID, timeout: f64) -> JsResult<AwarenessWasm> {
        let id = js_peer_to_peer(peer.into())?;
        Ok(AwarenessWasm {
            inner: InternalAwareness::new(id, timeout as i64),
        })
    }

    /// Encodes the state of the given peers.
    pub fn encode(&self, peers: Array) -> JsResult<Vec<u8>> {
        let peers_val: JsValue = peers.into();
        let arr = crate::convert::expect_js_array(&peers_val, "Expected an array of peers")?;
        let len = crate::convert::js_array_len(arr)?;
        let mut peer_vec = Vec::with_capacity((len as usize).min(1024));
        for i in 0..len {
            let peer = crate::convert::js_array_get(arr, i)?;
            peer_vec.push(js_peer_to_peer(peer)?);
        }
        Ok(self.inner.encode(&peer_vec))
    }

    /// Applies the encoded state of peers.
    pub fn apply(&mut self, encoded_peers_info: Vec<u8>) -> JsResult<JsAwarenessApplyResult> {
        let (updated, added) = self
            .inner
            .try_apply(&encoded_peers_info)
            .map_err(|e| JsValue::from_str(&e))?;
        let ans = js_obj! {
            "updated" => Array::from_iter(updated.into_iter().map(|id| JsValue::from(crate::peer_id_to_js(id)))),
            "added" => Array::from_iter(added.into_iter().map(|id| JsValue::from(crate::peer_id_to_js(id)))),
        };
        Ok(JsValue::from(ans).into())
    }

    /// Sets the state of the local peer.
    #[wasm_bindgen(skip_typescript)]
    pub fn setLocalState(&mut self, value: JsValue) {
        self.inner.set_local_state(value);
    }

    /// Get the state of all peers.
    #[wasm_bindgen(skip_typescript)]
    pub fn getAllStates(&self) -> JsResult<JsAwarenessStates> {
        let obj = Object::new();
        for (peer, state) in self.inner.get_all_states() {
            Reflect::set(
                &obj,
                &crate::peer_id_to_js(*peer),
                &state.state.clone().into(),
            )?;
        }
        Ok(JsValue::from(obj).into())
    }

    /// Get the state of a given peer.
    #[wasm_bindgen(skip_typescript)]
    pub fn getState(&self, peer: JsIntoPeerID) -> JsResult<JsValue> {
        let id = js_peer_to_peer(peer.into())?;
        Ok(self
            .inner
            .get_all_states()
            .get(&id)
            .map(|s| s.state.clone().into())
            .unwrap_or(JsValue::UNDEFINED))
    }

    /// Get the timestamp of the state of a given peer.
    pub fn getTimestamp(&self, peer: JsIntoPeerID) -> JsResult<Option<f64>> {
        let id = js_peer_to_peer(peer.into())?;
        Ok(self
            .inner
            .get_all_states()
            .get(&id)
            .map(|r| r.timestamp as f64))
    }

    /// Remove the states of outdated peers.
    pub fn removeOutdated(&mut self) -> Vec<JsStrPeerID> {
        self.inner
            .remove_outdated()
            .into_iter()
            .map(crate::peer_id_to_js)
            .collect()
    }
}

fn str_slice_to_js_array(items: &[String]) -> Array {
    items.iter().map(|s| JsValue::from_str(s)).collect()
}

#[wasm_bindgen]
pub struct EphemeralStoreWasm {
    inner: InternalEphemeralStore,
}

delegate_wasm!(EphemeralStoreWasm {
    /// Creates a new `EphemeralStore` instance.
    #[wasm_bindgen(constructor)]
    fn new(timeout: f64) -> EphemeralStoreWasm => EphemeralStoreWasm {
        inner: InternalEphemeralStore::new(timeout as i64),
    };

    fn set(&self, key: &str, value: JsValue) => self.inner.set(key, value);

    fn delete(&self, key: &str) => self.inner.delete(key);

    fn get(&self, key: &str) -> JsValue =>
        self.inner.get(key).map(Into::into).unwrap_or(JsValue::UNDEFINED);

    fn encode(&self, key: &str) -> Vec<u8> => self.inner.encode(key);

    fn encodeAll(&self) -> Vec<u8> => self.inner.encode_all();

    fn apply(&self, data: &[u8]) -> Result<(), JsValue> =>
        self.inner.apply(data).map_err(|e| JsValue::from_str(&e));

    fn removeOutdated(&self) => self.inner.remove_outdated();

    /// If the state is empty.
    fn isEmpty(&self) -> bool => self.inner.is_empty();

    /// Returns true if any entries exist internally, including deletion tombstones
    /// that still need periodic expiration cleanup.
    fn hasEntries(&self) -> bool => self.inner.has_entries();

    fn keys(&self) -> Vec<String> => self.inner.keys();
});

#[wasm_bindgen]
impl EphemeralStoreWasm {
    pub fn getAllStates(&self) -> JsResult<JsValue> {
        let obj = Object::new();
        for (key, value) in self.inner.get_all_states() {
            crate::js_set(&obj, &key, &value.into())?;
        }
        Ok(obj.into())
    }

    #[wasm_bindgen(skip_typescript)]
    pub fn subscribeLocalUpdates(&self, f: js_sys::Function) -> JsValue {
        let observer = observer::Observer::new(f);
        let sub = self.inner.subscribe_local_updates(Box::new(move |e| {
            put_js_value_in_pending_queue(observer.clone(), crate::copy_bytes_to_js(e));
            true
        }));
        subscription_to_js_function_callback(sub)
    }

    #[wasm_bindgen(skip_typescript)]
    pub fn subscribe(&self, f: js_sys::Function) -> JsValue {
        let observer = observer::Observer::new(f);
        let sub = self.inner.subscribe(Box::new(
            move |EphemeralStoreEvent {
                      by,
                      added,
                      updated,
                      removed,
                  }| {
                let by = match by {
                    EphemeralEventTrigger::Local => "local",
                    EphemeralEventTrigger::Import => "import",
                    EphemeralEventTrigger::Timeout => "timeout",
                };
                let obj = js_obj!(@unwrap
                    "added" => str_slice_to_js_array(added.as_slice()),
                    "updated" => str_slice_to_js_array(updated.as_slice()),
                    "removed" => str_slice_to_js_array(removed.as_slice()),
                    "by" => by,
                );
                put_js_value_in_pending_queue(observer.clone(), obj.into());
                true
            },
        ));
        subscription_to_js_function_callback(sub)
    }
}
