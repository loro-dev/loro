//! Loro WASM bindings.
#![allow(non_snake_case)]
#![allow(clippy::uninlined_format_args)]
#![allow(clippy::empty_docs)]
#![allow(clippy::doc_lazy_continuation)]
// #![warn(missing_docs)]

macro_rules! wasm_ts_types {
    ($( $(#[$meta:meta])* $vis:vis type $name:ident = $ts:literal; )*) => {
        #[wasm_bindgen]
        extern "C" {
            $(
                $(#[$meta])*
                #[wasm_bindgen(typescript_type = $ts)]
                $vis type $name;
            )*
        }
    };
}

macro_rules! js_obj {
    (@unwrap $( $key:expr => $val:expr ),* $(,)?) => {{
        let obj = js_sys::Object::new();
        $(
            crate::js_set_unwrap(&obj, $key, wasm_bindgen::JsValue::from($val));
        )*
        obj
    }};
    ($( $key:expr => $val:expr ),* $(,)?) => {{
        let obj = js_sys::Object::new();
        $(
            crate::js_set_owned(&obj, $key, wasm_bindgen::JsValue::from($val))?;
        )*
        obj
    }};
}

macro_rules! for_each_wasm_container {
    ($mac:ident) => {
        $mac! {
            ("Text", Text, LoroText),
            ("Map", Map, LoroMap),
            ("List", List, LoroList),
            ("Tree", Tree, LoroTree),
            ("MovableList", MovableList, LoroMovableList),
            ("Counter", Counter, LoroCounter),
        }
    };
}

macro_rules! impl_wasm_container_common {
    (
        $ty:ident,
        handler = $handler:path,
        $(read_cache $(=> $rc:tt)?,)?
        kind = $kind_str:literal => $kind_ty:ty,
        attached = $attached_ty:ty,
        subscribe = $sub_mode:ident
        $(, $extra:ident $(= $extra_ty:ty)? )* $(,)?
    ) => {
        impl $ty {
            pub(crate) fn from_handler(handler: $handler) -> Self {
                impl_wasm_container_common!(@init Self, handler $(, read_cache $(=> $rc)?)?)
            }
        }

        impl Default for $ty {
            fn default() -> Self {
                Self::new()
            }
        }

        #[wasm_bindgen]
        impl $ty {
            /// Create a new detached container (not attached to any LoroDoc).
            #[wasm_bindgen(constructor)]
            pub fn new() -> Self {
                Self::from_handler(<$handler>::new_detached())
            }

            pub fn kind(&self) -> $kind_ty {
                wasm_bindgen::JsValue::from_str($kind_str).into()
            }

            /// The container id of this handler.
            #[wasm_bindgen(js_name = "id", getter)]
            pub fn id(&self) -> crate::JsContainerID {
                crate::container_id_to_js(&self.handler)
            }

            /// Get the parent container.
            pub fn parent(&self) -> crate::JsResult<crate::JsContainerOrUndefined> {
                crate::parent_container(&self.handler)
            }

            /// Whether the container is attached to a document.
            #[wasm_bindgen(js_name = "isAttached")]
            pub fn is_attached(&self) -> bool {
                loro_internal::HandlerTrait::is_attached(&self.handler)
            }

            /// Get the attached container associated with this.
            #[wasm_bindgen(js_name = "getAttached")]
            pub fn get_attached(&self) -> crate::JsResult<$attached_ty> {
                crate::get_attached_container(self, &self.handler)
            }
        }

        impl_wasm_container_common!(@subscribe $ty, $sub_mode);
        $( impl_wasm_container_common!(@extra $ty, $extra $(= $extra_ty)?); )*
    };

    (@init $ty:ident, $handler:ident, read_cache) => {
        $ty {
            handler: $handler,
            read_cache: Default::default(),
        }
    };
    (@init $ty:ident, $handler:ident) => {
        $ty { handler: $handler }
    };

    (@subscribe $ty:ident, skip_ts) => {
        #[wasm_bindgen]
        impl $ty {
            #[wasm_bindgen(skip_typescript)]
            pub fn subscribe(&self, f: js_sys::Function) -> crate::JsResult<wasm_bindgen::JsValue> {
                crate::subscribe_container(&self.handler, f)
            }
        }
    };
    (@subscribe $ty:ident, emit_ts) => {
        #[wasm_bindgen]
        impl $ty {
            /// Subscribe to the changes of the counter.
            pub fn subscribe(&self, f: js_sys::Function) -> crate::JsResult<wasm_bindgen::JsValue> {
                crate::subscribe_container(&self.handler, f)
            }
        }
    };

    (@extra $ty:ident, non_counter) => {
        #[wasm_bindgen]
        impl $ty {
            /// Check if the container is deleted
            pub fn isDeleted(&self) -> bool {
                self.handler.is_deleted()
            }

            /// Get the deep value of the container with its container id.
            #[wasm_bindgen(js_name = "getDeepValueWithID", skip_typescript)]
            pub fn get_deep_value_with_id(&self) -> crate::JsResult<wasm_bindgen::JsValue> {
                Ok(self.handler.get_deep_value_with_id()?.into())
            }
        }
    };
    (@extra $ty:ident, rich = $shallow_ty:ty) => {
        #[wasm_bindgen]
        impl $ty {
            /// Get the JSON representation of the container, resolving child containers recursively.
            #[wasm_bindgen(js_name = "toJSON")]
            pub fn to_json(&self) -> crate::JsResult<wasm_bindgen::JsValue> {
                crate::to_json::handler_to_json_js_value(&self.handler, &self.read_cache)
            }

            /// Override automatic caching for this attached handle. Results are
            /// independent. Disable or free the handle to drop its private cache.
            /// The document and other handles have independent settings.
            #[wasm_bindgen(js_name = "setJsonCacheEnabled")]
            pub fn set_json_cache_enabled(&self, enabled: bool) {
                self.read_cache.set_enabled(enabled)
            }

            /// Get the shallow value of the container.
            #[wasm_bindgen(js_name = "getShallowValue")]
            pub fn get_shallow_value(&self) -> $shallow_ty {
                let v: wasm_bindgen::JsValue =
                    loro_internal::HandlerTrait::get_value(&self.handler).into();
                v.into()
            }
        }
    };
    (@extra $ty:ident, cursor) => {
        #[wasm_bindgen]
        impl $ty {
            /// Get the cursor at the given position.
            #[wasm_bindgen(skip_typescript)]
            pub fn getCursor(
                &self,
                pos: usize,
                side: crate::JsSide,
            ) -> crate::JsResult<Option<crate::Cursor>> {
                Ok(self
                    .handler
                    .get_cursor(pos, crate::parse_side(side)?)
                    .map(|pos| crate::Cursor { pos }))
            }
        }
    };
}

macro_rules! impl_doc_get_container {
    ($(
        $(#[$meta:meta])*
        $fn_name:ident => $inner_method:ident($kind:ident) -> $ret:ident;
    )+) => {
        #[wasm_bindgen]
        impl LoroDoc {
            $(
                $(#[$meta])*
                pub fn $fn_name(&self, cid: &JsIntoContainerID) -> JsResult<$ret> {
                    let container_id =
                        resolve_typed_container_id(&self.doc, cid, ContainerType::$kind)?;
                    Ok($ret::from_handler(self.doc.$inner_method(container_id)))
                }
            )+
        }
    };
}

macro_rules! impl_ensure_mergeable {
    ($(
        $(#[$meta:meta])*
        $fn_name:ident => $ret:ident;
    )+) => {
        #[wasm_bindgen]
        impl LoroMap {
            $(
                $(#[$meta])*
                pub fn $fn_name(&self, key: &str) -> JsResult<$ret> {
                    let handler = self.handler.$fn_name(key)?;
                    Ok($ret::from_handler(handler))
                }
            )+
        }
    };
}

macro_rules! delegate_wasm {
    ($ty:ident {
        $(
            $(#[$meta:meta])*
            fn $name:ident($($sig:tt)*) $(-> $ret:ty)? => $body:expr;
        )*
    }) => {
        #[wasm_bindgen]
        impl $ty {
            $(
                $(#[$meta])*
                pub fn $name($($sig)*) $(-> $ret)? {
                    $body
                }
            )*
        }
    };
}

mod container_tree;
#[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
mod paged_snapshot;
mod to_json;

use bytes::Bytes;
use convert::{
    import_batch_detail_to_js_value, import_blob_metadata_to_js, import_status_to_js_value,
    js_diff_to_inner_diff, js_json_schema_to_loro_json_schema, js_to_id_span,
    js_value_to_loro_value, loro_json_schema_to_js_json_schema, resolved_diff_to_js,
};
use js_sys::{Array, Object, Promise, Reflect, Uint8Array};
use loro_internal::version::VersionRange;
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
        Handler, ListHandler, MapHandler, TextHandler, TreeHandler, UpdateOptions, ValueOrHandler,
    },
    id::{Counter, PeerID, TreeID, ID},
    loro::{BatchBlobSortKey, CommitOptions, ExportMode},
    loro_common::{check_root_container_name, IdSpanVector},
    memory::{DocMemoryStats, GlobalMemoryBudget, GlobalMemoryStats, MemoryBudget},
    reclaim_global_memory, set_global_memory_budget, try_reclaim_global_to_budget,
    undo::{DiffBatch, UndoItemMeta, UndoOrRedo},
    version::Frontiers,
    ContainerType, DiffEvent, FxHashMap, HandlerTrait, IdLp, LoroDoc as LoroDocInner, LoroResult,
    LoroValue, MovableListHandler, SubscriberSetWithQueue, Subscription, TreeNodeWithChildren,
    TreeParentId, UndoManager as InnerUndoManager, VersionVector as InternalVersionVector,
};
use parking_lot::lock_api::ReentrantMutex;
use rle::HasLength;
use std::sync::atomic::{self, AtomicBool};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::{Cell, RefCell},
    cmp::Ordering,
    collections::VecDeque,
    ops::ControlFlow,
    rc::Rc,
    sync::{Arc, Mutex},
};
use wasm_bindgen::{prelude::*, throw_val};
use wasm_bindgen_derive::TryFromJsValue;
mod counter;
pub use counter::LoroCounter;
mod awareness;
mod json_write;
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
    loro_internal::memory::enable_global_heap_tracker();
    init_panic_hook();
}

fn init_panic_hook() {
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
    log::set_debug_subscriber();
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
    read_cache: to_json::ReadCache,
    doc: LoroDocInner,
    root_event_sub: Arc<Mutex<Option<RootEventSubState>>>,
}

wasm_ts_types! {
    pub type JsIntoPeerID = "number | bigint | `${number}`";
    pub type JsStrPeerID = "PeerID";
    pub type JsContainerID = "ContainerID";
    pub type JsIntoContainerID = "ContainerID | string";
    pub type JsID = "{ peer: PeerID, counter: number }";
    pub type JsIDs = "{ peer: PeerID, counter: number }[]";
    /// Stable MovableList element id. `lamport` is the insert op's lamport, not an op counter.
    ///
    /// `ElemId.peer` is `PeerID` (`${number}`), the same decimal string this
    /// value is passed back into `getIndexOfElemId`.
    pub type JsIdLp = "ElemId";
    pub type JsIdLps = "ElemId[]";
    pub type JsMapEditId = "{ peer: PeerID, lamport: number }";
    pub type JsRange = "{ start: number, end: number }";
    pub type JsTreeID = "TreeID";
    pub type JsParentTreeID = "TreeID | undefined";
    pub type JsGetNodesProp = "{ withDeleted: boolean }";
    pub type JsTreeNodeOrUndefined = "LoroTreeNode | undefined";
    pub type JsPositionOrUndefined = "string | undefined";
    pub type JsStringDelta = "Delta<string>[]";
    pub type JsVersionVector = "VersionVector";
    pub type JsVersionVectorMap = "Map<PeerID, number>";
    pub type JsChanges = "Map<PeerID, Change[]>";
    pub type JsChange = "Change";
    pub type JsChangeOrUndefined = "Change | undefined";
    pub type JsIntoVersionVector = "Map<PeerID, number> | Uint8Array | VersionVector | undefined | null";
    pub type JsContainer = "Container";
    pub type JsLoroValue = "Value";
    pub type JsValueOrContainer = "Value | Container";
    pub type JsValueOrContainerOrUndefined = "Value | Container | undefined";
    pub type JsContainerOrUndefined = "Container | undefined";
    pub type JsLoroTextOrUndefined = "LoroText | undefined";
    pub type JsLoroMapOrUndefined = "LoroMap | undefined";
    pub type JsLoroListOrUndefined = "LoroList | undefined";
    pub type JsLoroTreeOrUndefined = "LoroTree | undefined";
    pub type MapEntry = "[string, Value | Container]";
    pub type JsTextStyles = "{[key: string]: { expand: 'before'|'after'|'none'|'both' }}";
    pub type JsTextStyle = "{ expand: 'before'|'after'|'none'|'both' } | undefined";
    pub type JsDelta = "Delta<string>[]";
    pub type JsPartialOrd = "-1 | 1 | 0 | undefined";
    pub type JsTextStr = "'Text'";
    pub type JsTreeStr = "'Tree'";
    pub type JsMapStr = "'Map'";
    pub type JsListStr = "'List'";
    pub type JsMovableListStr = "'MovableList'";
    pub type JsCounterStr = "'Counter'";
    pub type JsImportBlobMetadata = "ImportBlobMetadata";
    pub type JsSide = "Side";
    pub type JsCursorQueryAns = "{ update?: Cursor, offset: number, side: Side } | undefined";
    pub type JsUndoConfig = "UndoConfig";
    pub type JsExportMode = "ExportMode";
    pub type JsCommitOption = "{ origin?: string, timestamp?: number, message?: string }";
    pub type JsImportStatus = "ImportStatus";
    pub type JsImportBatchDetail = "ImportBatchDetail";
    pub type JsTravelChangeFunction = "(change: Change) => boolean";
    pub type JsContainerPath = "(string|number)[]";
    pub type JsTextIterCallback = "(text: string) => boolean";
    pub type JsStrArg = "string";
    pub type JsUint8Array = "Uint8Array";
    pub type JsBinaryArray = "Uint8Array[]";
    pub type JsLoroMapValue = "Record<string, Value>";
    pub type JsLoroListValue = "Value[]";
    pub type JsLoroTreeValue = "TreeNodeShallowValue[]";
    pub type JsLoroRootShallowValue = "Record<string, ContainerID>";
    pub type JsVersionVectorDiff = "VersionVectorDiff";
    pub type JsDiffBatch = "[ContainerID, Diff|JsonDiff][]";
    pub type JsApplyDiffOptions = "ApplyDiffOptions";
    pub type JsMemoryBudget = "MemoryBudget";
    pub type JsDocMemoryStats = "DocMemoryStats";
    pub type JsGlobalMemoryBudget = "GlobalMemoryBudget";
    pub type JsGlobalMemoryStats = "GlobalMemoryStats";
    pub type JsIdSpan = "{ peer: PeerID, counter: number, length: number }";
    pub type JsJsonSchema = "JsonSchema";
    pub type JsJsonChange = "JsonChange";
    pub type JsJsonChanges = "JsonChange[]";
    pub type JsJsonSchemaOrString = "string | JsonSchema";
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

#[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
fn normalize_u8_view(val: &JsValue) -> JsResult<(Uint8Array, usize)> {
    paged_snapshot::normalize_u8_view(val)
}

#[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
fn normalize_u8_view(val: &JsValue) -> JsResult<(Uint8Array, usize)> {
    let view = match val.dyn_ref::<Uint8Array>() {
        Some(u8_arr) => u8_arr.clone(),
        None => Uint8Array::new(val),
    };
    let len = view.byte_length() as usize;
    Ok((view, len))
}

#[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
fn read_u8_view(view: &Uint8Array, len: usize) -> Result<Vec<u8>, loro_internal::LoroError> {
    paged_snapshot::read_u8_view(view, len)
}

#[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
fn read_u8_view(view: &Uint8Array, _len: usize) -> Result<Vec<u8>, loro_internal::LoroError> {
    Ok(view.to_vec())
}

fn u8_view_to_bytes_checked(
    doc: &LoroDocInner,
    view: &Uint8Array,
    len: usize,
) -> Result<Bytes, loro_internal::LoroError> {
    doc.preflight_external_import_alloc(len)?;
    Ok(Bytes::from(read_u8_view(view, len)?))
}

/// Extract and normalize every element of `data` once up front (with zero Rust
/// locks held) so streaming batch loaders never re-index the input array or
/// invoke user JS getters/proxies under `txn` lock or `BatchImportGuard`.
fn normalize_js_binary_array(data: JsBinaryArray) -> JsResult<(Vec<(Uint8Array, usize)>, usize)> {
    let data: JsValue = data.into();
    let array = convert::expect_js_array(&data, "Expected an array")?;
    let len = convert::js_array_len(array)?;
    let mut views = Vec::with_capacity((len as usize).min(1024));
    let mut total_bytes = 0usize;
    for i in 0..len {
        let item = convert::js_array_get(array, i)?;
        let (view, byte_len) = normalize_u8_view(&item)?;
        total_bytes = total_bytes.saturating_add(byte_len);
        views.push((view, byte_len));
    }
    Ok((views, total_bytes))
}

fn normalized_views_to_bytes_checked(
    doc: &LoroDocInner,
    views: &[(Uint8Array, usize)],
) -> JsResult<Vec<Bytes>> {
    let mut out = Vec::with_capacity(views.len());
    for (view, len) in views {
        out.push(u8_view_to_bytes_checked(doc, view, *len)?);
    }
    Ok(out)
}

#[inline(never)]
pub(crate) fn js_set(obj: &Object, key: &str, value: &JsValue) -> JsResult<()> {
    Reflect::set(obj, &JsValue::from_str(key), value)?;
    Ok(())
}

#[inline(never)]
pub(crate) fn js_set_owned(obj: &Object, key: &str, value: JsValue) -> JsResult<()> {
    js_set(obj, key, &value)
}

#[inline(never)]
pub(crate) fn js_set_unwrap(obj: &Object, key: &str, value: JsValue) {
    if js_set(obj, key, &value).is_err() {
        panic!("js_set failed");
    }
}

#[inline(never)]
pub(crate) fn js_get_prop(obj: &JsValue, key: &str) -> JsResult<JsValue> {
    Reflect::get(obj, &JsValue::from_str(key))
}

#[inline]
pub(crate) fn is_non_neg_int(n: f64, max: f64) -> bool {
    n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n <= max
}

#[inline]
fn validate_non_neg_int(n: f64, max: f64, msg: &str) -> JsResult<f64> {
    if !is_non_neg_int(n, max) {
        return Err(JsError::new(msg).into());
    }
    Ok(n)
}

#[inline]
fn ordering_to_i32(ord: Ordering) -> i32 {
    match ord {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

fn parse_style_config(value: &JsValue) -> JsResult<StyleConfig> {
    let expand =
        crate::js_get_prop(value, "expand").map_err(|_| JsError::new("`expand` not specified"))?;
    let expand_str = expand
        .as_string()
        .ok_or_else(|| JsError::new("`expand` must be a string"))?;
    let expand = ExpandType::try_from_str(&expand_str)
        .ok_or_else(|| JsError::new("`expand` must be one of `none`, `start`, `end`, `both`"))?;
    Ok(StyleConfig { expand })
}

#[allow(clippy::type_complexity)]
fn make_streaming_batch_loaders<'a, M>(
    doc: &'a LoroDocInner,
    views: Vec<(Uint8Array, usize)>,
    mut on_key: impl FnMut(LoroResult<BatchBlobSortKey>) -> JsResult<M>,
) -> JsResult<Vec<(M, impl FnOnce() -> LoroResult<Bytes> + 'a)>> {
    let mut decode = BatchBlobSortKey::decoder();
    let mut blobs = Vec::with_capacity(views.len());
    for (view, byte_len) in views {
        let key = on_key(u8_view_to_bytes_checked(doc, &view, byte_len).and_then(&mut decode))?;
        blobs.push((key, move || u8_view_to_bytes_checked(doc, &view, byte_len)));
    }
    Ok(blobs)
}

fn ids_to_frontiers(ids: Vec<JsID>) -> JsResult<Frontiers> {
    let mut frontiers = Frontiers::default();
    for id in ids {
        frontiers.push(js_id_to_id(id)?);
    }
    Ok(frontiers)
}

fn id_to_js(id: &ID) -> JsResult<JsValue> {
    Ok(js_obj! {
        "peer" => id.peer.to_string(),
        "counter" => id.counter,
    }
    .into())
}

fn idlp_to_js(id: &IdLp) -> JsResult<JsValue> {
    Ok(js_obj! {
        "peer" => id.peer.to_string(),
        "lamport" => id.lamport as f64,
    }
    .into())
}

fn js_to_idlp(id: JsIdLp) -> JsResult<IdLp> {
    let value: JsValue = id.into();
    let peer = js_peer_to_peer(crate::js_get_prop(&value, "peer")?)?;
    let lamport = crate::js_get_prop(&value, "lamport")?
        .as_f64()
        .ok_or_else(|| JsValue::from_str("lamport must be a number"))?;
    if !is_non_neg_int(lamport, u32::MAX as f64) {
        return Err(JsValue::from_str(
            "lamport must be an integer in 0..=4294967295",
        ));
    }
    Ok(IdLp::new(peer, lamport as u32))
}

pub(crate) fn peer_id_to_js(peer: PeerID) -> JsStrPeerID {
    let v: JsValue = peer.to_string().into();
    v.into()
}

const MAX_SAFE_JS_INTEGER: f64 = 9_007_199_254_740_991.0;

fn read_optional_int_field(
    obj: &JsValue,
    scope: &str,
    key: &str,
    max: f64,
) -> JsResult<Option<f64>> {
    let val = crate::js_get_prop(obj, key)?;
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    let Some(num) = val.as_f64() else {
        return Err(JsError::new(&format!("{scope}.{key} must be a number")).into());
    };
    if !is_non_neg_int(num, max) {
        return Err(JsError::new(&format!("{scope}.{key} must be a non-negative integer")).into());
    }
    Ok(Some(num))
}

fn ensure_js_object(obj: JsValue, name: &str) -> JsResult<JsValue> {
    if !obj.is_object() || obj.is_null() {
        return Err(JsError::new(&format!("{name} must be an object")).into());
    }
    Ok(obj)
}

fn set_num_fields<T: Copy>(
    obj: &Object,
    fields: &[(&str, T)],
    to_f64: impl Fn(T) -> f64,
) -> JsResult<()> {
    for &(key, value) in fields {
        Reflect::set(
            obj,
            &JsValue::from_str(key),
            &JsValue::from_f64(to_f64(value)),
        )?;
    }
    Ok(())
}

fn set_optional_num_fields<T: Copy>(
    obj: &Object,
    fields: &[(&str, Option<T>)],
    to_f64: impl Fn(T) -> f64,
) -> JsResult<()> {
    for &(key, value) in fields {
        if let Some(v) = value {
            Reflect::set(obj, &JsValue::from_str(key), &JsValue::from_f64(to_f64(v)))?;
        }
    }
    Ok(())
}

fn js_to_memory_budget(js: JsMemoryBudget) -> JsResult<MemoryBudget> {
    let obj = ensure_js_object(js.into(), "MemoryBudget")?;
    let u = |k| -> JsResult<Option<usize>> {
        Ok(
            read_optional_int_field(&obj, "MemoryBudget", k, usize::MAX as f64)?
                .map(|n| n as usize),
        )
    };
    Ok(MemoryBudget {
        max_doc_bytes: u("maxDocBytes")?,
        high_watermark_bytes: u("highWatermarkBytes")?,
        target_watermark_bytes: u("targetWatermarkBytes")?,
        max_import_blob_bytes: u("maxImportBlobBytes")?,
        max_pending_bytes: u("maxPendingBytes")?,
        max_kv_block_cache_bytes: u("maxKvBlockCacheBytes")?,
        max_decoded_value_cache_bytes: u("maxDecodedValueCacheBytes")?,
        max_undo_bytes: u("maxUndoBytes")?,
        spill_dir: None,
    })
}

fn memory_budget_to_js(budget: &MemoryBudget) -> JsResult<JsValue> {
    let obj = Object::new();
    set_optional_num_fields(
        &obj,
        &[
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
        ],
        |v| v as f64,
    )?;
    Ok(obj.into())
}

fn doc_memory_stats_to_js(stats: &DocMemoryStats) -> JsResult<JsValue> {
    let obj = Object::new();
    set_num_fields(
        &obj,
        &[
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
        ],
        |v| v as f64,
    )?;
    Ok(obj.into())
}

fn js_to_global_memory_budget(js: JsGlobalMemoryBudget) -> JsResult<GlobalMemoryBudget> {
    let obj = ensure_js_object(js.into(), "GlobalMemoryBudget")?;
    let u64_f = |k| -> JsResult<Option<u64>> {
        Ok(
            read_optional_int_field(&obj, "GlobalMemoryBudget", k, MAX_SAFE_JS_INTEGER)?
                .map(|n| n as u64),
        )
    };
    let usize_f = |k| -> JsResult<Option<usize>> {
        Ok(
            read_optional_int_field(&obj, "GlobalMemoryBudget", k, usize::MAX as f64)?
                .map(|n| n as usize),
        )
    };
    Ok(GlobalMemoryBudget {
        max_heap_bytes: u64_f("maxHeapBytes")?,
        max_wasm_linear_bytes: u64_f("maxWasmLinearBytes")?,
        high_watermark_bytes: u64_f("highWatermarkBytes")?,
        target_watermark_bytes: u64_f("targetWatermarkBytes")?,
        max_import_blob_bytes: usize_f("maxImportBlobBytes")?,
        max_kv_block_cache_bytes: usize_f("maxKvBlockCacheBytes")?,
    })
}

fn global_memory_budget_to_js(budget: &GlobalMemoryBudget) -> JsResult<JsValue> {
    let obj = Object::new();
    set_optional_num_fields(
        &obj,
        &[
            ("maxHeapBytes", budget.max_heap_bytes),
            ("maxWasmLinearBytes", budget.max_wasm_linear_bytes),
            ("highWatermarkBytes", budget.high_watermark_bytes),
            ("targetWatermarkBytes", budget.target_watermark_bytes),
        ],
        |v| v as f64,
    )?;
    set_optional_num_fields(
        &obj,
        &[
            ("maxImportBlobBytes", budget.max_import_blob_bytes),
            ("maxKvBlockCacheBytes", budget.max_kv_block_cache_bytes),
        ],
        |v| v as f64,
    )?;
    Ok(obj.into())
}

fn global_memory_stats_to_js(stats: &GlobalMemoryStats) -> JsResult<JsValue> {
    let obj = Object::new();
    set_num_fields(
        &obj,
        &[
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
        ],
        |v| v,
    )?;
    // Pages never shrink: once past `maxWasmLinearBytes` they stay past it,
    // while `tryCommit` and `tryReclaimGlobalToBudget` may still succeed.
    crate::js_set_owned(
        &obj,
        "wasmLinearMemoryExceeded",
        JsValue::from_bool(loro_internal::wasm_linear_memory_exceeded()),
    )?;
    Ok(obj.into())
}

fn js_id_to_id(id: JsID) -> Result<ID, JsValue> {
    let peer = js_peer_to_peer(crate::js_get_prop(&id, "peer")?)?;
    let counter = crate::js_get_prop(&id, "counter")?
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

pub(crate) fn container_type_to_str(ty: ContainerType) -> &'static str {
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

fn resolve_typed_container_id(
    doc: &LoroDocInner,
    cid: &JsIntoContainerID,
    expected: ContainerType,
) -> JsResult<ContainerID> {
    let container_id = js_value_to_container_id(cid, expected)?;
    if !doc.has_container(&container_id) {
        return Err(JsValue::from_str("The container does not exist in the doc"));
    }
    ensure_expected_container_type(&container_id, expected)?;
    Ok(container_id)
}

fn change_meta_to_js(
    lamport: Lamport,
    length: u32,
    id: ID,
    deps: &Frontiers,
    timestamp: i64,
    message: Option<&Arc<str>>,
) -> JsValue {
    let deps_arr = Array::new_with_length(deps.len() as u32);
    for (i, dep) in deps.iter().enumerate() {
        deps_arr.set(
            i as u32,
            js_obj!(@unwrap
                "peer" => peer_id_to_js(dep.peer),
                "counter" => dep.counter,
            )
            .into(),
        );
    }
    let message = match message {
        Some(m) => JsValue::from_str(m),
        None => JsValue::UNDEFINED,
    };
    js_obj!(@unwrap
        "lamport" => lamport,
        "length" => length,
        "peer" => peer_id_to_js(id.peer),
        "counter" => id.counter,
        "deps" => deps_arr,
        "timestamp" => timestamp as f64,
        "message" => message,
    )
    .into()
}

fn loro_change_meta_to_js(meta: &loro_internal::ChangeMeta) -> JsValue {
    change_meta_to_js(
        meta.lamport,
        meta.len as u32,
        meta.id,
        &meta.deps,
        meta.timestamp,
        meta.message.as_ref(),
    )
}

fn change_to_meta_js(c: &loro_internal::change::Change) -> JsValue {
    change_meta_to_js(
        c.lamport(),
        c.atom_len() as u32,
        c.id(),
        c.deps(),
        c.timestamp(),
        c.message(),
    )
}

impl_doc_get_container! {
    /// Get a LoroText by container id.
    #[wasm_bindgen(js_name = "getText")]
    get_text => get_text(Text) -> LoroText;
    #[wasm_bindgen(js_name = "getMap", skip_typescript)]
    get_map => get_map(Map) -> LoroMap;
    #[wasm_bindgen(js_name = "getList", skip_typescript)]
    get_list => get_list(List) -> LoroList;
    #[wasm_bindgen(skip_typescript)]
    getMovableList => get_movable_list(MovableList) -> LoroMovableList;
    /// Get a LoroCounter by container id.
    #[wasm_bindgen(js_name = "getCounter")]
    get_counter => get_counter(Counter) -> LoroCounter;
    #[wasm_bindgen(js_name = "getTree", skip_typescript)]
    get_tree => get_tree(Tree) -> LoroTree;
}

delegate_wasm!(LoroDoc {
    /// Enables editing in detached mode, which is disabled by default.
    #[wasm_bindgen(js_name = "setDetachedEditing")]
    fn set_detached_editing(&self, enable: bool) => self.doc.set_detached_editing(enable);
    /// Whether the editing is enabled in detached mode.
    #[wasm_bindgen(js_name = "isDetachedEditingEnabled")]
    fn is_detached_editing_enabled(&self) -> bool => self.doc.is_detached_editing_enabled();
    /// Set whether to record the timestamp of each change. Default is `false`.
    #[wasm_bindgen(js_name = "setRecordTimestamp")]
    fn set_record_timestamp(&self, auto_record: bool) => self.doc.set_record_timestamp(auto_record);
    /// Maximum number of lazily loaded container values retained by handler reads.
    #[wasm_bindgen(js_name = "getDecodedValueCacheLimit")]
    fn decoded_value_cache_limit(&self) -> usize => self.doc.decoded_value_cache_limit();
    /// If two continuous local changes are within (<=) the interval(**in seconds**), they will be merged into one change.
    #[wasm_bindgen(js_name = "setChangeMergeInterval")]
    fn set_change_merge_interval(&self, interval: f64) => self.doc.set_change_merge_interval(interval as i64);
    /// Attach the document state to the latest known version.
    fn attach(&self) -> JsResult<()> => self.doc.try_attach().map_err(Into::into);
    /// Whether the document is detached from the latest version of `OpLog`.
    #[wasm_bindgen(js_name = "isDetached")]
    fn is_detached(&self) -> bool => self.doc.is_detached();
    /// Detach the document state from the latest known version.
    fn detach(&self) => self.doc.detach();
    /// Checkout the `DocState` to the latest version of `OpLog`.
    #[wasm_bindgen(js_name = "checkoutToLatest")]
    fn checkout_to_latest(&self) -> JsResult<()> => self.doc.try_checkout_to_latest().map_err(Into::into);
    /// Checkout the `DocState` to a specific version.
    fn checkout(&self, frontiers: Vec<JsID>) -> JsResult<()> => self.doc.checkout(&ids_to_frontiers(frontiers)?).map_err(Into::into);
    /// Peer ID of the current writer.
    #[wasm_bindgen(js_name = "peerId", getter)]
    fn peer_id(&self) -> u64 => self.doc.peer_id();
    /// Get peer id in decimal string.
    #[wasm_bindgen(js_name = "peerIdStr", getter)]
    fn peer_id_str(&self) -> JsStrPeerID => peer_id_to_js(self.doc.peer_id());
    /// Set the peer ID of the current writer.
    #[wasm_bindgen(js_name = "setPeerId")]
    fn set_peer_id(&self, peer_id: JsIntoPeerID) -> JsResult<()> => self.doc.set_peer_id(js_peer_to_peer(peer_id.into())?).map_err(Into::into);
    #[wasm_bindgen(js_name = "_commitNoOpts", skip_typescript)]
    fn commit_no_opts(&self) => { self.doc.commit_with(CommitOptions::default()); };
    /// Get the number of operations in the pending transaction.
    #[wasm_bindgen(js_name = "getPendingTxnLength")]
    fn get_pending_txn_len(&self) -> usize => self.doc.get_pending_txn_len();
    /// Set the commit message of the next commit
    #[wasm_bindgen(js_name = "setNextCommitMessage")]
    fn set_next_commit_message(&self, msg: &str) => self.doc.set_next_commit_message(msg);
    /// Set the origin of the next commit
    #[wasm_bindgen(js_name = "setNextCommitOrigin")]
    fn set_next_commit_origin(&self, origin: &str) => self.doc.set_next_commit_origin(origin);
    /// Set the timestamp of the next commit
    #[wasm_bindgen(js_name = "setNextCommitTimestamp")]
    fn set_next_commit_timestamp(&self, timestamp: f64) => self.doc.set_next_commit_timestamp(timestamp as i64);
    /// Clear the options of the next commit
    #[wasm_bindgen(js_name = "clearNextCommitOptions")]
    fn clear_next_commit_options(&self) => self.doc.clear_next_commit_options();
    /// Get deep value of the document with container id
    #[wasm_bindgen(js_name = "getDeepValueWithID")]
    fn get_deep_value_with_id(&self) -> JsValue => self.doc.get_deep_value_with_id().into();
    /// Get the version vector of the current document state.
    fn version(&self) -> JsResult<JsVersionVector> => Ok(VersionVector::wrap(self.doc.try_state_vv()?));
    /// The doc only contains the history since this version.
    #[wasm_bindgen(js_name = "shallowSinceVV")]
    fn shallow_since_vv(&self) -> JsVersionVector => VersionVector::wrap(InternalVersionVector::from_im_vv(&self.doc.shallow_since_vv()));
    /// Check if the doc contains the full history.
    #[wasm_bindgen(js_name = "isShallow")]
    fn is_shallow(&self) -> bool => self.doc.is_shallow();
    /// The doc only contains the history since this version.
    #[wasm_bindgen(js_name = "shallowSinceFrontiers")]
    fn shallow_since_frontiers(&self) -> JsResult<JsIDs> => frontiers_to_ids(&self.doc.shallow_since_frontiers());
    /// Get the version vector of the latest known version in OpLog.
    #[wasm_bindgen(js_name = "oplogVersion")]
    fn oplog_version(&self) -> JsVersionVector => VersionVector::wrap(self.doc.oplog_vv());
    /// Get the frontiers of the current document state.
    fn frontiers(&self) -> JsResult<JsIDs> => frontiers_to_ids(&self.doc.state_frontiers());
    /// Get the frontiers of the latest version in OpLog.
    #[wasm_bindgen(js_name = "oplogFrontiers")]
    fn oplog_frontiers(&self) -> JsResult<JsIDs> => frontiers_to_ids(&self.doc.oplog_frontiers());
    /// Compare the version of the OpLog with the specified frontiers.
    #[wasm_bindgen(js_name = "cmpWithFrontiers")]
    fn cmp_with_frontiers(&self, frontiers: Vec<JsID>) -> JsResult<i32> => Ok(ordering_to_i32(self.doc.cmp_with_frontiers(&ids_to_frontiers(frontiers)?)));
    /// Export remote updates still waiting for missing causal dependencies.
    #[wasm_bindgen(js_name = "exportPendingUpdates")]
    fn export_pending_updates(&self) -> JsResult<Option<Vec<u8>>> => self.doc.export_pending_updates().map_err(Into::into);
    /// @deprecated Use `importBatch` instead.
    #[wasm_bindgen(js_name = "importUpdateBatch")]
    fn import_update_batch(&self, data: JsBinaryArray) -> JsResult<JsImportStatus> => self.import_batch(data);
    /// Free the cached history index built for fast time-travel / checkout.
    #[wasm_bindgen(js_name = "freeHistoryCache")]
    fn free_history_cache(&self) => self.doc.free_history_cache();
    /// Free cached diff calculator state kept across checkouts and edits.
    #[wasm_bindgen(js_name = "freeDiffCalculator")]
    fn free_diff_calculator(&self) => self.doc.free_diff_calculator();
    /// Encode uncompacted changes into the KV change store and drop parsed ops from memory.
    #[wasm_bindgen(js_name = "compactChangeStore")]
    fn compact_change_store(&self) => self.doc.compact_change_store();
    /// Configure memory watermarks, cache caps, and hard quotas for this document.
    #[wasm_bindgen(js_name = "setMemoryBudget")]
    fn set_memory_budget(&self, budget: JsMemoryBudget) -> JsResult<()> => { self.doc.set_memory_budget(js_to_memory_budget(budget)?); Ok(()) };
    /// Get a snapshot of this document's current `MemoryBudget` configuration.
    #[wasm_bindgen(js_name = "getMemoryBudget")]
    fn get_memory_budget(&self) -> JsResult<JsMemoryBudget> => Ok(memory_budget_to_js(&self.doc.memory_budget())?.into());
    /// Get estimated RAM and spilled byte usage across this document's subsystems.
    #[wasm_bindgen(js_name = "memoryStats")]
    fn memory_stats(&self) -> JsResult<JsDocMemoryStats> => Ok(doc_memory_stats_to_js(&self.doc.memory_stats())?.into());
    /// Aggressively reclaim caches and demote cold container states, returning estimated freed bytes.
    #[wasm_bindgen(js_name = "reclaimMemory")]
    fn reclaim_memory(&self) -> f64 => {
        self.read_cache.clear();
        self.doc.reclaim_memory() as f64
    };
    /// Reclaim memory and throw `MemoryLimitExceededError` if usage still exceeds `maxDocBytes`.
    #[wasm_bindgen(js_name = "tryReclaimToBudget")]
    fn try_reclaim_to_budget(&self) -> JsResult<JsDocMemoryStats> => {
        self.read_cache.clear();
        Ok(doc_memory_stats_to_js(&self.doc.try_reclaim_to_budget()?)?.into())
    };
    /// Get the shallow json format of the document state.
    #[wasm_bindgen(js_name = "getShallowValue")]
    fn get_shallow_value(&self) -> JsResult<JsLoroRootShallowValue> => Ok(JsValue::from(self.doc.get_value()).into());
    /// Get the json format of the entire document state.
    #[wasm_bindgen(js_name = "toJSON")]
    fn to_json(&self) -> JsResult<JsValue> => to_json::to_json_js_value(&self.doc, None, &self.read_cache);
    /// Debug the size of the history
    #[wasm_bindgen(js_name = "debugHistory")]
    fn debug_history(&self) => {
        console_log!("{:#?}", self.doc.oplog().lock().diagnose_size());
    };
    /// Get the number of changes in the oplog.
    fn changeCount(&self) -> usize => self.doc.oplog().lock().len_changes();
    /// Get the number of ops in the oplog.
    fn opCount(&self) -> usize => self.doc.len_ops();
    /// Convert a version vector to frontiers
    #[wasm_bindgen(js_name = "vvToFrontiers")]
    fn vv_to_frontiers(&self, vv: &VersionVector) -> JsResult<JsIDs> => frontiers_to_ids(&self.doc.try_vv_to_frontiers(&vv.inner)?);
    /// Revert the document to the given frontiers.
    #[wasm_bindgen(js_name = "revertTo")]
    fn revert_to(&self, frontiers: Vec<JsID>) -> JsResult<()> => self.doc.revert_to(&ids_to_frontiers(frontiers)?).map_err(Into::into);
    /// Get the pending operations from the current transaction in JSON format
    fn getUncommittedOpsAsJson(&self) -> JsResult<Option<JsJsonSchema>> => self.doc.get_uncommitted_ops_as_json().map(loro_json_schema_to_js_json_schema).transpose();
    /// Delete the visible content of a root container and of every container nested
    /// in it with ordinary deletion ops, and hide the root in this document.
    ///
    /// Hiding is local: it is not synced or stored, so another document shows the root
    /// as empty unless it hides empty roots. State that later edits need stays: a text
    /// keeps its style anchors and the values of marks with `expand: "both"` (so such a
    /// root is still exported, empty, and text inserted there later takes the mark).
    /// History is not erased: a full snapshot keeps the original ops.
    ///
    /// Does nothing for a container that is not a root or that the document does not
    /// have. Other failures (such as a nested container of a type this version does
    /// not know) leave the document as it was and are not thrown; they only reach a
    /// `tracing` subscriber, if one is installed.
    fn deleteRootContainer(&self, cid: JsContainerID) -> JsResult<()> => { self.doc.delete_root_container(cid.to_owned().try_into()?); Ok(()) };
    /// Set whether to hide empty root containers.
    fn setHideEmptyRootContainers(&self, hide: bool) -> JsResult<()> => { self.doc.set_hide_empty_root_containers(hide); Ok(()) };
});

fn clear_empty_root_sub(slot: &Mutex<Option<RootEventSubState>>) {
    let removed = {
        let mut guard = slot.lock().unwrap();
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
}

impl LoroDoc {
    fn from_inner(doc: LoroDocInner) -> Self {
        #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
        doc.oplog().lock().set_history_writer(paged_snapshot::store);
        Self {
            doc,
            read_cache: Default::default(),
            root_event_sub: Arc::new(Mutex::new(None)),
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
        Self::from_inner(doc)
    }

    /// Override automatic caching for repeated large document reads.
    /// Each toJSON() result is still mutable and independent. Reclaiming
    /// memory drops the cache. Pass false to prevent caching on this handle.
    #[wasm_bindgen(js_name = "setJsonCacheEnabled")]
    pub fn set_json_cache_enabled(&self, enabled: bool) {
        self.read_cache.set_enabled(enabled)
    }

    /// Set how many lazily loaded container values handler reads may cache.
    #[wasm_bindgen(js_name = "setDecodedValueCacheLimit")]
    pub fn set_decoded_value_cache_limit(&self, limit: f64) -> JsResult<()> {
        let limit = validate_non_neg_int(
            limit,
            u32::MAX as f64,
            "Decoded value cache limit must be a finite integer between 0 and 4294967295",
        )? as usize;
        self.doc.set_decoded_value_cache_limit(limit);
        Ok(())
    }

    /// Set the rich text format configuration of the document.
    #[wasm_bindgen(js_name = "configTextStyle")]
    pub fn config_text_style(&self, styles: JsTextStyles) -> JsResult<()> {
        let mut style_config = StyleConfigMap::new();
        let keys = Reflect::own_keys(&styles)?;
        for i in 0..convert::js_array_len(&keys)? {
            let key = convert::js_array_get(&keys, i)?;
            let value = Reflect::get(&styles, &key)?;
            let key = key
                .as_string()
                .ok_or_else(|| JsError::new("Text style key must be a string"))?;
            if !value.is_object() {
                return Err("Text style config format error".into());
            }
            style_config.insert(key.into(), parse_style_config(&value)?);
        }

        self.doc.config_text_style(style_config);
        Ok(())
    }

    /// Configures the default text style for the document.
    #[wasm_bindgen(js_name = "configDefaultTextStyle")]
    pub fn config_default_text_style(&self, style: JsTextStyle) -> JsResult<()> {
        if style.is_undefined() {
            self.doc.config_default_text_style(None);
        } else {
            self.doc
                .config_default_text_style(Some(parse_style_config(&style.obj)?));
        }
        Ok(())
    }

    /// Create a loro document from the snapshot.
    #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
    #[wasm_bindgen(js_name = "fromSnapshot")]
    pub fn from_snapshot(snapshot: Vec<u8>) -> JsResult<LoroDoc> {
        let doc = LoroDocInner::from_snapshot_bytes(Bytes::from(snapshot))?;
        doc.start_auto_commit();
        Ok(Self::from_inner(doc))
    }

    /// Create a Loro document from the snapshot. In single-threaded WASM,
    /// compressed snapshots of 4 MiB or more use a private JS backing
    /// buffer. Small snapshots keep the contiguous WASM fast path.
    #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
    #[wasm_bindgen(js_name = "fromSnapshot")]
    pub fn from_snapshot(snapshot: &Uint8Array) -> JsResult<LoroDoc> {
        let doc = paged_snapshot::open_auto(snapshot)?;
        doc.start_auto_commit();
        Ok(Self::from_inner(doc))
    }

    /// Open a snapshot in a private, immutable JS byte buffer. Its index and
    /// decoded blocks live in WASM. By default the input is copied.
    /// Pass true only for a whole, transferable ArrayBuffer you own. This
    /// detaches all views of the buffer, even if decoding subsequently fails.
    /// Requires ArrayBuffer.prototype.transferToFixedLength for transfer.
    #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
    #[wasm_bindgen(js_name = "fromSnapshotPaged")]
    pub fn from_snapshot_paged(snapshot: &Uint8Array, transfer: Option<bool>) -> JsResult<LoroDoc> {
        let doc = paged_snapshot::open_paged(snapshot, transfer.unwrap_or(false))?;
        doc.start_auto_commit();
        Ok(Self::from_inner(doc))
    }

    /// Duplicate the document with a different PeerID.
    pub fn fork(&self) -> Self {
        Self::from_inner(self.doc.fork())
    }

    /// Creates a new LoroDoc at a specified version (Frontiers)
    #[wasm_bindgen(js_name = "forkAt")]
    pub fn fork_at(&self, frontiers: Vec<JsID>) -> JsResult<LoroDoc> {
        Ok(Self::from_inner(
            self.doc.fork_at(&ids_to_frontiers(frontiers)?)?,
        ))
    }

    /// Visit all the ancestors of the changes in causal order.
    #[wasm_bindgen(js_name = "travelChangeAncestors")]
    pub fn travel_change_ancestors(
        &self,
        ids: Vec<JsID>,
        f: JsTravelChangeFunction,
    ) -> JsResult<()> {
        let f: js_sys::Function = f
            .dyn_into::<js_sys::Function>()
            .map_err(|_| JsValue::from_str("Expected a function"))?;
        let observer = observer::Observer::new(f);
        let ids: Vec<_> = ids.into_iter().map(js_id_to_id).collect::<Result<_, _>>()?;
        self.doc
            .travel_change_ancestors(&ids, &mut |meta| {
                let Ok(res) = observer.call1(&loro_change_meta_to_js(&meta)) else {
                    return ControlFlow::Continue(());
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
    #[wasm_bindgen(js_name = "findIdSpansBetween")]
    pub fn find_id_spans_between(
        &self,
        from: Vec<JsID>,
        to: Vec<JsID>,
    ) -> JsResult<JsVersionVectorDiff> {
        fn id_span_vector_to_js(v: IdSpanVector) -> JsResult<JsValue> {
            let arr = Array::new();
            for (peer, span) in v.iter() {
                let item = js_obj!(
                    "peer" => peer.to_string(),
                    "counter" => span.start,
                    "length" => span.end - span.start,
                );
                arr.push(&item);
            }
            Ok(arr.into())
        }

        let from = ids_to_frontiers(from)?;
        let to = ids_to_frontiers(to)?;
        let diff = self.doc.try_find_id_spans_between(&from, &to)?;
        let obj = js_obj!(
            "retreat" => id_span_vector_to_js(diff.retreat)?,
            "forward" => id_span_vector_to_js(diff.forward)?,
        );
        Ok(JsValue::from(obj).into())
    }

    /// Commit the cumulative auto-committed transaction.
    pub fn commit(&self, options: Option<JsCommitOption>) -> JsResult<()> {
        let options = match options {
            Some(options) => js_commit_option_to_commit_options(options)?,
            None => CommitOptions::default(),
        };
        self.doc.commit_with(options);
        Ok(())
    }

    #[wasm_bindgen(js_name = "_pendingFlagBox", skip_typescript)]
    pub fn pending_flag_box() -> JsValue {
        get_pending_flag_box()
    }

    /// Commit the pending auto-commit transaction, enforcing `MemoryBudget.maxDocBytes`.
    #[wasm_bindgen(js_name = "tryCommit")]
    pub fn try_commit(&self, options: Option<JsCommitOption>) -> JsResult<()> {
        if let Some(options) = options {
            self.doc
                .try_commit_with(js_commit_option_to_commit_options(options)?)?;
        } else {
            self.doc.try_commit()?;
        }
        Ok(())
    }

    /// Check if the doc contains the target container.
    pub fn hasContainer(&self, container_id: JsContainerID) -> bool {
        let Ok(container_id) = ContainerID::try_from(container_id.to_owned()) else {
            return false;
        };
        self.doc.has_container(&container_id)
    }

    /// Get the container corresponding to the container id.
    #[wasm_bindgen(skip_typescript, js_name = "getContainerById")]
    pub fn get_container_by_id(&self, container_id: JsContainerID) -> JsResult<JsValue> {
        let container_id: ContainerID = container_id.to_owned().try_into()?;
        if !self.doc.has_container(&container_id) {
            return Ok(JsValue::UNDEFINED);
        }
        if matches!(container_id.container_type(), ContainerType::Unknown(_)) {
            return Err(JsValue::from_str(
                "You are attempting to get an unknown container",
            ));
        }
        match self.doc.get_handler(container_id) {
            Some(handler) => handler_to_js_value(handler, false),
            None => Ok(JsValue::UNDEFINED),
        }
    }

    /// Set the options of the next commit
    #[wasm_bindgen(js_name = "setNextCommitOptions")]
    pub fn set_next_commit_options(&self, options: JsCommitOption) -> JsResult<()> {
        self.doc
            .set_next_commit_options(js_commit_option_to_commit_options(options)?);
        Ok(())
    }

    /// Get the path from the root to the container
    #[wasm_bindgen(js_name = "getPathToContainer")]
    pub fn get_path_to_container(&self, id: JsContainerID) -> JsResult<Option<JsContainerPath>> {
        let id: ContainerID = id.to_owned().try_into()?;
        Ok(self
            .doc
            .get_path_to_container(&id)
            .map(|p| convert_container_path_to_js_value(&p)))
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

    /// Compare the ordering of two Frontiers.
    #[wasm_bindgen(js_name = "cmpFrontiers")]
    pub fn cmp_frontiers(&self, a: Vec<JsID>, b: Vec<JsID>) -> JsResult<JsPartialOrd> {
        let a = ids_to_frontiers(a)?;
        let b = ids_to_frontiers(b)?;
        let c = self
            .doc
            .cmp_frontiers(&a, &b)
            .map_err(|e| JsError::new(&e.to_string()))?;
        Ok(match c {
            Some(c) => JsValue::from(ordering_to_i32(c)).into(),
            None => JsValue::UNDEFINED.into(),
        })
    }

    /// Export the document based on the specified ExportMode.
    pub fn export(&self, mode: JsExportMode) -> JsResult<js_sys::Uint8Array> {
        let export_mode = js_to_export_mode(mode)
            .map_err(|e| JsValue::from_str(&format!("Invalid export mode. Error: {:?}", e)))?;
        let parts = match export_mode {
            ExportMode::Snapshot => self.doc.export_snapshot_parts(None)?,
            ExportMode::ShallowSnapshot(f) => self.doc.export_snapshot_parts(Some(&f))?,
            _ => {
                return Ok(js_sys::Uint8Array::from(
                    self.doc.export(export_mode)?.as_slice(),
                ))
            }
        };
        // Avoid a JS call and a subarray allocation for every header
        // and section when the entire envelope fits in one WASM page.
        if parts.encoded_len() <= 64 * 1024 {
            return Ok(js_sys::Uint8Array::from(parts.concat().as_slice()));
        }
        let u8s = js_sys::Uint8Array::new_with_length(
            u32::try_from(parts.encoded_len()).map_err(|_| JsError::new("Snapshot too large"))?,
        );
        parts.write_into(|offset, chunk| {
            u8s.subarray(offset as u32, (offset + chunk.len()) as u32)
                .copy_from(chunk)
        });
        Ok(u8s)
    }

    /// Export updates in the given range in JSON format.
    #[wasm_bindgen(js_name = "exportJsonUpdates", skip_typescript)]
    pub fn export_json_updates(
        &self,
        start_vv: JsValue,
        end_vv: JsValue,
        with_peer_compression: Option<bool>,
    ) -> JsResult<JsJsonSchema> {
        let start = if start_vv.is_null() || start_vv.is_undefined() {
            Rc::default()
        } else {
            VersionVector::resolve(&start_vv)?
        };
        let end = if end_vv.is_null() || end_vv.is_undefined() {
            Rc::new(self.doc.oplog_vv())
        } else {
            VersionVector::resolve(&end_vv)?
        };
        let json_schema = self.doc.try_export_json_updates(
            &start,
            &end,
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
        convert::json_changes_to_js(&json, false)
    }

    /// Import updates from the JSON format.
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
    pub fn import(&self, update_or_snapshot: JsUint8Array) -> JsResult<JsImportStatus> {
        let (view, len) = normalize_u8_view(&update_or_snapshot.into())?;
        let bytes = u8_view_to_bytes_checked(&self.doc, &view, len)?;
        let status = self.doc.import_bytes(bytes)?;
        Ok(import_status_to_js_value(status)?.into())
    }

    /// Import a batch of updates or snapshots.
    ///
    /// **The document may change even if this method throws.** If an update
    /// reuses an operation ID with different content (`UsedOpID`), Loro rejects
    /// that update, continues importing the others, then throws. Matching
    /// operations in overlapping updates are deduplicated.
    ///
    /// If any input's metadata cannot be decoded, no inputs are imported.
    /// If the batch fails final validation or cannot be applied to the
    /// document state, Loro rolls back the entire batch.
    ///
    /// Use `importBatchDetailed()` to find out which inputs succeeded or failed.
    #[wasm_bindgen(js_name = "importBatch")]
    pub fn import_batch(&self, data: JsBinaryArray) -> JsResult<JsImportStatus> {
        let (views, total_bytes) = normalize_js_binary_array(data)?;
        let status = if views.len() > 1 && total_bytes > STREAMING_BATCH_BYTES_THRESHOLD {
            let blobs =
                make_streaming_batch_loaders(&self.doc, views, |key| key.map_err(Into::into))?;
            self.doc.import_batch_with_loaders(blobs, false)?
        } else {
            let blobs = normalized_views_to_bytes_checked(&self.doc, &views)?;
            self.doc.import_batch_bytes(blobs)?
        };
        Ok(import_status_to_js_value(status)?.into())
    }

    /// Import a batch of updates or snapshots and report what happened to each of them.
    ///
    /// Like `importBatch()`, this can partially succeed. Check `blobs[i]` for the
    /// outcome of `data[i]` in input order. Individual errors are reported as
    /// `failed` instead of thrown. Unlike `importBatch()`, this method can still
    /// import other inputs when one input's metadata cannot be decoded.
    ///
    /// If the whole batch is rolled back, `rollbackError` explains why. Inputs
    /// that succeeded are marked `rolledBack` and individual failures stay `failed`.
    ///
    /// @example
    /// ```js
    /// const { blobs, rollbackError } = doc.importBatchDetailed(updates);
    /// if (rollbackError !== null) console.error(rollbackError);
    /// blobs.forEach((result, i) => {
    ///   if (result.type === "failed") console.error(i, result.error);
    /// });
    /// ```
    #[wasm_bindgen(js_name = "importBatchDetailed")]
    pub fn import_batch_detailed(&self, data: JsBinaryArray) -> JsResult<JsImportBatchDetail> {
        let (views, total_bytes) = normalize_js_binary_array(data)?;
        let detail = if views.is_empty() {
            self.doc.import_batch_detailed_bytes(Vec::new())?
        } else if views.len() > 1 && total_bytes > STREAMING_BATCH_BYTES_THRESHOLD {
            let blobs = make_streaming_batch_loaders(&self.doc, views, Ok)?;
            self.doc.import_batch_detailed_with_loaders(blobs, false)?
        } else {
            let blobs: Vec<_> = views
                .iter()
                .map(|(view, len)| u8_view_to_bytes_checked(&self.doc, view, *len))
                .collect();
            self.doc
                .import_batch_detailed_with_blob_results(blobs, false)?
        };
        Ok(import_batch_detail_to_js_value(detail)?.into())
    }

    /// Subscribe to the changes of the loro document.
    #[wasm_bindgen(skip_typescript)]
    pub fn subscribe(&self, f: js_sys::Function) -> JsValue {
        let observer = observer::Observer::new(f);
        let mut sub_state = self.root_event_sub.lock().unwrap();
        if sub_state.is_none() {
            let root_sub_set_weak = Arc::downgrade(&self.root_event_sub);
            let set = SubscriberSetWithQueue::new();
            let set_weak = set.downgrade();
            let rust_sub = self.doc.subscribe_root(Arc::new(move |e| {
                let Some(set) = set_weak.clone().upgrade() else {
                    return;
                };
                if set.inner().is_empty() {
                    if let Some(root_sub) = root_sub_set_weak.upgrade() {
                        clear_empty_root_sub(&root_sub);
                    }
                    return;
                }
                match diff_event_to_js_value(e, false) {
                    Ok(event) => set.emit(&(), SafeJsValue(event)),
                    Err(e) => console_error!("Failed to convert event: {:?}", e),
                }
                if set.inner().is_empty() {
                    if let Some(root_sub) = root_sub_set_weak.upgrade() {
                        clear_empty_root_sub(&root_sub);
                    }
                }
            }));
            *sub_state = Some(RootEventSubState {
                set,
                _rust_sub: rust_sub,
            });
        }

        let state_ref = sub_state.as_mut().unwrap();
        let sub = state_ref.set.subscribe(
            (),
            Box::new(move |e| {
                put_js_value_in_pending_queue(observer.clone(), e.0.clone());
                true
            }),
        );
        drop(sub_state);

        let root_sub_for_unsub = Arc::downgrade(&self.root_event_sub);
        subscription_to_js_function_callback_with_cleanup(sub, move || {
            if let Some(root_sub) = root_sub_for_unsub.upgrade() {
                clear_empty_root_sub(&root_sub);
            }
        })
    }

    /// Subscribe the updates from local edits
    #[wasm_bindgen(js_name = "subscribeLocalUpdates", skip_typescript)]
    pub fn subscribe_local_updates(&self, f: js_sys::Function) -> JsValue {
        let observer = observer::Observer::new(f);
        let sub = self.doc.subscribe_local_update(Box::new(move |e| {
            put_js_value_in_pending_queue(observer.clone(), copy_bytes_to_js(e.as_slice()));
            true
        }));

        subscription_to_js_function_callback(sub)
    }

    /// Get all of changes in the oplog.
    #[wasm_bindgen(js_name = "getAllChanges")]
    pub fn get_all_changes(&self) -> JsChanges {
        let oplog = self.doc.oplog().lock();
        let mut rows: FxHashMap<PeerID, js_sys::Array> = FxHashMap::default();
        oplog.change_store().visit_all_changes(&mut |c| {
            let row = rows.entry(c.peer()).or_default();
            row.push(&change_to_meta_js(c));
        });

        let ans = js_sys::Map::new();
        for (peer_id, row) in rows {
            ans.set(&peer_id_to_js(peer_id), &row);
        }

        JsValue::from(ans).into()
    }

    /// Get the change that contains the specific ID
    #[wasm_bindgen(js_name = "getChangeAt")]
    pub fn get_change_at(&self, id: JsID) -> JsResult<JsChange> {
        let id = js_id_to_id(id)?;
        let oplog = self.doc.oplog().lock();
        let change = oplog
            .try_get_change_at(id)?
            .ok_or_else(|| JsError::new(&format!("Change {:?} not found", id)))?;
        Ok(change_to_meta_js(&change).into())
    }

    /// Get the change of with specific peer_id and lamport <= given lamport
    #[wasm_bindgen(js_name = "getChangeAtLamport")]
    pub fn get_change_at_lamport(
        &self,
        peer_id: &str,
        lamport: u32,
    ) -> JsResult<JsChangeOrUndefined> {
        let oplog = self.doc.oplog().lock();
        let peer_id = peer_id
            .parse()
            .map_err(|_| JsValue::from_str(ID_CONVERT_ERROR))?;
        let Some(change) = oplog.try_get_change_with_lamport_lte(peer_id, lamport)? else {
            return Ok(JsValue::UNDEFINED.into());
        };
        Ok(change_to_meta_js(&change).into())
    }

    /// Get all ops of the change that contains the specific ID
    #[wasm_bindgen(js_name = "getOpsInChange")]
    pub fn get_ops_in_change(&self, id: JsID) -> JsResult<Vec<JsValue>> {
        let id = js_id_to_id(id)?;
        let oplog = self.doc.oplog().lock();
        let change = oplog
            .try_get_remote_change_at(id)?
            .ok_or_else(|| JsError::new(&format!("Change {:?} not found", id)))?;
        let ops = change
            .ops()
            .iter()
            .map(convert::remote_op_to_js)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ops)
    }

    /// Convert frontiers to a version vector
    #[wasm_bindgen(js_name = "frontiersToVV")]
    pub fn frontiers_to_vv(&self, frontiers: Vec<JsID>) -> JsResult<JsVersionVector> {
        let frontiers = ids_to_frontiers(frontiers)?;
        self.doc
            .try_frontiers_to_vv(&frontiers)?
            .map(VersionVector::wrap)
            .ok_or_else(|| JsError::new("Frontiers not found").into())
    }

    /// Get the value or container at the given path
    #[wasm_bindgen(js_name = "getByPath")]
    pub fn get_by_path(&self, path: &str) -> JsResult<JsValueOrContainerOrUndefined> {
        let v: JsValue = match self.doc.get_by_str_path(path) {
            Some(ValueOrHandler::Handler(h)) => handler_to_js_value(h, false)?,
            Some(ValueOrHandler::Value(v)) => v.into(),
            None => JsValue::UNDEFINED,
        };
        Ok(v.into())
    }

    /// Get the absolute position of the given Cursor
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
        if let Some(update) = ans.update {
            js_set(&obj, "update", &Cursor { pos: update }.into())?;
        }
        js_set(&obj, "offset", &JsValue::from(ans.current.pos))?;
        js_set(&obj, "side", &JsValue::from(ans.current.side.to_i32()))?;
        Ok(JsValue::from(obj).into())
    }

    /// Gets container IDs modified in the given ID range.
    pub fn getChangedContainersIn(&self, id: JsID, len: usize) -> JsResult<Vec<JsContainerID>> {
        let id = js_id_to_id(id)?;
        Ok(self
            .doc
            .try_get_changed_containers_in(id, len)?
            .into_iter()
            .map(|cid| JsValue::from(&cid).into())
            .collect())
    }

    /// Apply a batch of diff to the document
    #[wasm_bindgen(js_name = "applyDiff")]
    pub fn apply_diff(
        &self,
        diff: JsDiffBatch,
        options: Option<JsApplyDiffOptions>,
    ) -> JsResult<()> {
        let full_state = match options {
            Some(options) => {
                let full_state = crate::js_get_prop(&options, "fullState")?;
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
        let arr = convert::expect_js_array(&diff, "Expected an array")?;
        let len = convert::js_array_len(arr)?;
        let mut cid_to_events = FxHashMap::default();
        let mut order = Vec::with_capacity((len as usize).min(1024));
        for i in 0..len {
            let entry_val = convert::js_array_get(arr, i)?;
            let entry = convert::expect_js_array(&entry_val, "Expected diff tuple array")?;
            let cid: ContainerID = convert::js_array_get(entry, 0)?
                .as_string()
                .ok_or("Expected string key")?
                .as_str()
                .try_into()
                .map_err(|_| "Failed to convert key")?;
            let diff = js_diff_to_inner_diff(convert::js_array_get(entry, 1)?)?;
            order.push(cid.clone());
            cid_to_events.insert(cid, diff);
        }
        self.doc
            .apply_diff(DiffBatch::from_parts(cid_to_events, order, full_state))?;
        Ok(())
    }

    /// Calculate the differences between two frontiers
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
            if matches!(d, loro_internal::event::Diff::Unknown) {
                continue;
            }
            let entry = js_sys::Array::new();
            let v = resolved_diff_to_js(d, for_json.unwrap_or(true))?;
            entry.push(&id.to_string().into());
            entry.push(&v);
            arr.push(&entry.into());
        }
        Ok(JsValue::from(arr).into())
    }

    #[wasm_bindgen(js_name = "subscribeFirstCommitFromPeer", skip_typescript)]
    pub fn subscribe_first_commit_from_peer(&self, f: js_sys::Function) -> JsValue {
        let observer = observer::Observer::new(f);
        let sub = self
            .doc
            .subscribe_first_commit_from_peer(Box::new(move |e| {
                let obj = js_obj!(@unwrap "peer" => e.peer.to_string());
                put_js_value_in_pending_queue(observer.clone(), obj.into());
                true
            }));
        subscription_to_js_function_callback(sub)
    }

    /// Subscribe to the pre-commit event.
    #[wasm_bindgen(js_name = "subscribePreCommit", skip_typescript)]
    pub fn subscribe_pre_commit(&self, f: js_sys::Function) -> JsValue {
        let observer = observer::Observer::new(f);
        let sub = self.doc.subscribe_pre_commit(Box::new(move |e| {
            let obj = js_obj!(@unwrap
                "changeMeta" => loro_change_meta_to_js(&e.change_meta),
                "origin" => JsValue::from_str(&e.origin),
                "modifier" => ChangeModifier(e.modifier.clone()),
            );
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
}

enum PendingArgs {
    None,
    One(SafeJsValue),
    Three([SafeJsValue; 3]),
}

enum PendingCall {
    Js {
        observer: observer::Observer,
        args: PendingArgs,
    },
    Rust(Box<dyn FnOnce() + Send>),
}

struct PendingEvent {
    queue: VecDeque<PendingCall>,
    check_scheduled: bool,
}

mod pending_store {
    use super::{PendingCall, PendingEvent};
    use std::collections::VecDeque;

    #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
    mod sync_prim {
        use super::{PendingEvent, VecDeque};
        use std::cell::{Cell, RefCell};

        // SAFETY: `wasm32` without the `atomics` target feature is single-threaded.
        struct SingleThread<T>(T);
        unsafe impl<T> Sync for SingleThread<T> {}

        pub(super) struct Flag(SingleThread<Cell<bool>>);
        impl Flag {
            pub const fn new() -> Self {
                Self(SingleThread(Cell::new(false)))
            }
            #[inline(always)]
            pub fn load(&self) -> bool {
                self.0 .0.get()
            }
            #[inline(always)]
            pub fn set(&self, v: bool) {
                self.0 .0.set(v);
            }
            #[inline(always)]
            pub fn swap(&self, v: bool) -> bool {
                self.0 .0.replace(v)
            }
        }

        static PENDING: SingleThread<RefCell<PendingEvent>> =
            SingleThread(RefCell::new(PendingEvent {
                queue: VecDeque::new(),
                check_scheduled: false,
            }));

        #[inline]
        pub(super) fn with_pending<R>(f: impl FnOnce(&mut PendingEvent) -> R) -> R {
            f(&mut PENDING.0.borrow_mut())
        }
    }

    #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
    mod sync_prim {
        use super::{PendingEvent, VecDeque};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Mutex,
        };

        pub(super) struct Flag(AtomicBool);
        impl Flag {
            pub const fn new() -> Self {
                Self(AtomicBool::new(false))
            }
            #[inline(always)]
            pub fn load(&self) -> bool {
                self.0.load(Ordering::Acquire)
            }
            #[inline(always)]
            pub fn set(&self, v: bool) {
                self.0.store(v, Ordering::Release);
            }
            #[inline(always)]
            pub fn swap(&self, v: bool) -> bool {
                self.0.swap(v, Ordering::AcqRel)
            }
        }

        static PENDING: Mutex<PendingEvent> = Mutex::new(PendingEvent {
            queue: VecDeque::new(),
            check_scheduled: false,
        });

        #[inline]
        pub(super) fn with_pending<R>(f: impl FnOnce(&mut PendingEvent) -> R) -> R {
            f(&mut PENDING.lock().unwrap())
        }
    }

    static HAS_PENDING_EVENTS: sync_prim::Flag = sync_prim::Flag::new();
    static IS_CALLING: sync_prim::Flag = sync_prim::Flag::new();

    #[inline]
    pub(super) fn push(call: PendingCall) -> (bool, bool) {
        sync_prim::with_pending(|pending| {
            pending.queue.push_back(call);
            let was_active = HAS_PENDING_EVENTS.swap(true);
            let was_scheduled = std::mem::replace(&mut pending.check_scheduled, true);
            (was_scheduled, was_active)
        })
    }

    #[inline]
    pub(super) fn clear_scheduled_and_check_missed() -> bool {
        sync_prim::with_pending(|pending| {
            pending.check_scheduled = false;
            !pending.queue.is_empty()
        })
    }

    #[inline]
    pub(super) fn try_enter_drain() -> bool {
        HAS_PENDING_EVENTS.load() && !IS_CALLING.swap(true)
    }

    #[inline]
    pub(super) fn abort_drain() {
        IS_CALLING.set(false);
    }

    #[inline]
    pub(super) fn pop_or_finish_drain() -> Option<PendingCall> {
        sync_prim::with_pending(|pending| match pending.queue.pop_front() {
            Some(call) => Some(call),
            None => {
                HAS_PENDING_EVENTS.set(false);
                IS_CALLING.set(false);
                None
            }
        })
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

fn push_pending_call(call: PendingCall) {
    let (was_scheduled, was_active) = pending_store::push(call);
    if !was_scheduled {
        schedule_pending_event_check();
    } else if !was_active {
        set_pending_flag(true);
    }
}

fn enqueue_pending_call(observer: observer::Observer, args: PendingArgs) {
    push_pending_call(PendingCall::Js { observer, args });
}

fn enqueue_pending_rust(f: impl FnOnce() + Send + 'static) {
    push_pending_call(PendingCall::Rust(Box::new(f)));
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

    struct DrainGuard;
    impl Drop for DrainGuard {
        fn drop(&mut self) {
            pending_store::abort_drain();
        }
    }
    let _guard = DrainGuard;

    while let Some(call) = pending_store::pop_or_finish_drain() {
        match call {
            PendingCall::Js { observer, args } => {
                let result = match args {
                    PendingArgs::None => observer.call0(),
                    PendingArgs::One(arg) => observer.call1(&arg.0),
                    PendingArgs::Three([a, b, c]) => observer.call3(&a.0, &b.0, &c.0),
                };
                if let Err(error) = result {
                    throw_error_after_micro_task(error);
                }
            }
            PendingCall::Rust(f) => f(),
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
        let removed = self.root_event_sub.lock().unwrap().take();
        drop(removed);
    }
}

fn js_commit_option_to_commit_options(options: JsCommitOption) -> JsResult<CommitOptions> {
    if !options.is_object() {
        return Err(JsValue::from_str("Commit options must be an object"));
    }
    let origin: Option<String> = crate::js_get_prop(&options, "origin")
        .ok()
        .and_then(|x| x.as_string());
    let timestamp: Option<f64> = crate::js_get_prop(&options, "timestamp")
        .ok()
        .and_then(|x| x.as_f64());
    let message: Option<String> = crate::js_get_prop(&options, "message")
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
    let origin: &str = &event.event_meta.origin;
    let obj = js_obj!(
        "by" => event.event_meta.by.to_string(),
        "origin" => origin,
    );
    if let Some(t) = event.current_target.as_ref() {
        js_set(&obj, "currentTarget", &t.to_string().into())?;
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

    js_set(&obj, "events", &events.into())?;
    js_set(
        &obj,
        "from",
        &frontiers_to_ids(&event.event_meta.from)?.into(),
    )?;
    js_set(&obj, "to", &frontiers_to_ids(&event.event_meta.to)?.into())?;
    Ok(obj.into())
}

fn container_diff_to_js_value(
    event: &loro_internal::ContainerDiff,
    for_json: bool,
) -> JsResult<JsValue> {
    let obj = js_obj!(
        "target" => event.id.to_string(),
        "diff" => resolved_diff_to_js(&event.diff, for_json)?,
        "path" => convert_container_path_to_js_value(&event.path),
    );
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

pub(crate) fn container_id_to_js<H: HandlerTrait>(handler: &H) -> JsContainerID {
    let value: JsValue = (&handler.id()).into();
    value.into()
}

pub(crate) fn subscribe_container<H: HandlerTrait>(
    handler: &H,
    f: js_sys::Function,
) -> JsResult<JsValue> {
    let observer = observer::Observer::new(f);
    let doc = handler
        .doc()
        .ok_or_else(|| JsError::new("Document is not attached"))?;
    let sub = doc.subscribe(
        &handler.id(),
        Arc::new(move |e| {
            put_event_in_pending_queue(observer.clone(), e);
        }),
    );
    Ok(subscription_to_js_function_callback(sub))
}

pub(crate) fn parent_container<H: HandlerTrait>(handler: &H) -> JsResult<JsContainerOrUndefined> {
    if let Some(p) = HandlerTrait::parent(handler) {
        Ok(handler_to_js_value(p, false)?.into())
    } else {
        Ok(JsContainerOrUndefined::from(JsValue::UNDEFINED))
    }
}

pub(crate) fn get_attached_container<W, H, T>(wrapper: &W, handler: &H) -> JsResult<T>
where
    W: Clone + Into<JsValue>,
    H: HandlerTrait,
    T: From<JsValue>,
{
    if handler.is_attached() {
        let value: JsValue = wrapper.clone().into();
        return Ok(value.into());
    }
    match handler.get_attached() {
        Some(h) => Ok(handler_to_js_value(h.to_handler(), false)?.into()),
        None => Ok(JsValue::UNDEFINED.into()),
    }
}

fn js_loro_value_to_inner(value: JsLoroValue) -> JsResult<LoroValue> {
    let js_value: JsValue = value.into();
    js_value_to_loro_value(&js_value)
}

fn value_or_handler_opt_to_js(
    v: Option<ValueOrHandler>,
) -> JsResult<JsValueOrContainerOrUndefined> {
    Ok(match v {
        Some(ValueOrHandler::Value(v)) => JsValue::from(v),
        Some(ValueOrHandler::Handler(h)) => handler_to_js_value(h, false)?,
        None => JsValue::UNDEFINED,
    }
    .into())
}

fn js_insert_container(
    child: JsContainer,
    insert: impl FnOnce(Handler) -> LoroResult<Handler>,
) -> JsResult<JsContainer> {
    let child = js_to_container(child)?;
    let c = insert(child.to_handler())?;
    Ok(handler_to_js_value(c, false)?.into())
}

fn list_to_array(
    len: usize,
    for_each: impl FnOnce(&mut dyn FnMut(ValueOrHandler)),
) -> JsResult<Vec<JsValueOrContainer>> {
    let mut arr: Vec<JsValueOrContainer> = Vec::with_capacity(len);
    let mut err = None;
    for_each(&mut |x| {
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

fn list_pop_to_js(v: Option<LoroValue>) -> Option<JsLoroValue> {
    v.map(|v| {
        let v: JsValue = v.into();
        v.into()
    })
}

fn clamp_range(start: isize, end: isize) -> (usize, usize) {
    (start.max(0) as usize, end.max(0) as usize)
}

fn parse_update_options(options: JsValue) -> JsResult<UpdateOptions> {
    if options.is_null() || options.is_undefined() {
        return Ok(UpdateOptions {
            timeout_ms: None,
            use_refined_diff: true,
        });
    }
    let Some(opts) = js_sys::Object::try_from(&options) else {
        return Err(JsError::new("Invalid options").into());
    };
    Ok(UpdateOptions {
        timeout_ms: crate::js_get_prop(opts, "timeoutMs")
            .ok()
            .and_then(|v| v.as_f64()),
        use_refined_diff: crate::js_get_prop(opts, "useRefinedDiff")
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
    })
}

fn parse_pos_type(s: &str) -> Option<PosType> {
    match s {
        "unicode" => Some(PosType::Unicode),
        "utf16" => Some(PosType::Utf16),
        "utf8" => Some(PosType::Bytes),
        _ => None,
    }
}

/// The handler of a text container. It supports rich text CRDT.
///
/// Learn more at https://loro.dev/docs/tutorial/text
#[derive(Clone)]
#[wasm_bindgen]
pub struct LoroText {
    handler: TextHandler,
}

pub(crate) struct MarkRange {
    pub(crate) start: usize,
    pub(crate) end: usize,
}

impl_wasm_container_common!(
    LoroText,
    handler = TextHandler,
    kind = "Text" => JsTextStr,
    attached = JsLoroTextOrUndefined,
    subscribe = skip_ts,
    non_counter,
    cursor,
);

delegate_wasm!(LoroText {
    /// Update the current text to the target text.
    #[wasm_bindgen(skip_typescript)]
    fn update(&self, text: JsStrArg, options: JsValue) -> JsResult<()> =>
        self.handler.update(&js_str_to_string_checked(text)?, parse_update_options(options)?).map_err(update_error_to_js);

    /// Update the current text to the target text, the difference is calculated line by line.
    #[wasm_bindgen(js_name = "updateByLine", skip_typescript)]
    fn update_by_line(&self, text: JsStrArg, options: JsValue) -> JsResult<()> =>
        self.handler.update_by_line(&js_str_to_string_checked(text)?, parse_update_options(options)?).map_err(update_error_to_js);

    /// Insert the string at the given index (utf-16 index).
    fn insert(&self, index: usize, content: JsStrArg) -> JsResult<()> => {
        with_js_str_checked(content, |content| self.handler.insert(index, content, PosType::Utf16))??;
        Ok(())
    };

    /// Get a string slice (utf-16 index).
    fn slice(&mut self, start_index: usize, end_index: usize) -> JsResult<String> =>
        self.handler.slice(start_index, end_index, PosType::Utf16).map_err(Into::into);

    /// Get the character at the given position (utf-16 index).
    #[wasm_bindgen(js_name = "charAt")]
    fn char_at(&mut self, pos: usize) -> JsResult<char> =>
        self.handler.char_at(pos, PosType::Utf16).map_err(Into::into);

    /// Delete and return the string at the given range and insert a string at the same position (utf-16 index).
    fn splice(&mut self, pos: usize, len: usize, s: JsStrArg) -> JsResult<String> =>
        with_js_str_checked(s, |s| self.handler.splice(pos, len, s, PosType::Utf16))?.map_err(Into::into);

    /// Insert some string at utf-8 index.
    #[wasm_bindgen(js_name = "insertUtf8")]
    fn insert_utf8(&mut self, index: usize, content: JsStrArg) -> JsResult<()> => {
        with_js_str_checked(content, |content| self.handler.insert_utf8(index, content))??;
        Ok(())
    };

    /// Delete elements from index to index + len (utf-16 index).
    fn delete(&self, index: usize, len: usize) -> JsResult<()> =>
        self.handler.delete(index, len, PosType::Utf16).map_err(Into::into);

    /// Delete elements from index to utf-8 index + len
    #[wasm_bindgen(js_name = "deleteUtf8")]
    fn delete_utf8(&mut self, index: usize, len: usize) -> JsResult<()> =>
        self.handler.delete_utf8(index, len).map_err(Into::into);

    #[wasm_bindgen(js_name = "_markRange", skip_typescript)]
    fn mark_range(&self, start: usize, end: usize, key: &str, value: JsValue) -> JsResult<()> =>
        self.handler.mark(start, end, key, js_value_to_loro_value(&value)?, PosType::Utf16).map_err(JsValue::from);

    #[wasm_bindgen(js_name = "_unmarkRange", skip_typescript)]
    fn unmark_range(&self, start: usize, end: usize, key: &str) -> Result<(), JsValue> =>
        self.handler.unmark(start, end, key, PosType::Utf16).map_err(Into::into);

    /// Convert the text to a string
    #[allow(clippy::inherent_to_string)]
    #[wasm_bindgen(js_name = "toString")]
    fn to_string(&self) -> String =>
        self.handler.to_string();

    /// Get the text in [Delta](https://quilljs.com/docs/delta/) format.
    #[wasm_bindgen(js_name = "toDelta")]
    fn to_delta(&mut self) -> JsResult<JsStringDelta> =>
        Ok(convert::text_delta_to_js_value(self.handler.get_delta())?.into());

    /// Get the rich text delta in the given range (utf-16 index).
    #[wasm_bindgen(js_name = "sliceDelta")]
    fn slice_delta(&mut self, start: usize, end: usize) -> JsResult<JsStringDelta> =>
        self.slice_delta_with_pos(start, end, PosType::Utf16);

    /// Get the rich text delta in the given range (utf-8 index).
    #[wasm_bindgen(js_name = "sliceDeltaUtf8")]
    fn slice_delta_utf8(&mut self, start: usize, end: usize) -> JsResult<JsStringDelta> =>
        self.slice_delta_with_pos(start, end, PosType::Bytes);

    /// Get the length of text (utf-16 length).
    #[wasm_bindgen(js_name = "length", getter)]
    fn length(&self) -> usize => self.handler.len_utf16();

    /// Push a string to the end of the text.
    // Like insert, push can be called through the same handle from an iter callback.
    fn push(&self, s: &str) -> JsResult<()> => self.handler.push_str(s).map_err(Into::into);

    /// Get the editor of the text at the given position.
    fn getEditorOf(&self, pos: usize) -> Option<JsStrPeerID> =>
        self.handler.get_cursor(pos, Side::Middle).and_then(|x| x.id.map(|id| peer_id_to_js(id.peer)));

    /// Get the shallow value of the text. This equals to `text.toString()`.
    #[wasm_bindgen(js_name = "getShallowValue")]
    fn get_shallow_value(&self) -> String => self.to_string();

    /// Get the JSON representation of the text.
    #[wasm_bindgen(js_name = "toJSON")]
    fn to_json(&self) -> JsValue => self.handler.get_value().into();
});

#[wasm_bindgen]
impl LoroText {
    /// Iterate each text span(internal storage unit)
    pub fn iter(&self, callback: JsTextIterCallback) -> JsResult<()> {
        let callback: JsValue = callback.into();
        let callback: js_sys::Function = callback
            .dyn_into()
            .map_err(|_| JsError::new("Invalid callback"))?;
        let context = JsValue::NULL;
        self.handler.iter(|c| {
            callback
                .call1(&context, &JsValue::from(c))
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(true)
        });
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

    /// Convert a position between coordinate systems.
    #[wasm_bindgen(js_name = "convertPos")]
    pub fn convert_pos(&self, index: usize, from: String, to: String) -> JsValue {
        let (Some(from), Some(to)) = (parse_pos_type(&from), parse_pos_type(&to)) else {
            return JsValue::undefined();
        };
        match self.handler.convert_pos(index, from, to) {
            Some(v) => JsValue::from_f64(v as f64),
            None => JsValue::undefined(),
        }
    }

    /// Mark a range of text with a key and a value (utf-16 index).
    pub fn mark(&self, range: JsRange, key: &str, value: JsValue) -> JsResult<()> {
        let range = convert::js_to_mark_range(range.into())?;
        self.mark_range(range.start, range.end, key, value)
    }

    /// Unmark a range of text with a key and a value (utf-16 index).
    pub fn unmark(&self, range: JsRange, key: &str) -> Result<(), JsValue> {
        let range = convert::js_to_mark_range(range.into())?;
        self.unmark_range(range.start, range.end, key)
    }

    fn slice_delta_with_pos(
        &self,
        start: usize,
        end: usize,
        pos_type: PosType,
    ) -> JsResult<JsStringDelta> {
        let delta = self
            .handler
            .slice_delta(start, end, pos_type)
            .map_err(|e| JsError::new(&e.to_string()))?;
        Ok(convert::text_delta_to_js_value(delta)?.into())
    }

    /// Change the state of this text by delta.
    #[wasm_bindgen(js_name = "applyDelta")]
    pub fn apply_delta(&self, delta: JsDelta) -> JsResult<()> {
        let delta = convert::js_to_text_delta(delta.into())?;
        self.handler.apply_delta(&delta)?;
        Ok(())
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
    read_cache: to_json::ReadCache,
}

impl_wasm_container_common!(
    LoroMap,
    handler = MapHandler,
    read_cache,
    kind = "Map" => JsMapStr,
    attached = JsLoroMapOrUndefined,
    subscribe = skip_ts,
    non_counter,
    rich = JsLoroMapValue,
);

impl_ensure_mergeable! {
    /// Ensure a mergeable Counter exists under the given key and return it.
    #[wasm_bindgen(js_name = "ensureMergeableCounter")]
    ensure_mergeable_counter => LoroCounter;
    /// Ensure a mergeable Map exists under the given key and return it.
    #[wasm_bindgen(js_name = "ensureMergeableMap")]
    ensure_mergeable_map => LoroMap;
    /// Ensure a mergeable List exists under the given key and return it.
    #[wasm_bindgen(js_name = "ensureMergeableList")]
    ensure_mergeable_list => LoroList;
    /// Ensure a mergeable MovableList exists under the given key and return it.
    #[wasm_bindgen(js_name = "ensureMergeableMovableList")]
    ensure_mergeable_movable_list => LoroMovableList;
    /// Ensure a mergeable Text exists under the given key and return it.
    #[wasm_bindgen(js_name = "ensureMergeableText")]
    ensure_mergeable_text => LoroText;
    /// Ensure a mergeable Tree exists under the given key and return it.
    #[wasm_bindgen(js_name = "ensureMergeableTree")]
    ensure_mergeable_tree => LoroTree;
}

delegate_wasm!(LoroMap {
    /// Set the key with the value.
    #[wasm_bindgen(js_name = "set", skip_typescript)]
    fn insert(&mut self, key: &str, value: JsLoroValue) -> JsResult<()> =>
        self.handler.insert(key, js_loro_value_to_inner(value)?).map_err(Into::into);

    /// Remove the key from the map.
    fn delete(&mut self, key: &str) -> JsResult<()> =>
        self.handler.delete(key).map_err(Into::into);

    /// Get the value of the key.
    #[wasm_bindgen(skip_typescript)]
    fn get(&self, key: &str) -> JsResult<JsValueOrContainerOrUndefined> =>
        value_or_handler_opt_to_js(self.handler.get_(key));

    /// Get or create a regular child container at the given key.
    #[wasm_bindgen(js_name = "getOrCreateContainer", skip_typescript)]
    #[allow(deprecated)]
    fn get_or_create_container(&self, key: &str, child: JsContainer) -> JsResult<JsContainer> =>
        js_insert_container(child, |h| self.handler.get_or_create_container(key, h));

    /// Set the key with a regular child container.
    #[wasm_bindgen(js_name = "setContainer", skip_typescript)]
    fn insert_container(&mut self, key: &str, child: JsContainer) -> JsResult<JsContainer> =>
        js_insert_container(child, |h| self.handler.insert_container(key, h));

    /// Get the size of the map.
    #[wasm_bindgen(js_name = "size", getter)]
    fn size(&self) -> usize => self.handler.len();

    /// Delete all key-value pairs in the map.
    fn clear(&self) -> JsResult<()> => self.handler.clear().map_err(Into::into);

    /// Get the peer id of the last editor on the given entry
    fn getLastEditor(&self, key: &str) -> Option<JsStrPeerID> =>
        self.handler.get_last_editor(key).map(peer_id_to_js);

    /// Get the winning write, including a retained deletion. Its peer and
    /// Lamport timestamp can be passed to `doc.getChangeAtLamport`.
    fn getLastEditId(&self, key: &str) -> JsResult<Option<JsMapEditId>> =>
        self.handler.get_last_edit_id(key).map(|id| idlp_to_js(&id).map(JsMapEditId::from)).transpose();
});

impl LoroMap {
    fn collect_values<T>(&self, mut map_fn: impl FnMut(&str, JsValue) -> T) -> JsResult<Vec<T>> {
        let mut ans = Vec::with_capacity(self.handler.len());
        let mut err = None;
        self.handler.for_each(|k, v| {
            if err.is_some() {
                return;
            }
            match loro_value_to_js_value_or_container(v, false) {
                Ok(v) => ans.push(map_fn(k, v)),
                Err(e) => err = Some(e),
            }
        });
        if let Some(err) = err {
            return Err(err);
        }
        Ok(ans)
    }
}

#[wasm_bindgen]
impl LoroMap {
    /// Get the keys of the map.
    pub fn keys(&self) -> Vec<JsValue> {
        let mut ans = Vec::with_capacity(self.handler.len());
        self.handler.for_each(|k, _| ans.push(JsValue::from_str(k)));
        ans
    }

    /// Get the values of the map.
    pub fn values(&self) -> JsResult<Vec<JsValue>> {
        self.collect_values(|_, v| v)
    }

    /// Get the entries of the map.
    pub fn entries(&self) -> JsResult<Vec<MapEntry>> {
        self.collect_values(|k, v| {
            let array = Array::new();
            array.push(&JsValue::from_str(k));
            array.push(&v);
            JsValue::from(array).into()
        })
    }
}

macro_rules! impl_wasm_list_common {
    ($ty:ident) => {
        #[wasm_bindgen]
        impl $ty {
            /// Insert a value at index.
            #[wasm_bindgen(skip_typescript)]
            pub fn insert(&mut self, index: usize, value: JsLoroValue) -> JsResult<()> {
                self.handler.insert(index, js_loro_value_to_inner(value)?)?;
                Ok(())
            }

            /// Delete elements from index to index + len.
            pub fn delete(&mut self, index: usize, len: usize) -> JsResult<()> {
                self.handler.delete(index, len)?;
                Ok(())
            }

            /// Get the value at the index. If the value is a container, the corresponding handler will be returned.
            #[wasm_bindgen(skip_typescript)]
            pub fn get(&self, index: usize) -> JsResult<JsValueOrContainerOrUndefined> {
                value_or_handler_opt_to_js(self.handler.get_(index))
            }

            /// Get elements of the list. If the value is a child container, the corresponding
            /// `Container` will be returned.
            #[wasm_bindgen(js_name = "toArray", skip_typescript)]
            pub fn to_array(&mut self) -> JsResult<Vec<JsValueOrContainer>> {
                list_to_array(self.length(), |f| self.handler.for_each(f))
            }

            /// Get the deep value of the elements in the range `[start, end)`, with
            /// container ids.
            #[wasm_bindgen(js_name = "getRangeDeepValueWithID", skip_typescript)]
            pub fn get_range_deep_value_with_id(
                &self,
                start: isize,
                end: isize,
            ) -> JsResult<JsValue> {
                let (start, end) = clamp_range(start, end);
                Ok(self
                    .handler
                    .get_slice_deep_value_with_id(start, end)?
                    .into())
            }

            /// Get the deep value of the elements in the range `[start, end)`.
            #[wasm_bindgen(js_name = "getRangeValue", skip_typescript)]
            pub fn get_range_value(&self, start: isize, end: isize) -> JsResult<JsValue> {
                let (start, end) = clamp_range(start, end);
                Ok(self.handler.get_slice_deep_value(start, end)?.into())
            }

            /// Insert a container at the index.
            #[wasm_bindgen(js_name = "insertContainer", skip_typescript)]
            pub fn insert_container(
                &mut self,
                index: usize,
                child: JsContainer,
            ) -> JsResult<JsContainer> {
                js_insert_container(child, |h| self.handler.insert_container(index, h))
            }

            /// Push a container to the end of the list.
            #[wasm_bindgen(js_name = "pushContainer", skip_typescript)]
            pub fn push_container(&mut self, child: JsContainer) -> JsResult<JsContainer> {
                self.insert_container(self.length(), child)
            }

            /// Get the length of list.
            #[wasm_bindgen(js_name = "length", getter)]
            pub fn length(&self) -> usize {
                self.handler.len()
            }

            /// Push a value to the end of the list.
            #[wasm_bindgen(skip_typescript)]
            pub fn push(&self, value: JsLoroValue) -> JsResult<()> {
                self.handler.push(js_loro_value_to_inner(value)?)?;
                Ok(())
            }

            /// Pop a value from the end of the list.
            pub fn pop(&self) -> JsResult<Option<JsLoroValue>> {
                Ok(list_pop_to_js(self.handler.pop()?))
            }

            /// Delete all elements in the list.
            pub fn clear(&self) -> JsResult<()> {
                self.handler.clear()?;
                Ok(())
            }
        }
    };
}

/// The handler of a list container.
///
/// Learn more at https://loro.dev/docs/tutorial/list
#[derive(Clone)]
#[wasm_bindgen]
pub struct LoroList {
    handler: ListHandler,
    read_cache: to_json::ReadCache,
}

impl_wasm_container_common!(
    LoroList,
    handler = ListHandler,
    read_cache,
    kind = "List" => JsListStr,
    attached = JsLoroListOrUndefined,
    subscribe = skip_ts,
    non_counter,
    rich = JsLoroListValue,
    cursor,
);

impl_wasm_list_common!(LoroList);

delegate_wasm!(LoroList {
    fn getIdAt(&self, pos: usize) -> JsResult<Option<JsID>> =>
        self.handler.get_id_at(pos).map(|x| id_to_js(&x).map(JsID::from)).transpose();
});

/// The handler of a list container.
///
/// Learn more at https://loro.dev/docs/tutorial/list
#[derive(Clone)]
#[wasm_bindgen]
pub struct LoroMovableList {
    handler: MovableListHandler,
    read_cache: to_json::ReadCache,
}

impl_wasm_container_common!(
    LoroMovableList,
    handler = MovableListHandler,
    read_cache,
    kind = "MovableList" => JsMovableListStr,
    attached = JsLoroListOrUndefined,
    subscribe = skip_ts,
    non_counter,
    rich = JsLoroListValue,
    cursor,
);

impl_wasm_list_common!(LoroMovableList);

delegate_wasm!(LoroMovableList {
    /// Move the element from `from` to `to`.
    #[wasm_bindgen(js_name = "move")]
    fn mov(&self, from: usize, to: usize) -> JsResult<()> =>
        self.handler.mov(from, to).map_err(Into::into);

    /// Set the value at the given position.
    #[wasm_bindgen(skip_typescript)]
    fn set(&self, pos: usize, value: JsLoroValue) -> JsResult<()> =>
        self.handler.set(pos, js_loro_value_to_inner(value)?).map_err(Into::into);

    /// Set the container at the given position.
    #[wasm_bindgen(skip_typescript)]
    fn setContainer(&self, pos: usize, child: JsContainer) -> JsResult<JsContainer> =>
        js_insert_container(child, |h| self.handler.set_container(pos, h));

    /// Get the creator of the list item at the given position.
    fn getCreatorAt(&self, pos: usize) -> Option<JsStrPeerID> =>
        self.handler.get_creator_at(pos).map(peer_id_to_js);

    /// Get the last mover of the list item at the given position.
    fn getLastMoverAt(&self, pos: usize) -> Option<JsStrPeerID> =>
        self.handler.get_last_mover_at(pos).map(peer_id_to_js);

    /// Get the last editor of the list item at the given position.
    fn getLastEditorAt(&self, pos: usize) -> Option<JsStrPeerID> =>
        self.handler.get_last_editor_at(pos).map(peer_id_to_js);

    /// Id of the element visible at `pos`.
    fn getElemIdAt(&self, pos: usize) -> JsResult<Option<JsIdLp>> =>
        self.handler.get_elem_id_at(pos).map(|id| idlp_to_js(&id).map(JsIdLp::from)).transpose();

    /// User index of the visible element `id`, or `undefined` when this state does not contain it.
    fn getIndexOfElemId(&self, id: JsIdLp) -> JsResult<Option<usize>> =>
        Ok(self.handler.get_index_of_elem_id(js_to_idlp(id)?));
});

#[wasm_bindgen]
impl LoroMovableList {
    /// Element ids of the values visible in the current state, in user order.
    pub fn getElemIds(&self) -> JsResult<JsIdLps> {
        let arr = Array::new();
        for id in self.handler.get_elem_ids() {
            arr.push(&idlp_to_js(&id)?);
        }
        Ok(JsValue::from(arr).into())
    }
}

/// The handler of a tree(forest) container.
///
/// Learn more at https://loro.dev/docs/tutorial/tree
#[derive(Clone)]
#[wasm_bindgen]
pub struct LoroTree {
    handler: TreeHandler,
    read_cache: to_json::ReadCache,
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

fn create_tree_node(
    tree: &TreeHandler,
    parent: TreeParentId,
    index: Option<usize>,
) -> JsResult<LoroTreeNode> {
    let id = match index {
        Some(index) => tree.create_at(parent, index)?,
        None => tree.create(parent)?,
    };
    Ok(LoroTreeNode::from_tree(id, tree.clone()))
}

fn move_tree_node(
    tree: &TreeHandler,
    target: TreeID,
    parent: TreeParentId,
    index: Option<usize>,
) -> JsResult<()> {
    match index {
        Some(index) => tree.move_to(target, parent, index)?,
        None => tree.mov(target, parent)?,
    }
    Ok(())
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

impl LoroTreeNode {
    fn from_tree(id: TreeID, tree: TreeHandler) -> Self {
        Self { id, tree }
    }
}

delegate_wasm!(LoroTreeNode {
    /// The TreeID of the node.
    #[wasm_bindgen(getter, js_name = "id")]
    fn id(&self) -> JsTreeID => JsValue::from(self.id).into();

    /// Move the tree node to be after the target node.
    #[wasm_bindgen(js_name = "moveAfter")]
    fn mov_after(&self, target: &LoroTreeNode) -> JsResult<()> =>
        self.tree.mov_after(self.id, target.id).map_err(Into::into);

    /// Move the tree node to be before the target node.
    #[wasm_bindgen(js_name = "moveBefore")]
    fn mov_before(&self, target: &LoroTreeNode) -> JsResult<()> =>
        self.tree.mov_before(self.id, target.id).map_err(Into::into);

    /// Get the index of the node in the parent's children.
    fn index(&self) -> JsResult<Option<usize>> => Ok(self.tree.get_index_by_tree_id(&self.id));

    /// Get the associated metadata map container of a tree node.
    #[wasm_bindgen(getter, skip_typescript)]
    fn data(&self) -> JsResult<LoroMap> => Ok(LoroMap::from_handler(self.tree.get_meta(self.id)?));

    /// Check if the node is deleted.
    #[wasm_bindgen(js_name = "isDeleted")]
    fn is_deleted(&self) -> JsResult<bool> => self.tree.is_node_deleted(&self.id).map_err(Into::into);

    /// Get the last mover of this node.
    fn getLastMoveId(&self) -> JsResult<Option<JsID>> =>
        self.tree.get_last_move_id(&self.id).map(|x| id_to_js(&x).map(JsID::from)).transpose();

    /// Get the creation id of this node.
    fn creationId(&self) -> JsResult<JsID> => id_to_js(&self.id.id()).map(JsID::from);

    /// Get the creator of this node.
    fn creator(&self) -> JsStrPeerID => peer_id_to_js(self.id.peer);
});

#[wasm_bindgen]
impl LoroTreeNode {
    /// Create a new node as the child of the current node and return an instance of `LoroTreeNode`.
    #[wasm_bindgen(js_name = "createNode", skip_typescript)]
    pub fn create_node(&self, index: Option<usize>) -> JsResult<LoroTreeNode> {
        create_tree_node(&self.tree, TreeParentId::Node(self.id), index)
    }

    // Using custom typescript for generic parameter & optional argument
    #[wasm_bindgen(js_name = "move", skip_typescript)]
    pub fn mov(&self, parent: &JsTreeNodeOrUndefined, index: Option<usize>) -> JsResult<()> {
        let parent = parse_js_tree_node(parent)?.map(|x| x.id).into();
        move_tree_node(&self.tree, self.id, parent, index)
    }

    /// Get the `Fractional Index` of the node.
    #[wasm_bindgen(js_name = "fractionalIndex")]
    pub fn fractional_index(&self) -> JsResult<JsPositionOrUndefined> {
        if !self.tree.is_attached() {
            return Err(JsValue::from_str("Tree is detached"));
        }
        let ans = match self.tree.get_position_by_tree_id(&self.id) {
            Some(pos) => JsValue::from_str(&pos.to_string()),
            None => JsValue::UNDEFINED,
        };
        Ok(ans.into())
    }

    #[wasm_bindgen(js_name = "toJSON", skip_typescript)]
    pub fn get_deep_value(&self) -> JsResult<JsValue> {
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
            children: self
                .tree
                .get_all_hierarchy_nodes_under(TreeParentId::Node(self.id)),
        };
        LoroTree::from_handler(self.tree.clone())
            .get_node_with_children(vec![node], true)
            .map(|nodes| nodes.get(0))
    }

    // Using custom typescript for generic parameter on the returned node
    #[wasm_bindgen(skip_typescript)]
    pub fn parent(&self) -> JsResult<Option<LoroTreeNode>> {
        let parent = self
            .tree
            .get_node_parent(&self.id)
            .ok_or_else(|| JsValue::from_str(&format!("TreeID({}) not found", self.id)))?;
        Ok(parent
            .tree_id()
            .map(|p| LoroTreeNode::from_tree(p, self.tree.clone())))
    }

    /// Get the children of this node.
    #[wasm_bindgen(skip_typescript)]
    pub fn children(&self) -> JsValue {
        let Some(children) = self.tree.children(&TreeParentId::Node(self.id)) else {
            return JsValue::undefined();
        };
        let children = children
            .into_iter()
            .map(|c| JsValue::from(LoroTreeNode::from_tree(c, self.tree.clone())));
        Array::from_iter(children).into()
    }
}

impl_wasm_container_common!(
    LoroTree,
    handler = TreeHandler,
    read_cache,
    kind = "Tree" => JsTreeStr,
    attached = JsLoroTreeOrUndefined,
    subscribe = skip_ts,
    non_counter,
    rich = JsLoroTreeValue,
);

delegate_wasm!(LoroTree {
    /// Delete a tree node from the forest.
    fn delete(&mut self, target: &JsTreeID) -> JsResult<()> =>
        self.handler.delete(parse_js_tree_id(target)?).map_err(Into::into);

    /// Return `true` if the tree contains the TreeID, include deleted node.
    #[wasm_bindgen(js_name = "has")]
    fn contains(&self, target: &JsTreeID) -> bool =>
        TreeID::try_from(JsValue::from(target)).is_ok_and(|id| self.handler.contains(id));

    /// Return `None` if the node is not exist, otherwise return `Some(true)` if the node is deleted.
    #[wasm_bindgen(js_name = "isNodeDeleted")]
    fn is_node_deleted(&self, target: &JsTreeID) -> JsResult<bool> =>
        self.handler.is_node_deleted(&parse_js_tree_id(target)?).map_err(Into::into);

    /// Get the hierarchy array of the forest.
    #[wasm_bindgen(js_name = "toArray", skip_typescript)]
    fn to_array(&self) -> JsResult<Array> =>
        self.get_node_with_children(self.handler.get_all_hierarchy_nodes_under(TreeParentId::Root), false);

    /// Get all tree nodes of the forest, including deleted nodes.
    fn nodes(&mut self) -> Vec<LoroTreeNode> =>
        self.handler.nodes().into_iter().map(|n| LoroTreeNode::from_tree(n, self.handler.clone())).collect();

    /// Get the root nodes of the forest.
    fn roots(&self) -> Vec<LoroTreeNode> =>
        self.handler.roots().into_iter().map(|n| LoroTreeNode::from_tree(n, self.handler.clone())).collect();

    /// Set whether to generate a fractional index for moving and creating.
    #[wasm_bindgen(js_name = "enableFractionalIndex")]
    fn enable_fractional_index(&self, jitter: u8) => self.handler.enable_fractional_index(jitter);

    /// Disable the fractional index generation when you don't need the Tree's siblings to be sorted.
    #[wasm_bindgen(js_name = "disableFractionalIndex")]
    fn disable_fractional_index(&self) => self.handler.disable_fractional_index();

    /// Whether the tree enables the fractional index generation.
    #[wasm_bindgen(js_name = "isFractionalIndexEnabled")]
    fn is_fractional_index_enabled(&self) -> bool => self.handler.is_fractional_index_enabled();
});

impl LoroTree {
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
        let map = LoroMap::from_handler(self.handler.get_meta_for_existing_node(v.id)?);
        let meta: JsValue = if resolve_meta {
            map.to_json()?
        } else {
            map.into()
        };
        Ok(make_tree_node_obj(
            &id_str, parent, v.index, &position, meta, children,
        ))
    }
}

#[wasm_bindgen]
impl LoroTree {
    /// Create a new tree node as the child of parent and return a `LoroTreeNode` instance.
    #[wasm_bindgen(js_name = "createNode", skip_typescript)]
    pub fn create_node(
        &mut self,
        parent: &JsParentTreeID,
        index: Option<usize>,
    ) -> JsResult<LoroTreeNode> {
        let parent: Option<TreeID> = parse_js_parent(parent)?;
        create_tree_node(&self.handler, parent.into(), index)
    }

    /// Move the target tree node to be a child of the parent.
    #[wasm_bindgen(js_name = "move")]
    pub fn mov(
        &mut self,
        target: &JsTreeID,
        parent: &JsParentTreeID,
        index: Option<usize>,
    ) -> JsResult<()> {
        let target = parse_js_tree_id(target)?;
        let parent = parse_js_parent(parent)?;
        move_tree_node(&self.handler, target, parent.into(), index)
    }

    /// Get LoroTreeNode by the TreeID.
    #[wasm_bindgen(js_name = "getNodeByID", skip_typescript)]
    pub fn get_node_by_id(&self, target: &JsTreeID) -> Option<LoroTreeNode> {
        let target = TreeID::try_from(JsValue::from(target)).ok()?;
        (!self.handler.is_node_unexist(&target))
            .then(|| LoroTreeNode::from_tree(target, self.handler.clone()))
    }

    /// Get the flat array of the forest. If `with_deleted` is true, the deleted nodes will be included.
    #[wasm_bindgen(js_name = "getNodes", skip_typescript)]
    pub fn get_nodes(&self, options: JsGetNodesProp) -> JsResult<Array> {
        let with_deleted = !options.is_undefined()
            && crate::js_get_prop(&options, "withDeleted")?
                .as_bool()
                .unwrap_or(false);
        let nodes = Array::new();
        for v in self.handler.get_nodes_under(TreeParentId::Root) {
            nodes.push(&LoroTreeNode::from_tree(v.id, self.handler.clone()).into());
        }
        if with_deleted {
            for v in self.handler.get_nodes_under(TreeParentId::Deleted) {
                nodes.push(&LoroTreeNode::from_tree(v.id, self.handler.clone()).into());
            }
        }
        Ok(nodes)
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

delegate_wasm!(Cursor {
    /// Get the id of the given container.
    fn containerId(&self) -> JsContainerID => JsValue::from(self.pos.container.to_string()).into();

    /// Get the ID that represents the position.
    ///
    /// It can be undefined if it's not bind into a specific ID.
    fn pos(&self) -> JsResult<Option<JsID>> =>
        self.pos.id.map(|id| id_to_js(&id).map(JsID::from)).transpose();

    /// Get which side of the character/list item the cursor is on.
    fn side(&self) -> JsSide => JsValue::from(match self.pos.side {
        cursor::Side::Left => -1,
        cursor::Side::Middle => 0,
        cursor::Side::Right => 1,
    }).into();

    /// Encode the cursor into a Uint8Array.
    fn encode(&self) -> Vec<u8> => self.pos.encode();

    /// Decode the cursor from a Uint8Array.
    fn decode(data: &[u8]) -> JsResult<Cursor> =>
        Ok(Cursor { pos: cursor::Cursor::decode(data).map_err(|e| JsValue::from_str(&e.to_string()))? });

    /// "Cursor"
    fn kind(&self) -> JsValue => JsValue::from_str("Cursor");
});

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

delegate_wasm!(UndoManager {
    /// Undo the last operation.
    fn undo(&mut self) -> JsResult<bool> => self.undo.lock().undo().map_err(Into::into);

    /// Redo the last undone operation.
    fn redo(&mut self) -> JsResult<bool> => self.undo.lock().redo().map_err(Into::into);

    /// Get the peer id of the undo manager.
    fn peer(&self) -> JsStrPeerID => peer_id_to_js(self.undo.lock().peer());

    // Start a new grouping of undo operations.
    #[wasm_bindgen(skip_typescript)]
    fn groupStart(&mut self) -> JsResult<()> => self.undo.lock().group_start().map_err(Into::into);

    // End the current grouping of undo operations.
    #[wasm_bindgen(skip_typescript)]
    fn groupEnd(&mut self) => self.undo.lock().group_end();

    /// Whether any step is on the undo stack.
    fn canUndo(&self) -> bool => self.undo.lock().can_undo();

    /// Whether any step is on the redo stack. Like `canUndo()`.
    fn canRedo(&self) -> bool => self.undo.lock().can_redo();

    /// Get the value associated with the top undo stack item, if any.
    fn topUndoValue(&self) -> Option<JsLoroValue> =>
        self.undo.lock().top_undo_value().map(|v| JsValue::from(v).into());

    /// Get the value associated with the top redo stack item, if any.
    fn topRedoValue(&self) -> Option<JsLoroValue> =>
        self.undo.lock().top_redo_value().map(|v| JsValue::from(v).into());

    /// The number of max undo steps.
    fn setMaxUndoSteps(&mut self, steps: usize) => self.undo.lock().set_max_undo_steps(steps);

    /// Set the maximum retained bytes across the undo/redo stacks.
    #[wasm_bindgen(js_name = "setMaxUndoBytes")]
    fn set_max_undo_bytes(&mut self, max_bytes: f64) -> JsResult<()> => {
        let max_bytes = validate_non_neg_int(
            max_bytes,
            f64::MAX,
            "maxUndoBytes must be a non-negative integer",
        )? as usize;
        self.undo.lock().set_max_undo_bytes(max_bytes);
        Ok(())
    };

    /// Get the current estimated RAM usage in bytes of the undo/redo stacks.
    #[wasm_bindgen(js_name = "usedBytes")]
    fn used_bytes(&self) -> f64 => self.undo.lock().used_bytes() as f64;

    /// Set the merge interval (in ms).
    fn setMergeInterval(&mut self, interval: f64) =>
        self.undo.lock().set_merge_interval(interval as i64);

    /// If a local event's origin matches the given prefix, it will not be recorded in the undo stack.
    fn addExcludeOriginPrefix(&mut self, prefix: String) =>
        self.undo.lock().add_exclude_origin_prefix(&prefix);

    fn clear(&self) => self.undo.lock().clear();

    /// Clear only the redo stack, preserving the undo stack.
    fn clearRedo(&self) => self.undo.lock().clear_redo();

    /// Clear only the undo stack, preserving the redo stack.
    fn clearUndo(&self) => self.undo.lock().clear_undo();

    /// Pause the UndoManager so that local edits and checkout events are ignored.
    fn pause(&self) => self.undo.lock().pause();

    /// Resume the UndoManager after a `pause()`.
    fn resume(&self) => self.undo.lock().resume();

    /// Returns whether the UndoManager is currently paused.
    fn isPaused(&self) -> bool => self.undo.lock().is_paused();
});

// User getters (including a proxy's length or an array index) may throw or
// re-enter the document. Finish reading before locking or changing the stack.
fn read_undo_meta(obj: JsValue) -> JsResult<UndoItemMeta> {
    let mut meta = UndoItemMeta::new();
    if !obj.is_object() {
        return Ok(meta);
    }
    meta.value = convert::undo_value(&js_get_prop(&obj, "value")?)?;
    let cursors = js_get_prop(&obj, "cursors")?;
    convert::for_each_js_array_item(&cursors, |item| {
        let cursor = js_to_cursor(item)?;
        meta.add_cursor(&cursor.pos);
        Ok(())
    })?;
    Ok(meta)
}

#[wasm_bindgen]
impl UndoManager {
    /// `UndoManager` is responsible for handling undo and redo operations.
    #[wasm_bindgen(constructor)]
    pub fn new(doc: &LoroDoc, config: JsUndoConfig) -> Self {
        let max_undo_steps = crate::js_get_prop(&config, "maxUndoSteps")
            .unwrap_or(JsValue::from_f64(100.0))
            .as_f64()
            .unwrap_or(100.0) as usize;
        let merge_interval = crate::js_get_prop(&config, "mergeInterval")
            .unwrap_or(JsValue::from_f64(1000.0))
            .as_f64()
            .unwrap_or(1000.0) as i64;

        let mut exclude_origin_prefixes = Vec::new();
        if let Ok(val) = crate::js_get_prop(&config, "excludeOriginPrefixes") {
            let _ = convert::for_each_js_array_item(&val, |item| {
                if let Some(s) = item.as_string() {
                    exclude_origin_prefixes.push(s);
                }
                Ok(())
            });
        }
        let on_push = crate::js_get_prop(&config, "onPush").ok();
        let on_pop = crate::js_get_prop(&config, "onPop").ok();
        let max_undo_bytes = crate::js_get_prop(&config, "maxUndoBytes")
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

    /// Set the on push event listener.
    #[wasm_bindgen(skip_typescript)]
    pub fn setOnPush(&mut self, on_push: JsValue) {
        let Some(on_push) = on_push.dyn_into::<js_sys::Function>().ok() else {
            self.undo.lock().set_on_push(None);
            return;
        };
        let undo_inner = Arc::downgrade(&self.undo);
        let on_push = observer::Observer::new(on_push);
        self.undo
            .lock()
            .set_on_push(Some(Box::new(move |kind, span, event| {
                let is_undo = SafeJsValue(JsValue::from_bool(matches!(kind, UndoOrRedo::Undo)));
                let counter_range = SafeJsValue(
                    js_obj!(@unwrap
                        "start" => span.start as f64,
                        "end" => span.end as f64,
                    )
                    .into(),
                );
                let js_event = event
                    .and_then(|e| {
                        diff_event_to_js_value(e, false)
                            .map_err(|_e| {
                                console_error!("Failed to convert event in undo/redo: {:?}", _e);
                            })
                            .ok()
                    })
                    .map(SafeJsValue);

                let undo_inner = undo_inner.clone();
                let on_push = on_push.clone();
                enqueue_pending_rust(move || {
                    let (is_undo, counter_range, js_event) = (is_undo, counter_range, js_event);
                    let Some(manager_arc) = undo_inner.upgrade() else {
                        return;
                    };
                    let r = if let Some(e) = js_event {
                        on_push.call3(&is_undo.0, &counter_range.0, &e.0)
                    } else {
                        on_push.call2(&is_undo.0, &counter_range.0)
                    };

                    let meta = match r.and_then(read_undo_meta) {
                        Ok(meta) => meta,
                        Err(e) => {
                            throw_error_after_micro_task(e);
                            return;
                        }
                    };

                    // Another push or a merge may have changed the top span.
                    let manager = manager_arc.lock();
                    match kind {
                        UndoOrRedo::Undo if manager.top_undo_span() == Some(span) => {
                            manager.set_top_undo_meta(meta);
                        }
                        UndoOrRedo::Redo if manager.top_redo_span() == Some(span) => {
                            manager.set_top_redo_meta(meta);
                        }
                        _ => {}
                    }
                });

                UndoItemMeta::new()
            })));
    }

    /// Set the on pop event listener.
    #[wasm_bindgen(skip_typescript)]
    pub fn setOnPop(&mut self, on_pop: JsValue) {
        let Some(on_pop) = on_pop.dyn_into::<js_sys::Function>().ok() else {
            self.undo.lock().set_on_pop(None);
            return;
        };
        let on_pop = observer::Observer::new(on_pop);
        self.undo
            .lock()
            .set_on_pop(Some(Box::new(move |kind, span, value| {
                let is_undo = JsValue::from_bool(matches!(kind, UndoOrRedo::Undo));
                let cursors_array = js_sys::Array::new();
                for cursor in value.cursors {
                    cursors_array.push(&Cursor { pos: cursor.cursor }.into());
                }
                let meta = js_obj!(@unwrap
                    "value" => value.value,
                    "cursors" => cursors_array,
                );
                let counter_range = js_obj!(@unwrap
                    "start" => span.start as f64,
                    "end" => span.end as f64,
                );
                enqueue_pending_call(
                    on_pop.clone(),
                    PendingArgs::Three(
                        [is_undo, meta.into(), counter_range.into()].map(SafeJsValue),
                    ),
                );
            })));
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
#[derive(Debug)]
pub struct VersionVector {
    id: u64,
    inner: Rc<InternalVersionVector>,
}

// Export options contain arbitrary JS values. Only a wrapper we created in this
// WASM instance can name a vector, and neither table keeps that wrapper alive.
thread_local! {
    static VECTOR_IDS: VectorRegistry = new_vector_registry();
    static NEXT_VECTOR_ID: Cell<u64> = const { Cell::new(0) };
    static LIVE_VECTORS: RefCell<FxHashMap<u64, std::rc::Weak<InternalVersionVector>>> = RefCell::default();
}

#[wasm_bindgen(inline_js = "
const ownDescriptor = Object.getOwnPropertyDescriptor;
const define = Object.defineProperty;
export function newVectorRegistry() {
    const ids = new WeakMap();
    const ownerKey = Symbol();
    let destroy;

    function proxyOwner(value) {
        // Vue wraps object-valued reads. An own descriptor still points
        // directly at the original wrapper, even through nested proxies.
        const owner = ownDescriptor(value, ownerKey)?.value;
        if (!ids.has(owner)) return;

        // A copied descriptor must not be enough. A forwarding proxy sees
        // a fresh value on the same object. Reuse the slot on sealed objects.
        const probe = Symbol();
        define(owner, ownerKey, { value: probe });
        try {
            if (ownDescriptor(value, ownerKey)?.value === probe) return owner;
        } finally {
            define(owner, ownerKey, { value: owner });
        }
    }
    function destroyAsOwner() {
        // wasm-bindgen must unregister the exact same finalization token.
        const owner = ids.has(this) ? this : proxyOwner(this);
        if (!owner) throw new TypeError('Expected a VersionVector');
        return destroy.call(owner);
    }
    return {
        register(wrapper, id) {
            destroy ??= wrapper.__destroy_into_raw;
            define(wrapper, ownerKey, { value: wrapper, writable: true });
            // A proxy may wrap methods even on a sealed vector. Its get trap
            // can return a different function only if the slot stays writable.
            define(wrapper, '__destroy_into_raw', { value: destroyAsOwner, writable: true });
            ids.set(wrapper, id);
        },
        lookup(value) {
            return ids.get(value) ?? ids.get(proxyOwner(value));
        }
    };
}
")]
extern "C" {
    type VectorRegistry;
    #[wasm_bindgen(js_name = newVectorRegistry)]
    fn new_vector_registry() -> VectorRegistry;
    #[wasm_bindgen(method)]
    fn register(this: &VectorRegistry, wrapper: &JsValue, id: u64);
    #[wasm_bindgen(method, catch)]
    fn lookup(this: &VectorRegistry, value: &JsValue) -> JsResult<JsValue>;
}

impl VersionVector {
    fn wrap(value: InternalVersionVector) -> JsVersionVector {
        // Never reuse an id. A freed JS object may still be reachable.
        let id = NEXT_VECTOR_ID.with(|next| {
            let id = next.get();
            next.set(id.checked_add(1).expect("VersionVector id space exhausted"));
            id
        });
        let inner = Rc::new(value);
        LIVE_VECTORS.with_borrow_mut(|live| live.insert(id, Rc::downgrade(&inner)));
        // Wrap here so we can register the actual JS object, including when
        // called by the JS constructor or a factory such as decode().
        let wrapper = JsValue::from(Self { id, inner });
        VECTOR_IDS.with(|ids| ids.register(&wrapper, id));
        wrapper.unchecked_into()
    }

    fn resolve(js: &JsValue) -> JsResult<Rc<InternalVersionVector>> {
        Self::lookup(js)?.ok_or_else(Self::invalid)
    }

    fn invalid() -> JsValue {
        JsValue::from_str("Expected a live VersionVector from this WASM instance")
    }

    fn lookup(js: &JsValue) -> JsResult<Option<Rc<InternalVersionVector>>> {
        let result = VECTOR_IDS
            .with(|ids| ids.lookup(js))
            .map_err(|_| Self::invalid())?;
        if result.is_undefined() {
            return Ok(None);
        }
        let id = u64::try_from(result).map_err(|_| Self::invalid())?;
        LIVE_VECTORS
            .with_borrow(|live| live.get(&id)?.upgrade())
            .map(Some)
            .ok_or_else(Self::invalid)
    }

    fn edit(&mut self, f: impl FnOnce(&mut InternalVersionVector)) {
        LIVE_VECTORS.with_borrow_mut(|live| {
            let weak = live.get_mut(&self.id).expect("live VersionVector");
            // Drop the weak reference first so an ordinary edit stays in place.
            // An in-flight export keeps its own immutable snapshot.
            *weak = std::rc::Weak::new();
            f(Rc::make_mut(&mut self.inner));
            *weak = Rc::downgrade(&self.inner);
        });
    }
}

impl Drop for VersionVector {
    fn drop(&mut self) {
        LIVE_VECTORS.with_borrow_mut(|live| live.remove(&self.id));
    }
}

#[wasm_bindgen]
impl VersionVector {
    /// Create a new version vector.
    #[wasm_bindgen(constructor)]
    #[allow(clippy::new_ret_no_self)] // Register and return the actual JS wrapper.
    pub fn new(value: JsIntoVersionVector) -> JsResult<JsVersionVector> {
        let value: JsValue = value.into();
        if value.is_null() || value.is_undefined() {
            return Ok(Self::wrap(InternalVersionVector::default()));
        }

        if convert::is_uint8_array_checked(&value)? {
            return Self::decode(&convert::read_uint8_array_checked(&value)?);
        }

        if let Some(vector) = Self::lookup(&value)? {
            return Ok(Self::wrap((*vector).clone()));
        }

        // Keep accepting Maps from other JS realms, where instanceof Map is false.
        Self::from_json(JsVersionVectorMap::from(value))
    }

    /// Create a new version vector from a Map.
    #[wasm_bindgen(js_name = "parseJSON")]
    pub fn from_json(version: JsVersionVectorMap) -> JsResult<JsVersionVector> {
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

        Ok(Self::wrap(vv))
    }

    /// Convert the version vector to a Map
    #[wasm_bindgen(js_name = "toJSON")]
    pub fn to_json(&self) -> JsVersionVectorMap {
        let vv = &*self.inner;
        let map = js_sys::Map::new();
        for (k, v) in vv.iter() {
            let k = k.to_string().into();
            let v = JsValue::from(*v);
            map.set(&k, &v);
        }

        let value: JsValue = map.into();
        JsVersionVectorMap::from(value)
    }
}

delegate_wasm!(VersionVector {
    /// Encode entries in ascending numeric peer ID order. Identical entries
    /// produce identical bytes. Explicit zero counters are preserved, so use
    /// `compare()` to check logical equality.
    fn encode(&self) -> Vec<u8> => self.inner.encode();

    /// Decode the version vector from a Uint8Array.
    fn decode(bytes: &[u8]) -> JsResult<JsVersionVector> =>
        Ok(Self::wrap(InternalVersionVector::decode(bytes)?));

    /// Get the counter of a peer.
    fn get(&self, peer_id: JsIntoPeerID) -> JsResult<Option<Counter>> =>
        Ok(self.inner.get(&js_peer_to_peer(peer_id.into())?).copied());

    /// Compare the version vector with another version vector.
    ///
    /// If they are concurrent, return undefined.
    fn compare(&self, other: &VersionVector) -> Option<i32> =>
        self.inner.partial_cmp(&other.inner).map(ordering_to_i32);

    /// set the exclusive ending point. target id will NOT be included by self
    fn setEnd(&mut self, id: JsID) -> JsResult<()> => {
        let id = js_id_to_id(id)?;
        self.edit(|vv| vv.set_end(id));
        Ok(())
    };

    /// set the inclusive ending point. target id will be included
    fn setLast(&mut self, id: JsID) -> JsResult<()> => {
        let id = js_id_to_id(id)?;
        self.edit(|vv| vv.set_last(id));
        Ok(())
    };

    fn remove(&mut self, peer: JsStrPeerID) -> LoroResult<()> => {
        let peer = js_peer_to_peer(peer.into())?;
        self.edit(|vv| { vv.remove(&peer); });
        Ok(())
    };

    fn length(&self) -> usize => self.inner.len();
});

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
        macro_rules! to_h {
            ($( ($kind:literal, $variant:ident, $wasm_ty:ident), )+) => {
                match self {
                    $( Container::$variant(c) => Handler::$variant(c.handler.clone()), )+
                }
            };
        }
        for_each_wasm_container!(to_h)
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
    let target = target_bytes
        .map(|num| {
            validate_non_neg_int(
                num,
                MAX_SAFE_JS_INTEGER,
                "targetBytes must be a non-negative integer",
            )
            .map(|n| n as u64)
        })
        .transpose()?;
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
    let mode = crate::js_get_prop(&js_value, "mode")?
        .as_string()
        .ok_or_else(|| JsError::new("Invalid mode"))?;

    match mode.as_str() {
        "update" => {
            let from = crate::js_get_prop(&js_value, "from")?;
            if from.is_undefined() {
                Ok(ExportMode::all_updates())
            } else {
                let from = VersionVector::resolve(&from)?;
                Ok(ExportMode::updates_owned((*from).clone()))
            }
        }
        "snapshot" => Ok(ExportMode::Snapshot),
        "shallow-snapshot" => {
            let frontiers: JsValue = crate::js_get_prop(&js_value, "frontiers")?;
            let frontiers: Vec<JsID> = js_sys::try_iter(&frontiers)?
                .ok_or_else(|| JsError::new("frontiers is not iterable"))?
                .map(|res| res.map(JsID::from))
                .collect::<Result<_, _>>()?;
            let frontiers = ids_to_frontiers(frontiers)?;
            Ok(ExportMode::shallow_snapshot_owned(frontiers))
        }
        "updates-in-range" => {
            let spans = crate::js_get_prop(&js_value, "spans")?;
            let spans = convert::expect_js_array(&spans, "Expected spans array")?;
            let mut rust_spans = Vec::new();
            for i in 0..convert::js_array_len(spans)? {
                let span = convert::js_array_get(spans, i)?;
                let id = crate::js_get_prop(&span, "id")?;
                let len = crate::js_get_prop(&span, "len")?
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
    if !value.is_object() || value.is_null() || convert::is_array_checked(&value)? {
        return Err(JsValue::from_str("Version range must be an object"));
    }
    let obj = js_sys::Object::unchecked_from_js(value);
    let entries = convert::object_entries_checked(&obj)?;
    let mut range = VersionRange::new();

    convert::for_each_js_entry(
        &entries,
        "Invalid version range entry",
        "Version range peer key must be a string",
        &mut |peer_str, range_val| {
            let range_array =
                convert::expect_js_array(&range_val, "Version range must be [start, end]")?;
            if convert::js_array_len(&range_array)? != 2 {
                return Err(JsValue::from_str("Version range must be [start, end]"));
            }

            let start = convert::js_array_get(&range_array, 0)?
                .as_f64()
                .ok_or_else(|| JsValue::from_str("Range start must be a number"))?
                as Counter;

            let end = convert::js_array_get(&range_array, 1)?
                .as_f64()
                .ok_or_else(|| JsValue::from_str("Range end must be a number"))?
                as Counter;

            let peer_id = js_peer_to_peer(JsValue::from_str(&peer_str))?;
            range.insert(peer_id, start, end);
            Ok(())
        },
    )?;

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
    subscribe(listener: Listener): Subscription;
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
    /**
     * For a local edit, this runs before document and container subscribe
     * callbacks for that commit. Capture selection metadata before the edit or
     * derive it from the event. A selection updated by a subscription may still
     * refer to the previous edit. To skip a commit, pause the undo manager
     * or exclude its origin before committing.
     */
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
    /** Get the cursor position at the given index (see `LoroText.getCursor`). */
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
    /** Get the cursor position at the given index (see `LoroText.getCursor`). */
    getCursor(pos: number, side?: Side): Cursor | undefined;
}

export type Side = -1 | 0 | 1;
export type JsonContainerID =  `🦜:${ContainerID}` ;
export type JsonBinary = `🦜:binary:${string}`;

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

interface UndoManager {
    /**
     * Set the callback function that is called when an undo/redo step is pushed.
     * The return value is attached to the stack item. For local edits this
     * callback runs before document and container subscribe callbacks.
     * See UndoConfig.onPush for guidance on capturing selection metadata.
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
     * Subscribe to changes that may affect a JSONPath query.
     * Callback may fire false positives and carries no query result.
     * You can debounce/throttle the callback before running `JSONPath(...)` to optimize heavy reads.
     */
    subscribeJsonpath(path: string, callback: () => void): Subscription;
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

export type JsonOpID = `${number}@${PeerID}`;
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
}|{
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
"#;
