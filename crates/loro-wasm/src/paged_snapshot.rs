//! Immutable host bytes, only on single-threaded WASM.
use super::{JsResult, LoroDocInner, SafeJsValue};
use js_sys::Uint8Array;
use loro_internal::kv_store::{SnapshotSource, SnapshotWriter};
use std::sync::Arc;
use wasm_bindgen::prelude::*;

// The store can read this buffer from within a document lock. Capture
// intrinsics once and keep the backing buffer private. Never call view
// methods on the input, which may be a Buffer, a subclass or a subarray.
#[wasm_bindgen(inline_js = "
const U8 = Uint8Array, AB = ArrayBuffer;
const call = method => Function.prototype.call.bind(method);
const copy = call(U8.prototype.set);
const getter = (proto, key) => call(Object.getOwnPropertyDescriptor(proto, key).get);
const ta = Object.getPrototypeOf(U8.prototype);
const tag = getter(ta, Symbol.toStringTag), buffer = getter(ta, 'buffer');
const length = getter(ta, 'byteLength'), offset = getter(ta, 'byteOffset');
const size = getter(AB.prototype, 'byteLength');
const linearBuffer = getter(WebAssembly.Memory.prototype, 'buffer');
const take = AB.prototype.transferToFixedLength && call(AB.prototype.transferToFixedLength);
// The old Vec<u8> binding also accepted JS arrays and numeric typed arrays.
// Normalize once on the copying API: return an ArrayBuffer when `>= minPaged`
// (reusing the freshly normalized buffer without a second copy), or a
// Uint8Array for small snapshots.
export function snapshotAuto(input, minPaged) {
  const fresh = tag(input) !== 'Uint8Array';
  const view = fresh ? U8.from(input) : input;
  const n = length(view);
  if (n > 0xffffffff) throw new RangeError('snapshot exceeds 32-bit offset range');
  if (n >= minPaged) return fresh ? buffer(view) : buffer(new U8(view));
  return view;
}
export function snapshotCopy(input, transfer) {
  if (tag(input) !== 'Uint8Array') throw new TypeError('expected a Uint8Array snapshot');
  const n = length(input);
  if (n > 0xffffffff) throw new RangeError('snapshot exceeds 32-bit offset range');
  if (!transfer) return buffer(new U8(input));
  const b = buffer(input);
  if (!take || offset(input) !== 0 || n !== size(b)) {
    throw new TypeError('expected a whole, transferable ArrayBuffer');
  }
  return take(b);
}
export function snapshotStore(memory, src, n) {
  return buffer(new U8(new U8(linearBuffer(memory), src, n)));
}
export function snapshotRead(buffer, offset, length, memory, dest) {
  copy(new U8(linearBuffer(memory), dest, length), new U8(buffer, offset, length));
}
export function snapshotNormalizeView(input) {
  const view = tag(input) === 'Uint8Array' ? input : U8.from(input);
  const n = length(view);
  if (n > 0xffffffff) throw new RangeError('input exceeds 32-bit offset range');
  return view;
}
export function snapshotViewLen(view) {
  return length(view);
}
export function snapshotReadView(view, len, memory, dest) {
  copy(
    new U8(linearBuffer(memory), dest, len),
    new U8(buffer(view), offset(view), len),
  );
}
")]
extern "C" {
    #[wasm_bindgen(catch)]
    fn snapshotAuto(input: &Uint8Array, min_paged: u32) -> JsResult<JsValue>;
    #[wasm_bindgen(catch)]
    fn snapshotCopy(input: &Uint8Array, transfer: bool) -> JsResult<js_sys::ArrayBuffer>;
    #[wasm_bindgen(catch)]
    fn snapshotStore(memory: &JsValue, src: u32, n: u32) -> JsResult<js_sys::ArrayBuffer>;
    #[wasm_bindgen(catch)]
    fn snapshotRead(
        buffer: &JsValue,
        offset: u32,
        length: u32,
        memory: &JsValue,
        dest: u32,
    ) -> JsResult<()>;
    #[wasm_bindgen(catch)]
    fn snapshotNormalizeView(input: &JsValue) -> JsResult<Uint8Array>;
    #[wasm_bindgen(catch)]
    fn snapshotViewLen(view: &Uint8Array) -> JsResult<u32>;
    #[wasm_bindgen(catch)]
    fn snapshotReadView(view: &Uint8Array, len: u32, memory: &JsValue, dest: u32) -> JsResult<()>;
}

/// Normalize a JS binary element (`Uint8Array`, `Buffer`, `Array<number>`, etc.)
/// into a validated `Uint8Array` and its captured `byteLength` **before** taking
/// any document lock.
pub(super) fn normalize_u8_view(val: &JsValue) -> JsResult<(Uint8Array, usize)> {
    let view = snapshotNormalizeView(val)?;
    let len = snapshotViewLen(&view)? as usize;
    Ok((view, len))
}

/// Copy bytes out of an already-normalized `Uint8Array` using captured
/// `Uint8Array` intrinsics (`#[wasm_bindgen(catch)]`), so no user JS getters,
/// proxies, or overridden prototype methods can execute while Rust locks are held.
pub(super) fn read_u8_view(view: &Uint8Array, len: usize) -> loro_internal::LoroResult<Vec<u8>> {
    let cur_len = snapshotViewLen(view).map_err(|_| {
        loro_internal::LoroError::DecodeError("failed to read Uint8Array length".into())
    })? as usize;
    if cur_len != len {
        return Err(loro_internal::LoroError::DecodeError(
            "Uint8Array length changed during import".into(),
        ));
    }
    let mut out = vec![0u8; len];
    if len > 0 {
        let memory = wasm_bindgen::memory();
        snapshotReadView(view, len as u32, &memory, out.as_mut_ptr() as u32).map_err(|_| {
            loro_internal::LoroError::DecodeError("failed to copy Uint8Array bytes".into())
        })?;
    }
    Ok(out)
}

struct HostBytes {
    buffer: SafeJsValue,
    memory: SafeJsValue,
    len: usize,
}

impl std::fmt::Debug for HostBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostBytes").field("len", &self.len).finish()
    }
}

pub(super) fn store(data: &[u8]) -> Arc<dyn SnapshotSource> {
    let memory = wasm_bindgen::memory();
    let buffer = snapshotStore(&memory, data.as_ptr() as u32, data.len() as u32)
        .expect("HostBytes::store failed to allocate host ArrayBuffer");
    Arc::new(HostBytes {
        buffer: SafeJsValue(buffer.into()),
        memory: SafeJsValue(memory),
        len: data.len(),
    })
}

impl SnapshotSource for HostBytes {
    fn byte_len(&self) -> usize {
        self.len
    }
    fn writer(&self) -> Option<SnapshotWriter> {
        Some(store)
    }

    fn read_exact(&self, offset: usize, out: &mut [u8]) {
        assert!(
            offset
                .checked_add(out.len())
                .is_some_and(|end| end <= self.len),
            "HostBytes::read_exact out of bounds: offset={offset}, len={}, total={}",
            out.len(),
            self.len
        );
        // Passing &mut [u8] through the generated shim would dynamically
        // dispatch to TypedArray.prototype.subarray under a Rust lock.
        // Use the current linear buffer and the exact, exclusively borrowed
        // range. The synchronous helper never stores or returns that view.
        snapshotRead(
            &self.buffer.0,
            offset as u32,
            out.len() as u32,
            &self.memory.0,
            out.as_mut_ptr() as u32,
        )
        .expect("HostBytes::read_exact failed");
    }
}

fn open_buffer(owned: js_sys::ArrayBuffer) -> JsResult<LoroDocInner> {
    let len = owned.byte_length() as usize;
    let data = HostBytes {
        len,
        buffer: SafeJsValue(owned.into()),
        memory: SafeJsValue(wasm_bindgen::memory()),
    };
    Ok(LoroDocInner::from_snapshot_source(Arc::new(data))?)
}

pub(super) fn open_auto(snapshot: &Uint8Array) -> JsResult<LoroDocInner> {
    // Several mid-size documents can be hot in the same WASM instance.
    // Account for the decoded state and scratch buffers used by their
    // next import, not just the cost of the initial copy.
    const PAGED_SNAPSHOT_BYTES: u32 = 4 * 1024 * 1024;
    match snapshotAuto(snapshot, PAGED_SNAPSHOT_BYTES)?.dyn_into::<js_sys::ArrayBuffer>() {
        Ok(buf) => open_buffer(buf),
        Err(view) => {
            let view = Uint8Array::from(view);
            Ok(LoroDocInner::from_snapshot_bytes(view.to_vec().into())?)
        }
    }
}

pub(super) fn open_paged(snapshot: &Uint8Array, transfer: bool) -> JsResult<LoroDocInner> {
    let owned = snapshotCopy(snapshot, transfer)?;
    open_buffer(owned)
}
