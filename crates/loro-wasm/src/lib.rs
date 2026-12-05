//! Loro WASM bindings.
#![allow(non_snake_case)]
#![allow(clippy::uninlined_format_args)]
#![allow(clippy::empty_docs)]
#![allow(clippy::doc_lazy_continuation)]
// #![warn(missing_docs)]

mod container_tree;
mod to_json;

use bytes::Bytes;
use convert::{
    import_batch_detail_to_js_value, import_blob_metadata_to_js, import_status_to_js_value,
    js_diff_to_inner_diff, js_json_schema_to_loro_json_schema, js_to_id_span, js_to_version_vector,
    js_value_to_loro_value, loro_json_schema_to_js_json_schema, resolved_diff_to_js,
};
use js_sys::{Array, Object, Promise, Reflect, Uint8Array};
use loro_internal::{
    change::Lamport,
    configure::{StyleConfig, StyleConfigMap},
    container::{richtext::ExpandType, ContainerID},
    cursor::{self, PosType, Side},
    diff::diff_impl::UpdateTimeoutError,
    encoding::ImportBlobMetadata,
    event::Index,
    global_memory_budget, global_memory_stats,
    handler::{
        Handler, ListHandler, MapHandler, TextDelta, TextHandler, TreeHandler, UpdateOptions,
        ValueOrHandler,
    },
    id::{Counter, PeerID, TreeID, ID},
    loro::{CommitOptions, ExportMode},
    loro_common::{check_root_container_name, IdSpanVector},
    memory::{DocMemoryStats, GlobalMemoryBudget, GlobalMemoryStats, MemoryBudget},
    reclaim_global_memory, set_global_memory_budget, try_reclaim_global_to_budget,
    undo::{DiffBatch, UndoItemMeta, UndoOrRedo},
    version::{Frontiers, VersionRange},
    ContainerType, DiffEvent, FxHashMap, HandlerTrait, IdLp, IdSpan, LoroDoc as LoroDocInner,
    LoroResult, LoroValue, MovableListHandler, SubscriberSetWithQueue, Subscription,
    TreeNodeWithChildren, TreeParentId, UndoManager as InnerUndoManager,
    VersionVector as InternalVersionVector,
};
use parking_lot::lock_api::ReentrantMutex;
use rle::HasLength;
use serde::{Deserialize, Serialize};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::{Cell, RefCell},
    cmp::Ordering,
    collections::VecDeque,
    ops::ControlFlow,
    rc::Rc,
    sync::{
        atomic::{self, AtomicBool},
        Arc, Mutex,
    },
};
use wasm_bindgen::{prelude::*, throw_val};
use wasm_bindgen_derive::TryFromJsValue;
mod counter;
pub use counter::LoroCounter;
mod awareness;
mod log;
use crate::{
    convert::{handler_to_js_value, js_to_container, js_to_cursor},
    observer::SafeJsValue,
};
pub use awareness::{AwarenessWasm, EphemeralStoreWasm};
mod convert;

/// Get the version of Loro
#[wasm_bindgen]
pub fn LORO_VERSION() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Returns whether `value` is a syntactically valid container ID.
#[wasm_bindgen(js_name = "isValidContainerId")]
pub fn is_valid_container_id(value: &str) -> bool {
    ContainerID::try_from(value).is_ok()
}

/// The key of the global variable that stores the last Rust panic as a JS
/// `Error` object: `.message` carries the panic message and `file:line:col`,
/// and `.stack` carries the stack captured at panic time, including the Rust
/// frames that led to the panic.
///
/// A Rust panic traps the whole WASM instance, so JS only catches an
/// uninformative `RuntimeError: unreachable executed`. When you catch one,
/// read this global to recover the real panic:
///
/// ```ts
/// try {
///   // ...
/// } catch (e) {
///   if (e instanceof RuntimeError) {
///     console.error((globalThis as any).__LORO_WASM_LAST_PANIC__?.stack);
///   }
/// }
/// ```
const LAST_PANIC_ERROR_GLOBAL_KEY: &str = "__LORO_WASM_LAST_PANIC__";

#[wasm_bindgen(start)]
fn run() {
    init_panic_hook();
}

fn init_panic_hook() {
    loro_internal::memory::enable_global_heap_tracker();
    // Clear the slot only when it is absent: if another loro-crdt instance in
    // this realm already trapped and recorded a panic, keep that first record.
    let global = js_sys::global();
    let key = JsValue::from_str(LAST_PANIC_ERROR_GLOBAL_KEY);
    if js_sys::Reflect::get(&global, &key)
        .unwrap_or_default()
        .is_undefined()
    {
        let _ = js_sys::Reflect::set(&global, &key, &JsValue::NULL);
    }

    std::panic::set_hook(Box::new(|info| {
        report_trap_to_js(info.to_string());
    }));
}

/// Report a fatal error (panic or OOM) to JS right before the instance traps:
/// store a JS `Error` carrying the full message and the stack on
/// `globalThis.__LORO_WASM_LAST_PANIC__`, and print it via `console.error`.
///
/// This function must never panic or recurse into a failing allocation:
/// avoid unwrap/expect and ignore all fallible JS reflection results.
fn report_trap_to_js(message: String) {
    let global = js_sys::global();

    // V8 keeps only 10 stack frames by default, which truncates the Rust
    // call path below the panic-hook machinery. Raise the limit while
    // capturing the stack, then restore it. Non-V8 engines ignore this.
    let error_ctor = js_sys::Reflect::get(&global, &JsValue::from_str("Error")).ok();
    let prev_limit = error_ctor
        .as_ref()
        .and_then(|c| js_sys::Reflect::get(c, &JsValue::from_str("stackTraceLimit")).ok());
    if let Some(c) = &error_ctor {
        let _ = js_sys::Reflect::set(
            c,
            &JsValue::from_str("stackTraceLimit"),
            &JsValue::from_f64(100.0),
        );
    }

    let error = js_sys::Error::new(&message);
    // js-sys 0.3.77 has no `Error.stack` accessor; read it via reflection.
    let stack = js_sys::Reflect::get(&error, &JsValue::from_str("stack"))
        .ok()
        .and_then(|s| s.as_string())
        .unwrap_or_default();

    if let (Some(c), Some(prev)) = (&error_ctor, prev_limit) {
        let _ = js_sys::Reflect::set(c, &JsValue::from_str("stackTraceLimit"), &prev);
    }

    let _ = js_sys::Reflect::set(
        &global,
        &JsValue::from_str(LAST_PANIC_ERROR_GLOBAL_KEY),
        &error,
    );

    // Keep the console output that `console_error_panic_hook` provided.
    crate::log::error(&format!("{message}\n\nStack:\n\n{stack}"));
}

/// Report out-of-memory failures through the same channel as panics.
///
/// On `wasm32-unknown-unknown`, Rust's default allocation-error path aborts
/// immediately: no message, no panic hook, and JS only sees an uninformative
/// `RuntimeError: unreachable executed` that is indistinguishable from other
/// traps. Overriding the rustc-internal `__rust_alloc_error_handler*` weak
/// symbols would be the obvious hook, but the compiler resolves them inside
/// the precompiled std, so downstream overrides are silently ignored.
/// Wrapping the global allocator is the stable interception point: when the
/// inner allocator returns null, report the failure to JS, then trap.
struct ReportingAlloc;

unsafe impl GlobalAlloc for ReportingAlloc {
    // `#[inline(always)]` lets the wrapper collapse into the rustc-generated
    // `__rust_alloc`/`__rust_dealloc` shims, leaving only null check + relaxed counter update.
    #[inline(always)]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if ptr.is_null() {
            report_oom_and_trap(layout.size());
        }
        loro_internal::memory::record_global_alloc(layout.size());
        ptr
    }

    #[inline(always)]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        loro_internal::memory::record_global_dealloc(layout.size());
        unsafe { System.dealloc(ptr, layout) }
    }

    // Forward these too: the trait defaults would turn dlmalloc's in-place
    // `realloc`/`calloc` into alloc+copy+dealloc / alloc+memset, regressing
    // both speed and peak memory on buffer growth.
    #[inline(always)]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if new_ptr.is_null() {
            report_oom_and_trap(new_size);
        }
        loro_internal::memory::record_global_realloc(layout.size(), new_size);
        new_ptr
    }

    #[inline(always)]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if ptr.is_null() {
            report_oom_and_trap(layout.size());
        }
        loro_internal::memory::record_global_alloc(layout.size());
        ptr
    }
}

/// Reporting allocates (formatting + JS interop), which can fail again when
/// the heap is exhausted; the guard turns that infinite recursion into an
/// immediate trap.
#[cold]
#[inline(never)]
fn report_oom_and_trap(size: usize) -> ! {
    static REPORTING: AtomicBool = AtomicBool::new(false);
    if !REPORTING.swap(true, atomic::Ordering::SeqCst) {
        report_trap_to_js(format!(
            "loro-crdt: out of WASM memory: allocation of {size} bytes failed"
        ));
    }
    std::process::abort();
}

#[global_allocator]
static ALLOC: ReportingAlloc = ReportingAlloc;

/// Parse the optional `side` argument of `getCursor` methods.
///
/// Only `undefined` selects the default (`Middle`); a provided value must be
/// exactly -1, 0, or 1 — anything else (including `null`, `false`, `NaN`, and
/// non-integers like 0.5) is a readable error rather than a silent coercion.
fn parse_side(side: JsSide) -> JsResult<Side> {
    let side: JsValue = side.into();
    if side.is_undefined() {
        return Ok(Side::Middle);
    }
    let err = || JsValue::from_str("Side must be -1 | 0 | 1");
    let Some(num) = side.as_f64() else {
        return Err(err());
    };
    if num == -1.0 {
        return Ok(Side::Left);
    }
    if num == 0.0 {
        return Ok(Side::Middle);
    }
    if num == 1.0 {
        return Ok(Side::Right);
    }
    Err(err())
}

#[wasm_bindgen]
pub fn encodeFrontiers(frontiers: Vec<JsID>) -> JsResult<Vec<u8>> {
    let frontiers = ids_to_frontiers(frontiers)?;
    let encoded = frontiers.encode();
    Ok(encoded)
}

#[wasm_bindgen]
pub fn decodeFrontiers(bytes: &[u8]) -> JsResult<JsIDs> {
    let frontiers =
        Frontiers::decode(bytes).map_err(|_| JsError::new("Invalid frontiers binary data"))?;
    frontiers_to_ids(&frontiers)
}

/// Enable debug info of Loro
#[wasm_bindgen(js_name = setDebug)]
pub fn set_debug() {
    tracing_wasm::set_as_global_default();
}

type JsResult<T> = Result<T, JsValue>;
type EventCallback = Box<dyn Fn(&SafeJsValue) -> bool + Send + Sync + 'static>;

thread_local! {
    static IN_PRE_COMMIT_CALLBACK: Cell<bool> = const { Cell::new(false) };
}

/// The CRDTs document. Loro supports different CRDTs include [**List**](LoroList),
/// [**RichText**](LoroText), [**Map**](LoroMap) and [**Movable Tree**](LoroTree),
/// you could build all kind of applications by these.
///
/// **Important:** Loro is a pure library and does not handle network protocols.
/// It is the responsibility of the user to manage the storage, loading, and synchronization
/// of the bytes exported by Loro in a manner suitable for their specific environment.
///
/// Container handles (`getText()`, `map.get()`, an attached `new LoroText()` and so
/// on) keep the document alive. `free()` releases the document's memory only once
/// those handles are freed too, or once the garbage collector finalizes them, which
/// waits for the current task to yield. In a synchronous loop that creates and drops
/// many documents, free the handles first. See "Things to know" in the package README.
///
/// @example
/// ```ts
/// import { LoroDoc } from "loro-crdt"
///
/// const loro = new LoroDoc();
/// const text = loro.getText("text");
/// const list = loro.getList("list");
/// const map = loro.getMap("Map");
/// const tree = loro.getTree("tree");
/// ```
struct RootEventSubState {
    set: SubscriberSetWithQueue<(), EventCallback, SafeJsValue>,
    _rust_sub: Subscription,
}

#[wasm_bindgen]
pub struct LoroDoc {
    doc: LoroDocInner,
    root_event_sub: Arc<Mutex<Option<RootEventSubState>>>,
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "number | bigint | `${number}`")]
    pub type JsIntoPeerID;
    #[wasm_bindgen(typescript_type = "PeerID")]
    pub type JsStrPeerID;
    #[wasm_bindgen(typescript_type = "ContainerID")]
    pub type JsContainerID;
    #[wasm_bindgen(typescript_type = "ContainerID | string")]
    pub type JsIntoContainerID;
    #[wasm_bindgen(typescript_type = "Transaction | LoroDoc")]
    pub type JsTransaction;
    #[wasm_bindgen(typescript_type = "string | undefined")]
    pub type JsOrigin;
    #[wasm_bindgen(typescript_type = "{ peer: PeerID, counter: number }")]
    pub type JsID;
    #[wasm_bindgen(typescript_type = "{ peer: PeerID, counter: number }[]")]
    pub type JsIDs;
    /// Stable MovableList element id. `lamport` is the insert op's lamport, not an op counter.
    ///
    /// `ElemId.peer` is `PeerID` (`${number}`), the same decimal string this
    /// value is passed back into `getIndexOfElemId`.
    #[wasm_bindgen(typescript_type = "ElemId")]
    pub type JsIdLp;
    #[wasm_bindgen(typescript_type = "ElemId[]")]
    pub type JsIdLps;
    #[wasm_bindgen(typescript_type = "{ start: number, end: number }")]
    pub type JsRange;
    #[wasm_bindgen(typescript_type = "number|bool|string|null")]
    pub type JsMarkValue;
    #[wasm_bindgen(typescript_type = "TreeID")]
    pub type JsTreeID;
    #[wasm_bindgen(typescript_type = "TreeID | undefined")]
    pub type JsParentTreeID;
    #[wasm_bindgen(typescript_type = "{ withDeleted: boolean }")]
    pub type JsGetNodesProp;
    #[wasm_bindgen(typescript_type = "LoroTreeNode | undefined")]
    pub type JsTreeNodeOrUndefined;
    #[wasm_bindgen(typescript_type = "string | undefined")]
    pub type JsPositionOrUndefined;
    #[wasm_bindgen(typescript_type = "Delta<string>[]")]
    pub type JsStringDelta;
    #[wasm_bindgen(typescript_type = "Map<PeerID, number>")]
    pub type JsVersionVectorMap;
    #[wasm_bindgen(typescript_type = "Map<PeerID, Change[]>")]
    pub type JsChanges;
    #[wasm_bindgen(typescript_type = "Change")]
    pub type JsChange;
    #[wasm_bindgen(typescript_type = "Change | undefined")]
    pub type JsChangeOrUndefined;
    #[wasm_bindgen(
        typescript_type = "Map<PeerID, number> | Uint8Array | VersionVector | undefined | null"
    )]
    pub type JsIntoVersionVector;
    #[wasm_bindgen(typescript_type = "Container")]
    pub type JsContainer;
    #[wasm_bindgen(typescript_type = "Value")]
    pub type JsLoroValue;
    #[wasm_bindgen(typescript_type = "Value | Container")]
    pub type JsValueOrContainer;
    #[wasm_bindgen(typescript_type = "Value | Container | undefined")]
    pub type JsValueOrContainerOrUndefined;
    #[wasm_bindgen(typescript_type = "Container | undefined")]
    pub type JsContainerOrUndefined;
    #[wasm_bindgen(typescript_type = "LoroText | undefined")]
    pub type JsLoroTextOrUndefined;
    #[wasm_bindgen(typescript_type = "LoroMap | undefined")]
    pub type JsLoroMapOrUndefined;
    #[wasm_bindgen(typescript_type = "LoroList | undefined")]
    pub type JsLoroListOrUndefined;
    #[wasm_bindgen(typescript_type = "LoroTree | undefined")]
    pub type JsLoroTreeOrUndefined;
    #[wasm_bindgen(typescript_type = "[string, Value | Container]")]
    pub type MapEntry;
    #[wasm_bindgen(typescript_type = "{[key: string]: { expand: 'before'|'after'|'none'|'both' }}")]
    pub type JsTextStyles;
    #[wasm_bindgen(typescript_type = "{ expand: 'before'|'after'|'none'|'both' } | undefined")]
    pub type JsTextStyle;
    #[wasm_bindgen(typescript_type = "Delta<string>[]")]
    pub type JsDelta;
    #[wasm_bindgen(typescript_type = "-1 | 1 | 0 | undefined")]
    pub type JsPartialOrd;
    #[wasm_bindgen(typescript_type = "'Tree'|'Map'|'List'|'Text'")]
    pub type JsContainerKind;
    #[wasm_bindgen(typescript_type = "'Text'")]
    pub type JsTextStr;
    #[wasm_bindgen(typescript_type = "'Tree'")]
    pub type JsTreeStr;
    #[wasm_bindgen(typescript_type = "'Map'")]
    pub type JsMapStr;
    #[wasm_bindgen(typescript_type = "'List'")]
    pub type JsListStr;
    #[wasm_bindgen(typescript_type = "'MovableList'")]
    pub type JsMovableListStr;
    #[wasm_bindgen(typescript_type = "'Counter'")]
    pub type JsCounterStr;
    #[wasm_bindgen(typescript_type = "ImportBlobMetadata")]
    pub type JsImportBlobMetadata;
    #[wasm_bindgen(typescript_type = "Side")]
    pub type JsSide;
    #[wasm_bindgen(typescript_type = "{ update?: Cursor, offset: number, side: Side } | undefined")]
    pub type JsCursorQueryAns;
    #[wasm_bindgen(typescript_type = "UndoConfig")]
    pub type JsUndoConfig;
    #[wasm_bindgen(typescript_type = "JsonSchema")]
    pub type JsJsonSchema;
    #[wasm_bindgen(typescript_type = "JsonChange")]
    pub type JsJsonChange;
    #[wasm_bindgen(typescript_type = "JsonChange[]")]
    pub type JsJsonChanges;
    #[wasm_bindgen(typescript_type = "string | JsonSchema")]
    pub type JsJsonSchemaOrString;
    #[wasm_bindgen(typescript_type = "ExportMode")]
    pub type JsExportMode;
    #[wasm_bindgen(typescript_type = "{ origin?: string, timestamp?: number, message?: string }")]
    pub type JsCommitOption;
    #[wasm_bindgen(typescript_type = "ImportStatus")]
    pub type JsImportStatus;
    #[wasm_bindgen(typescript_type = "ImportBatchDetail")]
    pub type JsImportBatchDetail;
    #[wasm_bindgen(typescript_type = "(change: Change) => boolean")]
    pub type JsTravelChangeFunction;
    #[wasm_bindgen(typescript_type = "(string|number)[]")]
    pub type JsContainerPath;
    #[wasm_bindgen(typescript_type = "(text: string) => boolean")]
    pub type JsTextIterCallback;
    #[wasm_bindgen(typescript_type = "string")]
    pub type JsStrArg;
    #[wasm_bindgen(typescript_type = "Uint8Array")]
    pub type JsUint8Array;
    #[wasm_bindgen(typescript_type = "Uint8Array[]")]
    pub type JsBinaryArray;
    #[wasm_bindgen(typescript_type = "Record<string, Value>")]
    pub type JsLoroMapValue;
    #[wasm_bindgen(typescript_type = "Value[]")]
    pub type JsLoroListValue;
    #[wasm_bindgen(typescript_type = "TreeNodeShallowValue[]")]
    pub type JsLoroTreeValue;
    #[wasm_bindgen(typescript_type = "Record<string, ContainerID>")]
    pub type JsLoroRootShallowValue;
    #[wasm_bindgen(typescript_type = "{ peer: PeerID, counter: number, length: number }")]
    pub type JsIdSpan;
    #[wasm_bindgen(typescript_type = "VersionVectorDiff")]
    pub type JsVersionVectorDiff;
    #[wasm_bindgen(typescript_type = "[ContainerID, Diff|JsonDiff][]")]
    pub type JsDiffBatch;
    #[wasm_bindgen(typescript_type = "ApplyDiffOptions")]
    pub type JsApplyDiffOptions;
    #[wasm_bindgen(typescript_type = "MemoryBudget")]
    pub type JsMemoryBudget;
    #[wasm_bindgen(typescript_type = "DocMemoryStats")]
    pub type JsDocMemoryStats;
    #[wasm_bindgen(typescript_type = "GlobalMemoryBudget")]
    pub type JsGlobalMemoryBudget;
    #[wasm_bindgen(typescript_type = "GlobalMemoryStats")]
    pub type JsGlobalMemoryStats;
}

mod observer {
    #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
    use std::rc::Rc;
    #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
    use std::sync::Arc;
    #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
    use std::thread::ThreadId;

    use wasm_bindgen::JsValue;

    use crate::JsResult;

    #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
    struct ObserverInner {
        f: js_sys::Function,
        thread: ThreadId,
    }
    #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
    unsafe impl Send for ObserverInner {}
    #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
    unsafe impl Sync for ObserverInner {}

    /// We need to wrap the observer function in a struct so that we can implement Send for it.
    /// Wrapping the JS function in `Rc`/`Arc` avoids `__wbindgen_object_clone_ref` / drop FFI
    /// roundtrips whenever an event is enqueued into the pending queue.
    #[derive(Clone)]
    pub(crate) struct Observer {
        #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
        inner: Rc<js_sys::Function>,
        #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
        inner: Arc<ObserverInner>,
    }

    #[derive(Clone, Debug)]
    pub(crate) struct SafeJsValue(pub JsValue);

    impl Observer {
        pub fn new(f: js_sys::Function) -> Self {
            #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
            {
                Self { inner: Rc::new(f) }
            }
            #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
            {
                Self {
                    inner: Arc::new(ObserverInner {
                        f,
                        thread: std::thread::current().id(),
                    }),
                }
            }
        }

        #[inline]
        fn with_fn(
            &self,
            f: impl FnOnce(&js_sys::Function) -> JsResult<JsValue>,
        ) -> JsResult<JsValue> {
            #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
            {
                f(&self.inner)
            }
            #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
            {
                if std::thread::current().id() == self.inner.thread {
                    f(&self.inner.f)
                } else {
                    Err(JsValue::from_str("Observer called from different thread"))
                }
            }
        }

        #[inline]
        pub fn call0(&self) -> JsResult<JsValue> {
            self.with_fn(|f| f.call0(&JsValue::NULL))
        }

        #[inline]
        pub fn call1(&self, arg: &JsValue) -> JsResult<JsValue> {
            self.with_fn(|f| f.call1(&JsValue::NULL, arg))
        }

        #[inline]
        pub fn call2(&self, arg1: &JsValue, arg2: &JsValue) -> JsResult<JsValue> {
            self.with_fn(|f| f.call2(&JsValue::NULL, arg1, arg2))
        }

        #[inline]
        pub fn call3(&self, arg1: &JsValue, arg2: &JsValue, arg3: &JsValue) -> JsResult<JsValue> {
            self.with_fn(|f| f.call3(&JsValue::NULL, arg1, arg2, arg3))
        }
    }

    unsafe impl Send for Observer {}
    unsafe impl Sync for Observer {}
    unsafe impl Send for SafeJsValue {}
    unsafe impl Sync for SafeJsValue {}
}

fn update_error_to_js(err: UpdateTimeoutError) -> JsValue {
    match err {
        UpdateTimeoutError::Timeout => JsError::new("Update timeout").into(),
        UpdateTimeoutError::Loro(err) => JsError::new(&err.to_string()).into(),
    }
}

const STREAMING_BATCH_BYTES_THRESHOLD: usize = 256 * 1024;

fn js_str_to_string_checked(arg: JsStrArg) -> JsResult<String> {
    let val: JsValue = arg.into();
    if loro_internal::loro::has_global_wasm_linear_limit() {
        if !val.is_string() {
            return Err(JsError::new("Expected a string").into());
        }
        let js_str: &js_sys::JsString = wasm_bindgen::JsCast::unchecked_ref(&val);
        let code_units = js_str.length() as u64;
        if code_units >= 64 * 1024 {
            loro_internal::loro::preflight_wasm_linear_alloc(code_units.saturating_mul(3))?;
        }
    }
    val.as_string()
        .ok_or_else(|| JsError::new("Expected a string").into())
}

#[wasm_bindgen(inline_js = "
const charCodeAt = Function.call.bind(String.prototype.charCodeAt);
export function shortTextCodeUnit(text) {
    if (typeof text !== 'string') return -1;
    if (text.length === 0) return -2;
    if (text.length === 1) return charCodeAt(text, 0);
    return text.length <= 42 ? -3 : -1;
}
let shortTextEncoder;
export function encodeShortText(text, target) {
    // All UTF-16 sequences up to 42 units fit in 128 UTF-8 bytes.
    try {
        if (typeof TextEncoder !== 'function') return -1;
        shortTextEncoder ??= new TextEncoder();
        if (typeof shortTextEncoder.encodeInto !== 'function') return -1;
        return shortTextEncoder.encodeInto(text, target).written;
    } catch {
        return -1;
    }
}
const pendingFlag = { active: false };
export function getPendingFlagBox() {
    return pendingFlag;
}
export function setPendingFlag(active) {
    pendingFlag.active = active;
}
export function schedulePendingCheck(onCheck) {
    pendingFlag.active = true;
    Promise.resolve(null).then(() => {
        if (!onCheck()) {
            pendingFlag.active = false;
        }
    });
}
export function copyBytesToJs(bytes) {
    return bytes.slice();
}
export function makeTreeNodeObj(id, parent, index, fractionalIndex, meta, children) {
    return { id, parent, index, fractionalIndex, meta, children };
}
")]
extern "C" {
    #[wasm_bindgen(js_name = shortTextCodeUnit)]
    fn short_text_code_unit(value: &JsValue) -> i32;
    #[wasm_bindgen(js_name = encodeShortText)]
    fn encode_short_text(value: &JsValue, target: &mut [u8]) -> i32;
    #[wasm_bindgen(js_name = getPendingFlagBox)]
    fn get_pending_flag_box() -> JsValue;
    #[wasm_bindgen(js_name = setPendingFlag)]
    fn set_pending_flag(active: bool);
    #[wasm_bindgen(js_name = schedulePendingCheck)]
    fn schedule_pending_check(on_check: &JsValue);
    #[wasm_bindgen(js_name = copyBytesToJs)]
    pub(crate) fn copy_bytes_to_js(bytes: &[u8]) -> JsValue;
    #[wasm_bindgen(js_name = makeTreeNodeObj)]
    fn make_tree_node_obj(
        id: &str,
        parent: JsValue,
        index: usize,
        fractional_index: &str,
        meta: JsValue,
        children: &Array,
    ) -> JsValue;
}

fn with_js_str_checked<R>(arg: JsStrArg, f: impl FnOnce(&str) -> R) -> JsResult<R> {
    match short_text_code_unit(arg.as_ref()) {
        -2 => return Ok(f("")),
        code @ 0..=0xffff => {
            let mut buffer = [0; 4];
            let ch = char::from_u32(code as u32).unwrap_or('\u{fffd}');
            return Ok(f(ch.encode_utf8(&mut buffer)));
        }
        -3 => {
            let mut buffer = [0; 128];
            let written = encode_short_text(arg.as_ref(), &mut buffer);
            let text = usize::try_from(written)
                .ok()
                .and_then(|written| buffer.get(..written))
                .and_then(|bytes| std::str::from_utf8(bytes).ok());
            if let Some(text) = text {
                return Ok(f(text));
            }
        }
        _ => {}
    }
    let text = js_str_to_string_checked(arg)?;
    Ok(f(&text))
}

fn js_u8_byte_len(val: &JsValue) -> usize {
    if let Some(u8_arr) = val.dyn_ref::<Uint8Array>() {
        return u8_arr.byte_length() as usize;
    }
    if let Some(buf) = val.dyn_ref::<js_sys::ArrayBuffer>() {
        return buf.byte_length() as usize;
    }
    Uint8Array::new(val).byte_length() as usize
}

fn js_u8_to_bytes_checked(
    doc: &LoroDocInner,
    val: &JsValue,
) -> Result<Bytes, loro_internal::LoroError> {
    if let Some(u8_arr) = val.dyn_ref::<Uint8Array>() {
        let len = u8_arr.byte_length() as usize;
        doc.preflight_external_import_alloc(len)?;
        return Ok(Bytes::from(u8_arr.to_vec()));
    }
    let u8_arr = Uint8Array::new(val);
    let len = u8_arr.byte_length() as usize;
    doc.preflight_external_import_alloc(len)?;
    Ok(Bytes::from(u8_arr.to_vec()))
}

fn js_binary_array_info(data: JsBinaryArray) -> JsResult<(Array, usize, usize)> {
    let array: Array = data.dyn_into()?;
    let len = array.length() as usize;
    let mut total_bytes = 0usize;
    for i in 0..len {
        let item = array.get(i as u32);
        let u8_len = js_u8_byte_len(&item);
        total_bytes = total_bytes.saturating_add(u8_len);
    }
    Ok((array, len, total_bytes))
}

fn js_binary_array_to_bytes_checked(doc: &LoroDocInner, array: &Array) -> JsResult<Vec<Bytes>> {
    let len = array.length();
    let mut out = Vec::with_capacity(len as usize);
    for i in 0..len {
        out.push(js_u8_to_bytes_checked(doc, &array.get(i))?);
    }
    Ok(out)
}

fn ids_to_frontiers(ids: Vec<JsID>) -> JsResult<Frontiers> {
    let mut frontiers = Frontiers::default();
    for id in ids {
        let id = js_id_to_id(id)?;
        frontiers.push(id);
    }

    Ok(frontiers)
}

fn id_to_js(id: &ID) -> JsResult<JsValue> {
    let obj = Object::new();
    Reflect::set(&obj, &"peer".into(), &id.peer.to_string().into())?;
    Reflect::set(&obj, &"counter".into(), &id.counter.into())?;
    Ok(obj.into())
}

fn idlp_to_js(id: &IdLp) -> JsResult<JsValue> {
    let obj = Object::new();
    Reflect::set(&obj, &"peer".into(), &id.peer.to_string().into())?;
    Reflect::set(&obj, &"lamport".into(), &(id.lamport as f64).into())?;
    Ok(obj.into())
}

fn js_to_idlp(id: JsIdLp) -> JsResult<IdLp> {
    let value: JsValue = id.into();
    let peer = js_peer_to_peer(Reflect::get(&value, &"peer".into())?)?;
    let lamport_value = Reflect::get(&value, &"lamport".into())?;
    let Some(lamport) = lamport_value.as_f64() else {
        return Err(JsValue::from_str("lamport must be a number"));
    };
    if !lamport.is_finite() || lamport < 0.0 || lamport > u32::MAX as f64 || lamport.fract() != 0.0
    {
        return Err(JsValue::from_str(
            "lamport must be an integer in 0..=4294967295",
        ));
    }
    Ok(IdLp::new(peer, lamport as u32))
}

fn peer_id_to_js(peer: PeerID) -> JsStrPeerID {
    let v: JsValue = peer.to_string().into();
    v.into()
}

fn read_optional_budget_usize(obj: &JsValue, key: &str) -> JsResult<Option<usize>> {
    let val = Reflect::get(obj, &JsValue::from_str(key))?;
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    let Some(num) = val.as_f64() else {
        return Err(JsError::new(&format!("MemoryBudget.{key} must be a number")).into());
    };
    if !num.is_finite() || num < 0.0 || num.fract() != 0.0 || num > usize::MAX as f64 {
        return Err(JsError::new(&format!(
            "MemoryBudget.{key} must be a non-negative integer"
        ))
        .into());
    }
    Ok(Some(num as usize))
}

fn js_to_memory_budget(js: JsMemoryBudget) -> JsResult<MemoryBudget> {
    let obj: JsValue = js.into();
    if !obj.is_object() || obj.is_null() {
        return Err(JsError::new("MemoryBudget must be an object").into());
    }
    Ok(MemoryBudget {
        max_doc_bytes: read_optional_budget_usize(&obj, "maxDocBytes")?,
        high_watermark_bytes: read_optional_budget_usize(&obj, "highWatermarkBytes")?,
        target_watermark_bytes: read_optional_budget_usize(&obj, "targetWatermarkBytes")?,
        max_import_blob_bytes: read_optional_budget_usize(&obj, "maxImportBlobBytes")?,
        max_pending_bytes: read_optional_budget_usize(&obj, "maxPendingBytes")?,
        max_kv_block_cache_bytes: read_optional_budget_usize(&obj, "maxKvBlockCacheBytes")?,
        max_decoded_value_cache_bytes: read_optional_budget_usize(
            &obj,
            "maxDecodedValueCacheBytes",
        )?,
        max_undo_bytes: read_optional_budget_usize(&obj, "maxUndoBytes")?,
        spill_dir: None,
    })
}

fn memory_budget_to_js(budget: &MemoryBudget) -> JsResult<JsValue> {
    let obj = Object::new();
    let fields: [(&str, Option<usize>); 8] = [
        ("maxDocBytes", budget.max_doc_bytes),
        ("highWatermarkBytes", budget.high_watermark_bytes),
        ("targetWatermarkBytes", budget.target_watermark_bytes),
        ("maxImportBlobBytes", budget.max_import_blob_bytes),
        ("maxPendingBytes", budget.max_pending_bytes),
        ("maxKvBlockCacheBytes", budget.max_kv_block_cache_bytes),
        (
            "maxDecodedValueCacheBytes",
            budget.max_decoded_value_cache_bytes,
        ),
        ("maxUndoBytes", budget.max_undo_bytes),
    ];
    for (key, value) in fields {
        if let Some(v) = value {
            Reflect::set(&obj, &JsValue::from_str(key), &JsValue::from_f64(v as f64))?;
        }
    }
    Ok(obj.into())
}

fn doc_memory_stats_to_js(stats: &DocMemoryStats) -> JsResult<JsValue> {
    let obj = Object::new();
    let fields: [(&str, usize); 14] = [
        ("totalBytes", stats.total_bytes),
        ("stateBytes", stats.state_bytes),
        ("valueCacheBytes", stats.value_cache_bytes),
        ("kvBytes", stats.kv_bytes),
        ("blockCacheBytes", stats.block_cache_bytes),
        ("changeCacheBytes", stats.change_cache_bytes),
        ("dagBytes", stats.dag_bytes),
        ("arenaBytes", stats.arena_bytes),
        ("pendingBytes", stats.pending_bytes),
        ("historyCacheBytes", stats.history_cache_bytes),
        ("diffCalcBytes", stats.diff_calc_bytes),
        ("undoBytes", stats.undo_bytes),
        ("uncommittedTxnBytes", stats.uncommitted_txn_bytes),
        ("spilledDiskBytes", stats.spilled_disk_bytes),
    ];
    for (key, value) in fields {
        Reflect::set(
            &obj,
            &JsValue::from_str(key),
            &JsValue::from_f64(value as f64),
        )?;
    }
    Ok(obj.into())
}

const MAX_SAFE_JS_INTEGER: f64 = 9_007_199_254_740_991.0;

fn parse_non_negative_safe_u64(val: &JsValue, label: &str) -> JsResult<u64> {
    let Some(num) = val.as_f64() else {
        return Err(JsError::new(&format!("{label} must be a number")).into());
    };
    if !num.is_finite() || num < 0.0 || num.fract() != 0.0 || num > MAX_SAFE_JS_INTEGER {
        return Err(JsError::new(&format!("{label} must be a non-negative integer")).into());
    }
    Ok(num as u64)
}

fn read_optional_global_budget_u64(obj: &JsValue, key: &str) -> JsResult<Option<u64>> {
    let val = Reflect::get(obj, &JsValue::from_str(key))?;
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    parse_non_negative_safe_u64(&val, &format!("GlobalMemoryBudget.{key}")).map(Some)
}

fn read_optional_global_budget_usize(obj: &JsValue, key: &str) -> JsResult<Option<usize>> {
    let val = Reflect::get(obj, &JsValue::from_str(key))?;
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    let Some(num) = val.as_f64() else {
        return Err(JsError::new(&format!("GlobalMemoryBudget.{key} must be a number")).into());
    };
    if !num.is_finite() || num < 0.0 || num.fract() != 0.0 || num > usize::MAX as f64 {
        return Err(JsError::new(&format!(
            "GlobalMemoryBudget.{key} must be a non-negative integer"
        ))
        .into());
    }
    Ok(Some(num as usize))
}

fn js_to_global_memory_budget(js: JsGlobalMemoryBudget) -> JsResult<GlobalMemoryBudget> {
    let obj: JsValue = js.into();
    if !obj.is_object() || obj.is_null() {
        return Err(JsError::new("GlobalMemoryBudget must be an object").into());
    }
    Ok(GlobalMemoryBudget {
        max_heap_bytes: read_optional_global_budget_u64(&obj, "maxHeapBytes")?,
        max_wasm_linear_bytes: read_optional_global_budget_u64(&obj, "maxWasmLinearBytes")?,
        high_watermark_bytes: read_optional_global_budget_u64(&obj, "highWatermarkBytes")?,
        target_watermark_bytes: read_optional_global_budget_u64(&obj, "targetWatermarkBytes")?,
        max_import_blob_bytes: read_optional_global_budget_usize(&obj, "maxImportBlobBytes")?,
        max_kv_block_cache_bytes: read_optional_global_budget_usize(&obj, "maxKvBlockCacheBytes")?,
    })
}

fn global_memory_budget_to_js(budget: &GlobalMemoryBudget) -> JsResult<JsValue> {
    let obj = Object::new();
    let u64_fields: [(&str, Option<u64>); 4] = [
        ("maxHeapBytes", budget.max_heap_bytes),
        ("maxWasmLinearBytes", budget.max_wasm_linear_bytes),
        ("highWatermarkBytes", budget.high_watermark_bytes),
        ("targetWatermarkBytes", budget.target_watermark_bytes),
    ];
    for (key, value) in u64_fields {
        if let Some(v) = value {
            Reflect::set(&obj, &JsValue::from_str(key), &JsValue::from_f64(v as f64))?;
        }
    }
    let usize_fields: [(&str, Option<usize>); 2] = [
        ("maxImportBlobBytes", budget.max_import_blob_bytes),
        ("maxKvBlockCacheBytes", budget.max_kv_block_cache_bytes),
    ];
    for (key, value) in usize_fields {
        if let Some(v) = value {
            Reflect::set(&obj, &JsValue::from_str(key), &JsValue::from_f64(v as f64))?;
        }
    }
    Ok(obj.into())
}

fn global_memory_stats_to_js(stats: &GlobalMemoryStats) -> JsResult<JsValue> {
    let obj = Object::new();
    let fields: [(&str, f64); 7] = [
        ("liveDocCount", stats.live_doc_count as f64),
        ("docsEstimatedBytes", stats.docs_estimated_bytes as f64),
        (
            "globalBlockCacheBytes",
            stats.global_block_cache_bytes as f64,
        ),
        ("allocatedHeapBytes", stats.allocated_heap_bytes as f64),
        (
            "peakAllocatedHeapBytes",
            stats.peak_allocated_heap_bytes as f64,
        ),
        (
            "wasmLinearMemoryBytes",
            stats.wasm_linear_memory_bytes as f64,
        ),
        ("spilledDiskBytes", stats.spilled_disk_bytes as f64),
    ];
    for (key, value) in fields {
        Reflect::set(&obj, &JsValue::from_str(key), &JsValue::from_f64(value))?;
    }
    // Pages never shrink: once past `maxWasmLinearBytes` they stay past it,
    // while `tryCommit` and `tryReclaimGlobalToBudget` may still succeed.
    Reflect::set(
        &obj,
        &JsValue::from_str("wasmLinearMemoryExceeded"),
        &JsValue::from_bool(loro_internal::wasm_linear_memory_exceeded()),
    )?;
    Ok(obj.into())
}

fn js_id_to_id(id: JsID) -> Result<ID, JsValue> {
    let peer = js_peer_to_peer(Reflect::get(&id, &"peer".into())?)?;
    let counter = Reflect::get(&id, &"counter".into())?
        .as_f64()
        .ok_or_else(|| JsValue::from_str("counter must be a number"))? as Counter;
    let id = ID::new(peer, counter);
    Ok(id)
}

fn frontiers_to_ids(frontiers: &Frontiers) -> JsResult<JsIDs> {
    let js_arr = Array::new();
    for id in frontiers.iter() {
        let value = id_to_js(&id)?;
        js_arr.push(&value);
    }

    let value: JsValue = js_arr.into();
    Ok(value.into())
}

fn js_value_to_container_id(
    cid: &JsIntoContainerID,
    kind: ContainerType,
) -> Result<ContainerID, JsValue> {
    if !cid.is_string() {
        return Err(JsValue::from_str(&format!(
            "ContainerID must be a string, but found {}",
            cid.js_typeof().as_string().unwrap(),
        )));
    }

    let s = cid.as_string().unwrap();
    if let Ok(cid) = ContainerID::try_from(s.as_str()) {
        Ok(cid)
    } else if check_root_container_name(s.as_str()) {
        Ok(ContainerID::new_root(s.as_str(), kind))
    } else {
        Err(JsValue::from_str(
            "Invalid root container name! Don't include '/' or '\\0'",
        ))
    }
}

fn container_type_to_str(ty: ContainerType) -> &'static str {
    match ty {
        ContainerType::Text => "Text",
        ContainerType::Map => "Map",
        ContainerType::List => "List",
        ContainerType::MovableList => "MovableList",
        ContainerType::Tree => "Tree",
        ContainerType::Counter => "Counter",
        ContainerType::Unknown(_) => "Unknown",
    }
}

fn ensure_expected_container_type(
    container_id: &ContainerID,
    expected: ContainerType,
) -> Result<(), JsValue> {
    let actual = container_id.container_type();
    if actual == expected {
        return Ok(());
    }

    let msg = format!(
        "Container type mismatch. Expected `{}` but found `{}`",
        container_type_to_str(expected),
        container_type_to_str(actual),
    );
    Err(JsValue::from_str(&msg))
}

#[derive(Debug, Clone, Serialize)]
struct StringID {
    peer: String,
    counter: Counter,
}

#[derive(Debug, Clone, Serialize)]
struct ChangeMeta {
    lamport: Lamport,
    length: u32,
    peer: String,
    counter: Counter,
    deps: Vec<StringID>,
    timestamp: f64,
    message: Option<Arc<str>>,
}

impl ChangeMeta {
    fn to_js(&self) -> JsValue {
        let s = serde_wasm_bindgen::Serializer::new();
        self.serialize(&s).unwrap()
    }

    fn from_loro(meta: &loro_internal::ChangeMeta) -> Self {
        Self {
            lamport: meta.lamport,
            length: meta.len as u32,
            peer: meta.id.peer.to_string(),
            counter: meta.id.counter,
            deps: meta
                .deps
                .iter()
                .map(|id| StringID {
                    peer: id.peer.to_string(),
                    counter: id.counter,
                })
                .collect(),
            timestamp: meta.timestamp as f64,
            message: meta.message.clone(),
        }
    }
}

#[wasm_bindgen]
impl LoroDoc {
    /// Create a new loro document.
    ///
    /// New document will have a random peer id.
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        let doc = LoroDocInner::new();
        doc.start_auto_commit();
        Self {
            doc,
            root_event_sub: Arc::new(Mutex::new(None)),
        }
    }

    /// Enables editing in detached mode, which is disabled by default.
    ///
    /// The doc enter detached mode after calling `detach` or checking out a non-latest version.
    ///
    /// # Important Notes:
    ///
    /// - This mode uses a different PeerID for each checkout.
    /// - Ensure no concurrent operations share the same PeerID if set manually.
    /// - Importing does not affect the document's state or version; changes are
    ///   recorded in the [OpLog] only. Call `checkout` to apply changes.
    #[wasm_bindgen(js_name = "setDetachedEditing")]
    pub fn set_detached_editing(&self, enable: bool) {
        self.doc.set_detached_editing(enable);
    }

    /// Whether the editing is enabled in detached mode.
    ///
    /// The doc enter detached mode after calling `detach` or checking out a non-latest version.
    ///
    /// # Important Notes:
    ///
    /// - This mode uses a different PeerID for each checkout.
    /// - Ensure no concurrent operations share the same PeerID if set manually.
    /// - Importing does not affect the document's state or version; changes are
    ///   recorded in the [OpLog] only. Call `checkout` to apply changes.
    #[wasm_bindgen(js_name = "isDetachedEditingEnabled")]
    pub fn is_detached_editing_enabled(&self) -> bool {
        self.doc.is_detached_editing_enabled()
    }

    /// Set whether to record the timestamp of each change. Default is `false`.
    ///
    /// If enabled, the Unix timestamp (in seconds) will be recorded for each change automatically.
    ///
    /// You can also set each timestamp manually when you commit a change.
    /// The timestamp manually set will override the automatic one.
    ///
    /// NOTE: Timestamps are forced to be in ascending order in the OpLog's history.
    /// If you commit a new change with a timestamp that is less than the existing one,
    /// the largest existing timestamp will be used instead.
    #[wasm_bindgen(js_name = "setRecordTimestamp")]
    pub fn set_record_timestamp(&self, auto_record: bool) {
        self.doc.set_record_timestamp(auto_record);
    }

    /// Maximum number of lazily loaded container values retained by handler reads.
    /// The default is 2048.
    #[wasm_bindgen(js_name = "getDecodedValueCacheLimit")]
    pub fn decoded_value_cache_limit(&self) -> usize {
        self.doc.decoded_value_cache_limit()
    }

    /// Set how many lazily loaded container values handler reads may cache.
    ///
    /// The default is 2048. A larger finite limit trades memory for faster repeated
    /// reads of large imported snapshots. Zero disables this cache. Lowering the
    /// limit immediately evicts excess cached values without losing local edits.
    ///
    /// This counts cached values, not bytes or all document state: modified
    /// containers and materialized tree state are outside this bound. Bulk reads
    /// such as `doc.toJSON()` do not populate this cache.
    ///
    /// The setting is local to this document, is copied independently by forks,
    /// and is not encoded in snapshots or updates. `limit` must be a finite
    /// integer between 0 and 4294967295 (inclusive); Infinity is not supported.
    #[wasm_bindgen(js_name = "setDecodedValueCacheLimit")]
    pub fn set_decoded_value_cache_limit(&self, limit: f64) -> JsResult<()> {
        if !limit.is_finite() || limit < 0.0 || limit.fract() != 0.0 || limit > u32::MAX as f64 {
            return Err(JsError::new(
                "Decoded value cache limit must be a finite integer between 0 and 4294967295",
            )
            .into());
        }
        self.doc.set_decoded_value_cache_limit(limit as usize);
        Ok(())
    }

    /// If two continuous local changes are within (<=) the interval(**in seconds**), they will be merged into one change.
    ///
    /// The default value is 1_000 seconds.
    ///
    /// By default, we record timestamps in seconds for each change. So if the merge interval is 1, and changes A and B
    /// have timestamps of 3 and 4 respectively, then they will be merged into one change
    #[wasm_bindgen(js_name = "setChangeMergeInterval")]
    pub fn set_change_merge_interval(&self, interval: f64) {
        self.doc.set_change_merge_interval(interval as i64);
    }

    /// Set the rich text format configuration of the document.
    ///
    /// You need to config it if you use rich text `mark` method.
    /// Specifically, you need to config the `expand` property of each style.
    ///
    /// Expand is used to specify the behavior of expanding when new text is inserted at the
    /// beginning or end of the style.
    ///
    /// You can specify the `expand` option to set the behavior when inserting text at the boundary of the range.
    ///
    /// - `after`(default): when inserting text right after the given range, the mark will be expanded to include the inserted text
    /// - `before`: when inserting text right before the given range, the mark will be expanded to include the inserted text
    /// - `none`: the mark will not be expanded to include the inserted text at the boundaries
    /// - `both`: when inserting text either right before or right after the given range, the mark will be expanded to include the inserted text
    ///
    /// @example
    /// ```ts
    /// const doc = new LoroDoc();
    /// doc.configTextStyle({
    ///   bold: { expand: "after" },
    ///   link: { expand: "before" }
    /// });
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello World!");
    /// text.mark({ start: 0, end: 5 }, "bold", true);
    /// expect(text.toDelta()).toStrictEqual([
    ///   {
    ///     insert: "Hello",
    ///     attributes: {
    ///       bold: true,
    ///     },
    ///   },
    ///   {
    ///     insert: " World!",
    ///   },
    /// ] as Delta<string>[]);
    /// ```
    #[wasm_bindgen(js_name = "configTextStyle")]
    pub fn config_text_style(&self, styles: JsTextStyles) -> JsResult<()> {
        let mut style_config = StyleConfigMap::new();
        // read key value pair in styles
        for key in Reflect::own_keys(&styles)?.iter() {
            let value = Reflect::get(&styles, &key)?;
            let key = key
                .as_string()
                .ok_or_else(|| JsError::new("Text style key must be a string"))?;
            // Assert value is an object, otherwise throw an error with desc
            if !value.is_object() {
                return Err("Text style config format error".into());
            }
            // read expand value from value
            let expand = Reflect::get(&value, &"expand".into())
                .map_err(|_| JsError::new("`expand` not specified"))?;
            let expand_str = expand
                .as_string()
                .ok_or_else(|| JsError::new("`expand` must be a string"))?;
            // read allowOverlap value from value
            style_config.insert(
                key.into(),
                StyleConfig {
                    expand: ExpandType::try_from_str(&expand_str).ok_or_else(|| {
                        JsError::new("`expand` must be one of `none`, `start`, `end`, `both`")
                    })?,
                },
            );
        }

        self.doc.config_text_style(style_config);
        Ok(())
    }

    /// Configures the default text style for the document.
    ///
    /// This method sets the default text style configuration for the document when using LoroText.
    /// If `None` is provided, the default style is reset.
    #[wasm_bindgen(js_name = "configDefaultTextStyle")]
    pub fn config_default_text_style(&self, style: JsTextStyle) -> JsResult<()> {
        let mut style_config = StyleConfig::new();
        if style.is_undefined() {
            self.doc.config_default_text_style(None);
        } else {
            let value = style.obj;
            let expand = Reflect::get(&value, &"expand".into())
                .map_err(|_| JsError::new("`expand` not specified"))?;
            let expand_str = expand
                .as_string()
                .ok_or_else(|| JsError::new("`expand` must be a string"))?;

            style_config.expand = ExpandType::try_from_str(&expand_str).ok_or_else(|| {
                JsError::new("`expand` must be one of `none`, `start`, `end`, `both`")
            })?;

            self.doc.config_default_text_style(Some(style_config));
        }
        Ok(())
    }
    /// Create a loro document from the snapshot.
    ///
    /// @see You can learn more [here](https://loro.dev/docs/tutorial/encoding).
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt"
    ///
    /// const doc = new LoroDoc();
    /// // ...
    /// const bytes = doc.export({ mode: "snapshot" });
    /// const loro = LoroDoc.fromSnapshot(bytes);
    /// ```
    ///
    #[wasm_bindgen(js_name = "fromSnapshot")]
    pub fn from_snapshot(snapshot: Vec<u8>) -> JsResult<LoroDoc> {
        let doc = LoroDocInner::from_snapshot_bytes(Bytes::from(snapshot))?;
        doc.start_auto_commit();
        Ok(Self {
            doc,
            root_event_sub: Arc::new(Mutex::new(None)),
        })
    }

    /// Attach the document state to the latest known version.
    ///
    /// > The document becomes detached during a `checkout` operation.
    /// > Being `detached` implies that the `DocState` is not synchronized with the latest version of the `OpLog`.
    /// > In a detached state, the document is not editable, and any `import` operations will be
    /// > recorded in the `OpLog` without being applied to the `DocState`.
    ///
    /// This method has the same effect as invoking `checkoutToLatest`.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// const frontiers = doc.frontiers();
    /// text.insert(0, "Hello World!");
    /// doc.checkout(frontiers);
    /// // you need call `attach()` or `checkoutToLatest()` before changing the doc.
    /// doc.attach();
    /// text.insert(0, "Hi");
    /// ```
    ///
    /// @throws When the latest version cannot be checked out, such as when a forged
    /// update imported while detached is rejected by the state. The doc stays detached
    /// and usable. It used to trap.
    pub fn attach(&self) -> JsResult<()> {
        self.doc.try_attach()?;
        Ok(())
    }

    /// `detached` indicates that the `DocState` is not synchronized with the latest version of `OpLog`.
    ///
    /// > The document becomes detached during a `checkout` operation.
    /// > Being `detached` implies that the `DocState` is not synchronized with the latest version of the `OpLog`.
    /// > In a detached state, the document is not editable by default, and any `import` operations will be
    /// > recorded in the `OpLog` without being applied to the `DocState`.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// const frontiers = doc.frontiers();
    /// text.insert(0, "Hello World!");
    /// console.log(doc.isDetached());  // false
    /// doc.checkout(frontiers);
    /// console.log(doc.isDetached());  // true
    /// doc.attach();
    /// console.log(doc.isDetached());  // false
    /// ```
    ///
    #[wasm_bindgen(js_name = "isDetached")]
    pub fn is_detached(&self) -> bool {
        self.doc.is_detached()
    }

    /// Detach the document state from the latest known version.
    ///
    /// After detaching, all import operations will be recorded in the `OpLog` without being applied to the `DocState`.
    /// When `detached`, the document is not editable.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// doc.detach();
    /// console.log(doc.isDetached());  // true
    /// ```
    pub fn detach(&self) {
        self.doc.detach()
    }

    /// Duplicate the document with a different PeerID.
    /// The fork inherits an independent copy of the document memory budget.
    ///
    /// The time complexity and space complexity of this operation are both O(n),
    ///
    /// When called in detached mode, it will fork at the current state frontiers.
    /// It will have the same effect as `forkAt(&self.frontiers())`.
    pub fn fork(&self) -> Self {
        Self {
            doc: self.doc.fork(),
            root_event_sub: Arc::new(Mutex::new(None)),
        }
    }

    /// Creates a new LoroDoc at a specified version (Frontiers)
    ///
    /// The created doc will only contain the history before the specified frontiers.
    #[wasm_bindgen(js_name = "forkAt")]
    pub fn fork_at(&self, frontiers: Vec<JsID>) -> JsResult<LoroDoc> {
        Ok(Self {
            doc: self.doc.fork_at(&ids_to_frontiers(frontiers)?)?,
            root_event_sub: Arc::new(Mutex::new(None)),
        })
    }

    /// Checkout the `DocState` to the latest version of `OpLog`.
    ///
    /// > The document becomes detached during a `checkout` operation.
    /// > Being `detached` implies that the `DocState` is not synchronized with the latest version of the `OpLog`.
    /// > In a detached state, the document is not editable by default, and any `import` operations will be
    /// > recorded in the `OpLog` without being applied to the `DocState`.
    ///
    /// This has the same effect as `attach`.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// const frontiers = doc.frontiers();
    /// text.insert(0, "Hello World!");
    /// doc.checkout(frontiers);
    /// // you need call `checkoutToLatest()` or `attach()` before changing the doc.
    /// doc.checkoutToLatest();
    /// text.insert(0, "Hi");
    /// ```
    ///
    /// @throws When the latest version cannot be checked out, as `attach`.
    #[wasm_bindgen(js_name = "checkoutToLatest")]
    pub fn checkout_to_latest(&self) -> JsResult<()> {
        self.doc.try_checkout_to_latest()?;
        Ok(())
    }

    /// Visit all the ancestors of the changes in causal order.
    ///
    /// @param ids - the changes to visit
    /// @param f - the callback function, return `true` to continue visiting, return `false` to stop
    #[wasm_bindgen(js_name = "travelChangeAncestors")]
    pub fn travel_change_ancestors(
        &self,
        ids: Vec<JsID>,
        f: JsTravelChangeFunction,
    ) -> JsResult<()> {
        let f: js_sys::Function = match f.dyn_into::<js_sys::Function>() {
            Ok(f) => f,
            Err(_) => return Err(JsValue::from_str("Expected a function")),
        };
        let observer = observer::Observer::new(f);
        let ids: Result<Vec<_>, _> = ids.into_iter().map(js_id_to_id).collect();
        let ids = ids?;
        self.doc
            .travel_change_ancestors(&ids, &mut |meta| {
                let res = match observer.call1(
                    &ChangeMeta {
                        lamport: meta.lamport,
                        length: meta.len as u32,
                        peer: meta.id.peer.to_string(),
                        counter: meta.id.counter,
                        deps: meta
                            .deps
                            .iter()
                            .map(|id| StringID {
                                peer: id.peer.to_string(),
                                counter: id.counter,
                            })
                            .collect(),
                        timestamp: meta.timestamp as f64,
                        message: meta.message,
                    }
                    .to_js(),
                ) {
                    Ok(v) => v,
                    Err(_) => return ControlFlow::Continue(()),
                };
                if res.as_bool().unwrap_or(true) {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(())
                }
            })
            .map_err(|e| JsValue::from(e.to_string()))
    }

    /// Find the op id spans that between the `from` version and the `to` version.
    ///
    /// You can combine it with `exportJsonInIdSpan` to get the changes between two versions.
    ///
    /// You can use it to travel all the changes from `from` to `to`. `from` and `to` are frontiers,
    /// and they can be concurrent to each other. You can use it to find all the changes related to an event:
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const docA = new LoroDoc();
    /// docA.setPeerId("1");
    /// const docB = new LoroDoc();
    ///
    /// docA.getText("text").update("Hello");
    /// docA.commit();
    /// const snapshot = docA.export({ mode: "snapshot" });
    /// let done = false;
    /// docB.subscribe(e => {
    ///   const spans = docB.findIdSpansBetween(e.from, e.to);
    ///   const changes = docB.exportJsonInIdSpan(spans.forward[0]);
    ///   console.log(changes);
    ///   // [{
    ///   //   id: "0@1",
    ///   //   timestamp: expect.any(Number),
    ///   //   deps: [],
    ///   //   lamport: 0,
    ///   //   msg: undefined,
    ///   //   ops: [{
    ///   //     container: "cid:root-text:Text",
    ///   //     counter: 0,
    ///   //     content: {
    ///   //       type: "insert",
    ///   //       pos: 0,
    ///   //       text: "Hello"
    ///   //     }
    ///   //   }]
    ///   // }]
    /// });
    /// docB.import(snapshot);
    /// ```
    #[wasm_bindgen(js_name = "findIdSpansBetween")]
    pub fn find_id_spans_between(
        &self,
        from: Vec<JsID>,
        to: Vec<JsID>,
    ) -> JsResult<JsVersionVectorDiff> {
        fn id_span_to_js(v: IdSpan) -> JsValue {
            let obj = Object::new();
            js_sys::Reflect::set(&obj, &"peer".into(), &JsValue::from(v.peer.to_string())).unwrap();
            js_sys::Reflect::set(&obj, &"counter".into(), &JsValue::from(v.counter.start)).unwrap();
            js_sys::Reflect::set(
                &obj,
                &"length".into(),
                &JsValue::from(v.counter.end - v.counter.start),
            )
            .unwrap();
            obj.into()
        }

        fn id_span_vector_to_js(v: IdSpanVector) -> JsValue {
            let arr = Array::new();
            for (peer, span) in v.iter() {
                let v = id_span_to_js(IdSpan {
                    peer: *peer,
                    counter: *span,
                });
                arr.push(&v);
            }
            arr.into()
        }

        let from = ids_to_frontiers(from)?;
        let to = ids_to_frontiers(to)?;
        let diff = self.doc.try_find_id_spans_between(&from, &to)?;
        let obj = Object::new();

        js_sys::Reflect::set(&obj, &"retreat".into(), &id_span_vector_to_js(diff.retreat)).unwrap();
        js_sys::Reflect::set(&obj, &"forward".into(), &id_span_vector_to_js(diff.forward)).unwrap();
        let v: JsValue = obj.into();
        Ok(v.into())
    }

    /// Checkout the `DocState` to a specific version.
    ///
    /// > The document becomes detached during a `checkout` operation.
    /// > Being `detached` implies that the `DocState` is not synchronized with the latest version of the `OpLog`.
    /// > In a detached state, the document is not editable, and any `import` operations will be
    /// > recorded in the `OpLog` without being applied to the `DocState`.
    ///
    /// You should call `attach` to attach the `DocState` to the latest version of `OpLog`.
    ///
    /// @param frontiers - the specific frontiers
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// const frontiers = doc.frontiers();
    /// text.insert(0, "Hello World!");
    /// doc.checkout(frontiers);
    /// console.log(doc.toJSON()); // {"text": ""}
    /// ```
    pub fn checkout(&self, frontiers: Vec<JsID>) -> JsResult<()> {
        self.doc.checkout(&ids_to_frontiers(frontiers)?)?;
        Ok(())
    }

    /// Peer ID of the current writer.
    #[wasm_bindgen(js_name = "peerId", getter)]
    pub fn peer_id(&self) -> u64 {
        self.doc.peer_id()
    }

    /// Get peer id in decimal string.
    #[wasm_bindgen(js_name = "peerIdStr", getter)]
    pub fn peer_id_str(&self) -> JsStrPeerID {
        let v: JsValue = format!("{}", self.doc.peer_id()).into();
        v.into()
    }

    /// Set the peer ID of the current writer.
    ///
    /// It must be a number, a BigInt, or a decimal string that can be parsed to a unsigned 64-bit integer.
    ///
    /// Note: use it with caution. You need to make sure there is not chance that two peers
    /// have the same peer ID. Otherwise, we cannot ensure the consistency of the document.
    #[wasm_bindgen(js_name = "setPeerId")]
    pub fn set_peer_id(&self, peer_id: JsIntoPeerID) -> JsResult<()> {
        let id = js_peer_to_peer(peer_id.into())?;
        self.doc.set_peer_id(id)?;
        Ok(())
    }

    /// Commit the cumulative auto-committed transaction.
    ///
    /// You can specify the `origin`, `timestamp`, and `message` of the commit.
    ///
    /// - The `origin` is used to mark the event
    /// - The `message` works like a git commit message, which will be recorded and synced to peers
    /// - The `timestamp` is the number of seconds that have elapsed since 00:00:00 UTC on January 1, 1970.
    ///   It defaults to `Date.now() / 1000` when timestamp recording is enabled
    ///
    /// The events will be emitted after a transaction is committed. A transaction is committed when:
    ///
    /// - `doc.commit()` is called.
    /// - `doc.export(mode)` is called.
    /// - `doc.import(data)` is called.
    /// - `doc.checkout(version)` is called.
    ///
    /// NOTE: Timestamps are forced to be in ascending order.
    /// If you commit a new change with a timestamp that is less than the existing one,
    /// the largest existing timestamp will be used instead.
    ///
    /// NOTE: The `origin` will not be persisted, but the `message` will.
    ///
    /// Behavior on empty commits:
    /// - This method is an explicit commit. If the pending transaction is empty, any provided
    ///   options (message/timestamp/origin) are swallowed and will not carry over to the next commit.
    /// - Implicit commits triggered by `export`/`checkout` act as processing barriers. If the
    ///   transaction is empty in those cases, `message`/`timestamp`/`origin` are preserved for the
    ///   next commit.
    pub fn commit(&self, options: Option<JsCommitOption>) -> JsResult<()> {
        if let Some(options) = options {
            let options = js_commit_option_to_commit_options(options)?;
            self.doc.commit_with(options);
        } else {
            self.doc.commit_with(CommitOptions::default());
        }
        Ok(())
    }

    #[wasm_bindgen(js_name = "_commitNoOpts", skip_typescript)]
    pub fn commit_no_opts(&self) {
        self.doc.commit_with(CommitOptions::default());
    }

    #[wasm_bindgen(js_name = "_pendingFlagBox", skip_typescript)]
    pub fn pending_flag_box() -> JsValue {
        get_pending_flag_box()
    }

    /// Commit the pending auto-commit transaction, enforcing `MemoryBudget.maxDocBytes`.
    ///
    /// If committing would exceed `maxDocBytes` after cache and cold-state reclamation,
    /// uncommitted operations since the budget was armed are rolled back atomically without
    /// firing subscribers and a `MemoryLimitExceededError` is thrown.
    #[wasm_bindgen(js_name = "tryCommit")]
    pub fn try_commit(&self, options: Option<JsCommitOption>) -> JsResult<()> {
        if let Some(options) = options {
            let options = js_commit_option_to_commit_options(options)?;
            self.doc.try_commit_with(options)?;
        } else {
            self.doc.try_commit()?;
        }
        Ok(())
    }

    /// Get the number of operations in the pending transaction.
    ///
    /// The pending transaction is the one that is not committed yet. It will be committed
    /// automatically after calling `doc.commit()`, `doc.export(mode)` or `doc.checkout(version)`.
    #[wasm_bindgen(js_name = "getPendingTxnLength")]
    pub fn get_pending_txn_len(&self) -> usize {
        self.doc.get_pending_txn_len()
    }

    /// Get a LoroText by container id.
    ///
    /// The object returned is a new js object each time because it need to cross
    /// the WASM boundary.
    ///
    /// If the container does not exist, an error will be thrown.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// ```
    #[wasm_bindgen(js_name = "getText")]
    pub fn get_text(&self, cid: &JsIntoContainerID) -> JsResult<LoroText> {
        let container_id = js_value_to_container_id(cid, ContainerType::Text)?;
        if !self.doc.has_container(&container_id) {
            return Err(JsValue::from_str("The container does not exist in the doc"));
        }
        ensure_expected_container_type(&container_id, ContainerType::Text)?;
        Ok(LoroText {
            handler: self.doc.get_text(container_id),
        })
    }

    /// Get a LoroMap by container id
    ///
    /// The object returned is a new js object each time because it need to cross
    /// the WASM boundary.
    ///
    /// If the container does not exist, an error will be thrown.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// ```
    #[wasm_bindgen(js_name = "getMap", skip_typescript)]
    pub fn get_map(&self, cid: &JsIntoContainerID) -> JsResult<LoroMap> {
        let container_id = js_value_to_container_id(cid, ContainerType::Map)?;
        if !self.doc.has_container(&container_id) {
            return Err(JsValue::from_str("The container does not exist in the doc"));
        }
        ensure_expected_container_type(&container_id, ContainerType::Map)?;
        Ok(LoroMap {
            handler: self.doc.get_map(container_id),
        })
    }

    /// Get a LoroList by container id
    ///
    /// The object returned is a new js object each time because it need to cross
    /// the WASM boundary.
    ///
    /// If the container does not exist, an error will be thrown.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// ```
    #[wasm_bindgen(js_name = "getList", skip_typescript)]
    pub fn get_list(&self, cid: &JsIntoContainerID) -> JsResult<LoroList> {
        let container_id = js_value_to_container_id(cid, ContainerType::List)?;
        if !self.doc.has_container(&container_id) {
            return Err(JsValue::from_str("The container does not exist in the doc"));
        }
        ensure_expected_container_type(&container_id, ContainerType::List)?;
        Ok(LoroList {
            handler: self.doc.get_list(container_id),
        })
    }

    /// Get a LoroMovableList by container id
    ///
    /// The object returned is a new js object each time because it need to cross
    /// the WASM boundary.
    ///
    /// If the container does not exist, an error will be thrown.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getMovableList("list");
    /// ```
    #[wasm_bindgen(skip_typescript)]
    pub fn getMovableList(&self, cid: &JsIntoContainerID) -> JsResult<LoroMovableList> {
        let container_id = js_value_to_container_id(cid, ContainerType::MovableList)?;
        if !self.doc.has_container(&container_id) {
            return Err(JsValue::from_str("The container does not exist in the doc"));
        }
        ensure_expected_container_type(&container_id, ContainerType::MovableList)?;
        Ok(LoroMovableList {
            handler: self.doc.get_movable_list(container_id),
        })
    }

    /// Get a LoroCounter by container id
    ///
    /// If the container does not exist, an error will be thrown.
    ///
    #[wasm_bindgen(js_name = "getCounter")]
    pub fn get_counter(&self, cid: &JsIntoContainerID) -> JsResult<LoroCounter> {
        let container_id = js_value_to_container_id(cid, ContainerType::Counter)?;
        if !self.doc.has_container(&container_id) {
            return Err(JsValue::from_str("The container does not exist in the doc"));
        }
        ensure_expected_container_type(&container_id, ContainerType::Counter)?;
        Ok(LoroCounter {
            handler: self.doc.get_counter(container_id),
        })
    }

    /// Get a LoroTree by container id
    ///
    /// The object returned is a new js object each time because it need to cross
    /// the WASM boundary.
    ///
    /// If the container does not exist, an error will be thrown.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const tree = doc.getTree("tree");
    /// ```
    #[wasm_bindgen(js_name = "getTree", skip_typescript)]
    pub fn get_tree(&self, cid: &JsIntoContainerID) -> JsResult<LoroTree> {
        let container_id = js_value_to_container_id(cid, ContainerType::Tree)?;
        if !self.doc.has_container(&container_id) {
            return Err(JsValue::from_str("The container does not exist in the doc"));
        }
        ensure_expected_container_type(&container_id, ContainerType::Tree)?;
        Ok(LoroTree {
            handler: self.doc.get_tree(container_id),
        })
    }

    /// Check if the doc contains the target container.
    ///
    /// A root container always exists, while a normal container exists
    /// if it has ever been created on the doc.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroMap, LoroText, LoroList } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// doc.setPeerId("1");
    /// const text = doc.getMap("map").setContainer("text", new LoroText());
    /// const list = doc.getMap("map").setContainer("list", new LoroList());
    /// expect(doc.isContainerExists("cid:root-map:Map")).toBe(true);
    /// expect(doc.isContainerExists("cid:0@1:Text")).toBe(true);
    /// expect(doc.isContainerExists("cid:1@1:List")).toBe(true);
    ///
    /// const doc2 = new LoroDoc();
    /// // Containers exist, as long as the history or the doc state include it
    /// doc.detach();
    /// doc2.import(doc.export({ mode: "update" }));
    /// expect(doc2.isContainerExists("cid:root-map:Map")).toBe(true);
    /// expect(doc2.isContainerExists("cid:0@1:Text")).toBe(true);
    /// expect(doc2.isContainerExists("cid:1@1:List")).toBe(true);
    /// ```
    pub fn hasContainer(&self, container_id: JsContainerID) -> bool {
        let container_id: ContainerID = match container_id.to_owned().try_into() {
            Ok(id) => id,
            Err(_) => return false,
        };
        self.doc.has_container(&container_id)
    }

    /// Get the container corresponding to the container id.
    ///
    /// If the container does not exist, it returns `undefined`.
    ///
    /// A mergeable container (created via `ensureMergeableMap` and friends) is resolvable
    /// right after it has been ensured — even before any op is written into it — for as
    /// long as the parent map's child ref is alive. A mergeable container id that was
    /// never ensured on this doc resolves to `undefined`.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// let text = doc.getText("text");
    /// const textId = text.id;
    /// text = doc.getContainerById(textId);
    /// ```
    #[wasm_bindgen(skip_typescript, js_name = "getContainerById")]
    pub fn get_container_by_id(&self, container_id: JsContainerID) -> JsResult<JsValue> {
        let container_id: ContainerID = container_id.to_owned().try_into()?;
        if !self.doc.has_container(&container_id) {
            return Ok(JsValue::UNDEFINED);
        }

        let ty = container_id.container_type();
        Ok(match ty {
            ContainerType::Map => {
                let map = self.doc.get_map(container_id);
                LoroMap { handler: map }.into()
            }
            ContainerType::List => {
                let list = self.doc.get_list(container_id);
                LoroList { handler: list }.into()
            }
            ContainerType::Text => {
                let richtext = self.doc.get_text(container_id);
                LoroText { handler: richtext }.into()
            }
            ContainerType::Tree => {
                let tree = self.doc.get_tree(container_id);
                LoroTree { handler: tree }.into()
            }
            ContainerType::MovableList => {
                let list = self.doc.get_movable_list(container_id);
                LoroMovableList { handler: list }.into()
            }
            ContainerType::Counter => {
                let counter = self.doc.get_counter(container_id);
                LoroCounter { handler: counter }.into()
            }
            ContainerType::Unknown(_) => {
                return Err(JsValue::from_str(
                    "You are attempting to get an unknown container",
                ));
            }
        })
    }

    /// Set the commit message of the next commit
    #[wasm_bindgen(js_name = "setNextCommitMessage")]
    pub fn set_next_commit_message(&self, msg: &str) {
        self.doc.set_next_commit_message(msg);
    }

    /// Set the origin of the next commit
    #[wasm_bindgen(js_name = "setNextCommitOrigin")]
    pub fn set_next_commit_origin(&self, origin: &str) {
        self.doc.set_next_commit_origin(origin);
    }

    /// Set the timestamp of the next commit
    #[wasm_bindgen(js_name = "setNextCommitTimestamp")]
    pub fn set_next_commit_timestamp(&self, timestamp: f64) {
        self.doc.set_next_commit_timestamp(timestamp as i64);
    }

    /// Set the options of the next commit
    #[wasm_bindgen(js_name = "setNextCommitOptions")]
    pub fn set_next_commit_options(&self, options: JsCommitOption) -> JsResult<()> {
        let options = js_commit_option_to_commit_options(options)?;
        self.doc.set_next_commit_options(options);
        Ok(())
    }

    /// Clear the options of the next commit
    #[wasm_bindgen(js_name = "clearNextCommitOptions")]
    pub fn clear_next_commit_options(&self) {
        self.doc.clear_next_commit_options();
    }

    /// Get deep value of the document with container id
    #[wasm_bindgen(js_name = "getDeepValueWithID")]
    pub fn get_deep_value_with_id(&self) -> JsValue {
        self.doc.get_deep_value_with_id().into()
    }

    /// Get the path from the root to the container
    #[wasm_bindgen(js_name = "getPathToContainer")]
    pub fn get_path_to_container(&self, id: JsContainerID) -> JsResult<Option<JsContainerPath>> {
        let id: ContainerID = id.to_owned().try_into()?;
        let ans = self
            .doc
            .get_path_to_container(&id)
            .map(|p| convert_container_path_to_js_value(&p));
        Ok(ans)
    }

    /// Evaluate JSONPath against a LoroDoc
    #[wasm_bindgen(js_name = "JSONPath")]
    pub fn json_path(&self, jsonpath: &str) -> JsResult<Array> {
        let ans = Array::new();
        for v in self
            .doc
            .jsonpath(jsonpath)
            .map_err(|e| JsValue::from(e.to_string()))?
            .into_iter()
        {
            ans.push(&match v {
                ValueOrHandler::Handler(h) => handler_to_js_value(h, false)?,
                ValueOrHandler::Value(v) => v.into(),
            });
        }
        Ok(ans)
    }

    /// Subscribe to changes that may affect a JSONPath query.
    ///
    /// The callback receives no query result; it is a lightweight notifier and may
    /// fire false positives so callers can debounce/throttle before running JSONPath
    /// themselves.
    #[wasm_bindgen(js_name = "subscribeJsonpath", skip_typescript)]
    pub fn subscribe_jsonpath(&self, jsonpath: &str, f: js_sys::Function) -> JsResult<JsValue> {
        let observer = observer::Observer::new(f);
        let sub = self.doc.subscribe_jsonpath(
            jsonpath,
            Arc::new(move || {
                enqueue_pending_call(observer.clone(), PendingArgs::None);
            }),
        )?;

        Ok(subscription_to_js_function_callback(sub))
    }

    /// Get the version vector of the current document state.
    ///
    /// If you checkout to a specific version, the version vector will change.
    pub fn version(&self) -> JsResult<VersionVector> {
        Ok(VersionVector(self.doc.try_state_vv()?))
    }

    /// The doc only contains the history since this version
    ///
    /// This is empty if the doc is not shallow.
    ///
    /// The ops included by the shallow history start version vector are not in the doc.
    #[wasm_bindgen(js_name = "shallowSinceVV")]
    pub fn shallow_since_vv(&self) -> VersionVector {
        VersionVector(InternalVersionVector::from_im_vv(
            &self.doc.shallow_since_vv(),
        ))
    }

    /// Check if the doc contains the full history.
    #[wasm_bindgen(js_name = "isShallow")]
    pub fn is_shallow(&self) -> bool {
        self.doc.is_shallow()
    }

    /// The doc only contains the history since this version
    ///
    /// This is empty if the doc is not shallow.
    ///
    /// The ops included by the shallow history start frontiers are not in the doc.
    #[wasm_bindgen(js_name = "shallowSinceFrontiers")]
    pub fn shallow_since_frontiers(&self) -> JsResult<JsIDs> {
        frontiers_to_ids(&self.doc.shallow_since_frontiers())
    }

    /// Get the version vector of the latest known version in OpLog.
    ///
    /// If you checkout to a specific version, this version vector will not change.
    #[wasm_bindgen(js_name = "oplogVersion")]
    pub fn oplog_version(&self) -> VersionVector {
        VersionVector(self.doc.oplog_vv())
    }

    /// Get the [frontiers](https://loro.dev/docs/advanced/version_deep_dive) of the current document state.
    ///
    /// If you checkout to a specific version, this value will change.
    pub fn frontiers(&self) -> JsResult<JsIDs> {
        frontiers_to_ids(&self.doc.state_frontiers())
    }

    /// Get the [frontiers](https://loro.dev/docs/advanced/version_deep_dive) of the latest version in OpLog.
    ///
    /// If you checkout to a specific version, this value will not change.
    #[wasm_bindgen(js_name = "oplogFrontiers")]
    pub fn oplog_frontiers(&self) -> JsResult<JsIDs> {
        frontiers_to_ids(&self.doc.oplog_frontiers())
    }

    /// Compare the version of the OpLog with the specified frontiers.
    ///
    /// This method is useful to compare the version by only a small amount of data.
    ///
    /// This method returns an integer indicating the relationship between the version of the OpLog (referred to as 'self')
    /// and the provided 'frontiers' parameter:
    ///
    /// - -1: The version of 'self' is either less than 'frontiers' or is non-comparable (parallel) to 'frontiers',
    ///        indicating that it is not definitively less than 'frontiers'.
    /// - 0: The version of 'self' is equal to 'frontiers'.
    /// - 1: The version of 'self' is greater than 'frontiers'.
    ///
    /// # Internal
    ///
    /// Frontiers cannot be compared without the history of the OpLog.
    ///
    #[wasm_bindgen(js_name = "cmpWithFrontiers")]
    pub fn cmp_with_frontiers(&self, frontiers: Vec<JsID>) -> JsResult<i32> {
        let frontiers = ids_to_frontiers(frontiers)?;
        Ok(match self.doc.cmp_with_frontiers(&frontiers) {
            Ordering::Less => -1,
            Ordering::Greater => 1,
            Ordering::Equal => 0,
        })
    }

    /// Compare the ordering of two Frontiers.
    ///
    /// It's assumed that both Frontiers are included by the doc. Otherwise, an error will be thrown.
    ///
    /// Return value:
    ///
    /// - -1: a < b
    /// - 0: a == b
    /// - 1: a > b
    /// - undefined: a ∥ b: a and b are concurrent
    #[wasm_bindgen(js_name = "cmpFrontiers")]
    pub fn cmp_frontiers(&self, a: Vec<JsID>, b: Vec<JsID>) -> JsResult<JsPartialOrd> {
        let a = ids_to_frontiers(a)?;
        let b = ids_to_frontiers(b)?;
        let c = self
            .doc
            .cmp_frontiers(&a, &b)
            .map_err(|e| JsError::new(&e.to_string()))?;
        if let Some(c) = c {
            let v: JsValue = match c {
                Ordering::Less => -1,
                Ordering::Greater => 1,
                Ordering::Equal => 0,
            }
            .into();
            Ok(v.into())
        } else {
            Ok(JsValue::UNDEFINED.into())
        }
    }

    /// Export the document based on the specified ExportMode.
    ///
    /// @param mode - The export mode to use. Can be one of:
    ///   - `{ mode: "snapshot" }`: Export a full snapshot of the document.
    ///   - `{ mode: "update", from?: VersionVector }`: Export updates from the given version vector.
    ///     If `from` is not provided, it will export the whole history of the document.
    ///   - `{ mode: "updates-in-range", spans: { id: ID, len: number }[] }`: Export updates within the specified ID spans.
    ///   - `{ mode: "shallow-snapshot", frontiers: Frontiers }`: Export a garbage-collected snapshot up to the given frontiers.
    ///
    /// @returns A byte array containing the exported data.
    ///
    /// This export commits the current local transaction before producing bytes.
    ///
    /// Snapshot and update exports do not include remote updates that are still
    /// waiting for missing causal dependencies. Use `exportPendingUpdates()` to
    /// persist those updates separately.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// doc.setPeerId("1");
    /// doc.getText("text").update("Hello World");
    ///
    /// // Export a full snapshot
    /// const snapshotBytes = doc.export({ mode: "snapshot" });
    ///
    /// // Export updates from a specific version
    /// const vv = doc.oplogVersion();
    /// doc.getText("text").update("Hello Loro");
    /// const updateBytes = doc.export({ mode: "update", from: vv });
    ///
    /// // Export a shallow snapshot that only includes the history since the frontiers
    /// const shallowBytes = doc.export({ mode: "shallow-snapshot", frontiers: doc.oplogFrontiers() });
    ///
    /// // Export updates within specific ID spans
    /// const spanBytes = doc.export({
    ///   mode: "updates-in-range",
    ///   spans: [{ id: { peer: "1", counter: 0 }, len: 10 }]
    /// });
    /// ```
    pub fn export(&self, mode: JsExportMode) -> JsResult<Vec<u8>> {
        let export_mode = js_to_export_mode(mode)
            .map_err(|e| JsValue::from_str(&format!("Invalid export mode. Error: {:?}", e)))?;
        Ok(self.doc.export(export_mode)?)
    }

    /// Export remote updates received through import APIs that are still waiting
    /// for missing causal dependencies. These differ from uncommitted local operations.
    ///
    /// Returns `undefined` when no remote updates are pending. Ordinary snapshot
    /// and update exports exclude these pending updates, so persist this result
    /// as a separate sidecar to a normal snapshot. Export errors are thrown;
    /// they are not returned as `undefined`.
    ///
    /// Restore the snapshot first, then pass the sidecar bytes to ordinary
    /// `import()`. The restored updates remain pending until later imports supply
    /// their real missing dependencies. This method only exports operations already
    /// received; it cannot supply missing predecessors.
    ///
    /// This method is read-only: it does not consume pending updates, advance the
    /// applied version vector/frontiers, emit document events, or commit a local
    /// transaction. Uncommitted local operations are excluded. Ordinary snapshot
    /// export still commits local operations as usual.
    ///
    /// Coordinate document mutations while collecting the snapshot and sidecar,
    /// and persist them as one consistent checkpoint. The two export calls do not
    /// form an atomic capture. Replace the saved checkpoint only after both exports
    /// succeed. As part of that successful replacement, `undefined` means remove
    /// any old pending sidecar. If either export throws, keep the previous checkpoint.
    ///
    /// This method does not define or advance a sync cursor or establish that the
    /// document is synced. `undefined` only means no received remote updates are
    /// currently pending.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const source = new LoroDoc();
    /// source.setPeerId("1");
    /// source.getText("text").insert(0, "base|");
    /// const baseSnapshot = source.export({ mode: "snapshot" });
    /// const beforeA = source.oplogVersion();
    /// source.getText("text").insert(5, "A");
    /// const a = source.export({ mode: "update", from: beforeA });
    /// const beforeB = source.oplogVersion();
    /// source.getText("text").insert(6, "B");
    /// const b = source.export({ mode: "update", from: beforeB });
    ///
    /// const doc = new LoroDoc();
    /// doc.import(baseSnapshot);
    /// doc.import(b); // A is missing, so B stays pending.
    /// // Coordinate checkpoint collection and storage with document mutations.
    /// let savedCheckpoint = {
    ///   snapshot: doc.export({ mode: "snapshot" }),
    ///   pending: doc.exportPendingUpdates(),
    /// };
    ///
    /// const restored = new LoroDoc();
    /// restored.import(savedCheckpoint.snapshot);
    /// if (savedCheckpoint.pending !== undefined) restored.import(savedCheckpoint.pending);
    /// console.assert(restored.getText("text").toString() === "base|");
    /// restored.import(a);
    /// console.assert(restored.getText("text").toString() === "base|AB");
    ///
    /// savedCheckpoint = {
    ///   snapshot: restored.export({ mode: "snapshot" }),
    ///   pending: restored.exportPendingUpdates(),
    /// };
    /// console.assert(savedCheckpoint.pending === undefined);
    /// // After both exports succeed, replace the checkpoint and remove its old pending sidecar.
    /// ```
    #[wasm_bindgen(js_name = "exportPendingUpdates")]
    pub fn export_pending_updates(&self) -> JsResult<Option<Vec<u8>>> {
        Ok(self.doc.export_pending_updates()?)
    }

    /// Export updates in the given range in JSON format.
    #[wasm_bindgen(js_name = "exportJsonUpdates", skip_typescript)]
    pub fn export_json_updates(
        &self,
        start_vv: JsValue,
        end_vv: JsValue,
        with_peer_compression: Option<bool>,
    ) -> JsResult<JsJsonSchema> {
        let mut json_start_vv: &InternalVersionVector = &Default::default();
        let temp_start_vv: Option<wasm_bindgen::__rt::RcRef<VersionVector>>;
        if !start_vv.is_null() && !start_vv.is_undefined() {
            temp_start_vv = Some(js_to_version_vector(start_vv)?);
            json_start_vv = &temp_start_vv.as_ref().unwrap().0;
        }
        let mut json_end_vv = &self.oplog_version().0;
        let temp_end_vv: Option<wasm_bindgen::__rt::RcRef<VersionVector>>;
        if !end_vv.is_null() && !end_vv.is_undefined() {
            temp_end_vv = Some(js_to_version_vector(end_vv)?);
            json_end_vv = &temp_end_vv.as_ref().unwrap().0;
        }
        let json_schema = self.doc.try_export_json_updates(
            json_start_vv,
            json_end_vv,
            with_peer_compression.unwrap_or(true),
        )?;

        loro_json_schema_to_js_json_schema(json_schema)
    }

    #[wasm_bindgen(js_name = "exportJsonInIdSpan", skip_typescript)]
    pub fn exportJsonInIdSpan(&self, idSpan: JsIdSpan) -> JsResult<JsValue> {
        let id_span = js_to_id_span(idSpan)?;
        // Most LoroDoc reads run in an implicit-commit barrier (export/checkout/etc.).
        // `exportJsonInIdSpan` is special: it is often called from `subscribePreCommit`,
        // where the txn lock is already held. In that case, triggering another implicit
        // commit would deadlock/panic. We skip the barrier while inside pre-commit.
        let json = if IN_PRE_COMMIT_CALLBACK.with(|f| f.get()) {
            self.doc.export_json_in_id_span(id_span)
        } else {
            self.doc
                .with_barrier(|| self.doc.export_json_in_id_span(id_span))
        };
        let s = serde_wasm_bindgen::Serializer::new().serialize_maps_as_objects(true);
        let v = json
            .serialize(&s)
            .map_err(std::convert::Into::<JsValue>::into)?;
        Ok(v)
    }

    /// Import updates from the JSON format.
    ///
    /// only supports backward compatibility but not forward compatibility.
    #[wasm_bindgen(js_name = "importJsonUpdates")]
    pub fn import_json_updates(&self, json: JsJsonSchemaOrString) -> JsResult<JsImportStatus> {
        let js_val: &JsValue = json.as_ref();
        if let Some(s) = js_val.as_string() {
            self.doc.check_import_blob_limit(s.len())?;
        }
        let json_schema = js_json_schema_to_loro_json_schema(json)?;
        let status = self.doc.import_json_updates(json_schema)?;
        Ok(import_status_to_js_value(status)?.into())
    }

    /// Import snapshot or updates into current doc.
    ///
    /// Note:
    /// - Updates within the current version will be ignored
    /// - Updates with missing dependencies will be pending until the dependencies are received
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// // get all updates of the doc
    /// const updates = doc.export({ mode: "update" });
    /// const snapshot = doc.export({ mode: "snapshot" });
    /// const doc2 = new LoroDoc();
    /// // import snapshot
    /// doc2.import(snapshot);
    /// // or import updates
    /// doc2.import(updates);
    /// ```
    pub fn import(&self, update_or_snapshot: JsUint8Array) -> JsResult<JsImportStatus> {
        let bytes = js_u8_to_bytes_checked(&self.doc, &update_or_snapshot.into())?;
        let status = self.doc.import_bytes(bytes)?;
        Ok(import_status_to_js_value(status)?.into())
    }

    /// Import a batch of updates and snapshots.
    ///
    /// It's more efficient than importing updates one by one.
    ///
    /// @deprecated Use `importBatch` instead.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// const updates = doc.export({ mode: "update" });
    /// const snapshot = doc.export({ mode: "snapshot" });
    /// const doc2 = new LoroDoc();
    /// doc2.importBatch([snapshot, updates]);
    /// ```
    #[wasm_bindgen(js_name = "importUpdateBatch")]
    pub fn import_update_batch(&self, data: JsBinaryArray) -> JsResult<JsImportStatus> {
        self.import_batch(data)
    }

    /// Import a batch of updates or snapshots.
    ///
    /// It's more efficient than importing updates one by one.
    ///
    /// A batch is not all-or-nothing. When an update fails on its own, for example
    /// with `UsedOpID` or bytes that do not decode, this throws, but the other updates
    /// are still imported and stay in the document. So an error does not mean that
    /// nothing was applied, and it does not say which update failed. Use
    /// `importBatchDetailed` to get the result of each update. An error leaves the
    /// document unchanged only when the batch failed as a whole: an update whose
    /// metadata does not decode (`decodeImportBlobMeta` throws for it) fails the batch
    /// before anything is imported, and a failure of the final checkout, which applies
    /// the batch to the state, rolls the whole batch back.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// const updates = doc.export({ mode: "update" });
    /// const snapshot = doc.export({ mode: "snapshot" });
    /// const doc2 = new LoroDoc();
    /// doc2.importBatch([snapshot, updates]);
    /// ```
    #[wasm_bindgen(js_name = "importBatch")]
    pub fn import_batch(&self, data: JsBinaryArray) -> JsResult<JsImportStatus> {
        let (array, len, total_bytes) = js_binary_array_info(data)?;
        let status = if len > 1 && total_bytes > STREAMING_BATCH_BYTES_THRESHOLD {
            let mut blobs = Vec::with_capacity(len);
            for i in 0..len {
                let item = array.get(i as u32);
                let bytes = js_u8_to_bytes_checked(&self.doc, &item)?;
                let meta = LoroDocInner::decode_import_blob_meta_bytes(bytes, false)?;
                let arr = &array;
                blobs.push((meta, move || {
                    js_u8_to_bytes_checked(&self.doc, &arr.get(i as u32))
                }));
            }
            self.doc.import_batch_with_loaders(blobs, false)?
        } else {
            let blobs = js_binary_array_to_bytes_checked(&self.doc, &array)?;
            self.doc.import_batch_bytes(blobs)?
        };
        Ok(import_status_to_js_value(status)?.into())
    }

    /// Import a batch of updates or snapshots and report what happened to each of them.
    ///
    /// It imports as `importBatch` does: any order, one state update and one event for
    /// the whole batch. Where `importBatch` throws when an update fails, this returns
    /// an `ImportBatchDetail`:
    ///
    /// - `blobs[i]` is the outcome of `data[i]`:
    ///   - `{ type: "imported", status }`: the update is in the document. `status` is
    ///     the `ImportStatus` of that update. Its `pending` ops wait for a dependency,
    ///     which a later update of the same batch may have brought.
    ///   - `{ type: "failed", error }`: the update failed on its own, and the others
    ///     were imported without it. `error` is the message `import` would throw.
    ///   - `{ type: "rolledBack" }`: see below.
    /// - `status` is the batch as a whole: `success` is everything it imported, and
    ///   `pending` is everything the document still waits for when the batch ends.
    /// - `rollbackError` is `null` unless the whole batch was rolled back.
    ///
    /// The updates of a batch reach the document state together, in one final
    /// checkout. When the state rejects it, such as a list insert past the end from a
    /// forged update, the whole batch is rolled back: the document is as it was before
    /// the call, and no event is emitted. `rollbackError` then holds the error, every
    /// update that had imported is `rolledBack`, none is `imported`, and
    /// `status.success` is empty. An update that failed on its own keeps its `failed`
    /// entry. The checkout checks the batch as a whole and cannot say which update it
    /// rejected: import the `rolledBack` ones one at a time to find it.
    ///
    /// Two differences from `importBatch`: an update whose metadata does not decode
    /// (`decodeImportBlobMeta` throws for it) is `failed` and the others are imported,
    /// where `importBatch` throws before it imports anything. When every update fails
    /// that way, nothing is imported and the document is left as it was, including an
    /// uncommitted local change. And a batch of one update is a plain `import`, which
    /// the state checks at once, so its failure is `failed` and never a rollback.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// doc.getText("text").insert(0, "Hello");
    /// const updates = doc.export({ mode: "update" });
    /// const doc2 = new LoroDoc();
    /// const detail = doc2.importBatchDetailed([updates, new Uint8Array([1, 2, 3])]);
    /// console.log(detail.blobs[0].type); // "imported"
    /// console.log(detail.blobs[1].type); // "failed"
    /// console.log(detail.rollbackError); // null
    /// ```
    #[wasm_bindgen(js_name = "importBatchDetailed")]
    pub fn import_batch_detailed(&self, data: JsBinaryArray) -> JsResult<JsImportBatchDetail> {
        let (array, len, total_bytes) = js_binary_array_info(data)?;
        let detail = if len == 0 {
            self.doc.import_batch_detailed_bytes(Vec::new())?
        } else if len > 1 && total_bytes > STREAMING_BATCH_BYTES_THRESHOLD {
            let mut blobs = Vec::with_capacity(len);
            for i in 0..len {
                let item = array.get(i as u32);
                let meta = js_u8_to_bytes_checked(&self.doc, &item)
                    .and_then(|bytes| LoroDocInner::decode_import_blob_meta_bytes(bytes, false));
                let arr = &array;
                blobs.push((meta, move || {
                    js_u8_to_bytes_checked(&self.doc, &arr.get(i as u32))
                }));
            }
            self.doc.import_batch_detailed_with_loaders(blobs, false)?
        } else {
            // Retain at most the small-batch threshold (or one blob), and share
            // each allocation between metadata and import. Failed admissions
            // stay per-blob errors rather than failing the whole batch.
            let blobs: Vec<_> = (0..len)
                .map(|i| js_u8_to_bytes_checked(&self.doc, &array.get(i as u32)))
                .collect();
            self.doc
                .import_batch_detailed_with_blob_results(blobs, false)?
        };
        Ok(import_batch_detail_to_js_value(detail)?.into())
    }

    /// Free the cached history index built for fast time-travel / checkout.
    #[wasm_bindgen(js_name = "freeHistoryCache")]
    pub fn free_history_cache(&self) {
        self.doc.free_history_cache();
    }

    /// Free cached diff calculator state kept across checkouts and edits.
    #[wasm_bindgen(js_name = "freeDiffCalculator")]
    pub fn free_diff_calculator(&self) {
        self.doc.free_diff_calculator();
    }

    /// Encode uncompacted changes into the KV change store and drop parsed ops from memory.
    ///
    /// Commits the current auto-commit transaction if active.
    #[wasm_bindgen(js_name = "compactChangeStore")]
    pub fn compact_change_store(&self) {
        self.doc.compact_change_store();
    }

    /// Configure memory watermarks, cache caps, and hard quotas for this document.
    #[wasm_bindgen(js_name = "setMemoryBudget")]
    pub fn set_memory_budget(&self, budget: JsMemoryBudget) -> JsResult<()> {
        let budget = js_to_memory_budget(budget)?;
        self.doc.set_memory_budget(budget);
        Ok(())
    }

    /// Get a snapshot of this document's current `MemoryBudget` configuration.
    #[wasm_bindgen(js_name = "getMemoryBudget")]
    pub fn get_memory_budget(&self) -> JsResult<JsMemoryBudget> {
        let budget = self.doc.memory_budget();
        Ok(memory_budget_to_js(&budget)?.into())
    }

    /// Get estimated RAM and spilled byte usage across this document's subsystems.
    #[wasm_bindgen(js_name = "memoryStats")]
    pub fn memory_stats(&self) -> JsResult<JsDocMemoryStats> {
        let stats = self.doc.memory_stats();
        Ok(doc_memory_stats_to_js(&stats)?.into())
    }

    /// Aggressively reclaim caches and demote cold container states, returning estimated freed bytes.
    #[wasm_bindgen(js_name = "reclaimMemory")]
    pub fn reclaim_memory(&self) -> f64 {
        self.doc.reclaim_memory() as f64
    }

    /// Reclaim memory and throw `MemoryLimitExceededError` if usage still exceeds `maxDocBytes`.
    #[wasm_bindgen(js_name = "tryReclaimToBudget")]
    pub fn try_reclaim_to_budget(&self) -> JsResult<JsDocMemoryStats> {
        let stats = self.doc.try_reclaim_to_budget()?;
        Ok(doc_memory_stats_to_js(&stats)?.into())
    }

    /// Get the shallow json format of the document state.
    ///
    /// Unlike `toJSON()` which recursively resolves all containers to their values,
    /// `getShallowValue()` returns container IDs as strings for any nested containers.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// const tree = doc.getTree("tree");
    /// const map = doc.getMap("map");
    /// const shallowValue = doc.getShallowValue();
    /// console.log(shallowValue);
    /// // {
    /// //   list: 'cid:root-list:List',
    /// //   tree: 'cid:root-tree:Tree',
    /// //   map: 'cid:root-map:Map'
    /// // }
    ///
    /// // It points to the same container as `list`
    /// const listB = doc.getContainerById(shallowValue.list);
    /// ```
    #[wasm_bindgen(js_name = "getShallowValue")]
    pub fn get_shallow_value(&self) -> JsResult<JsLoroRootShallowValue> {
        let json = self.doc.get_value();
        let v: JsValue = json.into();
        Ok(v.into())
    }

    /// Get the json format of the entire document state.
    ///
    /// Unlike `getShallowValue()` which returns container IDs as strings,
    /// `toJSON()` recursively resolves all containers to their actual values.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText, LoroMap } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, "Hello");
    /// const text = list.insertContainer(0, new LoroText());
    /// text.insert(0, "Hello");
    /// const map = list.insertContainer(1, new LoroMap());
    /// map.set("foo", "bar");
    /// console.log(doc.toJSON());
    /// // {"list": ["Hello", {"foo": "bar"}]}
    /// ```
    #[wasm_bindgen(js_name = "toJSON")]
    pub fn to_json(&self) -> JsResult<JsValue> {
        to_json::doc_to_json_js_value(&self.doc)
    }

    /// Subscribe to the changes of the loro document. The function will be called when the
    /// transaction is committed and after importing updates/snapshot from remote.
    ///
    /// Returns a subscription callback, which can be used to unsubscribe.
    ///
    /// The events will be emitted after a transaction is committed. A transaction is committed when:
    ///
    /// - `doc.commit()` is called.
    /// - `doc.export(mode)` is called.
    /// - `doc.import(data)` is called.
    /// - `doc.checkout(version)` is called.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// const sub = doc.subscribe((event)=>{
    ///     console.log(event);
    /// });
    /// text.insert(0, "Hello");
    /// // the events will be emitted when `commit()` is called.
    /// doc.commit();
    /// // unsubscribe
    /// sub();
    /// ```
    // TODO: convert event and event sub config
    #[wasm_bindgen(skip_typescript)]
    pub fn subscribe(&self, f: js_sys::Function) -> JsValue {
        let observer = observer::Observer::new(f);
        let mut sub_state = self.root_event_sub.lock().unwrap();
        if sub_state.is_none() {
            let root_sub_set_clone = Arc::clone(&self.root_event_sub);
            let set = SubscriberSetWithQueue::new();
            let set_weak = set.downgrade();
            let rust_sub = self.doc.subscribe_root(Arc::new(move |e| {
                let Some(set) = set_weak.clone().upgrade() else {
                    return;
                };
                if set.inner().is_empty() {
                    let removed = root_sub_set_clone.lock().unwrap().take();
                    drop(removed);
                    return;
                }
                match diff_event_to_js_value(e, false) {
                    Ok(event) => set.emit(&(), SafeJsValue(event)),
                    Err(e) => console_error!("Failed to convert event: {:?}", e),
                }
                if set.inner().is_empty() {
                    let removed = root_sub_set_clone.lock().unwrap().take();
                    drop(removed);
                }
            }));
            *sub_state = Some(RootEventSubState {
                set,
                _rust_sub: rust_sub,
            });
        }

        let state_ref = sub_state.as_mut().unwrap();
        let (sub, activate) = state_ref.set.inner().insert(
            (),
            Box::new(move |e| {
                let ob = observer.clone();
                put_js_value_in_pending_queue(ob, e.0.clone());
                true
            }),
        );
        activate();
        drop(sub_state);

        let root_sub_for_unsub = Arc::clone(&self.root_event_sub);
        subscription_to_js_function_callback_with_cleanup(sub, move || {
            let removed = {
                let mut guard = root_sub_for_unsub.lock().unwrap();
                if guard
                    .as_ref()
                    .is_some_and(|state| state.set.inner().is_empty())
                {
                    guard.take()
                } else {
                    None
                }
            };
            drop(removed);
        })
    }

    /// Subscribe the updates from local edits
    #[wasm_bindgen(js_name = "subscribeLocalUpdates", skip_typescript)]
    pub fn subscribe_local_updates(&self, f: js_sys::Function) -> JsValue {
        let observer = observer::Observer::new(f);
        let sub = self.doc.subscribe_local_update(Box::new(move |e| {
            let bytes = copy_bytes_to_js(e.as_slice());
            put_js_value_in_pending_queue(observer.clone(), bytes);
            true
        }));

        subscription_to_js_function_callback(sub)
    }

    /// Debug the size of the history
    #[wasm_bindgen(js_name = "debugHistory")]
    pub fn debug_history(&self) {
        let borrow_mut = &self.doc;
        let oplog = borrow_mut.oplog().lock();
        console_log!("{:#?}", oplog.diagnose_size());
    }

    /// Get the number of changes in the oplog.
    pub fn changeCount(&self) -> usize {
        let borrow_mut = &self.doc;
        let oplog = borrow_mut.oplog().lock();
        oplog.len_changes()
    }

    /// Get the number of ops in the oplog.
    pub fn opCount(&self) -> usize {
        self.doc.len_ops()
    }

    /// Get all of changes in the oplog.
    ///
    /// Note: this method is expensive when the oplog is large. O(n)
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// const changes = doc.getAllChanges();
    ///
    /// for (let [peer, c] of changes.entries()){
    ///     console.log("peer: ", peer);
    ///     for (let change of c){
    ///         console.log("change: ", change);
    ///     }
    /// }
    /// ```
    #[wasm_bindgen(js_name = "getAllChanges")]
    pub fn get_all_changes(&self) -> JsChanges {
        let borrow_mut = &self.doc;
        let oplog = borrow_mut.oplog().lock();
        let mut changes: FxHashMap<PeerID, Vec<ChangeMeta>> = FxHashMap::default();
        oplog.change_store().visit_all_changes(&mut |c| {
            let change_meta = ChangeMeta {
                lamport: c.lamport(),
                length: c.atom_len() as u32,
                peer: c.peer().to_string(),
                counter: c.id().counter,
                deps: c
                    .deps()
                    .iter()
                    .map(|dep| StringID {
                        peer: dep.peer.to_string(),
                        counter: dep.counter,
                    })
                    .collect(),
                timestamp: c.timestamp() as f64,
                message: c.message().cloned(),
            };
            changes.entry(c.peer()).or_default().push(change_meta);
        });

        let ans = js_sys::Map::new();
        for (peer_id, changes) in changes {
            let row = js_sys::Array::new_with_length(changes.len() as u32);
            for (i, change) in changes.iter().enumerate() {
                row.set(i as u32, change.to_js());
            }
            ans.set(&peer_id.to_string().into(), &row);
        }

        let value: JsValue = ans.into();
        value.into()
    }

    /// Get the change that contains the specific ID
    #[wasm_bindgen(js_name = "getChangeAt")]
    pub fn get_change_at(&self, id: JsID) -> JsResult<JsChange> {
        let id = js_id_to_id(id)?;
        let borrow_mut = &self.doc;
        let oplog = borrow_mut.oplog().lock();
        let change = oplog
            .try_get_change_at(id)?
            .ok_or_else(|| JsError::new(&format!("Change {:?} not found", id)))?;
        let change = ChangeMeta {
            lamport: change.lamport(),
            length: change.atom_len() as u32,
            peer: change.peer().to_string(),
            counter: change.id().counter,
            deps: change
                .deps()
                .iter()
                .map(|dep| StringID {
                    peer: dep.peer.to_string(),
                    counter: dep.counter,
                })
                .collect(),
            timestamp: change.timestamp() as f64,
            message: change.message().cloned(),
        };
        Ok(change.to_js().into())
    }

    /// Get the change of with specific peer_id and lamport <= given lamport
    #[wasm_bindgen(js_name = "getChangeAtLamport")]
    pub fn get_change_at_lamport(
        &self,
        peer_id: &str,
        lamport: u32,
    ) -> JsResult<JsChangeOrUndefined> {
        let borrow_mut = &self.doc;
        let oplog = borrow_mut.oplog().lock();
        let peer_id = peer_id
            .parse()
            .map_err(|_| JsValue::from_str(ID_CONVERT_ERROR))?;
        let change = oplog.try_get_change_with_lamport_lte(peer_id, lamport)?;
        let Some(change) = change else {
            return Ok(JsValue::UNDEFINED.into());
        };

        let change = ChangeMeta {
            lamport: change.lamport(),
            length: change.atom_len() as u32,
            peer: change.peer().to_string(),
            counter: change.id().counter,
            deps: change
                .deps()
                .iter()
                .map(|dep| StringID {
                    peer: dep.peer.to_string(),
                    counter: dep.counter,
                })
                .collect(),
            timestamp: change.timestamp() as f64,
            message: change.message().cloned(),
        };
        Ok(change.to_js().into())
    }

    /// Get all ops of the change that contains the specific ID
    #[wasm_bindgen(js_name = "getOpsInChange")]
    pub fn get_ops_in_change(&self, id: JsID) -> JsResult<Vec<JsValue>> {
        let id = js_id_to_id(id)?;
        let borrow_mut = &self.doc;
        let oplog = borrow_mut.oplog().lock();

        let serializer =
            serde_wasm_bindgen::Serializer::new().serialize_large_number_types_as_bigints(true);

        let change = oplog
            .try_get_remote_change_at(id)?
            .ok_or_else(|| JsError::new(&format!("Change {:?} not found", id)))?;
        let ops = change
            .ops()
            .iter()
            .map(|op| op.serialize(&serializer))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(ops)
    }

    /// Convert frontiers to a version vector
    ///
    /// Learn more about frontiers and version vector [here](https://loro.dev/docs/advanced/version_deep_dive)
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// const frontiers = doc.frontiers();
    /// const version = doc.frontiersToVV(frontiers);
    /// ```
    #[wasm_bindgen(js_name = "frontiersToVV")]
    pub fn frontiers_to_vv(&self, frontiers: Vec<JsID>) -> JsResult<VersionVector> {
        let frontiers = ids_to_frontiers(frontiers)?;
        self.doc
            .try_frontiers_to_vv(&frontiers)?
            .map(VersionVector)
            .ok_or_else(|| JsError::new("Frontiers not found").into())
    }

    /// Convert a version vector to frontiers
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// const version = doc.version();
    /// const frontiers = doc.vvToFrontiers(version);
    /// ```
    #[wasm_bindgen(js_name = "vvToFrontiers")]
    pub fn vv_to_frontiers(&self, vv: &VersionVector) -> JsResult<JsIDs> {
        let f = self.doc.try_vv_to_frontiers(&vv.0)?;
        frontiers_to_ids(&f)
    }

    /// Get the value or container at the given path
    ///
    /// The path can be specified in different ways depending on the container type:
    ///
    /// For Tree:
    /// 1. Using node IDs: `tree/{node_id}/property`
    /// 2. Using indices: `tree/0/1/property`
    ///
    /// For List and MovableList:
    /// - Using indices: `list/0` or `list/1/property`
    ///
    /// For Map:
    /// - Using keys: `map/key` or `map/nested/property`
    ///
    /// For tree structures, index-based paths follow depth-first traversal order.
    /// The indices start from 0 and represent the position of a node among its siblings.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// map.set("key", 1);
    /// console.log(doc.getByPath("map/key")); // 1
    /// console.log(doc.getByPath("map"));     // LoroMap
    /// ```
    #[wasm_bindgen(js_name = "getByPath")]
    pub fn get_by_path(&self, path: &str) -> JsResult<JsValueOrContainerOrUndefined> {
        let ans = self.doc.get_by_str_path(path);
        let v: JsValue = match ans {
            Some(ValueOrHandler::Handler(h)) => handler_to_js_value(h, false)?,
            Some(ValueOrHandler::Value(v)) => v.into(),
            None => JsValue::UNDEFINED,
        };
        Ok(v.into())
    }

    /// Get the absolute position of the given Cursor
    ///
    /// @example
    /// ```ts
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "123");
    /// const pos0 = text.getCursor(0, 0);
    /// {
    ///    const ans = doc.getCursorPos(pos0!);
    ///    expect(ans.offset).toBe(0);
    /// }
    /// text.insert(0, "1");
    /// {
    ///    const ans = doc.getCursorPos(pos0!);
    ///    expect(ans.offset).toBe(1);
    /// }
    /// ```
    pub fn getCursorPos(&self, cursor: &Cursor) -> JsResult<JsCursorQueryAns> {
        let ans = match self.doc.try_get_cursor_pos(&cursor.pos) {
            Ok(ans) => ans,
            Err(loro_internal::LoroError::NotFoundError(msg))
                if msg.contains("history is cleared") =>
            {
                console_warn!(
                    "Cannot find cursor position because the related history is cleared: {msg}"
                );
                return Ok(JsValue::UNDEFINED.into());
            }
            Err(loro_internal::LoroError::NotFoundError(_)) => {
                return Ok(JsValue::UNDEFINED.into());
            }
            Err(err) => return Err(err.into()),
        };

        let obj = Object::new();
        let update = ans.update.map(|u| Cursor { pos: u });
        if let Some(update) = update {
            let update_value: JsValue = update.into();
            Reflect::set(&obj, &JsValue::from_str("update"), &update_value)?;
        }
        Reflect::set(
            &obj,
            &JsValue::from_str("offset"),
            &JsValue::from(ans.current.pos),
        )?;
        Reflect::set(
            &obj,
            &JsValue::from_str("side"),
            &JsValue::from(ans.current.side.to_i32()),
        )?;
        Ok(JsValue::from(obj).into())
    }

    /// Gets container IDs modified in the given ID range.
    ///
    /// **NOTE:** This method will implicitly commit.
    ///
    /// This method identifies which containers were affected by changes in a given range of operations.
    /// It can be used together with `doc.travelChangeAncestors()` to analyze the history of changes
    /// and determine which containers were modified by each change.
    ///
    /// @param id - The starting ID of the change range
    /// @param len - The length of the change range to check
    /// @returns An array of container IDs that were modified in the given range
    pub fn getChangedContainersIn(&self, id: JsID, len: usize) -> JsResult<Vec<JsContainerID>> {
        let id = js_id_to_id(id)?;
        Ok(self
            .doc
            .try_get_changed_containers_in(id, len)?
            .into_iter()
            .map(|cid| {
                let v: JsValue = (&cid).into();
                v.into()
            })
            .collect())
    }

    /// Revert the document to the given frontiers.
    ///
    /// The doc will not become detached when using this method. Instead, it will generate a series
    /// of operations to revert the document to the given version.
    ///
    /// @example
    /// ```ts
    /// const doc = new LoroDoc();
    /// doc.setPeerId("1");
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// doc.commit();
    /// doc.revertTo([{ peer: "1", counter: 1 }]);
    /// expect(doc.getText("text").toString()).toBe("He");
    /// ```
    #[wasm_bindgen(js_name = "revertTo")]
    pub fn revert_to(&self, frontiers: Vec<JsID>) -> JsResult<()> {
        let frontiers = ids_to_frontiers(frontiers)?;
        self.doc.revert_to(&frontiers)?;
        Ok(())
    }

    /// Apply a batch of diff to the document
    ///
    /// A diff batch represents a set of changes between two versions of the document.
    /// You can calculate a diff batch using `doc.diff()`.
    ///
    /// Changes are associated with container IDs. During diff application, if new containers were created in the source
    /// document, they will be assigned fresh IDs in the target document. Loro automatically handles remapping these
    /// container IDs from their original IDs to the new IDs as the diff is applied.
    ///
    /// @example
    /// ```ts
    /// const doc1 = new LoroDoc();
    /// const doc2 = new LoroDoc();
    ///
    /// // Make some changes to doc1
    /// const text = doc1.getText("text");
    /// text.insert(0, "Hello");
    ///
    /// // Calculate diff between empty and current state
    /// const diff = doc1.diff([], doc1.frontiers());
    ///
    /// // Apply changes to doc2
    /// doc2.applyDiff(diff);
    /// console.log(doc2.getText("text").toString()); // "Hello"
    /// ```
    ///
    /// Pass `{ fullState: true }` when applying the result of `doc.diff()` to a document that may
    /// keep hidden state for a mergeable child the diff makes visible again (e.g. applying
    /// `doc.diff(afterDelete, beforeDelete)` to `doc` itself or to a copy of it). The child's
    /// entry is then read as its full content and aligned with that hidden state. Without it
    /// (the default), entries are applied as increments, which is right for events forwarded to
    /// a document that shares the source's hidden state. Never pass it for events from local
    /// commits; see `ApplyDiffOptions.fullState`.
    ///
    /// ```ts
    /// const text = doc.getMap("m").ensureMergeableText("t");
    /// text.insert(0, "hello");
    /// const before = doc.frontiers();
    /// doc.getMap("m").delete("t");
    /// doc.applyDiff(doc.diff(doc.frontiers(), before), { fullState: true });
    /// console.log(doc.getMap("m").get("t").toString()); // "hello"
    /// ```
    #[wasm_bindgen(js_name = "applyDiff")]
    pub fn apply_diff(
        &self,
        diff: JsDiffBatch,
        options: Option<JsApplyDiffOptions>,
    ) -> JsResult<()> {
        let full_state = match options {
            Some(options) => {
                let full_state = Reflect::get(&options, &JsValue::from_str("fullState"))?;
                if full_state.is_undefined() || full_state.is_null() {
                    false
                } else {
                    full_state
                        .as_bool()
                        .ok_or("`fullState` must be a boolean")?
                }
            }
            None => false,
        };
        let diff: JsValue = diff.into();
        let arr: js_sys::Array = diff.into();
        let mut cid_to_events = FxHashMap::default();
        let mut order = Vec::default();
        for entry in js_sys::Array::iter(&arr) {
            let entry = entry.unchecked_into::<js_sys::Array>();
            let cid = entry.get(0);
            let cid: ContainerID = cid
                .as_string()
                .ok_or("Expected string key")?
                .as_str()
                .try_into()
                .map_err(|_| "Failed to convert key")?;
            let diff = entry.get(1);
            let diff = js_diff_to_inner_diff(diff)?;
            order.push(cid.clone());
            cid_to_events.insert(cid, diff);
        }
        self.doc
            .apply_diff(DiffBatch::from_parts(cid_to_events, order, full_state))?;
        Ok(())
    }

    /// Calculate the differences between two frontiers
    ///
    /// The entries in the returned object are sorted by causal order: the creation of a child container will be
    /// presented before its use.
    #[wasm_bindgen(skip_typescript)]
    pub fn diff(
        &self,
        from: Vec<JsID>,
        to: Vec<JsID>,
        for_json: Option<bool>,
    ) -> JsResult<JsDiffBatch> {
        let from = ids_to_frontiers(from)?;
        let to = ids_to_frontiers(to)?;
        let diff = self.doc.diff(&from, &to)?;
        let arr = js_sys::Array::new();
        for (id, d) in diff.iter() {
            // A container of a type unknown to this version (created by a
            // newer loro-crdt) has no readable diff. Applying its entry is a
            // no-op, also for a full state, so it can be left out.
            if matches!(d, loro_internal::event::Diff::Unknown) {
                continue;
            }
            let entry = js_sys::Array::new();
            let id_str = id.to_string();
            let v = resolved_diff_to_js(d, for_json.unwrap_or(true))?;
            entry.push(&id_str.into());
            entry.push(&v);
            arr.push(&entry.into());
        }
        let v: JsValue = arr.into();
        Ok(v.into())
    }

    /// Get the pending operations from the current transaction in JSON format
    ///
    /// This method returns a JSON representation of operations that have been applied
    /// but not yet committed in the current transaction.
    ///
    /// It will use the same data format as `doc.exportJsonUpdates()`
    ///
    /// @example
    /// ```ts
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// // Get pending ops before commit
    /// const pendingOps = doc.getPendingOpsFromCurrentTxnAsJson();
    /// doc.commit();
    /// const emptyOps = doc.getPendingOpsFromCurrentTxnAsJson(); // this is undefined
    /// ```
    pub fn getUncommittedOpsAsJson(&self) -> JsResult<Option<JsJsonSchema>> {
        let json_schema = self.doc.get_uncommitted_ops_as_json();
        json_schema
            .map(loro_json_schema_to_js_json_schema)
            .transpose()
    }

    #[wasm_bindgen(js_name = "subscribeFirstCommitFromPeer", skip_typescript)]
    pub fn subscribe_first_commit_from_peer(&self, f: js_sys::Function) -> JsValue {
        let observer = observer::Observer::new(f);
        let sub = self
            .doc
            .subscribe_first_commit_from_peer(Box::new(move |e| {
                let obj = js_sys::Object::new();
                Reflect::set(&obj, &"peer".into(), &e.peer.to_string().into()).unwrap();
                let js_value: JsValue = obj.into();
                put_js_value_in_pending_queue(observer.clone(), js_value);
                true
            }));

        subscription_to_js_function_callback(sub)
    }

    /// Subscribe to the pre-commit event.
    ///
    /// The callback will be called when the changes are committed but not yet applied to the OpLog.
    /// You can modify the commit message and timestamp in the callback by `ChangeModifier`.
    #[wasm_bindgen(js_name = "subscribePreCommit", skip_typescript)]
    pub fn subscribe_pre_commit(&self, f: js_sys::Function) -> JsValue {
        let observer = observer::Observer::new(f);
        let sub = self.doc.subscribe_pre_commit(Box::new(move |e| {
            let obj = js_sys::Object::new();
            Reflect::set(
                &obj,
                &"changeMeta".into(),
                &ChangeMeta::from_loro(&e.change_meta).to_js(),
            )
            .unwrap();
            Reflect::set(&obj, &"origin".into(), &JsValue::from_str(&e.origin)).unwrap();
            Reflect::set(
                &obj,
                &"modifier".into(),
                &ChangeModifier(e.modifier.clone()).into(),
            )
            .unwrap();
            let res = IN_PRE_COMMIT_CALLBACK.with(|f| {
                let prev = f.replace(true);
                let res = observer.call1(&obj.into());
                f.set(prev);
                res
            });
            if let Err(e) = res {
                console_error!("Error: {:?}", e);
            }
            true
        }));

        subscription_to_js_function_callback(sub)
    }

    /// Delete all content from a root container and hide it from the document.
    ///
    /// When a root container is empty and hidden:
    /// - It won't show up in `get_deep_value()` results
    /// - It won't be included in document snapshots
    ///
    /// Only works on root containers (containers without parents).
    pub fn deleteRootContainer(&self, cid: JsContainerID) -> JsResult<()> {
        let cid: ContainerID = cid.to_owned().try_into()?;
        self.doc.delete_root_container(cid);
        Ok(())
    }

    /// Set whether to hide empty root containers.
    ///
    /// @example
    /// ```ts
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// console.log(doc.toJSON()); // { map: {} }
    /// doc.setHideEmptyRootContainers(true);
    /// console.log(doc.toJSON()); // {}
    /// ```
    pub fn setHideEmptyRootContainers(&self, hide: bool) -> JsResult<()> {
        self.doc.set_hide_empty_root_containers(hide);
        Ok(())
    }
}

enum PendingArgs {
    None,
    One(SafeJsValue),
    Three([SafeJsValue; 3]),
}

struct PendingCall {
    observer: observer::Observer,
    args: PendingArgs,
}

struct PendingEvent {
    queue: VecDeque<PendingCall>,
    check_scheduled: bool,
}

#[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
mod pending_store {
    use super::{PendingCall, PendingEvent};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    // SAFETY: `wasm32` without the `atomics` target feature is single-threaded.
    struct SingleThread<T>(T);
    unsafe impl<T> Sync for SingleThread<T> {}

    static PENDING: SingleThread<RefCell<PendingEvent>> =
        SingleThread(RefCell::new(PendingEvent {
            queue: VecDeque::new(),
            check_scheduled: false,
        }));
    static HAS_PENDING_EVENTS: SingleThread<Cell<bool>> = SingleThread(Cell::new(false));
    static IS_CALLING: SingleThread<Cell<bool>> = SingleThread(Cell::new(false));

    #[inline(always)]
    pub(super) fn push(call: PendingCall) -> (bool, bool) {
        let mut pending = PENDING.0.borrow_mut();
        pending.queue.push_back(call);
        let was_active = HAS_PENDING_EVENTS.0.replace(true);
        let was_scheduled = std::mem::replace(&mut pending.check_scheduled, true);
        (was_scheduled, was_active)
    }

    #[inline(always)]
    pub(super) fn clear_scheduled_and_check_missed() -> bool {
        let mut pending = PENDING.0.borrow_mut();
        pending.check_scheduled = false;
        !pending.queue.is_empty()
    }

    #[inline(always)]
    pub(super) fn try_enter_drain() -> bool {
        if !HAS_PENDING_EVENTS.0.get() || IS_CALLING.0.replace(true) {
            return false;
        }
        true
    }

    #[inline(always)]
    pub(super) fn pop_or_finish_drain() -> Option<PendingCall> {
        let mut pending = PENDING.0.borrow_mut();
        match pending.queue.pop_front() {
            Some(call) => Some(call),
            None => {
                HAS_PENDING_EVENTS.0.set(false);
                IS_CALLING.0.set(false);
                None
            }
        }
    }
}

#[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
mod pending_store {
    use super::{PendingCall, PendingEvent};
    use std::collections::VecDeque;
    use std::sync::{
        atomic::{self, AtomicBool},
        Mutex,
    };

    static GLOBAL_PENDING_EVENTS: Mutex<PendingEvent> = Mutex::new(PendingEvent {
        queue: VecDeque::new(),
        check_scheduled: false,
    });
    static HAS_PENDING_EVENTS: AtomicBool = AtomicBool::new(false);
    static IS_CALLING: AtomicBool = AtomicBool::new(false);

    #[inline(always)]
    pub(super) fn push(call: PendingCall) -> (bool, bool) {
        let mut pending = GLOBAL_PENDING_EVENTS.lock().unwrap();
        pending.queue.push_back(call);
        let was_active = HAS_PENDING_EVENTS.swap(true, atomic::Ordering::AcqRel);
        let was_scheduled = std::mem::replace(&mut pending.check_scheduled, true);
        (was_scheduled, was_active)
    }

    #[inline(always)]
    pub(super) fn clear_scheduled_and_check_missed() -> bool {
        let mut pending = GLOBAL_PENDING_EVENTS.lock().unwrap();
        pending.check_scheduled = false;
        !pending.queue.is_empty()
    }

    #[inline(always)]
    pub(super) fn try_enter_drain() -> bool {
        if !HAS_PENDING_EVENTS.load(atomic::Ordering::Acquire)
            || IS_CALLING.swap(true, atomic::Ordering::Acquire)
        {
            return false;
        }
        true
    }

    #[inline(always)]
    pub(super) fn pop_or_finish_drain() -> Option<PendingCall> {
        let mut pending = GLOBAL_PENDING_EVENTS.lock().unwrap();
        match pending.queue.pop_front() {
            Some(call) => Some(call),
            None => {
                HAS_PENDING_EVENTS.store(false, atomic::Ordering::Release);
                IS_CALLING.store(false, atomic::Ordering::Release);
                None
            }
        }
    }
}

thread_local! {
    static PENDING_CHECK_CLOSURE: Closure<dyn FnMut() -> bool> = Closure::new(|| {
        let missed = pending_store::clear_scheduled_and_check_missed();
        if missed {
            console_error!("[LORO_INTERNAL_ERROR] Event not called");
        }
        missed
    });
}

fn schedule_pending_event_check() {
    PENDING_CHECK_CLOSURE.with(|closure| {
        schedule_pending_check(closure.as_ref());
    });
}

fn enqueue_pending_call(observer: observer::Observer, args: PendingArgs) {
    let (was_scheduled, was_active) = pending_store::push(PendingCall { observer, args });
    if !was_scheduled {
        schedule_pending_event_check();
    } else if !was_active {
        set_pending_flag(true);
    }
}

pub(crate) fn put_js_value_in_pending_queue(observer: observer::Observer, value: JsValue) {
    enqueue_pending_call(observer, PendingArgs::One(SafeJsValue(value)));
}

fn put_event_in_pending_queue(ob: observer::Observer, event: DiffEvent) {
    match diff_event_to_js_value(event, false) {
        Ok(event) => put_js_value_in_pending_queue(ob, event),
        Err(e) => console_error!("Failed to convert event: {:?}", e),
    }
}

#[wasm_bindgen]
pub fn callPendingEvents() {
    if !pending_store::try_enter_drain() {
        return;
    }

    while let Some(PendingCall { observer, args }) = pending_store::pop_or_finish_drain() {
        let result = match args {
            PendingArgs::None => observer.call0(),
            PendingArgs::One(arg) => observer.call1(&arg.0),
            PendingArgs::Three([a, b, c]) => observer.call3(&a.0, &b.0, &c.0),
        };
        if let Err(error) = result {
            throw_error_after_micro_task(error);
        }
    }
    set_pending_flag(false);
}

impl Default for LoroDoc {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LoroDoc {
    fn drop(&mut self) {
        self.doc.commit_then_renew();
        callPendingEvents();
    }
}

fn js_commit_option_to_commit_options(options: JsCommitOption) -> JsResult<CommitOptions> {
    if !options.is_object() {
        return Err(JsValue::from_str("Commit options must be an object"));
    }
    let origin: Option<String> = Reflect::get(&options, &JsValue::from_str("origin"))
        .ok()
        .and_then(|x| x.as_string());
    let timestamp: Option<f64> = Reflect::get(&options, &JsValue::from_str("timestamp"))
        .ok()
        .and_then(|x| x.as_f64());
    let message: Option<String> = Reflect::get(&options, &JsValue::from_str("message"))
        .ok()
        .and_then(|x| x.as_string());

    let mut options = CommitOptions::default();
    options.set_origin(origin.as_deref());
    options.set_timestamp(timestamp.map(|x| x as i64));
    if let Some(msg) = message {
        options = options.commit_msg(&msg);
    }
    Ok(options)
}

fn diff_event_to_js_value(event: DiffEvent, for_json: bool) -> JsResult<JsValue> {
    let obj = js_sys::Object::new();
    Reflect::set(&obj, &"by".into(), &event.event_meta.by.to_string().into())?;
    let origin: &str = &event.event_meta.origin;
    Reflect::set(&obj, &"origin".into(), &JsValue::from_str(origin))?;
    if let Some(t) = event.current_target.as_ref() {
        Reflect::set(&obj, &"currentTarget".into(), &t.to_string().into())?;
    }

    // Containers of a type unknown to this version (created by a newer Loro)
    // have no readable diff, and a diff holding one as a child value cannot be
    // converted either. Skip those container events, but keep the others.
    let events = js_sys::Array::new();
    for &event in event.events.iter() {
        if matches!(event.diff, loro_internal::event::Diff::Unknown) {
            continue;
        }
        match container_diff_to_js_value(event, for_json) {
            Ok(v) => {
                events.push(&v);
            }
            Err(e) => console_error!("Skipped the event of container {}: {:?}", event.id, e),
        }
    }

    Reflect::set(&obj, &"events".into(), &events.into())?;
    Reflect::set(
        &obj,
        &"from".into(),
        &frontiers_to_ids(&event.event_meta.from)?.into(),
    )?;
    Reflect::set(
        &obj,
        &"to".into(),
        &frontiers_to_ids(&event.event_meta.to)?.into(),
    )?;
    Ok(obj.into())
}

/// /**
///  * The concrete event of Loro.
///  */
/// export interface LoroEvent {
///   /**
///    * The container ID of the event's target.
///    */
///   target: ContainerID;
///   diff: Diff;
///   /**
///    * The absolute path of the event's emitter, which can be an index of a list container or a key of a map container.
///    */
///   path: Path;
/// }
///
fn container_diff_to_js_value(
    event: &loro_internal::ContainerDiff,
    for_json: bool,
) -> JsResult<JsValue> {
    let obj = js_sys::Object::new();
    Reflect::set(&obj, &"target".into(), &event.id.to_string().into())?;
    Reflect::set(
        &obj,
        &"diff".into(),
        &resolved_diff_to_js(&event.diff, for_json)?,
    )?;
    Reflect::set(
        &obj,
        &"path".into(),
        &convert_container_path_to_js_value(&event.path),
    )?;
    Ok(obj.into())
}

fn convert_container_path_to_js_value(path: &[(ContainerID, Index)]) -> JsContainerPath {
    let arr = Array::new();
    for p in path.iter() {
        arr.push(&p.1.clone().into());
    }
    let v: JsValue = arr.into();
    v.into()
}

/// The handler of a text container. It supports rich text CRDT.
///
/// Learn more at https://loro.dev/docs/tutorial/text
#[derive(Clone)]
#[wasm_bindgen]
pub struct LoroText {
    handler: TextHandler,
}

#[derive(Serialize, Deserialize)]
struct MarkRange {
    start: usize,
    end: usize,
}

#[wasm_bindgen]
impl LoroText {
    /// Create a new detached LoroText (not attached to any LoroDoc).
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            handler: TextHandler::new_detached(),
        }
    }

    /// "Text"
    pub fn kind(&self) -> JsTextStr {
        JsValue::from_str("Text").into()
    }

    /// Iterate each text span(internal storage unit)
    ///
    /// The callback function will be called for each span in the text.
    /// If the callback returns `false`, the iteration will stop.
    ///
    /// The current text chunks are snapshotted before callbacks run, so the callback
    /// may read or mutate the document without re-entering internal state locks.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// text.iter((str) => (console.log(str), true));
    /// ```
    pub fn iter(&self, callback: JsTextIterCallback) -> JsResult<()> {
        let callback: JsValue = callback.into();
        let callback: js_sys::Function = match callback.dyn_into() {
            Ok(f) => f,
            Err(_) => return Err(JsError::new("Invalid callback").into()),
        };
        let context = JsValue::NULL;
        self.handler.iter(|c| {
            let result = match callback.call1(&context, &JsValue::from(c)) {
                Ok(v) => v,
                Err(_) => return true,
            };
            match result.as_bool() {
                Some(true) => true,
                Some(false) => false,
                None => true,
            }
        });
        Ok(())
    }

    /// Update the current text to the target text.
    ///
    /// It will calculate the minimal difference and apply it to the current text.
    /// It uses Myers' diff algorithm to compute the optimal difference.
    ///
    /// This could take a long time for large texts (e.g. > 50_000 characters).
    /// In that case, you should use `updateByLine` instead.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// text.update("Hello World");
    /// console.log(text.toString()); // "Hello World"
    /// ```
    ///
    #[wasm_bindgen(skip_typescript)]
    pub fn update(&self, text: JsStrArg, options: JsValue) -> JsResult<()> {
        let text = js_str_to_string_checked(text)?;
        let options = if options.is_null() || options.is_undefined() {
            UpdateOptions {
                timeout_ms: None,
                use_refined_diff: true,
            }
        } else {
            let opts = match js_sys::Object::try_from(&options) {
                Some(o) => o,
                None => return Err(JsError::new("Invalid options").into()),
            };
            UpdateOptions {
                timeout_ms: js_sys::Reflect::get(opts, &"timeoutMs".into())
                    .ok()
                    .and_then(|v| v.as_f64()),
                use_refined_diff: js_sys::Reflect::get(opts, &"useRefinedDiff".into())
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
            }
        };
        self.handler
            .update(&text, options)
            .map_err(update_error_to_js)
    }

    /// Update the current text to the target text, the difference is calculated line by line.
    ///
    /// It uses Myers' diff algorithm to compute the optimal difference.
    #[wasm_bindgen(js_name = "updateByLine", skip_typescript)]
    pub fn update_by_line(&self, text: JsStrArg, options: JsValue) -> JsResult<()> {
        let text = js_str_to_string_checked(text)?;
        let options = if options.is_null() || options.is_undefined() {
            UpdateOptions {
                timeout_ms: None,
                use_refined_diff: true,
            }
        } else {
            let opts = match js_sys::Object::try_from(&options) {
                Some(o) => o,
                None => return Err(JsError::new("Invalid options").into()),
            };
            UpdateOptions {
                timeout_ms: js_sys::Reflect::get(opts, &"timeoutMs".into())
                    .ok()
                    .and_then(|v| v.as_f64()),
                use_refined_diff: js_sys::Reflect::get(opts, &"useRefinedDiff".into())
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
            }
        };
        self.handler
            .update_by_line(&text, options)
            .map_err(update_error_to_js)
    }

    /// Insert the string at the given index (utf-16 index).
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// ```
    pub fn insert(&self, index: usize, content: JsStrArg) -> JsResult<()> {
        with_js_str_checked(content, |content| {
            self.handler.insert(index, content, PosType::Utf16)
        })??;
        Ok(())
    }

    #[wasm_bindgen(js_name = "_insertCodeUnit", skip_typescript)]
    pub fn insert_code_unit(&self, index: usize, code_unit: u32) -> JsResult<()> {
        let mut buf = [0u8; 4];
        let ch = char::from_u32(code_unit).unwrap_or('\u{fffd}');
        self.handler
            .insert(index, ch.encode_utf8(&mut buf), PosType::Utf16)?;
        Ok(())
    }

    /// Get a string slice (utf-16 index).
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// text.slice(0, 2); // "He"
    /// ```
    pub fn slice(&mut self, start_index: usize, end_index: usize) -> JsResult<String> {
        match self.handler.slice(start_index, end_index, PosType::Utf16) {
            Ok(x) => Ok(x),
            Err(x) => Err(x.into()),
        }
    }

    /// Get the character at the given position (utf-16 index).
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// text.charAt(0); // "H"
    /// ```
    #[wasm_bindgen(js_name = "charAt")]
    pub fn char_at(&mut self, pos: usize) -> JsResult<char> {
        match self.handler.char_at(pos, PosType::Utf16) {
            Ok(x) => Ok(x),
            Err(x) => Err(x.into()),
        }
    }

    /// Delete and return the string at the given range and insert a string at the same position (utf-16 index).
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// text.splice(2, 3, "llo"); // "llo"
    /// ```
    pub fn splice(&mut self, pos: usize, len: usize, s: JsStrArg) -> JsResult<String> {
        with_js_str_checked(s, |s| self.handler.splice(pos, len, s, PosType::Utf16))?
            .map_err(Into::into)
    }

    /// Insert some string at utf-8 index.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insertUtf8(0, "Hello");
    /// ```
    #[wasm_bindgen(js_name = "insertUtf8")]
    pub fn insert_utf8(&mut self, index: usize, content: JsStrArg) -> JsResult<()> {
        with_js_str_checked(content, |content| self.handler.insert_utf8(index, content))??;
        Ok(())
    }

    /// Delete elements from index to index + len (utf-16 index).
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// text.delete(1, 3);
    /// const s = text.toString();
    /// console.log(s); // "Ho"
    /// ```
    pub fn delete(&self, index: usize, len: usize) -> JsResult<()> {
        self.handler.delete(index, len, PosType::Utf16)?;
        Ok(())
    }

    /// Delete elements from index to utf-8 index + len
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insertUtf8(0, "Hello");
    /// text.deleteUtf8(1, 3);
    /// const s = text.toString();
    /// console.log(s); // "Ho"
    /// ```
    #[wasm_bindgen(js_name = "deleteUtf8")]
    pub fn delete_utf8(&mut self, index: usize, len: usize) -> JsResult<()> {
        self.handler.delete_utf8(index, len)?;
        Ok(())
    }

    /// Convert a position between coordinate systems.
    ///
    /// Supported values: `"unicode"`, `"utf16"`, `"utf8"`.
    ///
    /// Returns `undefined` when out of bounds or unsupported.
    #[wasm_bindgen(js_name = "convertPos")]
    pub fn convert_pos(&self, index: usize, from: String, to: String) -> JsValue {
        let from = match from.as_str() {
            "unicode" => PosType::Unicode,
            "utf16" => PosType::Utf16,
            "utf8" => PosType::Bytes,
            _ => return JsValue::undefined(),
        };
        let to = match to.as_str() {
            "unicode" => PosType::Unicode,
            "utf16" => PosType::Utf16,
            "utf8" => PosType::Bytes,
            _ => return JsValue::undefined(),
        };

        match self.handler.convert_pos(index, from, to) {
            Some(v) => JsValue::from_f64(v as f64),
            None => JsValue::undefined(),
        }
    }

    /// Mark a range of text with a key and a value (utf-16 index).
    ///
    /// > You should call `configTextStyle` before using `mark` and `unmark`.
    ///
    /// You can use it to create a highlight, make a range of text bold, or add a link to a range of text.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// doc.configTextStyle({bold: {expand: "after"}});
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello World!");
    /// text.mark({ start: 0, end: 5 }, "bold", true);
    /// ```
    pub fn mark(&self, range: JsRange, key: &str, value: JsValue) -> JsResult<()> {
        let range: MarkRange = serde_wasm_bindgen::from_value(range.into())
            .map_err(|err| JsValue::from_str(&err.to_string()))?;
        let loro_value = js_value_to_loro_value(&value)?;
        self.handler
            .mark(range.start, range.end, key, loro_value, PosType::Utf16)
            .map_err(JsValue::from)?;
        Ok(())
    }

    #[wasm_bindgen(js_name = "_markRange", skip_typescript)]
    pub fn mark_range(&self, start: usize, end: usize, key: &str, value: JsValue) -> JsResult<()> {
        let loro_value = js_value_to_loro_value(&value)?;
        self.handler
            .mark(start, end, key, loro_value, PosType::Utf16)
            .map_err(JsValue::from)?;
        Ok(())
    }

    /// Unmark a range of text with a key and a value (utf-16 index).
    ///
    /// > You should call `configTextStyle` before using `mark` and `unmark`.
    ///
    /// You can use it to remove highlights, bolds or links
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// doc.configTextStyle({bold: {expand: "after"}});
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello World!");
    /// text.mark({ start: 0, end: 5 }, "bold", true);
    /// text.unmark({ start: 0, end: 5 }, "bold");
    /// ```
    pub fn unmark(&self, range: JsRange, key: &str) -> Result<(), JsValue> {
        // Internally, this may be marking with null or deleting all the marks with key in the range entirely.
        let range: MarkRange = serde_wasm_bindgen::from_value(range.into())?;
        self.handler
            .unmark(range.start, range.end, key, PosType::Utf16)?;
        Ok(())
    }

    #[wasm_bindgen(js_name = "_unmarkRange", skip_typescript)]
    pub fn unmark_range(&self, start: usize, end: usize, key: &str) -> Result<(), JsValue> {
        self.handler.unmark(start, end, key, PosType::Utf16)?;
        Ok(())
    }

    /// Convert the text to a string
    #[allow(clippy::inherent_to_string)]
    #[wasm_bindgen(js_name = "toString")]
    pub fn to_string(&self) -> String {
        self.handler.get_value().as_string().unwrap().to_string()
    }

    /// Get the text in [Delta](https://quilljs.com/docs/delta/) format.
    ///
    /// The returned value will include the rich text information.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// doc.configTextStyle({bold: {expand: "after"}});
    /// text.insert(0, "Hello World!");
    /// text.mark({ start: 0, end: 5 }, "bold", true);
    /// console.log(text.toDelta());  // [ { insert: 'Hello', attributes: { bold: true } } ]
    /// ```
    #[wasm_bindgen(js_name = "toDelta")]
    pub fn to_delta(&mut self) -> JsResult<JsStringDelta> {
        let delta = self.handler.get_delta();
        let value = convert::text_delta_to_js_value(delta)?;
        Ok(value.into())
    }

    /// Get the rich text delta in the given range (utf-16 index).
    #[wasm_bindgen(js_name = "sliceDelta")]
    pub fn slice_delta(&mut self, start: usize, end: usize) -> JsResult<JsStringDelta> {
        let delta = self
            .handler
            .slice_delta(start, end, PosType::Utf16)
            .map_err(|e| JsError::new(&e.to_string()))?;
        let value = convert::text_delta_to_js_value(delta)?;
        Ok(value.into())
    }

    /// Get the rich text delta in the given range (utf-8 index).
    #[wasm_bindgen(js_name = "sliceDeltaUtf8")]
    pub fn slice_delta_utf8(&mut self, start: usize, end: usize) -> JsResult<JsStringDelta> {
        let delta = self
            .handler
            .slice_delta(start, end, PosType::Bytes)
            .map_err(|e| JsError::new(&e.to_string()))?;
        let value = convert::text_delta_to_js_value(delta)?;
        Ok(value.into())
    }

    /// Get the container id of the text.
    #[wasm_bindgen(js_name = "id", getter)]
    pub fn id(&self) -> JsContainerID {
        let value: JsValue = (&self.handler.id()).into();
        value.into()
    }

    /// Get the length of text (utf-16 length).
    #[wasm_bindgen(js_name = "length", getter)]
    pub fn length(&self) -> usize {
        self.handler.len_utf16()
    }

    /// Subscribe to the changes of the text.
    ///
    /// The events will be emitted after a transaction is committed. A transaction is committed when:
    ///
    /// - `doc.commit()` is called.
    /// - `doc.export(mode)` is called.
    /// - `doc.import(data)` is called.
    /// - `doc.checkout(version)` is called.
    ///
    /// returns a subscription callback, which can be used to unsubscribe.
    #[wasm_bindgen(skip_typescript)]
    pub fn subscribe(&self, f: js_sys::Function) -> JsResult<JsValue> {
        let observer = observer::Observer::new(f);
        let doc = self
            .handler
            .doc()
            .ok_or_else(|| JsError::new("Document is not attached"))?;
        let ans = doc.subscribe(
            &self.handler.id(),
            Arc::new(move |e| {
                put_event_in_pending_queue(observer.clone(), e);
            }),
        );

        Ok(subscription_to_js_function_callback(ans))
    }

    /// Change the state of this text by delta.
    ///
    /// If a delta item is `insert`, it should include all the attributes of the inserted text.
    /// Loro's rich text CRDT may make the inserted text inherit some styles when you use
    /// `insert` method directly. However, when you use `applyDelta` if some attributes are
    /// inherited from CRDT but not included in the delta, they will be removed.
    ///
    /// Another special property of `applyDelta` is if you format an attribute for ranges out of
    /// the text length, Loro will insert new lines to fill the gap first. It's useful when you
    /// build the binding between Loro and rich text editors like Quill, which might assume there
    /// is always a newline at the end of the text implicitly.
    ///
    /// @example
    /// ```ts
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// doc.configTextStyle({bold: {expand: "after"}});
    /// text.insert(0, "Hello World!");
    /// text.mark({ start: 0, end: 5 }, "bold", true);
    /// const delta = text.toDelta();
    /// const text2 = doc.getText("text2");
    /// text2.applyDelta(delta);
    /// expect(text2.toDelta()).toStrictEqual(delta);
    /// ```
    #[wasm_bindgen(js_name = "applyDelta")]
    pub fn apply_delta(&self, delta: JsDelta) -> JsResult<()> {
        let delta: Vec<TextDelta> = serde_wasm_bindgen::from_value(delta.into())?;
        self.handler.apply_delta(&delta)?;
        Ok(())
    }

    /// Get the parent container.
    ///
    /// - The parent of the root is `undefined`.
    /// - The object returned is a new js object each time because it need to cross
    ///   the WASM boundary.
    pub fn parent(&self) -> JsResult<JsContainerOrUndefined> {
        if let Some(p) = self.handler.parent() {
            Ok(handler_to_js_value(p, false)?.into())
        } else {
            Ok(JsContainerOrUndefined::from(JsValue::UNDEFINED))
        }
    }

    /// Whether the container is attached to a LoroDoc.
    ///
    /// If it's detached, the operations on the container will not be persisted.
    #[wasm_bindgen(js_name = "isAttached")]
    pub fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    /// Get the attached container associated with this.
    ///
    /// Returns an attached `Container` that is equal to this or created by this; otherwise, it returns `undefined`.
    #[wasm_bindgen(js_name = "getAttached")]
    pub fn get_attached(&self) -> JsResult<JsLoroTextOrUndefined> {
        if self.is_attached() {
            let value: JsValue = self.clone().into();
            return Ok(value.into());
        }

        if let Some(h) = self.handler.get_attached() {
            Ok(handler_to_js_value(Handler::Text(h), false)?.into())
        } else {
            Ok(JsValue::UNDEFINED.into())
        }
    }

    /// Get the cursor at the given position.
    ///
    /// - The first argument is the position (utf16-index).
    /// - The second argument is the side: `-1` for left, `0` for middle, `1` for right.
    #[wasm_bindgen(skip_typescript)]
    pub fn getCursor(&self, pos: usize, side: JsSide) -> JsResult<Option<Cursor>> {
        Ok(self
            .handler
            .get_cursor(pos, parse_side(side)?)
            .map(|pos| Cursor { pos }))
    }

    /// Push a string to the end of the text.
    pub fn push(&mut self, s: &str) -> JsResult<()> {
        self.handler.push_str(s)?;
        Ok(())
    }

    /// Get the editor of the text at the given position.
    ///
    /// Returns `undefined` if the position is out of range.
    pub fn getEditorOf(&self, pos: usize) -> Option<JsStrPeerID> {
        self.handler
            .get_cursor(pos, Side::Middle)
            .and_then(|x| x.id.map(|id| peer_id_to_js(id.peer)))
    }

    /// Check if the container is deleted
    pub fn isDeleted(&self) -> bool {
        self.handler.is_deleted()
    }

    /// Get the shallow value of the text. This equals to `text.toString()`.
    #[wasm_bindgen(js_name = "getShallowValue")]
    pub fn get_shallow_value(&self) -> String {
        self.handler.get_value().as_string().unwrap().to_string()
    }

    /// Get the JSON representation of the text.
    #[wasm_bindgen(js_name = "toJSON")]
    pub fn to_json(&self) -> JsValue {
        self.handler.get_value().into()
    }

    /// Get the deep value of the text with its container id.
    ///
    /// The result is a `{ cid, value }` object, where `cid` is the container id
    /// string (the same as `text.id`) and `value` is the text content. This is
    /// the same node shape that `LoroDoc.getDeepValueWithID()` emits for every
    /// container.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const text = doc.getText("text");
    /// text.insert(0, "Hello");
    /// console.log(text.getDeepValueWithID());  // { cid: "cid:root-text:Text", value: "Hello" }
    /// ```
    #[wasm_bindgen(js_name = "getDeepValueWithID", skip_typescript)]
    pub fn get_deep_value_with_id(&self) -> JsResult<JsValue> {
        Ok(self.handler.get_deep_value_with_id()?.into())
    }
}

impl Default for LoroText {
    fn default() -> Self {
        Self::new()
    }
}

/// The handler of a map container.
///
/// Learn more at https://loro.dev/docs/tutorial/map
///
/// ## Mergeable child containers
///
/// `ensureMergeable*` methods create deterministic child containers under a map
/// key. If two peers independently call the same method with the same parent
/// map, key, and container type, they get the same child container id and their
/// subsequent edits merge in that child.
///
/// Loro activates a mergeable child by writing a specially constructed binary
/// marker value into the parent map slot. String values do not activate
/// mergeable children. If the key already holds a non-mergeable value,
/// `ensureMergeable*` returns an error and leaves the value unchanged.
/// Calling `ensureMergeable*` with a different container type at an existing
/// mergeable key is a deliberate kind change: the map slot activates the new
/// type, while the state of the other mergeable child remains preserved under
/// its deterministic id.
///
/// Deleting the map key clears the ref and hides the mergeable child, but the
/// child's state is preserved. Calling the same `ensureMergeable*` method again
/// writes the ref back and resurfaces the preserved state.
#[derive(Clone)]
#[wasm_bindgen]
pub struct LoroMap {
    handler: MapHandler,
}

#[wasm_bindgen]
impl LoroMap {
    /// Create a new detached LoroMap (not attached to any LoroDoc).
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            handler: MapHandler::new_detached(),
        }
    }

    /// "Map"
    pub fn kind(&self) -> JsMapStr {
        JsValue::from_str("Map").into()
    }

    /// Set the key with the value.
    ///
    /// If the value of the key is exist, the old value will be updated.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// map.set("foo", "bar");
    /// map.set("foo", "baz");
    /// ```
    #[wasm_bindgen(js_name = "set", skip_typescript)]
    pub fn insert(&mut self, key: &str, value: JsLoroValue) -> JsResult<()> {
        let js_value: JsValue = value.into();
        let loro_value = js_value_to_loro_value(&js_value)?;
        self.handler.insert(key, loro_value)?;
        Ok(())
    }

    /// Remove the key from the map.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// map.set("foo", "bar");
    /// map.delete("foo");
    /// ```
    pub fn delete(&mut self, key: &str) -> JsResult<()> {
        self.handler.delete(key)?;
        Ok(())
    }

    /// Get the value of the key. If the value is a child container, the corresponding
    /// `Container` will be returned.
    ///
    /// The object/value returned is a new js object/value each time because it need to cross
    /// the WASM boundary.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// map.set("foo", "bar");
    /// const bar = map.get("foo");
    /// ```
    #[wasm_bindgen(skip_typescript)]
    pub fn get(&self, key: &str) -> JsResult<JsValueOrContainerOrUndefined> {
        let v = self.handler.get_(key);
        Ok((match v {
            Some(ValueOrHandler::Handler(c)) => handler_to_js_value(c, false)?,
            Some(ValueOrHandler::Value(v)) => v.into(),
            None => JsValue::UNDEFINED,
        })
        .into())
    }

    /// Get or create a regular child container at the given key.
    ///
    /// @deprecated Use `ensureMergeable*` for lazy map-key child creation. This
    /// method creates regular op-id children, so concurrent first creation at
    /// the same key can fork child state and leave one branch hidden by map
    /// conflict resolution. Use `setContainer` for regular replacement/attach
    /// semantics.
    ///
    /// If the key is empty or `null`, this creates a regular child container.
    /// If the key already holds a child of the same type, it returns that child.
    /// If the key holds a scalar or a child of another type, it throws.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// const text = map.getOrCreateContainer("text", new LoroText());
    /// text.insert(0, "legacy regular child");
    /// ```
    #[wasm_bindgen(js_name = "getOrCreateContainer", skip_typescript)]
    #[allow(deprecated)]
    pub fn get_or_create_container(&self, key: &str, child: JsContainer) -> JsResult<JsContainer> {
        let child = convert::js_to_container(child)?;
        let handler = self
            .handler
            .get_or_create_container(key, child.to_handler())?;
        Ok(handler_to_js_value(handler, false)?.into())
    }

    /// Get the keys of the map.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// map.set("foo", "bar");
    /// map.set("baz", "bar");
    /// const keys = map.keys(); // ["foo", "baz"]
    /// ```
    pub fn keys(&self) -> Vec<JsValue> {
        let mut ans = Vec::with_capacity(self.handler.len());
        self.handler.for_each(|k, _| {
            ans.push(k.to_string().into());
        });
        ans
    }

    /// Get the values of the map. If the value is a child container, the corresponding
    /// `Container` will be returned.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// map.set("foo", "bar");
    /// map.set("baz", "bar");
    /// const values = map.values(); // ["bar", "bar"]
    /// ```
    pub fn values(&self) -> JsResult<Vec<JsValue>> {
        let mut ans: Vec<JsValue> = Vec::with_capacity(self.handler.len());
        let mut err = None;
        self.handler.for_each(|_, v| {
            if err.is_some() {
                return;
            }
            match loro_value_to_js_value_or_container(v, false) {
                Ok(v) => ans.push(v),
                Err(e) => err = Some(e),
            }
        });
        if let Some(err) = err {
            return Err(err);
        }
        Ok(ans)
    }

    /// Get the entries of the map. If the value is a child container, the corresponding
    /// `Container` will be returned.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// map.set("foo", "bar");
    /// map.set("baz", "bar");
    /// const entries = map.entries(); // [["foo", "bar"], ["baz", "bar"]]
    /// ```
    pub fn entries(&self) -> JsResult<Vec<MapEntry>> {
        let mut ans: Vec<MapEntry> = Vec::with_capacity(self.handler.len());
        let mut err = None;
        self.handler.for_each(|k, v| {
            if err.is_some() {
                return;
            }
            match loro_value_to_js_value_or_container(v, false) {
                Ok(v) => {
                    let array = Array::new();
                    array.push(&k.to_string().into());
                    array.push(&v);
                    let v: JsValue = array.into();
                    ans.push(v.into());
                }
                Err(e) => err = Some(e),
            }
        });
        if let Some(err) = err {
            return Err(err);
        }
        Ok(ans)
    }

    /// The container id of this handler.
    #[wasm_bindgen(js_name = "id", getter)]
    pub fn id(&self) -> JsContainerID {
        let value: JsValue = (&self.handler.id()).into();
        value.into()
    }

    /// Get the keys and the values. If the type of value is a child container,
    /// it will be resolved recursively.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// map.set("foo", "bar");
    /// const text = map.setContainer("text", new LoroText());
    /// text.insert(0, "Hello");
    /// console.log(map.toJSON());  // {"foo": "bar", "text": "Hello"}
    /// ```
    #[wasm_bindgen(js_name = "toJSON")]
    pub fn to_json(&self) -> JsResult<JsValue> {
        to_json::handler_to_json_js_value(&self.handler)
    }

    /// Get the deep value of the map with its container id.
    ///
    /// The result is a `{ cid, value }` object, where `cid` is the container id
    /// string (the same as `map.id`) and `value` is the deep value of the map.
    /// Child containers inside `value` are recursively replaced by their own
    /// `{ cid, value }` nodes. This is the same node shape that
    /// `LoroDoc.getDeepValueWithID()` emits for every container.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// map.set("foo", "bar");
    /// const text = map.setContainer("text", new LoroText());
    /// text.insert(0, "Hello");
    /// console.log(map.getDeepValueWithID());
    /// // { cid: "cid:root-map:Map",
    /// //   value: { foo: "bar", text: { cid: "cid:0@1:Text", value: "Hello" } } }
    /// ```
    #[wasm_bindgen(js_name = "getDeepValueWithID", skip_typescript)]
    pub fn get_deep_value_with_id(&self) -> JsResult<JsValue> {
        Ok(self.handler.get_deep_value_with_id()?.into())
    }

    /// Set the key with a regular child container.
    ///
    /// The inserted child receives a regular op-created container id. Use this
    /// for replacement semantics or when each creation should produce a distinct
    /// child. Use `ensureMergeable*` when peers may lazily initialize the same
    /// logical child under a map key.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText, LoroList } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// map.set("foo", "bar");
    /// const text = map.setContainer("text", new LoroText());
    /// const list = map.setContainer("list", new LoroList());
    /// ```
    #[wasm_bindgen(js_name = "setContainer", skip_typescript)]
    pub fn insert_container(&mut self, key: &str, child: JsContainer) -> JsResult<JsContainer> {
        let child = convert::js_to_container(child)?;
        let c = self.handler.insert_container(key, child.to_handler())?;
        Ok(handler_to_js_value(c, false)?.into())
    }

    /// Ensure a mergeable Counter exists under the given key and return it.
    ///
    /// If the map is detached, or if the key already holds a non-mergeable
    /// value, this throws and leaves the value unchanged.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const counter = doc.getMap("state").ensureMergeableCounter("revision");
    /// counter.increment(1);
    /// ```
    #[wasm_bindgen(js_name = "ensureMergeableCounter")]
    pub fn ensure_mergeable_counter(&self, key: &str) -> JsResult<LoroCounter> {
        let handler = self.handler.ensure_mergeable_counter(key)?;
        Ok(LoroCounter { handler })
    }

    /// Ensure a mergeable Map exists under the given key and return it.
    ///
    /// If the map is detached, or if the key already holds a non-mergeable
    /// value, this throws and leaves the value unchanged.
    ///
    /// Prefer to avoid very deep mergeable-map chains: mergeable cids encode
    /// their flattened logical path, so cid size still grows with depth and
    /// rides through every op/snapshot reference to it.
    #[wasm_bindgen(js_name = "ensureMergeableMap")]
    pub fn ensure_mergeable_map(&self, key: &str) -> JsResult<LoroMap> {
        let handler = self.handler.ensure_mergeable_map(key)?;
        Ok(LoroMap { handler })
    }

    /// Ensure a mergeable List exists under the given key and return it.
    ///
    /// If the map is detached, or if the key already holds a non-mergeable
    /// value, this throws and leaves the value unchanged.
    #[wasm_bindgen(js_name = "ensureMergeableList")]
    pub fn ensure_mergeable_list(&self, key: &str) -> JsResult<LoroList> {
        let handler = self.handler.ensure_mergeable_list(key)?;
        Ok(LoroList { handler })
    }

    /// Ensure a mergeable MovableList exists under the given key and return it.
    ///
    /// If the map is detached, or if the key already holds a non-mergeable
    /// value, this throws and leaves the value unchanged.
    #[wasm_bindgen(js_name = "ensureMergeableMovableList")]
    pub fn ensure_mergeable_movable_list(&self, key: &str) -> JsResult<LoroMovableList> {
        let handler = self.handler.ensure_mergeable_movable_list(key)?;
        Ok(LoroMovableList { handler })
    }

    /// Ensure a mergeable Text exists under the given key and return it.
    ///
    /// If the map is detached, or if the key already holds a non-mergeable
    /// value, this throws and leaves the value unchanged.
    #[wasm_bindgen(js_name = "ensureMergeableText")]
    pub fn ensure_mergeable_text(&self, key: &str) -> JsResult<LoroText> {
        let handler = self.handler.ensure_mergeable_text(key)?;
        Ok(LoroText { handler })
    }

    /// Ensure a mergeable Tree exists under the given key and return it.
    ///
    /// If the map is detached, or if the key already holds a non-mergeable
    /// value, this throws and leaves the value unchanged.
    #[wasm_bindgen(js_name = "ensureMergeableTree")]
    pub fn ensure_mergeable_tree(&self, key: &str) -> JsResult<LoroTree> {
        let handler = self.handler.ensure_mergeable_tree(key)?;
        Ok(LoroTree { handler })
    }

    /// Subscribe to the changes of the map.
    ///
    /// Returns a subscription callback, which can be used to unsubscribe.
    ///
    /// The events will be emitted after a transaction is committed. A transaction is committed when:
    ///
    /// - `doc.commit()` is called.
    /// - `doc.export(mode)` is called.
    /// - `doc.import(data)` is called.
    /// - `doc.checkout(version)` is called.
    ///
    /// @param {Listener} f - Event listener
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// map.subscribe((event)=>{
    ///     console.log(event);
    /// });
    /// map.set("foo", "bar");
    /// doc.commit();
    /// ```
    #[wasm_bindgen(skip_typescript)]
    pub fn subscribe(&self, f: js_sys::Function) -> JsResult<JsValue> {
        let observer = observer::Observer::new(f);
        let doc = self
            .handler
            .doc()
            .ok_or_else(|| JsError::new("Document is not attached"))?;
        let sub = doc.subscribe(
            &self.handler.id(),
            Arc::new(move |e| {
                put_event_in_pending_queue(observer.clone(), e);
            }),
        );

        Ok(subscription_to_js_function_callback(sub))
    }

    /// Get the size of the map.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const map = doc.getMap("map");
    /// map.set("foo", "bar");
    /// console.log(map.size);   // 1
    /// ```
    #[wasm_bindgen(js_name = "size", getter)]
    pub fn size(&self) -> usize {
        self.handler.len()
    }

    /// Get the parent container.
    ///
    /// - The parent container of the root tree is `undefined`.
    /// - The object returned is a new js object each time because it need to cross
    ///   the WASM boundary.
    pub fn parent(&self) -> JsResult<JsContainerOrUndefined> {
        if let Some(p) = self.handler.parent() {
            Ok(handler_to_js_value(p, false)?.into())
        } else {
            Ok(JsContainerOrUndefined::from(JsValue::UNDEFINED))
        }
    }

    /// Whether the container is attached to a document.
    ///
    /// If it's detached, the operations on the container will not be persisted.
    #[wasm_bindgen(js_name = "isAttached")]
    pub fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    /// Get the attached container associated with this.
    ///
    /// Returns an attached `Container` that equals to this or created by this, otherwise `undefined`.
    #[wasm_bindgen(js_name = "getAttached")]
    pub fn get_attached(&self) -> JsResult<JsLoroMapOrUndefined> {
        if self.is_attached() {
            let value: JsValue = self.clone().into();
            return Ok(value.into());
        }

        let Some(h) = self.handler.get_attached() else {
            return Ok(JsValue::UNDEFINED.into());
        };
        Ok(handler_to_js_value(Handler::Map(h), false)?.into())
    }

    /// Delete all key-value pairs in the map.
    pub fn clear(&self) -> JsResult<()> {
        self.handler.clear()?;
        Ok(())
    }

    /// Get the peer id of the last editor on the given entry
    pub fn getLastEditor(&self, key: &str) -> Option<JsStrPeerID> {
        self.handler
            .get_last_editor(key)
            .map(|x| JsValue::from_str(&x.to_string()).into())
    }

    /// Check if the container is deleted
    pub fn isDeleted(&self) -> bool {
        self.handler.is_deleted()
    }

    /// Get the shallow value of the map.
    ///
    /// Unlike `toJSON()` which recursively resolves all containers to their values,
    /// `getShallowValue()` returns container IDs as strings for any nested containers.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// doc.setPeerId("1");
    /// const map = doc.getMap("map");
    /// map.set("key", "value");
    /// const subText = map.setContainer("text", new LoroText());
    /// subText.insert(0, "Hello");
    ///
    /// // Get shallow value - nested containers are represented by their IDs
    /// console.log(map.getShallowValue());
    /// // Output: { key: "value", text: "cid:1@1:Text" }
    ///
    /// // Get full value with nested containers resolved by `toJSON()`
    /// console.log(map.toJSON());
    /// // Output: { key: "value", text: "Hello" }
    /// ```
    ///
    #[wasm_bindgen(js_name = "getShallowValue")]
    pub fn get_shallow_value(&self) -> JsLoroMapValue {
        let v: JsValue = self.handler.get_value().into();
        v.into()
    }
}

impl Default for LoroMap {
    fn default() -> Self {
        Self::new()
    }
}

/// The handler of a list container.
///
/// Learn more at https://loro.dev/docs/tutorial/list
#[derive(Clone)]
#[wasm_bindgen]
pub struct LoroList {
    handler: ListHandler,
}

#[wasm_bindgen]
impl LoroList {
    /// Create a new detached LoroList (not attached to any LoroDoc).
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            handler: ListHandler::new_detached(),
        }
    }

    /// "List"
    pub fn kind(&self) -> JsListStr {
        JsValue::from_str("List").into()
    }

    /// Insert a value at index.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// list.insert(1, "foo");
    /// list.insert(2, true);
    /// console.log(list.value);  // [100, "foo", true];
    /// ```
    #[wasm_bindgen(skip_typescript)]
    pub fn insert(&mut self, index: usize, value: JsLoroValue) -> JsResult<()> {
        let js_value: JsValue = value.into();
        let loro_value = js_value_to_loro_value(&js_value)?;
        self.handler.insert(index, loro_value)?;
        Ok(())
    }

    /// Delete elements from index to index + len.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// list.delete(0, 1);
    /// console.log(list.value);  // []
    /// ```
    pub fn delete(&mut self, index: usize, len: usize) -> JsResult<()> {
        self.handler.delete(index, len)?;
        Ok(())
    }

    /// Get the value at the index. If the value is a container, the corresponding handler will be returned.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// console.log(list.get(0));  // 100
    /// console.log(list.get(1));  // undefined
    /// ```
    #[wasm_bindgen(skip_typescript)]
    pub fn get(&self, index: usize) -> JsResult<JsValueOrContainerOrUndefined> {
        let Some(v) = self.handler.get_(index) else {
            return Ok(JsValue::UNDEFINED.into());
        };

        Ok((match v {
            ValueOrHandler::Value(v) => v.into(),
            ValueOrHandler::Handler(h) => handler_to_js_value(h, false)?,
        })
        .into())
    }

    /// Get the id of this container.
    #[wasm_bindgen(js_name = "id", getter)]
    pub fn id(&self) -> JsContainerID {
        let value: JsValue = (&self.handler.id()).into();
        value.into()
    }

    /// Get elements of the list. If the value is a child container, the corresponding
    /// `Container` will be returned.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// list.insert(1, "foo");
    /// list.insert(2, true);
    /// list.insertContainer(3, new LoroText());
    /// console.log(list.value);  // [100, "foo", true, LoroText];
    /// ```
    #[wasm_bindgen(js_name = "toArray", skip_typescript)]
    pub fn to_array(&mut self) -> JsResult<Vec<JsValueOrContainer>> {
        let mut arr: Vec<JsValueOrContainer> = Vec::with_capacity(self.length());
        let mut err = None;
        self.handler.for_each(|x| {
            if err.is_some() {
                return;
            }
            match x {
                ValueOrHandler::Value(v) => {
                    let v: JsValue = v.into();
                    arr.push(v.into());
                }
                ValueOrHandler::Handler(h) => match handler_to_js_value(h, false) {
                    Ok(v) => arr.push(v.into()),
                    Err(e) => err = Some(e),
                },
            }
        });
        if let Some(err) = err {
            return Err(err);
        }
        Ok(arr)
    }

    /// Get elements of the list. If the type of a element is a container, it will be
    /// resolved recursively.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// const text = list.insertContainer(1, new LoroText());
    /// text.insert(0, "Hello");
    /// console.log(list.toJSON());  // [100, "Hello"];
    /// ```
    #[wasm_bindgen(js_name = "toJSON")]
    pub fn to_json(&self) -> JsResult<JsValue> {
        to_json::handler_to_json_js_value(&self.handler)
    }

    /// Get the deep value of the list with its container id.
    ///
    /// The result is a `{ cid, value }` object, where `cid` is the container id
    /// string (the same as `list.id`) and `value` is the deep value of the
    /// list. Child containers inside `value` are recursively replaced by their
    /// own `{ cid, value }` nodes. This is the same node shape that
    /// `LoroDoc.getDeepValueWithID()` emits for every container.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// const text = list.insertContainer(1, new LoroText());
    /// text.insert(0, "Hello");
    /// console.log(list.getDeepValueWithID());
    /// // { cid: "cid:root-list:List",
    /// //   value: [100, { cid: "cid:0@1:Text", value: "Hello" }] }
    /// ```
    #[wasm_bindgen(js_name = "getDeepValueWithID", skip_typescript)]
    pub fn get_deep_value_with_id(&self) -> JsResult<JsValue> {
        Ok(self.handler.get_deep_value_with_id()?.into())
    }

    /// Get the deep value of the elements in the range `[start, end)`, with
    /// container ids.
    ///
    /// Each child container in the range is recursively replaced by its own
    /// `{ cid, value }` node. Negative bounds are clamped to 0 and
    /// out-of-range bounds are clamped to the list length; an empty or
    /// inverted range returns `[]`.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// const text = list.insertContainer(1, new LoroText());
    /// text.insert(0, "Hello");
    /// console.log(list.getRangeDeepValueWithID(0, 2));
    /// // [100, { cid: "cid:0@1:Text", value: "Hello" }]
    /// ```
    #[wasm_bindgen(js_name = "getRangeDeepValueWithID", skip_typescript)]
    pub fn get_range_deep_value_with_id(&self, start: isize, end: isize) -> JsResult<JsValue> {
        let value = self
            .handler
            .get_slice_deep_value_with_id(start.max(0) as usize, end.max(0) as usize)?;
        Ok(value.into())
    }

    /// Get the deep value of the elements in the range `[start, end)`.
    ///
    /// Each child container in the range is recursively resolved to its deep
    /// value. Negative bounds are clamped to 0 and out-of-range bounds are
    /// clamped to the list length; an empty or inverted range returns `[]`.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// const text = list.insertContainer(1, new LoroText());
    /// text.insert(0, "Hello");
    /// console.log(list.getRangeValue(0, 2));  // [100, "Hello"]
    /// ```
    #[wasm_bindgen(js_name = "getRangeValue", skip_typescript)]
    pub fn get_range_value(&self, start: isize, end: isize) -> JsResult<JsValue> {
        let value = self
            .handler
            .get_slice_deep_value(start.max(0) as usize, end.max(0) as usize)?;
        Ok(value.into())
    }

    /// Insert a container at the index.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// const text = list.insertContainer(1, new LoroText());
    /// text.insert(0, "Hello");
    /// console.log(list.toJSON());  // [100, "Hello"];
    /// ```
    #[wasm_bindgen(js_name = "insertContainer", skip_typescript)]
    pub fn insert_container(&mut self, index: usize, child: JsContainer) -> JsResult<JsContainer> {
        let child = js_to_container(child)?;
        let c = self.handler.insert_container(index, child.to_handler())?;
        Ok(handler_to_js_value(c, false)?.into())
    }

    #[wasm_bindgen(js_name = "pushContainer", skip_typescript)]
    pub fn push_container(&mut self, child: JsContainer) -> JsResult<JsContainer> {
        self.insert_container(self.length(), child)
    }

    /// Subscribe to the changes of the list.
    ///
    /// Returns a subscription callback, which can be used to unsubscribe.
    ///
    /// The events will be emitted after a transaction is committed. A transaction is committed when:
    ///
    /// - `doc.commit()` is called.
    /// - `doc.export(mode)` is called.
    /// - `doc.import(data)` is called.
    /// - `doc.checkout(version)` is called.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.subscribe((event)=>{
    ///     console.log(event);
    /// });
    /// list.insert(0, 100);
    /// doc.commit();
    /// ```
    #[wasm_bindgen(skip_typescript)]
    pub fn subscribe(&self, f: js_sys::Function) -> JsResult<JsValue> {
        let observer = observer::Observer::new(f);
        let doc = self
            .handler
            .doc()
            .ok_or_else(|| JsError::new("Document is not attached"))?;
        let sub = doc.subscribe(
            &self.handler.id(),
            Arc::new(move |e| {
                put_event_in_pending_queue(observer.clone(), e);
            }),
        );
        Ok(subscription_to_js_function_callback(sub))
    }

    /// Get the length of list.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// list.insert(1, "foo");
    /// list.insert(2, true);
    /// console.log(list.length);  // 3
    /// ```
    #[wasm_bindgen(js_name = "length", getter)]
    pub fn length(&self) -> usize {
        self.handler.len()
    }

    /// Get the parent container.
    ///
    /// - The parent container of the root tree is `undefined`.
    /// - The object returned is a new js object each time because it need to cross
    ///   the WASM boundary.
    pub fn parent(&self) -> JsResult<JsContainerOrUndefined> {
        if let Some(p) = self.handler.parent() {
            Ok(handler_to_js_value(p, false)?.into())
        } else {
            Ok(JsContainerOrUndefined::from(JsValue::UNDEFINED))
        }
    }

    /// Whether the container is attached to a document.
    ///
    /// If it's detached, the operations on the container will not be persisted.
    #[wasm_bindgen(js_name = "isAttached")]
    pub fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    /// Get the attached container associated with this.
    ///
    /// Returns an attached `Container` that equals to this or created by this, otherwise `undefined`.
    #[wasm_bindgen(js_name = "getAttached")]
    pub fn get_attached(&self) -> JsResult<JsLoroListOrUndefined> {
        if self.is_attached() {
            let value: JsValue = self.clone().into();
            return Ok(value.into());
        }

        if let Some(h) = self.handler.get_attached() {
            Ok(handler_to_js_value(Handler::List(h), false)?.into())
        } else {
            Ok(JsValue::UNDEFINED.into())
        }
    }

    /// Get the cursor at the position.
    ///
    /// - The first argument is the position .
    /// - The second argument is the side: `-1` for left, `0` for middle, `1` for right.
    #[wasm_bindgen(skip_typescript)]
    pub fn getCursor(&self, pos: usize, side: JsSide) -> JsResult<Option<Cursor>> {
        Ok(self
            .handler
            .get_cursor(pos, parse_side(side)?)
            .map(|pos| Cursor { pos }))
    }

    /// Push a value to the end of the list.
    #[wasm_bindgen(skip_typescript)]
    pub fn push(&self, value: JsLoroValue) -> JsResult<()> {
        let js_value: JsValue = value.into();
        let loro_value = js_value_to_loro_value(&js_value)?;
        self.handler.push(loro_value)?;
        Ok(())
    }

    /// Pop a value from the end of the list.
    pub fn pop(&self) -> JsResult<Option<JsLoroValue>> {
        let v = self.handler.pop()?;
        if let Some(v) = v {
            let v: JsValue = v.into();
            Ok(Some(v.into()))
        } else {
            Ok(None)
        }
    }

    /// Delete all elements in the list.
    pub fn clear(&self) -> JsResult<()> {
        self.handler.clear()?;
        Ok(())
    }

    pub fn getIdAt(&self, pos: usize) -> JsResult<Option<JsID>> {
        match self.handler.get_id_at(pos) {
            Some(x) => Ok(Some(id_to_js(&x)?.into())),
            None => Ok(None),
        }
    }

    /// Check if the container is deleted
    pub fn isDeleted(&self) -> bool {
        self.handler.is_deleted()
    }

    /// Get the shallow value of the list.
    ///
    /// Unlike `toJSON()` which recursively resolves all containers to their values,
    /// `getShallowValue()` returns container IDs as strings for any nested containers.
    ///
    /// ```js
    /// const doc = new LoroDoc();
    /// doc.setPeerId("1");
    /// const list = doc.getList("list");
    /// list.insert(0, 1);
    /// list.insert(1, "two");
    /// const subList = list.insertContainer(2, new LoroList());
    /// subList.insert(0, "sub");
    /// list.getShallowValue(); // [1, "two", "cid:2@1:List"]
    /// list.toJSON(); // [1, "two", ["sub"]]
    /// ```
    ///
    #[wasm_bindgen(js_name = "getShallowValue")]
    pub fn get_shallow_value(&self) -> JsLoroListValue {
        let v: JsValue = self.handler.get_value().into();
        v.into()
    }
}

impl Default for LoroList {
    fn default() -> Self {
        Self::new()
    }
}

/// The handler of a list container.
///
/// Learn more at https://loro.dev/docs/tutorial/list
#[derive(Clone)]
#[wasm_bindgen]
pub struct LoroMovableList {
    handler: MovableListHandler,
}

impl Default for LoroMovableList {
    fn default() -> Self {
        Self::new()
    }
}

#[wasm_bindgen]
impl LoroMovableList {
    /// Create a new detached LoroMovableList (not attached to any LoroDoc).
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            handler: MovableListHandler::new_detached(),
        }
    }

    /// "MovableList"
    pub fn kind(&self) -> JsMovableListStr {
        JsValue::from_str("MovableList").into()
    }

    /// Insert a value at index.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// list.insert(1, "foo");
    /// list.insert(2, true);
    /// console.log(list.value);  // [100, "foo", true];
    /// ```
    #[wasm_bindgen(skip_typescript)]
    pub fn insert(&mut self, index: usize, value: JsLoroValue) -> JsResult<()> {
        let js_value: JsValue = value.into();
        let loro_value = js_value_to_loro_value(&js_value)?;
        self.handler.insert(index, loro_value)?;
        Ok(())
    }

    /// Delete elements from index to index + len.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// list.delete(0, 1);
    /// console.log(list.value);  // []
    /// ```
    pub fn delete(&mut self, index: usize, len: usize) -> JsResult<()> {
        self.handler.delete(index, len)?;
        Ok(())
    }

    /// Get the value at the index. If the value is a container, the corresponding handler will be returned.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// console.log(list.get(0));  // 100
    /// console.log(list.get(1));  // undefined
    /// ```
    #[wasm_bindgen(skip_typescript)]
    pub fn get(&self, index: usize) -> JsResult<JsValueOrContainerOrUndefined> {
        let Some(v) = self.handler.get_(index) else {
            return Ok(JsValue::UNDEFINED.into());
        };

        Ok((match v {
            ValueOrHandler::Value(v) => v.into(),
            ValueOrHandler::Handler(h) => handler_to_js_value(h, false)?,
        })
        .into())
    }

    /// Get the id of this container.
    #[wasm_bindgen(js_name = "id", getter)]
    pub fn id(&self) -> JsContainerID {
        let value: JsValue = (&self.handler.id()).into();
        value.into()
    }

    /// Get elements of the list. If the value is a child container, the corresponding
    /// `Container` will be returned.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// list.insert(1, "foo");
    /// list.insert(2, true);
    /// list.insertContainer(3, new LoroText());
    /// console.log(list.value);  // [100, "foo", true, LoroText];
    /// ```
    #[wasm_bindgen(js_name = "toArray", skip_typescript)]
    pub fn to_array(&mut self) -> JsResult<Vec<JsValueOrContainer>> {
        let mut arr: Vec<JsValueOrContainer> = Vec::with_capacity(self.length());
        let mut err = None;
        self.handler.for_each(|x| {
            if err.is_some() {
                return;
            }
            match x {
                ValueOrHandler::Value(v) => {
                    let v: JsValue = v.into();
                    arr.push(v.into());
                }
                ValueOrHandler::Handler(h) => match handler_to_js_value(h, false) {
                    Ok(v) => arr.push(v.into()),
                    Err(e) => err = Some(e),
                },
            }
        });
        if let Some(err) = err {
            return Err(err);
        }
        Ok(arr)
    }

    /// Get elements of the list. If the type of a element is a container, it will be
    /// resolved recursively.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// const text = list.insertContainer(1, new LoroText());
    /// text.insert(0, "Hello");
    /// console.log(list.toJSON());  // [100, "Hello"];
    /// ```
    #[wasm_bindgen(js_name = "toJSON")]
    pub fn to_json(&self) -> JsResult<JsValue> {
        to_json::handler_to_json_js_value(&self.handler)
    }

    /// Get the deep value of the movable list with its container id.
    ///
    /// The result is a `{ cid, value }` object, where `cid` is the container id
    /// string (the same as `list.id`) and `value` is the deep value of the
    /// list. Child containers inside `value` are recursively replaced by their
    /// own `{ cid, value }` nodes. This is the same node shape that
    /// `LoroDoc.getDeepValueWithID()` emits for every container.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getMovableList("list");
    /// list.insert(0, 100);
    /// const text = list.insertContainer(1, new LoroText());
    /// text.insert(0, "Hello");
    /// console.log(list.getDeepValueWithID());
    /// // { cid: "cid:root-list:MovableList",
    /// //   value: [100, { cid: "cid:0@1:Text", value: "Hello" }] }
    /// ```
    #[wasm_bindgen(js_name = "getDeepValueWithID", skip_typescript)]
    pub fn get_deep_value_with_id(&self) -> JsResult<JsValue> {
        Ok(self.handler.get_deep_value_with_id()?.into())
    }

    /// Get the deep value of the elements in the range `[start, end)`, with
    /// container ids.
    ///
    /// Each child container in the range is recursively replaced by its own
    /// `{ cid, value }` node. Negative bounds are clamped to 0 and
    /// out-of-range bounds are clamped to the list length; an empty or
    /// inverted range returns `[]`.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getMovableList("list");
    /// list.insert(0, 100);
    /// const text = list.insertContainer(1, new LoroText());
    /// text.insert(0, "Hello");
    /// console.log(list.getRangeDeepValueWithID(0, 2));
    /// // [100, { cid: "cid:0@1:Text", value: "Hello" }]
    /// ```
    #[wasm_bindgen(js_name = "getRangeDeepValueWithID", skip_typescript)]
    pub fn get_range_deep_value_with_id(&self, start: isize, end: isize) -> JsResult<JsValue> {
        let value = self
            .handler
            .get_slice_deep_value_with_id(start.max(0) as usize, end.max(0) as usize)?;
        Ok(value.into())
    }

    /// Get the deep value of the elements in the range `[start, end)`.
    ///
    /// Each child container in the range is recursively resolved to its deep
    /// value. Negative bounds are clamped to 0 and out-of-range bounds are
    /// clamped to the list length; an empty or inverted range returns `[]`.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getMovableList("list");
    /// list.insert(0, 100);
    /// const text = list.insertContainer(1, new LoroText());
    /// text.insert(0, "Hello");
    /// console.log(list.getRangeValue(0, 2));  // [100, "Hello"]
    /// ```
    #[wasm_bindgen(js_name = "getRangeValue", skip_typescript)]
    pub fn get_range_value(&self, start: isize, end: isize) -> JsResult<JsValue> {
        let value = self
            .handler
            .get_slice_deep_value(start.max(0) as usize, end.max(0) as usize)?;
        Ok(value.into())
    }

    /// Insert a container at the index.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc, LoroText } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// const text = list.insertContainer(1, new LoroText());
    /// text.insert(0, "Hello");
    /// console.log(list.toJSON());  // [100, "Hello"];
    /// ```
    #[wasm_bindgen(js_name = "insertContainer", skip_typescript)]
    pub fn insert_container(&mut self, index: usize, child: JsContainer) -> JsResult<JsContainer> {
        let child = js_to_container(child)?;
        let c = self.handler.insert_container(index, child.to_handler())?;
        Ok(handler_to_js_value(c, false)?.into())
    }

    /// Push a container to the end of the list.
    #[wasm_bindgen(js_name = "pushContainer", skip_typescript)]
    pub fn push_container(&mut self, child: JsContainer) -> JsResult<JsContainer> {
        self.insert_container(self.length(), child)
    }

    /// Subscribe to the changes of the list.
    ///
    /// Returns a subscription callback, which can be used to unsubscribe.
    ///
    /// The events will be emitted after a transaction is committed. A transaction is committed when:
    ///
    /// - `doc.commit()` is called.
    /// - `doc.export(mode)` is called.
    /// - `doc.import(data)` is called.
    /// - `doc.checkout(version)` is called.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.subscribe((event)=>{
    ///     console.log(event);
    /// });
    /// list.insert(0, 100);
    /// doc.commit();
    /// ```
    #[wasm_bindgen(skip_typescript)]
    pub fn subscribe(&self, f: js_sys::Function) -> JsResult<JsValue> {
        let observer = observer::Observer::new(f);
        let loro = self
            .handler
            .doc()
            .ok_or_else(|| JsError::new("Document is not attached"))?;
        let sub = loro.subscribe(
            &self.handler.id(),
            Arc::new(move |e| {
                put_event_in_pending_queue(observer.clone(), e);
            }),
        );
        Ok(subscription_to_js_function_callback(sub))
    }

    /// Get the length of list.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const list = doc.getList("list");
    /// list.insert(0, 100);
    /// list.insert(1, "foo");
    /// list.insert(2, true);
    /// console.log(list.length);  // 3
    /// ```
    #[wasm_bindgen(js_name = "length", getter)]
    pub fn length(&self) -> usize {
        self.handler.len()
    }

    /// Get the parent container.
    ///
    /// - The parent container of the root tree is `undefined`.
    /// - The object returned is a new js object each time because it need to cross
    ///   the WASM boundary.
    pub fn parent(&self) -> JsResult<JsContainerOrUndefined> {
        if let Some(p) = self.handler.parent() {
            Ok(handler_to_js_value(p, false)?.into())
        } else {
            Ok(JsContainerOrUndefined::from(JsValue::UNDEFINED))
        }
    }

    /// Whether the container is attached to a document.
    ///
    /// If it's detached, the operations on the container will not be persisted.
    #[wasm_bindgen(js_name = "isAttached")]
    pub fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    /// Get the attached container associated with this.
    ///
    /// Returns an attached `Container` that equals to this or created by this, otherwise `undefined`.
    #[wasm_bindgen(js_name = "getAttached")]
    pub fn get_attached(&self) -> JsResult<JsLoroListOrUndefined> {
        if self.is_attached() {
            let value: JsValue = self.clone().into();
            return Ok(value.into());
        }

        if let Some(h) = self.handler.get_attached() {
            Ok(handler_to_js_value(Handler::MovableList(h), false)?.into())
        } else {
            Ok(JsValue::UNDEFINED.into())
        }
    }

    /// Get the cursor of the container.
    #[wasm_bindgen(skip_typescript)]
    pub fn getCursor(&self, pos: usize, side: JsSide) -> JsResult<Option<Cursor>> {
        Ok(self
            .handler
            .get_cursor(pos, parse_side(side)?)
            .map(|pos| Cursor { pos }))
    }

    /// Move the element from `from` to `to`.
    ///
    /// The new position of the element will be `to`.
    /// Move the element from `from` to `to`.
    ///
    /// The new position of the element will be `to`. This method is optimized to prevent redundant
    /// operations that might occur with a naive remove and insert approach. Specifically, it avoids
    /// creating surplus values in the list, unlike a delete followed by an insert, which can lead to
    /// additional values in cases of concurrent edits. This ensures more efficient and accurate
    /// operations in a MovableList.
    #[wasm_bindgen(js_name = "move")]
    pub fn mov(&self, from: usize, to: usize) -> JsResult<()> {
        self.handler.mov(from, to)?;
        Ok(())
    }

    /// Set the value at the given position.
    ///
    /// It's different from `delete` + `insert` that it will replace the value at the position.
    ///
    /// For example, if you have a list `[1, 2, 3]`, and you call `set(1, 100)`, the list will be `[1, 100, 3]`.
    /// If concurrently someone call `set(1, 200)`, the list will be `[1, 200, 3]` or `[1, 100, 3]`.
    ///
    /// But if you use `delete` + `insert` to simulate the set operation, they may create redundant operations
    /// and the final result will be `[1, 100, 200, 3]` or `[1, 200, 100, 3]`.
    #[wasm_bindgen(skip_typescript)]
    pub fn set(&self, pos: usize, value: JsLoroValue) -> JsResult<()> {
        let js_value: JsValue = value.into();
        let loro_value = js_value_to_loro_value(&js_value)?;
        self.handler.set(pos, loro_value)?;
        Ok(())
    }

    /// Set the container at the given position.
    #[wasm_bindgen(skip_typescript)]
    pub fn setContainer(&self, pos: usize, child: JsContainer) -> JsResult<JsContainer> {
        let child = js_to_container(child)?;
        let c = self.handler.set_container(pos, child.to_handler())?;
        Ok(handler_to_js_value(c, false)?.into())
    }

    /// Push a value to the end of the list.
    #[wasm_bindgen(skip_typescript)]
    pub fn push(&self, value: JsLoroValue) -> JsResult<()> {
        let js_value: JsValue = value.into();
        let loro_value = js_value_to_loro_value(&js_value)?;
        self.handler.push(loro_value)?;
        Ok(())
    }

    /// Pop a value from the end of the list.
    pub fn pop(&self) -> JsResult<Option<JsLoroValue>> {
        let v = self.handler.pop()?;
        Ok(v.map(|v| {
            let v: JsValue = v.into();
            v.into()
        }))
    }

    /// Delete all elements in the list.
    pub fn clear(&self) -> JsResult<()> {
        self.handler.clear()?;
        Ok(())
    }

    /// Get the creator of the list item at the given position.
    pub fn getCreatorAt(&self, pos: usize) -> Option<JsStrPeerID> {
        self.handler.get_creator_at(pos).map(peer_id_to_js)
    }

    /// Get the last mover of the list item at the given position.
    pub fn getLastMoverAt(&self, pos: usize) -> Option<JsStrPeerID> {
        self.handler.get_last_mover_at(pos).map(peer_id_to_js)
    }

    /// Get the last editor of the list item at the given position.
    pub fn getLastEditorAt(&self, pos: usize) -> Option<JsStrPeerID> {
        self.handler.get_last_editor_at(pos).map(peer_id_to_js)
    }

    /// Id of the element visible at `pos`.
    ///
    /// The id is assigned when the element is inserted (`{ peer, lamport }`).
    /// `move` and `set` do not change it.
    ///
    /// This is not the slot id a cursor anchors. `getCursor` anchors the list
    /// item at a position (`{ peer, counter }`), which is what
    /// `LoroList.getIdAt` returns. A move allocates a new list item and leaves
    /// this element id in place.
    ///
    /// The ids are those of the elements visible in the current document
    /// state: after `checkout`, while the document is detached, and after
    /// importing a shallow snapshot. A container that is not attached to a
    /// document has no element ids. An index past the end returns `undefined`.
    /// This does not throw for an out-of-range index.
    pub fn getElemIdAt(&self, pos: usize) -> JsResult<Option<JsIdLp>> {
        match self.handler.get_elem_id_at(pos) {
            Some(id) => Ok(Some(idlp_to_js(&id)?.into())),
            None => Ok(None),
        }
    }

    /// User index of the visible element `id`, or `undefined` when this state
    /// does not contain it.
    ///
    /// `id` is an element id (`{ peer, lamport }`), not the slot id from
    /// `getCursor` or `LoroList.getIdAt`. An unknown id and the id of an
    /// element deleted at this version return `undefined`. A malformed id
    /// throws a readable error.
    pub fn getIndexOfElemId(&self, id: JsIdLp) -> JsResult<Option<usize>> {
        Ok(self.handler.get_index_of_elem_id(js_to_idlp(id)?))
    }

    /// Element ids of the values visible in the current state, in user order.
    ///
    /// `getElemIds()[i]` is `getElemIdAt(i)`. A detached container returns
    /// `[]`. These are element ids, not the slot ids `getCursor` anchors or
    /// `LoroList.getIdAt` returns.
    pub fn getElemIds(&self) -> JsResult<JsIdLps> {
        let arr = Array::new();
        for id in self.handler.get_elem_ids() {
            arr.push(&idlp_to_js(&id)?);
        }
        let value: JsValue = arr.into();
        Ok(value.into())
    }

    /// Check if the container is deleted
    pub fn isDeleted(&self) -> bool {
        self.handler.is_deleted()
    }

    /// Get the shallow value of the movable list.
    ///
    /// Unlike `toJSON()` which recursively resolves all containers to their values,
    /// `getShallowValue()` returns container IDs as strings for any nested containers.
    ///
    /// ```js
    /// const doc = new LoroDoc();
    /// doc.setPeerId("1");
    /// const list = doc.getMovableList("list");
    /// list.insert(0, 1);
    /// list.insert(1, "two");
    /// const subList = list.insertContainer(2, new LoroList());
    /// subList.insert(0, "sub");
    /// list.getShallowValue(); // [1, "two", "cid:2@1:List"]
    /// list.toJSON(); // [1, "two", ["sub"]]
    /// ```
    #[wasm_bindgen(js_name = "getShallowValue")]
    pub fn get_shallow_value(&self) -> JsLoroListValue {
        let v: JsValue = self.handler.get_value().into();
        v.into()
    }
}

/// The handler of a tree(forest) container.
///
/// Learn more at https://loro.dev/docs/tutorial/tree
#[derive(Clone)]
#[wasm_bindgen]
pub struct LoroTree {
    handler: TreeHandler,
}

extern crate alloc;
/// The handler of a tree node.
#[allow(missing_docs)]
#[derive(TryFromJsValue, Clone)]
#[wasm_bindgen]
pub struct LoroTreeNode {
    id: TreeID,
    tree: TreeHandler,
}

fn parse_js_parent(parent: &JsParentTreeID) -> JsResult<Option<TreeID>> {
    let js_value: JsValue = parent.into();
    let parent: Option<TreeID> = if js_value.is_undefined() {
        None
    } else {
        Some(TreeID::try_from(js_value)?)
    };
    Ok(parent)
}

fn parse_js_tree_node(parent: &JsTreeNodeOrUndefined) -> JsResult<Option<LoroTreeNode>> {
    let js_value: &JsValue = parent.as_ref();
    let parent: Option<LoroTreeNode> = if js_value.is_undefined() {
        None
    } else {
        Some(LoroTreeNode::try_from(js_value)?)
    };
    Ok(parent)
}

// TODO: avoid converting
fn parse_js_tree_id(target: &JsTreeID) -> JsResult<TreeID> {
    let target: JsValue = target.into();
    let target = TreeID::try_from(target)?;
    Ok(target)
}

#[wasm_bindgen]
impl LoroTreeNode {
    fn from_tree(id: TreeID, tree: TreeHandler) -> Self {
        Self { id, tree }
    }

    /// The TreeID of the node.
    #[wasm_bindgen(getter, js_name = "id")]
    pub fn id(&self) -> JsTreeID {
        let value: JsValue = self.id.into();
        value.into()
    }

    /// Create a new node as the child of the current node and
    /// return an instance of `LoroTreeNode`.
    ///
    /// If the index is not provided, the new node will be appended to the end.
    ///
    /// @example
    /// ```typescript
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// let doc = new LoroDoc();
    /// let tree = doc.getTree("tree");
    /// let root = tree.createNode();
    /// let node = root.createNode();
    /// let node2 = root.createNode(0);
    /// //    root
    /// //    /  \
    /// // node2 node
    /// ```
    // Using custom typescript for generic on returned node
    #[wasm_bindgen(js_name = "createNode", skip_typescript)]
    pub fn create_node(&self, index: Option<usize>) -> JsResult<LoroTreeNode> {
        let id = if let Some(index) = index {
            self.tree.create_at(TreeParentId::Node(self.id), index)?
        } else {
            self.tree.create(TreeParentId::Node(self.id))?
        };
        let node = LoroTreeNode::from_tree(id, self.tree.clone());
        Ok(node)
    }

    // Using custom typescript for generic parameter & optional argument
    #[wasm_bindgen(js_name = "move", skip_typescript)]
    pub fn mov(&self, parent: &JsTreeNodeOrUndefined, index: Option<usize>) -> JsResult<()> {
        let parent: Option<LoroTreeNode> = parse_js_tree_node(parent)?;
        if let Some(index) = index {
            self.tree
                .move_to(self.id, parent.map(|x| x.id).into(), index)?
        } else {
            self.tree.mov(self.id, parent.map(|x| x.id).into())?;
        }

        Ok(())
    }

    /// Move the tree node to be after the target node.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const tree = doc.getTree("tree");
    /// const root = tree.createNode();
    /// const node = root.createNode();
    /// const node2 = root.createNode();
    /// node2.moveAfter(node);
    /// // root
    /// //  /  \
    /// // node node2
    /// ```
    #[wasm_bindgen(js_name = "moveAfter")]
    pub fn mov_after(&self, target: &LoroTreeNode) -> JsResult<()> {
        self.tree.mov_after(self.id, target.id)?;
        Ok(())
    }

    /// Move the tree node to be before the target node.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const tree = doc.getTree("tree");
    /// const root = tree.createNode();
    /// const node = root.createNode();
    /// const node2 = root.createNode();
    /// node2.moveBefore(node);
    /// //   root
    /// //  /    \
    /// // node2 node
    /// ```
    #[wasm_bindgen(js_name = "moveBefore")]
    pub fn mov_before(&self, target: &LoroTreeNode) -> JsResult<()> {
        self.tree.mov_before(self.id, target.id)?;
        Ok(())
    }

    /// Get the index of the node in the parent's children.
    #[wasm_bindgen]
    pub fn index(&self) -> JsResult<Option<usize>> {
        let index = self.tree.get_index_by_tree_id(&self.id);
        Ok(index)
    }

    /// Get the `Fractional Index` of the node.
    ///
    /// Note: the tree container must be attached to the document.
    #[wasm_bindgen(js_name = "fractionalIndex")]
    pub fn fractional_index(&self) -> JsResult<JsPositionOrUndefined> {
        if self.tree.is_attached() {
            let pos = self.tree.get_position_by_tree_id(&self.id);
            let ans = if let Some(pos) = pos.map(|x| x.to_string()) {
                JsValue::from_str(&pos).into()
            } else {
                JsValue::UNDEFINED.into()
            };
            Ok(ans)
        } else {
            Err(JsValue::from_str("Tree is detached"))
        }
    }

    /// Get the associated metadata map container of a tree node.
    #[wasm_bindgen(getter, skip_typescript)]
    pub fn data(&self) -> JsResult<LoroMap> {
        let data = self.tree.get_meta(self.id)?;
        let map = LoroMap { handler: data };
        Ok(map)
    }

    #[wasm_bindgen(js_name = "toJSON", skip_typescript)]
    pub fn get_deep_value(&self) -> JsResult<JsValue> {
        let value = self
            .tree
            .get_all_hierarchy_nodes_under(TreeParentId::Node(self.id));
        let node = TreeNodeWithChildren {
            id: self.id,
            parent: self
                .tree
                .get_node_parent(&self.id)
                .ok_or_else(|| JsError::new("Tree node parent not found"))?,
            fractional_index: self
                .tree
                .get_position_by_tree_id(&self.id)
                .unwrap_or_default(),
            index: self.tree.get_index_by_tree_id(&self.id).unwrap_or(0),
            children: value,
        };
        LoroTree {
            handler: self.tree.clone(),
        }
        .get_node_with_children(vec![node], true)
        .map(|nodes| nodes.get(0))
    }

    // Using custom typescript for generic parameter on the returned node
    #[wasm_bindgen(skip_typescript)]
    pub fn parent(&self) -> JsResult<Option<LoroTreeNode>> {
        let parent = self
            .tree
            .get_node_parent(&self.id)
            .ok_or(JsValue::from_str(&format!("TreeID({}) not found", self.id)))?;
        let ans = parent
            .tree_id()
            .map(|p| LoroTreeNode::from_tree(p, self.tree.clone()));
        Ok(ans)
    }

    /// Get the children of this node.
    ///
    /// The objects returned are new js objects each time because they need to cross
    /// the WASM boundary.
    #[wasm_bindgen(skip_typescript)]
    pub fn children(&self) -> JsValue {
        let Some(children) = self.tree.children(&TreeParentId::Node(self.id)) else {
            return JsValue::undefined();
        };
        let children = children.into_iter().map(|c| {
            let node = LoroTreeNode::from_tree(c, self.tree.clone());
            JsValue::from(node)
        });
        Array::from_iter(children).into()
    }

    /// Check if the node is deleted.
    #[wasm_bindgen(js_name = "isDeleted")]
    pub fn is_deleted(&self) -> JsResult<bool> {
        let ans = self.tree.is_node_deleted(&self.id)?;
        Ok(ans)
    }

    /// Get the last mover of this node.
    pub fn getLastMoveId(&self) -> JsResult<Option<JsID>> {
        match self.tree.get_last_move_id(&self.id) {
            Some(x) => Ok(Some(id_to_js(&x)?.into())),
            None => Ok(None),
        }
    }

    /// Get the creation id of this node.
    pub fn creationId(&self) -> JsResult<JsID> {
        Ok(id_to_js(&self.id.id())?.into())
    }

    /// Get the creator of this node.
    pub fn creator(&self) -> JsStrPeerID {
        peer_id_to_js(self.id.peer)
    }
}

#[wasm_bindgen]
impl LoroTree {
    /// Create a new detached LoroTree (not attached to any LoroDoc).
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            handler: TreeHandler::new_detached(),
        }
    }

    /// "Tree"
    pub fn kind(&self) -> JsTreeStr {
        JsValue::from_str("Tree").into()
    }

    /// Create a new tree node as the child of parent and return a `LoroTreeNode` instance.
    /// If the parent is undefined, the tree node will be a root node.
    ///
    /// If the index is not provided, the new node will be appended to the end.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const tree = doc.getTree("tree");
    /// const root = tree.createNode();
    /// const node = tree.createNode(undefined, 0);
    ///
    /// //  undefined
    /// //    /   \
    /// // node  root
    /// ```
    #[wasm_bindgen(js_name = "createNode", skip_typescript)]
    pub fn create_node(
        &mut self,
        parent: &JsParentTreeID,
        index: Option<usize>,
    ) -> JsResult<LoroTreeNode> {
        let parent: Option<TreeID> = parse_js_parent(parent)?;
        let id = if let Some(index) = index {
            self.handler.create_at(parent.into(), index)?
        } else {
            self.handler.create(parent.into())?
        };
        let node = LoroTreeNode::from_tree(id, self.handler.clone());
        Ok(node)
    }

    /// Move the target tree node to be a child of the parent.
    /// It's not allowed that the target is an ancestor of the parent
    /// or the target and the parent are the same node.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const tree = doc.getTree("tree");
    /// const root = tree.createNode();
    /// const node = root.createNode();
    /// const node2 = node.createNode();
    /// tree.move(node2.id, root.id);
    /// // Error will be thrown if move operation creates a cycle
    /// // tree.move(root.id, node.id);
    /// ```
    #[wasm_bindgen(js_name = "move")]
    pub fn mov(
        &mut self,
        target: &JsTreeID,
        parent: &JsParentTreeID,
        index: Option<usize>,
    ) -> JsResult<()> {
        let target = parse_js_tree_id(target)?;
        let parent = parse_js_parent(parent)?;

        if let Some(index) = index {
            self.handler.move_to(target, parent.into(), index)?
        } else {
            self.handler.mov(target, parent.into())?
        };

        Ok(())
    }

    /// Delete a tree node from the forest.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const tree = doc.getTree("tree");
    /// const root = tree.createNode();
    /// const node = root.createNode();
    /// tree.delete(node.id);
    /// ```
    pub fn delete(&mut self, target: &JsTreeID) -> JsResult<()> {
        let target = parse_js_tree_id(target)?;
        self.handler.delete(target)?;
        Ok(())
    }

    /// Get LoroTreeNode by the TreeID.
    // Using custom typescript for generic parameter on the returned node
    #[wasm_bindgen(js_name = "getNodeByID", skip_typescript)]
    pub fn get_node_by_id(&self, target: &JsTreeID) -> Option<LoroTreeNode> {
        let target: JsValue = target.into();
        let target = TreeID::try_from(target).ok()?;
        if self.handler.is_node_unexist(&target) {
            return None;
        }
        Some(LoroTreeNode::from_tree(target, self.handler.clone()))
    }

    /// Get the id of the container.
    #[wasm_bindgen(js_name = "id", getter)]
    pub fn id(&self) -> JsContainerID {
        let value: JsValue = (&self.handler.id()).into();
        value.into()
    }

    /// Return `true` if the tree contains the TreeID, include deleted node.
    #[wasm_bindgen(js_name = "has")]
    pub fn contains(&self, target: &JsTreeID) -> bool {
        let target: JsValue = target.into();
        match TreeID::try_from(target) {
            Ok(id) => self.handler.contains(id),
            Err(_) => false,
        }
    }

    /// Return `None` if the node is not exist, otherwise return `Some(true)` if the node is deleted.
    #[wasm_bindgen(js_name = "isNodeDeleted")]
    pub fn is_node_deleted(&self, target: &JsTreeID) -> JsResult<bool> {
        let target: JsValue = target.into();
        let target = TreeID::try_from(target)?;
        let ans = self.handler.is_node_deleted(&target)?;
        Ok(ans)
    }

    /// Get the hierarchy array of the forest.
    ///
    /// Note: the metadata will be not resolved. So if you don't only care about hierarchy
    /// but also the metadata, you should use `toJson()`.
    ///
    // TODO: perf
    #[wasm_bindgen(js_name = "toArray", skip_typescript)]
    pub fn to_array(&self) -> JsResult<Array> {
        let value = self
            .handler
            .get_all_hierarchy_nodes_under(TreeParentId::Root);
        self.get_node_with_children(value, false)
    }

    /// Get the flat array of the forest. If `with_deleted` is true, the deleted nodes will be included.
    #[wasm_bindgen(js_name = "getNodes", skip_typescript)]
    pub fn get_nodes(&self, options: JsGetNodesProp) -> JsResult<Array> {
        let with_deleted = if options.is_undefined() {
            false
        } else {
            Reflect::get(&options.into(), &JsValue::from_str("withDeleted"))?
                .as_bool()
                .unwrap_or(false)
        };
        let nodes = Array::new();
        for v in self.handler.get_nodes_under(TreeParentId::Root) {
            let node = LoroTreeNode::from_tree(v.id, self.handler.clone());
            nodes.push(&node.into());
        }
        if with_deleted {
            for v in self.handler.get_nodes_under(TreeParentId::Deleted) {
                let node = LoroTreeNode::from_tree(v.id, self.handler.clone());
                nodes.push(&node.into());
            }
        }
        Ok(nodes)
    }

    fn get_node_with_children(
        &self,
        value: Vec<TreeNodeWithChildren>,
        resolve_meta: bool,
    ) -> JsResult<Array> {
        let ans = Array::new();
        let mut pending = vec![(value, ans.clone())];
        while let Some((nodes, output)) = pending.pop() {
            let start = pending.len();
            for mut node in nodes {
                let children = Array::new();
                let obj = self.tree_node_to_shallow_js_obj(&node, resolve_meta, &children)?;
                output.push(&obj);
                let child_nodes = std::mem::take(&mut node.children);
                if !child_nodes.is_empty() {
                    pending.push((child_nodes, children));
                }
            }
            pending[start..].reverse();
        }
        Ok(ans)
    }

    fn tree_node_to_shallow_js_obj(
        &self,
        v: &TreeNodeWithChildren,
        resolve_meta: bool,
        children: &Array,
    ) -> JsResult<JsValue> {
        let id_str = v.id.to_string();
        let parent = v
            .parent
            .tree_id()
            .map(|x| JsValue::from_str(&x.to_string()))
            .unwrap_or(JsValue::undefined());
        let position = v.fractional_index.to_string();
        let map = LoroMap {
            handler: self.handler.get_meta_for_existing_node(v.id)?,
        };
        let meta: JsValue = if resolve_meta {
            map.to_json()?
        } else {
            map.into()
        };
        Ok(make_tree_node_obj(
            &id_str, parent, v.index, &position, meta, children,
        ))
    }

    /// Get the hierarchy array with metadata of the forest.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const tree = doc.getTree("tree");
    /// const root = tree.createNode();
    /// root.data.set("color", "red");
    /// // [ { id: '0@F2462C4159C4C8D1', parent: null, meta: { color: 'red' }, children: [] } ]
    /// console.log(tree.toJSON());
    /// ```
    #[wasm_bindgen(js_name = "toJSON")]
    pub fn to_json(&self) -> JsResult<JsValue> {
        to_json::handler_to_json_js_value(&self.handler)
    }

    /// Get the deep value of the tree with its container id.
    ///
    /// The result is a `{ cid, value }` object, where `cid` is the container id
    /// string (the same as `tree.id`) and `value` is the deep value of the
    /// tree (each node's `meta` is the deep value of its associated metadata
    /// map). This is the same node shape that `LoroDoc.getDeepValueWithID()`
    /// emits for every container.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const tree = doc.getTree("tree");
    /// const root = tree.createNode();
    /// root.data.set("color", "red");
    /// console.log(tree.getDeepValueWithID());
    /// // { cid: "cid:root-tree:Tree",
    /// //   value: [ { id: '0@1', parent: null, ..., meta: { color: 'red' }, children: [] } ] }
    /// ```
    #[wasm_bindgen(js_name = "getDeepValueWithID", skip_typescript)]
    pub fn get_deep_value_with_id(&self) -> JsResult<JsValue> {
        Ok(self.handler.get_deep_value_with_id()?.into())
    }

    /// Get all tree nodes of the forest, including deleted nodes.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const tree = doc.getTree("tree");
    /// const root = tree.createNode();
    /// const node = root.createNode();
    /// const node2 = node.createNode();
    /// console.log(tree.nodes());
    /// ```
    pub fn nodes(&mut self) -> Vec<LoroTreeNode> {
        self.handler
            .nodes()
            .into_iter()
            .map(|n| LoroTreeNode::from_tree(n, self.handler.clone()))
            .collect()
    }

    /// Get the root nodes of the forest.
    pub fn roots(&self) -> Vec<LoroTreeNode> {
        self.handler
            .roots()
            .into_iter()
            .map(|n| LoroTreeNode::from_tree(n, self.handler.clone()))
            .collect()
    }

    /// Subscribe to the changes of the tree.
    ///
    /// Returns a subscription callback, which can be used to unsubscribe.
    ///
    /// Trees have three types of events: `create`, `delete`, and `move`.
    /// - `create`: Creates a new node with its `target` TreeID. If `parent` is undefined,
    ///             a root node is created; otherwise, a child node of `parent` is created.
    ///             If the node being created was previously deleted and has archived child nodes,
    ///             create events for these child nodes will also be received.
    /// - `delete`: Deletes the target node. The structure and state of the target node and
    ///             its child nodes are archived, and delete events for the child nodes will not be received.
    /// - `move`:   Moves the target node. If `parent` is undefined, the target node becomes a root node;
    ///             otherwise, it becomes a child node of `parent`.
    ///
    /// If a tree container is subscribed, the event of metadata changes will also be received as a MapDiff.
    /// And event's `path` will end with `TreeID`.
    ///
    /// The events will be emitted after a transaction is committed. A transaction is committed when:
    ///
    /// - `doc.commit()` is called.
    /// - `doc.export(mode)` is called.
    /// - `doc.import(data)` is called.
    /// - `doc.checkout(version)` is called.
    ///
    /// @example
    /// ```ts
    /// import { LoroDoc } from "loro-crdt";
    ///
    /// const doc = new LoroDoc();
    /// const tree = doc.getTree("tree");
    /// tree.subscribe((event)=>{
    ///     // event.type: "create" | "delete" | "move"
    /// });
    /// const root = tree.createNode();
    /// const node = root.createNode();
    /// doc.commit();
    /// ```
    #[wasm_bindgen(skip_typescript)]
    pub fn subscribe(&self, f: js_sys::Function) -> JsResult<JsValue> {
        let observer = observer::Observer::new(f);
        let doc = self
            .handler
            .doc()
            .ok_or_else(|| JsError::new("Document is not attached"))?;
        let ans = doc.subscribe(
            &self.handler.id(),
            Arc::new(move |e| {
                put_event_in_pending_queue(observer.clone(), e);
            }),
        );
        Ok(subscription_to_js_function_callback(ans))
    }

    /// Get the parent container of the tree container.
    ///
    /// - The parent container of the root tree is `undefined`.
    /// - The object returned is a new js object each time because it need to cross
    ///   the WASM boundary.
    pub fn parent(&self) -> JsResult<JsContainerOrUndefined> {
        if let Some(p) = HandlerTrait::parent(&self.handler) {
            Ok(handler_to_js_value(p, false)?.into())
        } else {
            Ok(JsContainerOrUndefined::from(JsValue::UNDEFINED))
        }
    }

    /// Whether the container is attached to a document.
    ///
    /// If it's detached, the operations on the container will not be persisted.
    #[wasm_bindgen(js_name = "isAttached")]
    pub fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    /// Get the attached container associated with this.
    ///
    /// Returns an attached `Container` that equals to this or created by this, otherwise `undefined`.
    #[wasm_bindgen(js_name = "getAttached")]
    pub fn get_attached(&self) -> JsResult<JsLoroTreeOrUndefined> {
        if self.is_attached() {
            let value: JsValue = self.clone().into();
            return Ok(value.into());
        }

        if let Some(h) = self.handler.get_attached() {
            Ok(handler_to_js_value(Handler::Tree(h), false)?.into())
        } else {
            Ok(JsValue::UNDEFINED.into())
        }
    }

    /// Set whether to generate a fractional index for moving and creating.
    ///
    /// A fractional index can be used to determine the position of tree nodes among their siblings.
    ///
    /// The jitter is used to avoid conflicts when multiple users are creating a node at the same position.
    /// A value of 0 is the default, which means no jitter; any value larger than 0 will enable jitter.
    ///
    /// Generally speaking, higher jitter value will increase the size of the operation
    /// [Read more about it](https://www.loro.dev/blog/movable-tree#implementation-and-encoding-size)
    #[wasm_bindgen(js_name = "enableFractionalIndex")]
    pub fn enable_fractional_index(&self, jitter: u8) {
        self.handler.enable_fractional_index(jitter);
    }

    /// Disable the fractional index generation when you don't need the Tree's siblings to be sorted.
    /// The fractional index will always be set to the same default value 0.
    ///
    /// After calling this, you cannot use `tree.moveTo()`, `tree.moveBefore()`, `tree.moveAfter()`,
    /// and `tree.createAt()`.
    #[wasm_bindgen(js_name = "disableFractionalIndex")]
    pub fn disable_fractional_index(&self) {
        self.handler.disable_fractional_index();
    }

    /// Whether the tree enables the fractional index generation.
    #[wasm_bindgen(js_name = "isFractionalIndexEnabled")]
    pub fn is_fractional_index_enabled(&self) -> bool {
        self.handler.is_fractional_index_enabled()
    }

    /// Check if the container is deleted
    pub fn isDeleted(&self) -> bool {
        self.handler.is_deleted()
    }

    /// Get the shallow value of the tree.
    ///
    /// Unlike `toJSON()` which recursively resolves nested containers to their values,
    /// `getShallowValue()` returns container IDs as strings for any nested containers.
    ///
    /// @example
    /// ```ts
    /// const doc = new LoroDoc();
    /// doc.setPeerId("1");
    /// const tree = doc.getTree("tree");
    /// const root = tree.createNode();
    /// root.data.set("name", "root");
    /// const text = root.data.setContainer("content", new LoroText());
    /// text.insert(0, "Hello");
    ///
    /// console.log(tree.getShallowValue());
    /// // [{
    /// //   id: "0@1",
    /// //   parent: null,
    /// //   index: 0,
    /// //   fractional_index: "80",
    /// //   meta: "cid:0@1:Map",
    /// //   children: []
    /// // }]
    ///
    /// console.log(tree.toJSON());
    /// // [{
    /// //   id: "0@1",
    /// //   parent: null,
    /// //   index: 0,
    /// //   fractional_index: "80",
    /// //   meta: {
    /// //     name: "root",
    /// //     content: "Hello"
    /// //   },
    /// //   children: []
    /// // }]
    /// ```
    #[wasm_bindgen(js_name = "getShallowValue")]
    pub fn get_shallow_value(&self) -> JsLoroTreeValue {
        let v: JsValue = self.handler.get_value().into();
        v.into()
    }
}

impl Default for LoroTree {
    fn default() -> Self {
        Self::new()
    }
}

/// Cursor is a stable position representation in the doc.
/// When expressing the position of a cursor, using "index" can be unstable
/// because the cursor's position may change due to other deletions and insertions,
/// requiring updates with each edit. To stably represent a position or range within
/// a list structure, we can utilize the ID of each item/character on List CRDT or
/// Text CRDT for expression.
///
/// Loro optimizes State metadata by not storing the IDs of deleted elements. This
/// approach complicates tracking cursors since they rely on these IDs. The solution
/// recalculates position by replaying relevant history to update cursors
/// accurately. To minimize the performance impact of history replay, the system
/// updates cursor info to reference only the IDs of currently present elements,
/// thereby reducing the need for replay.
///
/// @example
/// ```ts
///
/// const doc = new LoroDoc();
/// const text = doc.getText("text");
/// text.insert(0, "123");
/// const pos0 = text.getCursor(0, 0);
/// {
///   const ans = doc.getCursorPos(pos0!);
///   expect(ans.offset).toBe(0);
/// }
/// text.insert(0, "1");
/// {
///   const ans = doc.getCursorPos(pos0!);
///   expect(ans.offset).toBe(1);
/// }
/// ```
#[derive(Clone)]
#[wasm_bindgen]
pub struct Cursor {
    pos: cursor::Cursor,
}

#[wasm_bindgen]
impl Cursor {
    /// Get the id of the given container.
    pub fn containerId(&self) -> JsContainerID {
        let js_value: JsValue = self.pos.container.to_string().into();
        JsContainerID::from(js_value)
    }

    /// Get the ID that represents the position.
    ///
    /// It can be undefined if it's not bind into a specific ID.
    pub fn pos(&self) -> JsResult<Option<JsID>> {
        match self.pos.id {
            Some(id) => {
                let value: JsValue = id_to_js(&id)?;
                Ok(Some(value.into()))
            }
            None => Ok(None),
        }
    }

    /// Get which side of the character/list item the cursor is on.
    pub fn side(&self) -> JsSide {
        JsValue::from(match self.pos.side {
            cursor::Side::Left => -1,
            cursor::Side::Middle => 0,
            cursor::Side::Right => 1,
        })
        .into()
    }

    /// Encode the cursor into a Uint8Array.
    pub fn encode(&self) -> Vec<u8> {
        self.pos.encode()
    }

    /// Decode the cursor from a Uint8Array.
    pub fn decode(data: &[u8]) -> JsResult<Cursor> {
        let pos = cursor::Cursor::decode(data).map_err(|e| JsValue::from_str(&e.to_string()))?;
        Ok(Cursor { pos })
    }

    /// "Cursor"
    pub fn kind(&self) -> JsValue {
        JsValue::from_str("Cursor")
    }
}

fn loro_value_to_js_value_or_container(value: ValueOrHandler, for_json: bool) -> JsResult<JsValue> {
    match value {
        ValueOrHandler::Value(v) => {
            let value: JsValue = v.into();
            Ok(value)
        }
        ValueOrHandler::Handler(c) => handler_to_js_value(c, for_json),
    }
}

/// `UndoManager` is responsible for handling undo and redo operations.
///
/// By default, the maxUndoSteps is set to 100, mergeInterval is set to 1000 ms.
///
/// Each commit made by the current peer is recorded as an undo step in the `UndoManager`.
/// Undo steps can be merged if they occur within a specified merge interval.
///
/// Note that undo operations are local and cannot revert changes made by other peers.
/// To undo changes made by other peers, consider using the time travel feature.
///
/// Once the `peerId` is bound to the `UndoManager` in the document, it cannot be changed.
/// Otherwise, the `UndoManager` may not function correctly.
#[wasm_bindgen]
#[derive(Debug)]
pub struct UndoManager {
    undo: Arc<parking_lot::ReentrantMutex<InnerUndoManager>>,
}

#[wasm_bindgen]
impl UndoManager {
    /// `UndoManager` is responsible for handling undo and redo operations.
    ///
    /// PeerID cannot be changed during the lifetime of the UndoManager.
    ///
    /// Note that undo operations are local and cannot revert changes made by other peers.
    /// To undo changes made by other peers, consider using the time travel feature.
    ///
    /// Each commit made by the current peer is recorded as an undo step in the `UndoManager`.
    /// Undo steps can be merged if they occur within a specified merge interval.
    ///
    /// ## Config
    ///
    /// - `mergeInterval`: Optional. The interval in milliseconds within which undo steps can be merged. Default is 1000 ms.
    /// - `maxUndoSteps`: Optional. The maximum number of undo steps to retain. Default is 100.
    /// - `excludeOriginPrefixes`: Optional. An array of string prefixes. Events with origins matching these prefixes will be excluded from undo steps.
    /// - `onPush`: Optional. A callback function that is called when an undo/redo step is pushed.
    ///    The function can return a meta data value that will be attached to the given stack item.
    /// - `onPop`: Optional. A callback function that is called when an undo/redo step is popped.
    ///    The function will have a meta data value that was attached to the given stack item when
    ///   `onPush` was called.
    #[wasm_bindgen(constructor)]
    pub fn new(doc: &LoroDoc, config: JsUndoConfig) -> Self {
        let max_undo_steps = Reflect::get(&config, &JsValue::from_str("maxUndoSteps"))
            .unwrap_or(JsValue::from_f64(100.0))
            .as_f64()
            .unwrap_or(100.0) as usize;
        let merge_interval = Reflect::get(&config, &JsValue::from_str("mergeInterval"))
            .unwrap_or(JsValue::from_f64(1000.0))
            .as_f64()
            .unwrap_or(1000.0) as i64;

        let exclude_origin_prefixes =
            Reflect::get(&config, &JsValue::from_str("excludeOriginPrefixes"))
                .ok()
                .and_then(|val| val.dyn_into::<js_sys::Array>().ok())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|val| val.as_string())
                        .collect::<Vec<String>>()
                })
                .unwrap_or_default();
        let on_push = Reflect::get(&config, &JsValue::from_str("onPush")).ok();
        let on_pop = Reflect::get(&config, &JsValue::from_str("onPop")).ok();
        let max_undo_bytes = Reflect::get(&config, &JsValue::from_str("maxUndoBytes"))
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|&n| n.is_finite() && n >= 0.0)
            .map(|n| n as usize);

        let undo = InnerUndoManager::new(&doc.doc);

        undo.set_max_undo_steps(max_undo_steps);
        if let Some(max_bytes) = max_undo_bytes {
            undo.set_max_undo_bytes(max_bytes);
        }
        undo.set_merge_interval(merge_interval);
        for prefix in exclude_origin_prefixes {
            undo.add_exclude_origin_prefix(&prefix);
        }

        let mut ans = UndoManager {
            undo: Arc::new(ReentrantMutex::new(undo)),
        };

        if let Some(on_push) = on_push {
            ans.setOnPush(on_push);
        }
        if let Some(on_pop) = on_pop {
            ans.setOnPop(on_pop);
        }
        ans
    }

    /// Undo the last operation.
    ///
    /// Undo reverts this peer's own changes that are still in effect. Where a
    /// collaborator's change now decides a map key, a movable-list element's
    /// value or position, a text style or a tree node's position (or deleted
    /// that element or node), undo leaves that part as it is. Where this
    /// peer's change had won over a collaborator's concurrent one, undoing it
    /// shows the collaborator's value; a tree node is the exception and goes
    /// back to where it was before this peer's move.
    ///
    /// Each call skips steps that would change nothing and performs the first
    /// step that has an effect. A step changes nothing when remote changes
    /// left none of it to undo: collaborators deleted all the text it
    /// inserted, another peer's write won every key it set, the node or
    /// element it moved was deleted or moved again by another peer. Such a
    /// step is dropped by the call, and `onPop` is not called for it.
    ///
    /// A step is only skipped when Loro can tell in advance that it would
    /// change nothing. It cannot for text style marks, a text with inserted
    /// and deleted text in one step, a step that deletes a child container, a
    /// step in a container that is hidden but can come back (below a deleted
    /// tree node or movable-list element, or a mergeable map whose key was
    /// deleted), a very large step, and any step while the document is
    /// detached. Those are never skipped.
    ///
    /// Performs at most one history item, as defined by grouping and the
    /// merge interval. Returns whether local operations were generated.
    /// `false` means that only steps without effect were left (the stack is
    /// empty now), that the stack was empty, or that the step performed is
    /// one that cannot be checked in advance and generated none (it is
    /// consumed without undoing earlier items). Use `canUndo()` to check
    /// whether history remains.
    ///
    /// Throws without changing the doc if the step would have to recreate a
    /// container of a type unknown to this version (created by a newer
    /// loro-crdt). That step, with every edit merged into it, is dropped and its
    /// edits stay; the next call undoes the step before it, rebased over the
    /// dropped step's edits like over a remote peer's.
    pub fn undo(&mut self) -> JsResult<bool> {
        let executed = self.undo.lock().undo()?;
        Ok(executed)
    }

    /// Redo the last undone operation.
    ///
    /// Redo puts back the changes its undo removed, under the same rule as
    /// `undo()`: what a collaborator changed after the undo is left as it is.
    ///
    /// Like `undo()`, each call skips redo steps that would change nothing and
    /// performs the first one that has an effect.
    ///
    /// Performs at most one history item, including a no-op. Returns whether
    /// local operations were generated. A false result does not imply that the
    /// redo stack is empty; use `canRedo()` to check for remaining history.
    ///
    /// Throws like `undo` on steps that would recreate a container of an
    /// unknown type.
    pub fn redo(&mut self) -> JsResult<bool> {
        let executed = self.undo.lock().redo()?;
        Ok(executed)
    }

    /// Get the peer id of the undo manager.
    pub fn peer(&self) -> JsStrPeerID {
        let peer = self.undo.lock().peer();
        peer_id_to_js(peer)
    }

    // Start a new grouping of undo operations.
    #[wasm_bindgen(skip_typescript)]
    pub fn groupStart(&mut self) -> JsResult<()> {
        self.undo.lock().group_start()?;
        Ok(())
    }

    // End the current grouping of undo operations.
    #[wasm_bindgen(skip_typescript)]
    pub fn groupEnd(&mut self) {
        self.undo.lock().group_end()
    }

    /// Whether any step is on the undo stack.
    ///
    /// The steps may all be without effect (remote changes left them nothing
    /// to undo): nothing is removed from the stack when changes are imported.
    /// `undo()` then skips them and returns `false`, and this is `false`
    /// afterwards.
    pub fn canUndo(&self) -> bool {
        self.undo.lock().can_undo()
    }

    /// Whether any step is on the redo stack. Like `canUndo()`.
    pub fn canRedo(&self) -> bool {
        self.undo.lock().can_redo()
    }

    /// Get the value associated with the top undo stack item, if any.
    /// Returns `undefined` if there is no undo item.
    pub fn topUndoValue(&self) -> Option<JsLoroValue> {
        self.undo.lock().top_undo_value().map(|v| {
            let js: JsValue = v.into();
            js.into()
        })
    }

    /// Get the value associated with the top redo stack item, if any.
    /// Returns `undefined` if there is no redo item.
    pub fn topRedoValue(&self) -> Option<JsLoroValue> {
        self.undo.lock().top_redo_value().map(|v| {
            let js: JsValue = v.into();
            js.into()
        })
    }

    /// The number of max undo steps.
    /// If the number of undo steps exceeds this number, the oldest undo step will be removed.
    pub fn setMaxUndoSteps(&mut self, steps: usize) {
        self.undo.lock().set_max_undo_steps(steps);
    }

    /// Set the maximum retained bytes across the undo/redo stacks.
    #[wasm_bindgen(js_name = "setMaxUndoBytes")]
    pub fn set_max_undo_bytes(&mut self, max_bytes: f64) -> JsResult<()> {
        if !max_bytes.is_finite() || max_bytes < 0.0 || max_bytes.fract() != 0.0 {
            return Err(JsError::new("maxUndoBytes must be a non-negative integer").into());
        }
        self.undo.lock().set_max_undo_bytes(max_bytes as usize);
        Ok(())
    }

    /// Get the current estimated RAM usage in bytes of the undo/redo stacks.
    #[wasm_bindgen(js_name = "usedBytes")]
    pub fn used_bytes(&self) -> f64 {
        self.undo.lock().used_bytes() as f64
    }

    /// Set the merge interval (in ms).
    ///
    /// If the interval is set to 0, the undo steps will not be merged.
    /// Otherwise, the undo steps will be merged if the interval between the two steps is less than the given interval.
    pub fn setMergeInterval(&mut self, interval: f64) {
        self.undo.lock().set_merge_interval(interval as i64);
    }

    /// If a local event's origin matches the given prefix, it will not be recorded in the
    /// undo stack.
    pub fn addExcludeOriginPrefix(&mut self, prefix: String) {
        self.undo.lock().add_exclude_origin_prefix(&prefix)
    }
    /// Set the on push event listener.
    ///
    /// Every time an undo step or redo step is pushed, the on push event listener will be called.
    #[wasm_bindgen(skip_typescript)]
    pub fn setOnPush(&mut self, on_push: JsValue) {
        let on_push = on_push.dyn_into::<js_sys::Function>().ok();
        if let Some(on_push) = on_push {
            let undo_inner = Arc::downgrade(&self.undo);
            let on_push = observer::Observer::new(on_push);
            self.undo
                .lock()
                .set_on_push(Some(Box::new(move |kind, span, event| {
                    let is_undo = JsValue::from_bool(matches!(kind, UndoOrRedo::Undo));
                    let counter_range = js_sys::Object::new();
                    js_sys::Reflect::set(
                        &counter_range,
                        &JsValue::from_str("start"),
                        &JsValue::from_f64(span.start as f64),
                    )
                    .unwrap();
                    js_sys::Reflect::set(
                        &counter_range,
                        &JsValue::from_str("end"),
                        &JsValue::from_f64(span.end as f64),
                    )
                    .unwrap();
                    let js_event = if let Some(e) = event {
                        match diff_event_to_js_value(e, false) {
                            Ok(v) => Some(v),
                            Err(e) => {
                                console_error!("Failed to convert event in undo/redo: {:?}", e);
                                None
                            }
                        }
                    } else {
                        None
                    };

                    #[allow(clippy::type_complexity)]
                    let drop_handler: Rc<
                        RefCell<Option<Closure<dyn FnMut()>>>,
                    > = Rc::new(RefCell::new(None));
                    let drop_handler_clone = drop_handler.clone();
                    let undo_inner = undo_inner.clone();
                    let on_push = on_push.clone();
                    let closure = Closure::wrap(Box::new(move || {
                        let Some(manager_arc) = undo_inner.upgrade() else {
                            drop_handler_clone.borrow_mut().take();
                            return;
                        };
                        let r = if let Some(e) = js_event.clone() {
                            on_push.call3(&is_undo, &counter_range, &e)
                        } else {
                            on_push.call2(&is_undo, &counter_range)
                        };

                        // The metadata belongs to the item this push created, which is on top
                        // only while the top span equals the pushed span. A merged push extended
                        // the previous item's span, and a later push put another item on top.
                        let top_span = {
                            let manager = manager_arc.lock();
                            match kind {
                                UndoOrRedo::Undo => manager.top_undo_span(),
                                UndoOrRedo::Redo => manager.top_redo_span(),
                            }
                        };
                        if top_span == Some(span) {
                            let mut undo_item_meta = UndoItemMeta::new();
                            match r {
                                Ok(v) => {
                                    if let Ok(obj) = v.dyn_into::<js_sys::Object>() {
                                        if let Ok(value) =
                                            js_sys::Reflect::get(&obj, &JsValue::from_str("value"))
                                        {
                                            let value: LoroValue = value.into();
                                            undo_item_meta.value = value;
                                        }
                                        if let Ok(cursors) = js_sys::Reflect::get(
                                            &obj,
                                            &JsValue::from_str("cursors"),
                                        ) {
                                            let cursors: js_sys::Array = cursors.into();
                                            for cursor in cursors.iter() {
                                                let cursor = js_to_cursor(cursor).unwrap_throw();
                                                undo_item_meta.add_cursor(&cursor.pos);
                                            }
                                        }
                                    }
                                }
                                Err(e) => {
                                    throw_error_after_micro_task(e);
                                }
                            }

                            match kind {
                                UndoOrRedo::Undo => {
                                    manager_arc.lock().set_top_undo_meta(undo_item_meta);
                                }
                                UndoOrRedo::Redo => {
                                    manager_arc.lock().set_top_redo_meta(undo_item_meta);
                                }
                            }
                        }

                        drop_handler_clone.borrow_mut().take();
                    }) as Box<dyn FnMut()>);
                    let observer = observer::Observer::new(
                        closure.as_ref().unchecked_ref::<js_sys::Function>().clone(),
                    );
                    drop_handler.borrow_mut().replace(closure);
                    enqueue_pending_call(observer, PendingArgs::None);

                    UndoItemMeta::new()
                })));
        } else {
            self.undo.lock().set_on_push(None);
        }
    }

    /// Set the on pop event listener.
    ///
    /// Every time an undo step or redo step is popped, the on pop event listener will be called.
    ///
    /// It is called for the step an `undo()`/`redo()` call performs. It is not
    /// called for a step that leaves the stack another way: one evicted by
    /// `maxUndoSteps`, or one the call skipped because it would change nothing
    /// (see `undo()`).
    #[wasm_bindgen(skip_typescript)]
    pub fn setOnPop(&mut self, on_pop: JsValue) {
        let on_pop = on_pop.dyn_into::<js_sys::Function>().ok();
        if let Some(on_pop) = on_pop {
            let on_pop = observer::Observer::new(on_pop);
            self.undo
                .lock()
                .set_on_pop(Some(Box::new(move |kind, span, value| {
                    let is_undo = JsValue::from_bool(matches!(kind, UndoOrRedo::Undo));
                    let meta = js_sys::Object::new();
                    js_sys::Reflect::set(&meta, &JsValue::from_str("value"), &value.value.into())
                        .unwrap();
                    let cursors_array = js_sys::Array::new();
                    for cursor in value.cursors {
                        let c = Cursor { pos: cursor.cursor };
                        cursors_array.push(&c.into());
                    }
                    js_sys::Reflect::set(&meta, &JsValue::from_str("cursors"), &cursors_array)
                        .unwrap();
                    let counter_range = js_sys::Object::new();
                    js_sys::Reflect::set(
                        &counter_range,
                        &JsValue::from_str("start"),
                        &JsValue::from_f64(span.start as f64),
                    )
                    .unwrap();
                    js_sys::Reflect::set(
                        &counter_range,
                        &JsValue::from_str("end"),
                        &JsValue::from_f64(span.end as f64),
                    )
                    .unwrap();
                    let meta_js: JsValue = meta.into();
                    let counter_range_js: JsValue = counter_range.into();
                    enqueue_pending_call(
                        on_pop.clone(),
                        PendingArgs::Three([is_undo, meta_js, counter_range_js].map(SafeJsValue)),
                    );
                })));
        } else {
            self.undo.lock().set_on_pop(None);
        }
    }

    pub fn clear(&self) {
        self.undo.lock().clear();
    }

    /// Clear only the redo stack, preserving the undo stack.
    ///
    /// This is useful when coordinating undo/redo across multiple participants
    /// (e.g., multiple editors) where a new edit in one participant should
    /// invalidate redo in all other participants.
    pub fn clearRedo(&self) {
        self.undo.lock().clear_redo();
    }

    /// Clear only the undo stack, preserving the redo stack.
    pub fn clearUndo(&self) {
        self.undo.lock().clear_undo();
    }

    /// Pause the UndoManager so that local edits and checkout events are ignored.
    ///
    /// While paused, local edits are not recorded as undo steps and checkout
    /// events do not clear the stacks. Import events (remote changes) are still
    /// processed so that the stacks remain correctly transformed against
    /// concurrent edits.
    ///
    /// Use this before temporary checkouts (e.g. read-only history preview) that
    /// should not disturb undo/redo history. Close any open group before pausing.
    ///
    /// Call `resume()` after returning the document to its original state.
    pub fn pause(&self) {
        self.undo.lock().pause();
    }

    /// Resume the UndoManager after a `pause()`.
    pub fn resume(&self) {
        self.undo.lock().resume();
    }

    /// Returns whether the UndoManager is currently paused.
    pub fn isPaused(&self) -> bool {
        self.undo.lock().is_paused()
    }
}

/// Use this function to throw an error after the micro task.
///
/// We should avoid panic or use js_throw directly inside a event listener as it might
/// break the internal invariants.
fn throw_error_after_micro_task(error: JsValue) {
    let drop_handler = Rc::new(RefCell::new(None));
    let drop_handler_clone = drop_handler.clone();
    let closure = Closure::once(Box::new(move |_| {
        drop(drop_handler_clone);
        throw_val(error);
    }));
    let promise = Promise::resolve(&JsValue::NULL);
    let _ = promise.then(&closure);
    drop_handler.borrow_mut().replace(closure);
}

/// [VersionVector](https://en.wikipedia.org/wiki/Version_vector)
/// is a map from [PeerID] to [Counter]. Its a right-open interval.
///
/// i.e. a [VersionVector] of `{A: 1, B: 2}` means that A has 1 atomic op and B has 2 atomic ops,
/// thus ID of `{client: A, counter: 1}` is out of the range.
#[wasm_bindgen]
#[derive(Debug, Default)]
pub struct VersionVector(pub(crate) InternalVersionVector);

#[wasm_bindgen]
impl VersionVector {
    /// Create a new version vector.
    #[wasm_bindgen(constructor)]
    pub fn new(value: JsIntoVersionVector) -> JsResult<VersionVector> {
        let value: JsValue = value.into();
        if value.is_null() || value.is_undefined() {
            return Ok(Self::default());
        }

        let is_bytes = value.is_instance_of::<js_sys::Uint8Array>();
        if is_bytes {
            let bytes = js_sys::Uint8Array::from(value.clone());
            let bytes = bytes.to_vec();
            return VersionVector::decode(&bytes);
        }

        VersionVector::from_json(JsVersionVectorMap::from(value))
    }

    /// Create a new version vector from a Map.
    #[wasm_bindgen(js_name = "parseJSON")]
    pub fn from_json(version: JsVersionVectorMap) -> JsResult<VersionVector> {
        let map: JsValue = version.into();
        let map: js_sys::Map = map.into();
        let mut vv = InternalVersionVector::new();
        for pair in map.entries() {
            let pair = pair.unwrap_throw();
            let key = Reflect::get(&pair, &0.into()).unwrap_throw();
            let peer_id = key.as_string().expect_throw("PeerID must be string");
            let value = Reflect::get(&pair, &1.into()).unwrap_throw();
            let counter = value.as_f64().expect_throw("Invalid counter") as Counter;
            vv.insert(
                peer_id
                    .parse()
                    .expect_throw(&format!("{peer_id} cannot be parsed as u64")),
                counter,
            );
        }

        Ok(Self(vv))
    }

    /// Convert the version vector to a Map
    #[wasm_bindgen(js_name = "toJSON")]
    pub fn to_json(&self) -> JsVersionVectorMap {
        let vv = &self.0;
        let map = js_sys::Map::new();
        for (k, v) in vv.iter() {
            let k = k.to_string().into();
            let v = JsValue::from(*v);
            map.set(&k, &v);
        }

        let value: JsValue = map.into();
        JsVersionVectorMap::from(value)
    }

    /// Encode the version vector into a Uint8Array.
    pub fn encode(&self) -> Vec<u8> {
        self.0.encode()
    }

    /// Decode the version vector from a Uint8Array.
    pub fn decode(bytes: &[u8]) -> JsResult<VersionVector> {
        let vv = InternalVersionVector::decode(bytes)?;
        Ok(Self(vv))
    }

    /// Get the counter of a peer.
    pub fn get(&self, peer_id: JsIntoPeerID) -> JsResult<Option<Counter>> {
        let id = js_peer_to_peer(peer_id.into())?;
        Ok(self.0.get(&id).copied())
    }

    /// Compare the version vector with another version vector.
    ///
    /// If they are concurrent, return undefined.
    pub fn compare(&self, other: &VersionVector) -> Option<i32> {
        self.0.partial_cmp(&other.0).map(|o| match o {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        })
    }

    /// set the exclusive ending point. target id will NOT be included by self
    pub fn setEnd(&mut self, id: JsID) -> JsResult<()> {
        let id = js_id_to_id(id)?;
        self.0.set_end(id);
        Ok(())
    }

    /// set the inclusive ending point. target id will be included
    pub fn setLast(&mut self, id: JsID) -> JsResult<()> {
        let id = js_id_to_id(id)?;
        self.0.set_last(id);
        Ok(())
    }

    pub fn remove(&mut self, peer: JsStrPeerID) -> LoroResult<()> {
        let peer = js_peer_to_peer(peer.into())?;
        self.0.remove(&peer);
        Ok(())
    }

    pub fn length(&self) -> usize {
        self.0.len()
    }
}

const ID_CONVERT_ERROR: &str = "Invalid peer id. It must be a number, a BigInt, or a decimal string that can be parsed to a unsigned 64-bit integer";
fn js_peer_to_peer(value: JsValue) -> JsResult<u64> {
    if value.is_bigint() {
        let bigint = js_sys::BigInt::from(value);
        let v: u64 = bigint
            .try_into()
            .map_err(|_| JsValue::from_str(ID_CONVERT_ERROR))?;
        Ok(v)
    } else if value.is_string() {
        let v: u64 = value
            .as_string()
            .unwrap()
            .parse()
            .map_err(|_| JsValue::from_str(ID_CONVERT_ERROR))?;
        Ok(v)
    } else if let Some(v) = value.as_f64() {
        Ok(v as u64)
    } else {
        Err(JsValue::from_str(ID_CONVERT_ERROR))
    }
}

enum Container {
    Text(LoroText),
    Map(LoroMap),
    List(LoroList),
    Tree(LoroTree),
    MovableList(LoroMovableList),
    Counter(LoroCounter),
}

impl Container {
    fn to_handler(&self) -> Handler {
        match self {
            Container::Text(t) => Handler::Text(t.handler.clone()),
            Container::Map(m) => Handler::Map(m.handler.clone()),
            Container::List(l) => Handler::List(l.handler.clone()),
            Container::Tree(t) => Handler::Tree(t.handler.clone()),
            Container::MovableList(l) => Handler::MovableList(l.handler.clone()),
            Container::Counter(c) => Handler::Counter(c.handler.clone()),
        }
    }
}

/// Configure the WASM-instance-wide global memory budget across all live `LoroDoc`s.
#[wasm_bindgen(js_name = "setGlobalMemoryBudget")]
pub fn wasm_set_global_memory_budget(budget: JsGlobalMemoryBudget) -> JsResult<()> {
    loro_internal::memory::enable_global_heap_tracker();
    let budget = js_to_global_memory_budget(budget)?;
    set_global_memory_budget(budget);
    Ok(())
}

/// Get a snapshot of the active global memory budget configuration.
#[wasm_bindgen(js_name = "getGlobalMemoryBudget")]
pub fn wasm_get_global_memory_budget() -> JsResult<JsGlobalMemoryBudget> {
    let budget = global_memory_budget();
    Ok(global_memory_budget_to_js(&budget)?.into())
}

/// Get global memory statistics across all live `LoroDoc`s, live WASM heap allocations,
/// and committed WebAssembly linear memory (`wasmLinearMemoryBytes`).
#[wasm_bindgen(js_name = "globalMemoryStats")]
pub fn wasm_global_memory_stats() -> JsResult<JsGlobalMemoryStats> {
    loro_internal::memory::enable_global_heap_tracker();
    let stats = global_memory_stats();
    Ok(global_memory_stats_to_js(&stats)?.into())
}

/// Trigger cross-document cache eviction and cold-state demotion across idle `LoroDoc`s,
/// optionally down to `targetBytes`, returning the estimated reclaimed bytes.
#[wasm_bindgen(js_name = "reclaimGlobalMemory")]
pub fn wasm_reclaim_global_memory(target_bytes: Option<f64>) -> JsResult<f64> {
    loro_internal::memory::enable_global_heap_tracker();
    let target = match target_bytes {
        Some(num) => {
            if !num.is_finite() || num < 0.0 || num.fract() != 0.0 || num > MAX_SAFE_JS_INTEGER {
                return Err(JsError::new("targetBytes must be a non-negative integer").into());
            }
            Some(num as u64)
        }
        None => None,
    };
    Ok(reclaim_global_memory(target) as f64)
}

/// Aggressively reclaim global memory across all idle documents and throw
/// `MemoryLimitExceededError` (`kind: "GlobalBudget"`) if usage still exceeds the configured
/// global hard ceiling.
#[wasm_bindgen(js_name = "tryReclaimGlobalToBudget")]
pub fn wasm_try_reclaim_global_to_budget() -> JsResult<JsGlobalMemoryStats> {
    loro_internal::memory::enable_global_heap_tracker();
    let stats = try_reclaim_global_to_budget()?;
    Ok(global_memory_stats_to_js(&stats)?.into())
}

/// Decode the metadata of the import blob.
///
/// This method is useful to get the following metadata of the import blob:
///
/// - startVersionVector
/// - endVersionVector
/// - startTimestamp
/// - endTimestamp
/// - mode
/// - changeNum
#[wasm_bindgen(js_name = "decodeImportBlobMeta")]
pub fn decode_import_blob_meta(
    blob: &[u8],
    check_checksum: bool,
) -> JsResult<JsImportBlobMetadata> {
    let meta: ImportBlobMetadata = LoroDocInner::decode_import_blob_meta(blob, check_checksum)?;
    import_blob_metadata_to_js(meta)
}

fn js_to_export_mode(js_mode: JsExportMode) -> JsResult<ExportMode<'static>> {
    let js_value: JsValue = js_mode.into();
    let mode = js_sys::Reflect::get(&js_value, &JsValue::from_str("mode"))?
        .as_string()
        .ok_or_else(|| JsError::new("Invalid mode"))?;

    match mode.as_str() {
        "update" => {
            let from = js_sys::Reflect::get(&js_value, &JsValue::from_str("from"))?;
            if from.is_undefined() {
                Ok(ExportMode::all_updates())
            } else {
                let from = js_to_version_vector(from)?;
                // TODO: PERF: avoid this clone
                Ok(ExportMode::updates_owned(from.0.clone()))
            }
        }
        "snapshot" => Ok(ExportMode::Snapshot),
        "shallow-snapshot" => {
            let frontiers: JsValue =
                js_sys::Reflect::get(&js_value, &JsValue::from_str("frontiers"))?;
            let frontiers: Vec<JsID> = js_sys::try_iter(&frontiers)?
                .ok_or_else(|| JsError::new("frontiers is not iterable"))?
                .map(|res| res.map(JsID::from))
                .collect::<Result<_, _>>()?;
            let frontiers = ids_to_frontiers(frontiers)?;
            Ok(ExportMode::shallow_snapshot_owned(frontiers))
        }
        "updates-in-range" => {
            let spans = js_sys::Reflect::get(&js_value, &JsValue::from_str("spans"))?;
            let spans: js_sys::Array = spans.dyn_into()?;
            let mut rust_spans = Vec::new();
            for span in spans.iter() {
                let id = js_sys::Reflect::get(&span, &JsValue::from_str("id"))?;
                let len = js_sys::Reflect::get(&span, &JsValue::from_str("len"))?
                    .as_f64()
                    .ok_or_else(|| JsError::new("Invalid len"))?;
                let id = js_id_to_id(id.into())?;
                rust_spans.push(id.to_span(len as usize));
            }
            Ok(ExportMode::updates_in_range(rust_spans))
        }
        _ => Err(JsError::new("Invalid export mode").into()),
    }
}

fn subscription_to_js_function_callback(sub: Subscription) -> JsValue {
    subscription_to_js_function_callback_with_cleanup(sub, || {})
}

fn subscription_to_js_function_callback_with_cleanup(
    sub: Subscription,
    on_unsubscribe: impl FnOnce() + 'static,
) -> JsValue {
    struct JsSubscription {
        sub: Option<Subscription>,
    }

    impl Drop for JsSubscription {
        fn drop(&mut self) {
            if let Some(sub) = self.sub.take() {
                sub.detach();
            }
        }
    }

    let mut sub = JsSubscription { sub: Some(sub) };
    let mut on_unsubscribe = Some(on_unsubscribe);
    let closure = Closure::wrap(Box::new(move || {
        if let Some(sub) = sub.sub.take() {
            sub.unsubscribe();
        }
        if let Some(cleanup) = on_unsubscribe.take() {
            cleanup();
        }
    }) as Box<dyn FnMut()>);

    closure.into_js_value()
}

#[wasm_bindgen]
pub struct ChangeModifier(loro_internal::pre_commit::ChangeModifier);

#[wasm_bindgen]
impl ChangeModifier {
    #[wasm_bindgen(js_name = "setMessage")]
    pub fn set_message(&self, message: &str) -> Self {
        Self(self.0.set_message(message).clone())
    }

    #[wasm_bindgen(js_name = "setTimestamp")]
    pub fn set_timestamp(&self, timestamp: f64) -> Self {
        Self(self.0.set_timestamp(timestamp as i64).clone())
    }
}

fn js_value_to_version_range(value: JsValue) -> JsResult<VersionRange> {
    let obj = js_sys::Object::from(value);
    let entries = js_sys::Object::entries(&obj);
    let mut range = VersionRange::new();

    for i in 0..entries.length() {
        let entry = entries.get(i);
        let key_value = js_sys::Array::from(&entry);

        let peer_str = key_value
            .get(0)
            .as_string()
            .ok_or_else(|| JsValue::from_str("Version range peer key must be a string"))?;

        let range_array = js_sys::Array::from(&key_value.get(1));
        if range_array.length() != 2 {
            return Err(JsValue::from_str("Version range must be [start, end]"));
        }

        let start = range_array
            .get(0)
            .as_f64()
            .ok_or_else(|| JsValue::from_str("Range start must be a number"))?
            as Counter;

        let end = range_array
            .get(1)
            .as_f64()
            .ok_or_else(|| JsValue::from_str("Range end must be a number"))?
            as Counter;

        let peer_id = js_peer_to_peer(JsValue::from_str(&peer_str))?;
        range.insert(peer_id, start, end);
    }

    Ok(range)
}

/// Redacts sensitive content in JSON updates within the specified version range.
///
/// This function allows you to share document history while removing potentially sensitive content.
/// It preserves the document structure and collaboration capabilities while replacing content with
/// placeholders according to these redaction rules:
///
/// - Preserves delete and move operations
/// - Replaces text insertion content with the Unicode replacement character
/// - Substitutes list and map insert values with null
/// - Maintains structure of child containers
/// - Replaces text mark values with null
/// - Preserves map keys and text annotation keys
///
/// @param {Object|string} jsonUpdates - The JSON updates to redact (object or JSON string)
/// @param {Object} versionRange - Version range defining what content to redact,
///                  format: { peerId: [startCounter, endCounter], ... }
/// @returns {Object} The redacted JSON updates
#[wasm_bindgen(js_name = "redactJsonUpdates")]
pub fn redact_json_updates(
    json_updates: JsJsonSchemaOrString,
    version_range: JsValue,
) -> JsResult<JsJsonSchema> {
    let mut loro_json = js_json_schema_to_loro_json_schema(json_updates)?;
    let version_range = js_value_to_version_range(version_range)?;

    loro_internal::json::redact(&mut loro_json, version_range)
        .map_err(|e| JsValue::from_str(&format!("Failed to redact JSON: {e}")))?;

    loro_json_schema_to_js_json_schema(loro_json)
}

#[wasm_bindgen(typescript_custom_section)]
const TYPES: &'static str = r#"
/**
* Container types supported by loro.
*
* It is most commonly used to specify the type of sub-container to be created.
* @example
* ```ts
* import { LoroDoc, LoroText } from "loro-crdt";
*
* const doc = new LoroDoc();
* const list = doc.getList("list");
* list.insert(0, 100);
* const text = list.insertContainer(1, new LoroText());
* ```
*/
export type ContainerType = "Text" | "Map" | "List"| "Tree" | "MovableList" | "Counter";

export type PeerID = `${number}`;
export type TextPosType = "unicode" | "utf16" | "utf8";
/**
* The unique id of each container.
*
* @example
* ```ts
* import { LoroDoc } from "loro-crdt";
*
* const doc = new LoroDoc();
* const list = doc.getList("list");
* const containerId = list.id;
* ```
*/
export type ContainerID =
  | `cid:root-${string}:${ContainerType}`
  | `cid:${number}@${PeerID}:${ContainerType}`;

/**
 * The unique id of each tree node.
 */
export type TreeID = `${number}@${PeerID}`;

interface LoroDoc {
    /**
     *
     *  Get the container corresponding to the container id
     *
     *
     *  @example
     *  ```ts
     *  import { LoroDoc } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  let text = doc.getText("text");
     *  const textId = text.id;
     *  text = doc.getContainerById(textId);
     *  ```
     */
    getContainerById(id: ContainerID): Container | undefined;

    /**
     * Subscribe to updates from local edits.
     *
     * This method allows you to listen for local changes made to the document.
     * It's useful for syncing changes with other instances or saving updates.
     *
     * @param f - A callback function that receives a Uint8Array containing the update data.
     * @returns A function to unsubscribe from the updates.
     *
     * @example
     * ```ts
     * const loro = new Loro();
     * const text = loro.getText("text");
     *
     * const unsubscribe = loro.subscribeLocalUpdates((update) => {
     *   console.log("Local update received:", update);
     *   // You can send this update to other Loro instances
     * });
     *
     * text.insert(0, "Hello");
     * loro.commit();
     *
     * // Later, when you want to stop listening:
     * unsubscribe();
     * ```
     *
     * @example
     * ```ts
     * const loro1 = new Loro();
     * const loro2 = new Loro();
     *
     * // Set up two-way sync
     * loro1.subscribeLocalUpdates((updates) => {
     *   loro2.import(updates);
     * });
     *
     * loro2.subscribeLocalUpdates((updates) => {
     *   loro1.import(updates);
     * });
     *
     * // Now changes in loro1 will be reflected in loro2 and vice versa
     * ```
     */
    subscribeLocalUpdates(f: (bytes: Uint8Array) => void): () => void

    /**
     * Subscribe to the first commit from a peer. Operations performed on the `LoroDoc` within this callback
     * will be merged into the current commit.
     *
     * This is useful for managing the relationship between `PeerID` and user information.
     * For example, you could store user names in a `LoroMap` using `PeerID` as the key and the `UserID` as the value.
     *
     * @param f - A callback function that receives a peer id.
     *
     * @example
     * ```ts
     * const doc = new LoroDoc();
     * doc.setPeerId(0);
     * const p = [];
     * doc.subscribeFirstCommitFromPeer((peer) => {
     *   p.push(peer);
     *   doc.getMap("map").set(e.peer, "user-" + e.peer);
     * });
     * doc.getList("list").insert(0, 100);
     * doc.commit();
     * doc.getList("list").insert(0, 200);
     * doc.commit();
     * doc.setPeerId(1);
     * doc.getList("list").insert(0, 300);
     * doc.commit();
     * expect(p).toEqual(["0", "1"]);
     * expect(doc.getMap("map").get("0")).toBe("user-0");
     * ```
     **/
    subscribeFirstCommitFromPeer(f: (e: { peer: PeerID }) => void): () => void

    /**
     * Subscribe to the pre-commit event.
     *
     * The callback will be called when the changes are committed but not yet applied to the OpLog.
     * You can modify the commit message and timestamp in the callback by `ChangeModifier`.
     *
     * @example
     * ```ts
     * const doc = new LoroDoc();
     * doc.subscribePreCommit((e) => {
     *   e.modifier.setMessage("test").setTimestamp(Date.now());
     * });
     * doc.getList("list").insert(0, 100);
     * doc.commit();
     * expect(doc.getChangeAt({ peer: "0", counter: 0 }).message).toBe("test");
     * ```
     *
     * ### Advanced Example: Creating a Merkle DAG
     *
     * By combining `doc.subscribePreCommit` with `doc.exportJsonInIdSpan`, you can implement advanced features like representing Loro's editing history as a Merkle DAG:
     *
     * ```ts
     * const doc = new LoroDoc();
     * doc.setPeerId(0);
     * doc.subscribePreCommit((e) => {
     *   const changes = doc.exportJsonInIdSpan(e.changeMeta)
     *   expect(changes).toHaveLength(1);
     *   const hash = crypto.createHash('sha256');
     *   const change = {
     *     ...changes[0],
     *     deps: changes[0].deps.map(d => {
     *       const depChange = doc.getChangeAt(idStrToId(d))
     *       return depChange.message;
     *     })
     *   }
     *   console.log(change); // The output is shown below
     *   hash.update(JSON.stringify(change));
     *   const sha256Hash = hash.digest('hex');
     *   e.modifier.setMessage(sha256Hash);
     * });
     *
     * doc.getList("list").insert(0, 100);
     * doc.commit();
     * // Change 0
     * // {
     * //   id: '0@0',
     * //   timestamp: 0,
     * //   deps: [],
     * //   lamport: 0,
     * //   msg: undefined,
     * //   ops: [
     * //     {
     * //       container: 'cid:root-list:List',
     * //       content: { type: 'insert', pos: 0, value: [100] },
     * //       counter: 0
     * //     }
     * //   ]
     * // }
     *
     *
     * doc.getList("list").insert(0, 200);
     * doc.commit();
     * // Change 1
     * // {
     * //   id: '1@0',
     * //   timestamp: 0,
     * //   deps: [
     * //     '2af99cf93869173984bcf6b1ce5412610b0413d027a5511a8f720a02a4432853'
     * //   ],
     * //   lamport: 1,
     * //   msg: undefined,
     * //   ops: [
     * //     {
     * //       container: 'cid:root-list:List',
     * //       content: { type: 'insert', pos: 0, value: [200] },
     * //       counter: 1
     * //     }
     * //   ]
     * // }
     *
     * expect(doc.getChangeAt({ peer: "0", counter: 0 }).message).toBe("2af99cf93869173984bcf6b1ce5412610b0413d027a5511a8f720a02a4432853");
     * expect(doc.getChangeAt({ peer: "0", counter: 1 }).message).toBe("aedbb442c554ecf59090e0e8339df1d8febf647f25cc37c67be0c6e27071d37f");
     * ```
     *
     * @param f - A callback function that receives a pre commit event.
     *
     **/
    subscribePreCommit(f: (e: { changeMeta: Change, origin: string, modifier: ChangeModifier }) => void): () => void

    /**
     * Convert the document to a JSON value with a custom replacer function.
     *
     * This method works similarly to `JSON.stringify`'s replacer parameter.
     * The replacer function is called for each value in the document and can transform
     * how values are serialized to JSON.
     *
     * @param replacer - A function that takes a key and value, and returns how that value
     *                  should be serialized. Similar to JSON.stringify's replacer.
     *                  If return undefined, the value will be skipped.
     * @returns The JSON representation of the document after applying the replacer function.
     *
     * @example
     * ```ts
     * const doc = new LoroDoc();
     * const text = doc.getText("text");
     * text.insert(0, "Hello");
     * text.mark({ start: 0, end: 2 }, "bold", true);
     *
     * // Use delta to represent text
     * const json = doc.toJsonWithReplacer((key, value) => {
     *   if (value instanceof LoroText) {
     *     return value.toDelta();
     *   }
     *
     *   return value;
     * });
     * ```
     */
    toJsonWithReplacer(replacer: (key: string | number, value: Value | Container) => Value | Container | undefined): Value;

    /**
     * Calculate the differences between two frontiers
     *
     * The entries in the returned object are sorted by causal order: the creation of a child container will be
     * presented before its use.
     *
     * @param from - The source frontier to diff from. A frontier represents a consistent version of the document.
     * @param to - The target frontier to diff to. A frontier represents a consistent version of the document.
     * @param for_json - Controls the diff format:
     *                   - If true, returns JsonDiff format suitable for JSON serialization
     *                   - If false, returns Diff format that shares the same type as LoroEvent
     *                   - The default value is `true`
     */
    diff(from: OpId[], to: OpId[], for_json: false): [ContainerID, Diff][];
    diff(from: OpId[], to: OpId[], for_json: true): [ContainerID, JsonDiff][];
    diff(from: OpId[], to: OpId[], for_json: undefined): [ContainerID, JsonDiff][];
    diff(from: OpId[], to: OpId[], for_json?: boolean): [ContainerID, JsonDiff|Diff][];
}

/**
 * Options for `LoroDoc.applyDiff`.
 */
export interface ApplyDiffOptions {
    /**
     * Read the batch as the result of `doc.diff()`: a mergeable child that the batch makes
     * visible again carries its full content, which is aligned with whatever hidden state the
     * target document keeps for it (none, the same, or different).
     *
     * Only use it for `doc.diff()` results (also after a JSON round trip), or for events from
     * `import`/`checkout`, which report a revived child with its full content.
     *
     * Never use it for events from local commits. A local re-activation (such as
     * `ensureMergeableCounter` over a deleted key) reports only the parent map change plus the
     * commit's own ops, because the child's content did not change. With `fullState`, a
     * missing child entry means "empty" and an entry means the whole content, so the hidden
     * child would be cleared or overwritten (e.g. a counter at 7 becomes 0). Leave it unset
     * (the default) for such events: their entries are increments, which is right when the
     * target shares the source's hidden state.
     */
    fullState?: boolean;
}

/**
 * Represents a `Delta` type which is a union of different operations that can be performed.
 *
 * @typeparam T - The data type for the `insert` operation.
 *
 * The `Delta` type can be one of three distinct shapes:
 *
 * 1. Insert Operation:
 *    - `insert`: The item to be inserted, of type T.
 *    - `attributes`: (Optional) A dictionary of attributes, describing styles in richtext
 *
 * 2. Delete Operation:
 *    - `delete`: The number of elements to delete.
 *
 * 3. Retain Operation:
 *    - `retain`: The number of elements to retain.
 *    - `attributes`: (Optional) A dictionary of attributes, describing styles in richtext
 */
export type Delta<T> =
  | {
    insert: T;
    attributes?: { [key in string]: Value };
    retain?: undefined;
    delete?: undefined;
  }
  | {
    delete: number;
    attributes?: undefined;
    retain?: undefined;
    insert?: undefined;
  }
  | {
    retain: number;
    attributes?: { [key in string]: Value };
    delete?: undefined;
    insert?: undefined;
  };

/**
 * The unique id of each operation.
 */
export type OpId = { peer: PeerID, counter: number };

/**
 * Stable id of one movable-list element.
 *
 * Assigned when the element is inserted. `peer` is the decimal `PeerID`
 * string (`${number}`). `getElemIdAt` and `getElemIds` return this type, and
 * `getIndexOfElemId` accepts it. `move` and `set` do not change it.
 *
 * This is not the slot id a cursor anchors. That id is `OpId`
 * (`{ peer, counter }`), which is what `LoroList.getIdAt` returns.
 */
export type ElemId = { peer: PeerID, lamport: number };

/**
 * Change is a group of continuous operations
 */
export interface Change {
    peer: PeerID,
    counter: number,
    lamport: number,
    length: number,
    /**
     * The timestamp in seconds.
     *
     * [Unix time](https://en.wikipedia.org/wiki/Unix_time)
     * It is the number of seconds that have elapsed since 00:00:00 UTC on 1 January 1970.
     */
    timestamp: number,
    deps: OpId[],
    message: string | undefined,
}


/**
 * Data types supported by loro
 */
export type Value =
  | ContainerID
  | string
  | number
  | boolean
  | null
  | { [key: string]: Value }
  | Uint8Array
  | Value[]
  | undefined;

/**
 * A container node inside a deep value returned by `getDeepValueWithID()` or
 * `getRangeDeepValueWithID()`.
 *
 * `cid` is the container id string (the same as the container's `id`
 * property). `value` is the deep value of the container; child containers
 * inside it are recursively represented as `ValueWithContainerID` nodes.
 */
export type ValueWithContainerID = {
    cid: ContainerID,
    value: Value,
}

export type IdSpan = {
    peer: PeerID,
    counter: number,
    length: number,
}

export type VersionVectorDiff = {
    /**
     * The spans that the `from` side needs to retreat to reach the `to` side
     *
     * These spans are included in the `from`, but not in the `to`
     */
    retreat: IdSpan[],
    /**
     * The spans that the `from` side needs to forward to reach the `to` side
     *
     * These spans are included in the `to`, but not in the `from`
     */
    forward: IdSpan[],
}

export type UndoConfig = {
    mergeInterval?: number,
    maxUndoSteps?: number,
    maxUndoBytes?: number,
    excludeOriginPrefixes?: string[],
    onPush?: (isUndo: boolean, counterRange: { start: number, end: number }, event?: LoroEventBatch) => { value: Value, cursors: Cursor[] },
    /**
     * Called for the step an `undo()`/`redo()` call performs. Not called for a
     * step that leaves the stack another way: one evicted by `maxUndoSteps`,
     * or one the call skipped because it would change nothing.
     */
    onPop?: (isUndo: boolean, value: { value: Value, cursors: Cursor[] }, counterRange: { start: number, end: number }) => void
};

export type MemoryLimitKind =
    | "ImportBlob"
    | "PendingPool"
    | "DocBudget"
    | "GlobalBudget";

export type MemoryBudget = {
    maxDocBytes?: number;
    highWatermarkBytes?: number;
    targetWatermarkBytes?: number;
    maxImportBlobBytes?: number;
    maxPendingBytes?: number;
    maxKvBlockCacheBytes?: number;
    maxDecodedValueCacheBytes?: number;
    maxUndoBytes?: number;
};

export type GlobalMemoryBudget = {
    maxHeapBytes?: number;
    maxWasmLinearBytes?: number;
    highWatermarkBytes?: number;
    targetWatermarkBytes?: number;
    maxImportBlobBytes?: number;
    maxKvBlockCacheBytes?: number;
};

export type GlobalMemoryStats = {
    liveDocCount: number;
    docsEstimatedBytes: number;
    globalBlockCacheBytes: number;
    allocatedHeapBytes: number;
    peakAllocatedHeapBytes: number;
    wasmLinearMemoryBytes: number;
    spilledDiskBytes: number;
    /**
     * Whether the WebAssembly linear memory has grown past `maxWasmLinearBytes`.
     * Pages never shrink, so this stays true for the instance's lifetime even
     * when `tryCommit` and `tryReclaimGlobalToBudget` succeed again (live heap at
     * or below 70% of the ceiling). Recreate the instance to get the pages back.
     */
    wasmLinearMemoryExceeded: boolean;
};

export type DocMemoryStats = {
    totalBytes: number;
    stateBytes: number;
    valueCacheBytes: number;
    kvBytes: number;
    blockCacheBytes: number;
    changeCacheBytes: number;
    dagBytes: number;
    arenaBytes: number;
    pendingBytes: number;
    historyCacheBytes: number;
    diffCalcBytes: number;
    undoBytes: number;
    uncommittedTxnBytes: number;
    spilledDiskBytes: number;
};
export type Container = LoroList | LoroMap | LoroText | LoroTree | LoroMovableList | LoroCounter;

export interface ImportBlobMetadata {
    /**
     * The version vector of the start of the import.
     *
     * Import blob includes all the ops from `partial_start_vv` to `partial_end_vv`.
     * However, it does not constitute a complete version vector, as it only contains counters
     * from peers included within the import blob.
     */
    partialStartVersionVector: VersionVector;
    /**
     * The version vector of the end of the import.
     *
     * Import blob includes all the ops from `partial_start_vv` to `partial_end_vv`.
     * However, it does not constitute a complete version vector, as it only contains counters
     * from peers included within the import blob.
     */
    partialEndVersionVector: VersionVector;

    startFrontiers: OpId[],
    startTimestamp: number;
    endTimestamp: number;
    mode: "outdated-snapshot" | "outdated-update" | "snapshot" | "shallow-snapshot" | "update";
    changeNum: number;
}

interface LoroText {
    /**
     * Convert a position between coordinate systems.
     */
    convertPos(index: number, from: TextPosType, to: TextPosType): number | undefined;

    /**
     * Get the cursor position at the given pos.
     *
     * When expressing the position of a cursor, using "index" can be unstable
     * because the cursor's position may change due to other deletions and insertions,
     * requiring updates with each edit. To stably represent a position or range within
     * a list structure, we can utilize the ID of each item/character on List CRDT or
     * Text CRDT for expression.
     *
     * Loro optimizes State metadata by not storing the IDs of deleted elements. This
     * approach complicates tracking cursors since they rely on these IDs. The solution
     * recalculates position by replaying relevant history to update cursors
     * accurately. To minimize the performance impact of history replay, the system
     * updates cursor info to reference only the IDs of currently present elements,
     * thereby reducing the need for replay.
     *
     * @example
     * ```ts
     *
     * const doc = new LoroDoc();
     * const text = doc.getText("text");
     * text.insert(0, "123");
     * const pos0 = text.getCursor(0, 0);
     * {
     *   const ans = doc.getCursorPos(pos0!);
     *   expect(ans.offset).toBe(0);
     * }
     * text.insert(0, "1");
     * {
     *   const ans = doc.getCursorPos(pos0!);
     *   expect(ans.offset).toBe(1);
     * }
     * ```
     */
    getCursor(pos: number, side?: Side): Cursor | undefined;
}

interface LoroList {
    /**
     * Get the cursor position at the given pos.
     *
     * When expressing the position of a cursor, using "index" can be unstable
     * because the cursor's position may change due to other deletions and insertions,
     * requiring updates with each edit. To stably represent a position or range within
     * a list structure, we can utilize the ID of each item/character on List CRDT or
     * Text CRDT for expression.
     *
     * Loro optimizes State metadata by not storing the IDs of deleted elements. This
     * approach complicates tracking cursors since they rely on these IDs. The solution
     * recalculates position by replaying relevant history to update cursors
     * accurately. To minimize the performance impact of history replay, the system
     * updates cursor info to reference only the IDs of currently present elements,
     * thereby reducing the need for replay.
     *
     * @example
     * ```ts
     *
     * const doc = new LoroDoc();
     * const text = doc.getList("list");
     * text.insert(0, "1");
     * const pos0 = text.getCursor(0, 0);
     * {
     *   const ans = doc.getCursorPos(pos0!);
     *   expect(ans.offset).toBe(0);
     * }
     * text.insert(0, "1");
     * {
     *   const ans = doc.getCursorPos(pos0!);
     *   expect(ans.offset).toBe(1);
     * }
     * ```
     */
    getCursor(pos: number, side?: Side): Cursor | undefined;
}

export type TreeNodeShallowValue = {
    id: TreeID,
    parent: TreeID | undefined,
    index: number,
    fractionalIndex: string,
    meta: ContainerID,
    children: TreeNodeShallowValue[],
}

export type TreeNodeValue = {
    id: TreeID,
    parent: TreeID | undefined,
    index: number,
    fractionalIndex: string,
    meta: LoroMap,
    children: TreeNodeValue[],
}

export type TreeNodeJSON<T> = Omit<TreeNodeValue, 'meta' | 'children'> & {
    meta: T,
    children: TreeNodeJSON<T>[],
}

interface LoroMovableList {
    /**
     * Get the cursor position at the given pos.
     *
     * When expressing the position of a cursor, using "index" can be unstable
     * because the cursor's position may change due to other deletions and insertions,
     * requiring updates with each edit. To stably represent a position or range within
     * a list structure, we can utilize the ID of each item/character on List CRDT or
     * Text CRDT for expression.
     *
     * Loro optimizes State metadata by not storing the IDs of deleted elements. This
     * approach complicates tracking cursors since they rely on these IDs. The solution
     * recalculates position by replaying relevant history to update cursors
     * accurately. To minimize the performance impact of history replay, the system
     * updates cursor info to reference only the IDs of currently present elements,
     * thereby reducing the need for replay.
     *
     * @example
     * ```ts
     *
     * const doc = new LoroDoc();
     * const text = doc.getMovableList("text");
     * text.insert(0, "1");
     * const pos0 = text.getCursor(0, 0);
     * {
     *   const ans = doc.getCursorPos(pos0!);
     *   expect(ans.offset).toBe(0);
     * }
     * text.insert(0, "1");
     * {
     *   const ans = doc.getCursorPos(pos0!);
     *   expect(ans.offset).toBe(1);
     * }
     * ```
     */
    getCursor(pos: number, side?: Side): Cursor | undefined;
}

export type Side = -1 | 0 | 1;
export type JsonOpID = `${number}@${PeerID}`;
export type JsonContainerID =  `🦜:${ContainerID}` ;
export type JsonBinary = `🦜:binary:${string}`;
export type JsonValue  =
  | JsonContainerID
  | JsonBinary
  | string
  | number
  | boolean
  | null
  | { [key: string]: JsonValue }
  | Uint8Array
  | JsonValue[];

export type JsonSchema = {
  schema_version: number;
  start_version: Map<string, number>,
  peers: PeerID[],
  changes: JsonChange[]
};

export type JsonChange = {
  id: JsonOpID
  /**
   * The timestamp in seconds.
   *
   * [Unix time](https://en.wikipedia.org/wiki/Unix_time)
   * It is the number of seconds that have elapsed since 00:00:00 UTC on 1 January 1970.
   */
  timestamp: number,
  deps: JsonOpID[],
  lamport: number,
  msg: string | null,
  ops: JsonOp[]
}

export interface TextUpdateOptions {
    timeoutMs?: number,
    useRefinedDiff?: boolean,
}

export type ExportMode = {
    mode: "update",
    from?: VersionVector,
} | {
    mode: "snapshot",
} | {
    mode: "shallow-snapshot",
    frontiers: Frontiers,
} | {
    mode: "updates-in-range",
    spans: {
        id: OpId,
        len: number,
    }[],
};

export type JsonOp = {
  container: ContainerID,
  counter: number,
  content: ListOp | TextOp | MapOp | TreeOp | MovableListOp | UnknownOp
}

export type ListOp = {
  type: "insert",
  pos: number,
  value: JsonValue
} | {
  type: "delete",
  pos: number,
  len: number,
  start_id: JsonOpID,
};

export type MovableListOp = {
  type: "insert",
  pos: number,
  value: JsonValue
} | {
  type: "delete",
  pos: number,
  len: number,
  start_id: JsonOpID,
}| {
  type: "move",
  from: number,
  to: number,
  elem_id: JsonOpID,
}|{
  type: "set",
  elem_id: JsonOpID,
  value: JsonValue
}

export type TextOp = {
  type: "insert",
  pos: number,
  text: string
} | {
  type: "delete",
  pos: number,
  len: number,
  start_id: JsonOpID,
} | {
  type: "mark",
  start: number,
  end: number,
  style_key: string,
  style_value: JsonValue,
  info: number
}|{
  type: "mark_end"
};

export type MapOp = {
  type: "insert",
  key: string,
  value: JsonValue
} | {
  type: "delete",
  key: string,
};

export type TreeOp = {
  type: "create",
  target: TreeID,
  parent: TreeID | undefined,
  fractional_index: string
}|{
  type: "move",
  target: TreeID,
  parent: TreeID | undefined,
  fractional_index: string
}|{
  type: "delete",
  target: TreeID
};

export type UnknownOp = {
  type: "unknown"
  prop: number,
  value_type: "unknown",
  value: {
    kind: number,
    data: Uint8Array
  }
};

export type CounterSpan = { start: number, end: number };

export type ImportStatus = {
  success: Map<PeerID, CounterSpan>,
  pending: Map<PeerID, CounterSpan> | null
}

/**
 * What happened to one update of `LoroDoc.importBatchDetailed`.
 *
 * - `imported`: the update is in the document, with its own `ImportStatus`.
 * - `failed`: the update failed on its own; `error` is the message `import` would throw.
 * - `rolledBack`: the update imported, but the final checkout failed and the whole
 *   batch was rolled back. The error is in `ImportBatchDetail.rollbackError`.
 */
export type ImportBlobOutcome =
  | { type: "imported", status: ImportStatus }
  | { type: "failed", error: string }
  | { type: "rolledBack" };

/**
 * The result of `LoroDoc.importBatchDetailed`.
 */
export type ImportBatchDetail = {
  /** One outcome per update, in the order they were passed. */
  blobs: ImportBlobOutcome[],
  /**
   * The batch as a whole: `success` is everything it imported, and `pending` is
   * everything the document still waits for when the batch ends.
   */
  status: ImportStatus,
  /**
   * The error of the final checkout when it failed and the whole batch was rolled
   * back, otherwise `null`. When set, no update is `imported`.
   */
  rollbackError: string | null
}

export type Frontiers = OpId[];

/**
 * Represents a path to identify the exact location of an event's target.
 * The path is composed of numbers (e.g., indices of a list container) strings
 * (e.g., keys of a map container) and TreeID (the node of a tree container),
 * indicating the absolute position of the event's source within a loro document.
 */
export type Path = (number | string | TreeID)[];

/**
 * A batch of events that created by a single `import`/`transaction`/`checkout`.
 *
 * @prop by - How the event is triggered.
 * @prop origin - (Optional) Provides information about the origin of the event.
 * @prop diff - Contains the differential information related to the event.
 * @prop target - Identifies the container ID of the event's target.
 * @prop path - Specifies the absolute path of the event's emitter, which can be an index of a list container or a key of a map container.
 */
export interface LoroEventBatch {
    /**
     * How the event is triggered.
     *
     * - `local`: The event is triggered by a local transaction.
     * - `import`: The event is triggered by an import operation.
     * - `checkout`: The event is triggered by a checkout operation.
     */
    by: "local" | "import" | "checkout";
    origin?: string;
    /**
     * The container ID of the current event receiver.
     * It's undefined if the subscriber is on the root document.
     */
    currentTarget?: ContainerID;
    events: LoroEvent[];
    from: Frontiers;
    to: Frontiers;
}

/**
 * The concrete event of Loro.
 */
export interface LoroEvent {
    /**
     * The container ID of the event's target.
     */
    target: ContainerID;
    diff: Diff;
    /**
     * The absolute path of the event's emitter, which can be an index of a list container or a key of a map container.
     */
    path: Path;
}

export type ListDiff = {
    type: "list";
    diff: Delta<(Value | Container)[]>[];
};

export type ListJsonDiff = {
    type: "list";
    diff: Delta<(Value | JsonContainerID )[]>[];
};

export type TextDiff = {
    type: "text";
    diff: Delta<string>[];
};

export type MapDiff = {
    type: "map";
    updated: Record<string, Value | Container | undefined>;
};

export type MapJsonDiff = {
    type: "map";
    updated: Record<string, Value | JsonContainerID | undefined>;
};

export type TreeDiffItem =
    | {
        target: TreeID;
        action: "create";
        parent: TreeID | undefined;
        index: number;
        fractionalIndex: string;
    }
    | {
        target: TreeID;
        action: "delete";
        oldParent: TreeID | undefined;
        oldIndex: number;
    }
    | {
        target: TreeID;
        action: "move";
        parent: TreeID | undefined;
        index: number;
        fractionalIndex: string;
        oldParent: TreeID | undefined;
        oldIndex: number;
    };

export type TreeDiff = {
    type: "tree";
    diff: TreeDiffItem[];
};

export type CounterDiff = {
    type: "counter";
    increment: number;
};

export type Diff = ListDiff | TextDiff | MapDiff | TreeDiff | CounterDiff;
export type JsonDiff = ListJsonDiff | TextDiff | MapJsonDiff | CounterDiff | TreeDiff;
export type Subscription = () => void;
type NonNullableType<T> = Exclude<T, null | undefined>;
export type AwarenessListener = (
    arg: { updated: PeerID[]; added: PeerID[]; removed: PeerID[] },
    origin: "local" | "timeout" | "remote" | string,
) => void;

interface Listener {
    (event: LoroEventBatch): void;
}

interface LoroDoc {
    subscribe(listener: Listener): Subscription;
    /**
     * Subscribe to changes that may affect a JSONPath query.
     * Callback may fire false positives and carries no query result.
     * You can debounce/throttle the callback before running `JSONPath(...)` to optimize heavy reads.
     */
    subscribeJsonpath(path: string, callback: () => void): Subscription;
}

interface UndoManager {
    /**
     * Set the callback function that is called when an undo/redo step is pushed.
     * The function can return a meta data value that will be attached to the given stack item.
     *
     * @param listener - The callback function.
     */
    setOnPush(listener?: UndoConfig["onPush"]): void;
    /**
     * Set the callback function that is called when an undo/redo step is popped.
     * The function will have a meta data value that was attached to the given stack item when `onPush` was called.
     *
     * @param listener - The callback function.
     */
    setOnPop(listener?: UndoConfig["onPop"]): void;

    /**
     * Starts a new grouping of undo operations.
     * All changes/commits made after this call will be grouped/merged together.
     * to end the group, call `groupEnd`.
     *
     * If a remote import is received within the group, its possible that the undo item will be
     * split and the group will be automatically ended.
     *
     * Calling `groupStart` within an active group will throw but have no effect.
     *
     */
    groupStart(): void;

    /**
     * Ends the current grouping of undo operations.
     */
    groupEnd(): void;

    /**
     * Clear only the redo stack, preserving the undo stack.
     *
     * This is useful when coordinating undo/redo across multiple participants
     * (e.g., multiple editors) where a new edit in one participant should
     * invalidate redo in all other participants.
     */
    clearRedo(): void;

    /**
     * Clear only the undo stack, preserving the redo stack.
     */
    clearUndo(): void;
}
interface LoroDoc<T extends Record<string, Container> = Record<string, Container>> {
    /**
     * Subscribe to changes that may affect a JSONPath query.
     * Callback may fire false positives and carries no query result.
     * You can debounce/throttle the callback before running `JSONPath(...)` to optimize heavy reads.
     */
    subscribeJsonpath(path: string, callback: () => void): Subscription;
    /**
     * Get a LoroMap by container id
     *
     * The object returned is a new js object each time because it need to cross
     * the WASM boundary.
     *
     * @example
     * ```ts
     * import { LoroDoc } from "loro-crdt";
     *
     * const doc = new LoroDoc();
     * const map = doc.getMap("map");
     * ```
     */
    getMap<Key extends keyof T | ContainerID>(name: Key): T[Key] extends LoroMap ? T[Key] : LoroMap;
    /**
     * Get a LoroList by container id
     *
     * The object returned is a new js object each time because it need to cross
     * the WASM boundary.
     *
     * @example
     * ```ts
     * import { LoroDoc } from "loro-crdt";
     *
     * const doc = new LoroDoc();
     * const list = doc.getList("list");
     * ```
     */
    getList<Key extends keyof T | ContainerID>(name: Key): T[Key] extends LoroList ? T[Key] : LoroList;
    /**
     * Get a LoroMovableList by container id
     *
     * The object returned is a new js object each time because it need to cross
     * the WASM boundary.
     *
     * @example
     * ```ts
     * import { LoroDoc } from "loro-crdt";
     *
     * const doc = new LoroDoc();
     * const list = doc.getMovableList("list");
     * ```
     */
    getMovableList<Key extends keyof T | ContainerID>(name: Key): T[Key] extends LoroMovableList ? T[Key] : LoroMovableList;
    /**
     * Get a LoroTree by container id
     *
     *  The object returned is a new js object each time because it need to cross
     *  the WASM boundary.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const tree = doc.getTree("tree");
     *  ```
     */
    getTree<Key extends keyof T | ContainerID>(name: Key): T[Key] extends LoroTree ? T[Key] : LoroTree;
    getText(key: string | ContainerID): LoroText;
    /**
     * Export the updates in the given range.
     *
     * @param start - The start version vector.
     * @param end - The end version vector.
     * @param withPeerCompression - Whether to compress the peer IDs in the updates. Defaults to true. If you want to process the operations in application code, set this to false.
     * @returns The updates in the given range.
     */
    exportJsonUpdates(start?: VersionVector, end?: VersionVector, withPeerCompression?: boolean): JsonSchema;
    /**
     * Exports changes within the specified ID span to JSON schema format.
     *
     * The JSON schema format produced by this method is identical to the one generated by `export_json_updates`.
     * It ensures deterministic output, making it ideal for hash calculations and integrity checks.
     *
     * This method can also export pending changes from the uncommitted transaction that have not yet been applied to the OpLog.
     *
     * This method will implicitly commit pending local operations (like `export(...)`) so callers can
     * observe the latest local edits. When called inside `subscribePreCommit(...)`, it will NOT trigger
     * an additional implicit commit.
     *
     * @param idSpan - The id span to export.
     * @returns The changes in the given id span.
     */
    exportJsonInIdSpan(idSpan: IdSpan): JsonChange[];
}
interface LoroList<T = unknown> {
    new(): LoroList<T>;
    /**
     * Get the deep value of the list with its container id.
     *
     * The result is a `{ cid, value }` object, where `cid` is the container id
     * string (the same as `list.id`) and `value` is the deep value of the
     * list. Child containers inside `value` are recursively replaced by their
     * own `{ cid, value }` nodes.
     */
    getDeepValueWithID(): ValueWithContainerID;
    /**
     * Get the deep value of the elements in the range `[start, end)`, with
     * container ids.
     *
     * Each child container in the range is recursively replaced by its own
     * `{ cid, value }` node. Negative bounds are clamped to 0 and
     * out-of-range bounds are clamped to the list length; an empty or
     * inverted range returns `[]`.
     */
    getRangeDeepValueWithID(start: number, end: number): (ValueWithContainerID | Value)[];
    /**
     * Get the deep value of the elements in the range `[start, end)`.
     *
     * Each child container in the range is recursively resolved to its deep
     * value. Negative bounds are clamped to 0 and out-of-range bounds are
     * clamped to the list length; an empty or inverted range returns `[]`.
     */
    getRangeValue(start: number, end: number): Value[];
    /**
     *  Get elements of the list. If the value is a child container, the corresponding
     *  `Container` will be returned.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc, LoroText } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const list = doc.getList("list");
     *  list.insert(0, 100);
     *  list.insert(1, "foo");
     *  list.insert(2, true);
     *  list.insertContainer(3, new LoroText());
     *  console.log(list.value);  // [100, "foo", true, LoroText];
     *  ```
     */
    toArray(): T[];
    /**
     * Insert a container at the index.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc, LoroText } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const list = doc.getList("list");
     *  list.insert(0, 100);
     *  const text = list.insertContainer(1, new LoroText());
     *  text.insert(0, "Hello");
     *  console.log(list.toJSON());  // [100, "Hello"];
     *  ```
     */
    insertContainer<C extends Container>(pos: number, child: C): T extends C ? T : C;
    /**
     * Push a container to the end of the list.
     */
    pushContainer<C extends Container>(child: C): T extends C ? T : C;
    /**
     * Get the value at the index. If the value is a container, the corresponding handler will be returned.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const list = doc.getList("list");
     *  list.insert(0, 100);
     *  console.log(list.get(0));  // 100
     *  console.log(list.get(1));  // undefined
     *  ```
     */
    get(index: number): T;
    /**
     *  Insert a value at index.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const list = doc.getList("list");
     *  list.insert(0, 100);
     *  list.insert(1, "foo");
     *  list.insert(2, true);
     *  console.log(list.value);  // [100, "foo", true];
     *  ```
     */
    insert<V extends T>(pos: number, value: Exclude<V, Container>): void;
    delete(pos: number, len: number): void;
    push<V extends T>(value: Exclude<V, Container>): void;
    subscribe(listener: Listener): Subscription;
    getAttached(): undefined | LoroList<T>;
}
interface LoroMovableList<T = unknown> {
    new(): LoroMovableList<T>;
    /**
     * Get the deep value of the movable list with its container id.
     *
     * The result is a `{ cid, value }` object, where `cid` is the container id
     * string (the same as `list.id`) and `value` is the deep value of the
     * list. Child containers inside `value` are recursively replaced by their
     * own `{ cid, value }` nodes.
     */
    getDeepValueWithID(): ValueWithContainerID;
    /**
     * Get the deep value of the elements in the range `[start, end)`, with
     * container ids.
     *
     * Each child container in the range is recursively replaced by its own
     * `{ cid, value }` node. Negative bounds are clamped to 0 and
     * out-of-range bounds are clamped to the list length; an empty or
     * inverted range returns `[]`.
     */
    getRangeDeepValueWithID(start: number, end: number): (ValueWithContainerID | Value)[];
    /**
     * Get the deep value of the elements in the range `[start, end)`.
     *
     * Each child container in the range is recursively resolved to its deep
     * value. Negative bounds are clamped to 0 and out-of-range bounds are
     * clamped to the list length; an empty or inverted range returns `[]`.
     */
    getRangeValue(start: number, end: number): Value[];
    /**
     *  Get elements of the list. If the value is a child container, the corresponding
     *  `Container` will be returned.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc, LoroText } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const list = doc.getMovableList("list");
     *  list.insert(0, 100);
     *  list.insert(1, "foo");
     *  list.insert(2, true);
     *  list.insertContainer(3, new LoroText());
     *  console.log(list.value);  // [100, "foo", true, LoroText];
     *  ```
     */
    toArray(): T[];
    /**
     * Insert a container at the index.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc, LoroText } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const list = doc.getMovableList("list");
     *  list.insert(0, 100);
     *  const text = list.insertContainer(1, new LoroText());
     *  text.insert(0, "Hello");
     *  console.log(list.toJSON());  // [100, "Hello"];
     *  ```
     */
    insertContainer<C extends Container>(pos: number, child: C): T extends C ? T : C;
    /**
     * Push a container to the end of the list.
     */
    pushContainer<C extends Container>(child: C): T extends C ? T : C;
    /**
     * Get the value at the index. If the value is a container, the corresponding handler will be returned.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const list = doc.getMovableList("list");
     *  list.insert(0, 100);
     *  console.log(list.get(0));  // 100
     *  console.log(list.get(1));  // undefined
     *  ```
     */
    get(index: number): T;
    /**
     *  Insert a value at index.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const list = doc.getMovableList("list");
     *  list.insert(0, 100);
     *  list.insert(1, "foo");
     *  list.insert(2, true);
     *  console.log(list.value);  // [100, "foo", true];
     *  ```
     */
    insert<V extends T>(pos: number, value: Exclude<V, Container>): void;
    delete(pos: number, len: number): void;
    push<V extends T>(value: Exclude<V, Container>): void;
    subscribe(listener: Listener): Subscription;
    getAttached(): undefined | LoroMovableList<T>;
    /**
     *  Set the value at the given position.
     *
     *  It's different from `delete` + `insert` that it will replace the value at the position.
     *
     *  For example, if you have a list `[1, 2, 3]`, and you call `set(1, 100)`, the list will be `[1, 100, 3]`.
     *  If concurrently someone call `set(1, 200)`, the list will be `[1, 200, 3]` or `[1, 100, 3]`.
     *
     *  But if you use `delete` + `insert` to simulate the set operation, they may create redundant operations
     *  and the final result will be `[1, 100, 200, 3]` or `[1, 200, 100, 3]`.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const list = doc.getMovableList("list");
     *  list.insert(0, 100);
     *  list.insert(1, "foo");
     *  list.insert(2, true);
     *  list.set(1, "bar");
     *  console.log(list.value);  // [100, "bar", true];
     *  ```
     */
    set<V extends T>(pos: number, value: Exclude<V, Container>): void;
    /**
     * Set a container at the index.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc, LoroText } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const list = doc.getMovableList("list");
     *  list.insert(0, 100);
     *  const text = list.setContainer(0, new LoroText());
     *  text.insert(0, "Hello");
     *  console.log(list.toJSON());  // ["Hello"];
     *  ```
     */
    setContainer<C extends Container>(pos: number, child: C): T extends C ? T : C;
}

/**
 * Loro map container.
 *
 * ## Mergeable child containers
 *
 * `ensureMergeable*` methods create deterministic child containers under a map key.
 * If two peers independently call the same method with the same parent map, key,
 * and container type, they get the same child container id and their subsequent
 * edits merge in that child.
 *
 * Loro activates a mergeable child by writing a specially constructed binary
 * marker value into the parent map slot. String values do not activate
 * mergeable children. If the key already holds a non-mergeable value,
 * `ensureMergeable*` returns an error and leaves the value unchanged.
 *
 * Calling `ensureMergeable*` with a different container type at an existing
 * mergeable key is a deliberate kind change: the map slot activates the new
 * type, while the state of the other mergeable child remains preserved under
 * its deterministic id.
 *
 * Deleting the map key clears the ref and hides the mergeable child, but the
 * child's state is preserved. Calling the same `ensureMergeable*` method again
 * writes the ref back and resurfaces the preserved state.
 */
interface LoroMap<T extends Record<string, unknown> = Record<string, unknown>> {
    new(): LoroMap<T>;
    /**
     * Get the deep value of the map with its container id.
     *
     * The result is a `{ cid, value }` object, where `cid` is the container id
     * string (the same as `map.id`) and `value` is the deep value of the map.
     * Child containers inside `value` are recursively replaced by their own
     * `{ cid, value }` nodes.
     */
    getDeepValueWithID(): ValueWithContainerID;
    /**
     * Get or create a regular child container at the given key.
     *
     * @deprecated Use `ensureMergeable*` for lazy map-key child creation. This
     * method creates regular op-id children, so concurrent first creation at
     * the same key can fork child state and leave one branch hidden by map
     * conflict resolution. Use `setContainer` for regular replacement/attach
     * semantics.
     *
     * If the key is empty or `null`, this creates a regular child container.
     * If the key already holds a child of the same type, it returns that child.
     * If the key holds a scalar or a child of another type, it throws.
     */
    getOrCreateContainer<C extends Container>(key: string, child: C): C;
    /**
     * Set the key with a regular child container.
     *
     * The inserted child receives a regular op-created container id. Use this
     * for replacement semantics or when each creation should produce a distinct
     * child. Use `ensureMergeable*` when peers may lazily initialize the same
     * logical child under a map key.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc, LoroText, LoroList } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const map = doc.getMap("map");
     *  map.set("foo", "bar");
     *  const text = map.setContainer("text", new LoroText());
     *  const list = map.setContainer("list", new LoroList());
     *  ```
     */
    setContainer<C extends Container, Key extends keyof T>(key: Key, child: C): NonNullableType<T[Key]> extends C ? NonNullableType<T[Key]> : C;
    /**
     * Ensure a mergeable Counter exists under the given key and return it.
     *
     * If the map is detached, or if the key already holds a non-mergeable
     * value, this throws and leaves the value unchanged.
     */
    ensureMergeableCounter(key: string): LoroCounter;
    /**
     * Ensure a mergeable Map exists under the given key and return it.
     *
     * If the map is detached, or if the key already holds a non-mergeable
     * value, this throws and leaves the value unchanged.
     */
    ensureMergeableMap(key: string): LoroMap;
    /**
     * Ensure a mergeable List exists under the given key and return it.
     *
     * If the map is detached, or if the key already holds a non-mergeable
     * value, this throws and leaves the value unchanged.
     */
    ensureMergeableList(key: string): LoroList;
    /**
     * Ensure a mergeable MovableList exists under the given key and return it.
     *
     * If the map is detached, or if the key already holds a non-mergeable
     * value, this throws and leaves the value unchanged.
     */
    ensureMergeableMovableList(key: string): LoroMovableList;
    /**
     * Ensure a mergeable Text exists under the given key and return it.
     *
     * If the map is detached, or if the key already holds a non-mergeable
     * value, this throws and leaves the value unchanged.
     */
    ensureMergeableText(key: string): LoroText;
    /**
     * Ensure a mergeable Tree exists under the given key and return it.
     *
     * If the map is detached, or if the key already holds a non-mergeable
     * value, this throws and leaves the value unchanged.
     */
    ensureMergeableTree(key: string): LoroTree;
    /**
     *  Get the value of the key. If the value is a child container, the corresponding
     *  `Container` will be returned.
     *
     *  The object/value returned is a new js object/value each time because it need to cross
     *  the WASM boundary.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const map = doc.getMap("map");
     *  map.set("foo", "bar");
     *  const bar = map.get("foo");
     *  ```
     */
    get<Key extends keyof T>(key: Key): T[Key];
    /**
     *  Set the key with the value.
     *
     *  If the key already exists, its value will be updated. If the key doesn't exist,
     *  a new key-value pair will be created.
     *
     *  > **Note**: When calling `map.set(key, value)` on a LoroMap, if `map.get(key)` already returns `value`,
     *  > the operation will be a no-op (no operation recorded) to avoid unnecessary updates.
     *
     *  @example
     *  ```ts
     *  import { LoroDoc } from "loro-crdt";
     *
     *  const doc = new LoroDoc();
     *  const map = doc.getMap("map");
     *  map.set("foo", "bar");
     *  map.set("foo", "baz");
     *  ```
     */
    set<Key extends keyof T, V extends T[Key]>(key: Key, value: Exclude<V, Container>): void;
    delete(key: string): void;
    subscribe(listener: Listener): Subscription;
}
interface LoroText {
    new(): LoroText;
    /**
     * Get the deep value of the text with its container id.
     *
     * The result is a `{ cid, value }` object, where `cid` is the container id
     * string (the same as `text.id`) and `value` is the text content.
     */
    getDeepValueWithID(): { cid: ContainerID, value: string };
    insert(pos: number, text: string): void;
    delete(pos: number, len: number): void;
    subscribe(listener: Listener): Subscription;
    /**
     * Convert a position between coordinate systems.
     */
    convertPos(index: number, from: TextPosType, to: TextPosType): number | undefined;
    /**
     * Update the current text to the target text.
     *
     * It will calculate the minimal difference and apply it to the current text.
     * It uses Myers' diff algorithm to compute the optimal difference.
     *
     * This could take a long time for large texts (e.g. > 50_000 characters).
     * In that case, you should use `updateByLine` instead.
     *
     * @example
     * ```ts
     * import { LoroDoc } from "loro-crdt";
     *
     * const doc = new LoroDoc();
     * const text = doc.getText("text");
     * text.insert(0, "Hello");
     * text.update("Hello World");
     * console.log(text.toString()); // "Hello World"
     * ```
     */
    update(text: string, options?: TextUpdateOptions): void;
    /**
     * Update the current text based on the provided text.
     * This update calculation is line-based, which will be more efficient but less precise.
     */
    updateByLine(text: string, options?: TextUpdateOptions): void;
}
interface LoroTree<T extends Record<string, unknown> = Record<string, unknown>> {
    new(): LoroTree<T>;
    /**
     * Get the deep value of the tree with its container id.
     *
     * The result is a `{ cid, value }` object, where `cid` is the container id
     * string (the same as `tree.id`) and `value` is the deep value of the
     * tree. This is the same node shape that `LoroDoc.getDeepValueWithID()`
     * emits for every container.
     */
    getDeepValueWithID(): ValueWithContainerID;
    /**
     * Create a new tree node as the child of parent and return a `LoroTreeNode` instance.
     * If the parent is undefined, the tree node will be a root node.
     *
     * If the index is not provided, the new node will be appended to the end.
     *
     * @example
     * ```ts
     * import { LoroDoc } from "loro-crdt";
     *
     * const doc = new LoroDoc();
     * const tree = doc.getTree("tree");
     * const root = tree.createNode();
     * const node = tree.createNode(undefined, 0);
     *
     * //  undefined
     * //    /   \
     * // node  root
     * ```
     */
    createNode(parent?: TreeID, index?: number): LoroTreeNode<T>;
    move(target: TreeID, parent?: TreeID, index?: number): void;
    delete(target: TreeID): void;
    has(target: TreeID): boolean;
    /**
     * Get LoroTreeNode by the TreeID.
     */
    getNodeByID(target: TreeID): LoroTreeNode<T> | undefined;
    subscribe(listener: Listener): Subscription;
    toArray(): TreeNodeValue[];
    getNodes(options?: { withDeleted?: boolean } ): LoroTreeNode<T>[];
}
interface LoroTreeNode<T extends Record<string, unknown> = Record<string, unknown>> {
    /**
     * Get the associated metadata map container of a tree node.
     */
    readonly data: LoroMap<T>;
    /**
     * Create a new node as the child of the current node and
     * return an instance of `LoroTreeNode`.
     *
     * If the index is not provided, the new node will be appended to the end.
     *
     * @example
     * ```typescript
     * import { LoroDoc } from "loro-crdt";
     *
     * let doc = new LoroDoc();
     * let tree = doc.getTree("tree");
     * let root = tree.createNode();
     * let node = root.createNode();
     * let node2 = root.createNode(0);
     * //    root
     * //    /  \
     * // node2 node
     * ```
     */
    createNode(index?: number): LoroTreeNode<T>;
    /**
     * Move this tree node to be a child of the parent.
     * If the parent is undefined, this node will be a root node.
     *
     * If the index is not provided, the node will be appended to the end.
     *
     * It's not allowed that the target is an ancestor of the parent.
     *
     * @example
     * ```ts
     * const doc = new LoroDoc();
     * const tree = doc.getTree("tree");
     * const root = tree.createNode();
     * const node = root.createNode();
     * const node2 = node.createNode();
     * node2.move(undefined, 0);
     * // node2   root
     * //          |
     * //         node
     *
     * ```
     */
    move(parent?: LoroTreeNode<T>, index?: number): void;
    /**
     * Get the parent node of this node.
     *
     * - The parent of the root node is `undefined`.
     * - The object returned is a new js object each time because it need to cross
     *   the WASM boundary.
     */
    parent(): LoroTreeNode<T> | undefined;
    /**
     * Get the children of this node.
     *
     * The objects returned are new js objects each time because they need to cross
     * the WASM boundary.
     */
    children(): Array<LoroTreeNode<T>> | undefined;
    toJSON(): TreeNodeJSON<T>;
}
interface AwarenessWasm<T extends Value = Value> {
    getState(peer: PeerID): T | undefined;
    getTimestamp(peer: PeerID): number | undefined;
    getAllStates(): Record<PeerID, T>;
    setLocalState(value: T): void;
    removeOutdated(): PeerID[];
}

type EphemeralListener = (event: EphemeralStoreEvent) => void;
type EphemeralLocalListener = (bytes: Uint8Array) => void;

interface EphemeralStoreWasm<T extends Value = Value> {
    set(key: string, value: T): void;
    get(key: string): T | undefined;
    getAllStates(): Record<string, T>;
    removeOutdated(): void;
    subscribeLocalUpdates(f: EphemeralLocalListener): () => void;
    subscribe(f: EphemeralListener): () => void;
}

interface EphemeralStoreEvent {
    by: "local" | "import" | "timeout";
    added: string[];
    updated: string[];
    removed: string[];
}

"#;
