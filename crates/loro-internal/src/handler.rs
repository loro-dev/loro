use super::{state::DocState, txn::Transaction};
use crate::sync::Mutex;
use crate::{
    container::{
        idx::ContainerIdx,
        list::list_op::{DeleteSpan, DeleteSpanWithId, ListOp},
        richtext::{
            richtext_state::{PosType, RichtextStateChunk},
            RichtextState, StyleKey, StyleOp, TextStyleInfoFlag,
        },
    },
    cursor::{Cursor, Side},
    delta::{StyleMeta, TreeExternalDiff},
    diff::{diff, diff_impl::UpdateTimeoutError, OperateProxy},
    event::{Diff, TextDiff, TextDiffItem, TextMeta},
    op::ListSlice,
    state::{IndexType, State, TreeParentId},
    txn::EventHint,
    utils::{string_slice::StringSlice, utf16::count_utf16_len},
    LoroDoc, LoroDocInner,
};
use append_only_bytes::BytesSlice;
use enum_as_inner::EnumAsInner;
use generic_btree::rle::HasLength;
use loro_common::{
    CompactIdLp, ContainerID, ContainerType, IdFull, IdLp, InternalString, LoroError, LoroResult,
    LoroValue, PeerID, TreeID, ID,
};
use loro_common::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, fmt::Debug, ops::Deref, sync::Arc};
use tracing::{error, instrument};

macro_rules! impl_handler_trait_common {
    ($variant:ident) => {
        fn is_attached(&self) -> bool {
            self.inner.is_attached()
        }

        fn attached_handler(&self) -> Option<&crate::handler::BasicHandler> {
            self.inner.attached_handler()
        }

        fn kind(&self) -> loro_common::ContainerType {
            loro_common::ContainerType::$variant
        }

        fn to_handler(&self) -> crate::handler::Handler {
            crate::handler::Handler::$variant(self.clone())
        }

        fn from_handler(h: crate::handler::Handler) -> Option<Self> {
            match h {
                crate::handler::Handler::$variant(x) => Some(x),
                _ => None,
            }
        }

        fn get_attached(&self) -> Option<Self> {
            self.inner.attached_basic().map(|a| Self {
                inner: crate::handler::MaybeDetached::Attached(a),
            })
        }

        fn doc(&self) -> Option<crate::LoroDoc> {
            self.inner.doc()
        }
    };
}

macro_rules! impl_detached_debug {
    ($ty:ty, $name:literal) => {
        impl std::fmt::Debug for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match &self.inner {
                    crate::handler::MaybeDetached::Detached(_) => {
                        write!(f, concat!($name, " Detached"))
                    }
                    crate::handler::MaybeDetached::Attached(a) => {
                        write!(f, concat!($name, " {}"), a.id)
                    }
                }
            }
        }
    };
}

macro_rules! dispatch_handler {
    ($self:expr, |$h:ident| $body:expr) => {
        match $self {
            Handler::Text($h) => $body,
            Handler::Map($h) => $body,
            Handler::List($h) => $body,
            Handler::MovableList($h) => $body,
            Handler::Tree($h) => $body,
            #[cfg(feature = "counter")]
            Handler::Counter($h) => $body,
            Handler::Unknown($h) => $body,
        }
    };
    ($self:expr, map |$h:ident| $body:expr) => {
        match $self {
            Handler::Text($h) => Ok(Handler::Text($body?)),
            Handler::Map($h) => Ok(Handler::Map($body?)),
            Handler::List($h) => Ok(Handler::List($body?)),
            Handler::MovableList($h) => Ok(Handler::MovableList($body?)),
            Handler::Tree($h) => Ok(Handler::Tree($body?)),
            #[cfg(feature = "counter")]
            Handler::Counter($h) => Ok(Handler::Counter($body?)),
            Handler::Unknown($h) => Ok(Handler::Unknown($body?)),
        }
    };
    ($self:expr, opt_map |$h:ident| $body:expr) => {
        match $self {
            Handler::Text($h) => $body.map(Handler::Text),
            Handler::Map($h) => $body.map(Handler::Map),
            Handler::List($h) => $body.map(Handler::List),
            Handler::MovableList($h) => $body.map(Handler::MovableList),
            Handler::Tree($h) => $body.map(Handler::Tree),
            #[cfg(feature = "counter")]
            Handler::Counter($h) => $body.map(Handler::Counter),
            Handler::Unknown($h) => $body.map(Handler::Unknown),
        }
    };
}

pub use crate::diff::diff_impl::UpdateOptions;
pub use tree::TreeHandler;
mod full_state;
mod movable_list_apply_delta;
pub(crate) use full_state::align_full_state;
mod tree;

fn text_units(s: &str) -> (usize, usize) {
    if s.is_ascii() {
        return (s.len(), s.len());
    }
    let mut unicode = 0;
    let mut utf16 = 0;
    for c in s.chars() {
        unicode += 1;
        utf16 += c.len_utf16();
    }
    (unicode, utf16)
}

const REGULAR_CONTAINER_VALUE_ARG_ERROR: &str =
    "Cannot use a LoroValue::Container as a regular value. To create a child container, use insert_container/set_container, or ensure_mergeable_* on maps for mergeable children";

mod text_update;

fn ensure_no_regular_container_value(value: &LoroValue) -> LoroResult<()> {
    // Fast path: scalar values can never transitively hold a container, so we
    // skip the heap allocation + traversal below. This is the common case on
    // the per-op insert hot path (inserting numbers/strings/bools), where the
    // previous unconditional `vec![value]` allocation showed up as a measurable
    // regression.
    if !matches!(
        value,
        LoroValue::Container(_) | LoroValue::List(_) | LoroValue::Map(_)
    ) {
        return Ok(());
    }

    let mut stack = vec![value];
    while let Some(value) = stack.pop() {
        match value {
            LoroValue::Container(_) => {
                return Err(LoroError::ArgErr(
                    REGULAR_CONTAINER_VALUE_ARG_ERROR
                        .to_string()
                        .into_boxed_str(),
                ));
            }
            LoroValue::List(list) => {
                stack.extend(list.iter());
            }
            LoroValue::Map(map) => {
                stack.extend(map.values());
            }
            LoroValue::Null
            | LoroValue::Bool(_)
            | LoroValue::Double(_)
            | LoroValue::I64(_)
            | LoroValue::Binary(_)
            | LoroValue::String(_) => {}
        }
    }

    Ok(())
}

#[cfg_attr(not(all(target_arch = "wasm32", feature = "min")), track_caller)]
fn out_of_bound(pos: usize, len: usize) -> LoroError {
    #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
    let info = {
        let loc = std::panic::Location::caller();
        crate::utils::source_position_info!(loc.file(), loc.line())
    };
    #[cfg(all(target_arch = "wasm32", feature = "min"))]
    let info = crate::utils::source_position_info!("", 0);
    LoroError::OutOfBound { pos, len, info }
}

#[cfg_attr(not(all(target_arch = "wasm32", feature = "min")), track_caller)]
fn checked_range_end(pos: usize, len: usize, container_len: usize) -> LoroResult<usize> {
    let Some(end) = pos.checked_add(len) else {
        return Err(out_of_bound(usize::MAX, container_len));
    };
    if end > container_len {
        return Err(out_of_bound(end, container_len));
    }

    Ok(end)
}

fn build_cursor(
    container: ContainerID,
    id: Option<ID>,
    len: usize,
    index: usize,
    origin_pos: usize,
    side: Side,
) -> Option<Cursor> {
    if len == 0 {
        return Some(Cursor {
            id: None,
            container,
            side: if side == Side::Middle {
                Side::Left
            } else {
                side
            },
            origin_pos: 0,
        });
    }

    if len <= index {
        return Some(Cursor {
            id: None,
            container,
            side: Side::Right,
            origin_pos: len,
        });
    }

    Some(Cursor {
        id: Some(id?),
        container,
        side,
        origin_pos,
    })
}

pub trait HandlerTrait: Clone + Sized {
    fn is_attached(&self) -> bool;
    fn attached_handler(&self) -> Option<&BasicHandler>;
    fn get_value(&self) -> LoroValue;
    fn get_deep_value(&self) -> LoroValue;
    fn kind(&self) -> ContainerType;
    fn to_handler(&self) -> Handler;
    fn from_handler(h: Handler) -> Option<Self>;
    fn doc(&self) -> Option<LoroDoc>;
    /// This method returns an attached handler.
    fn attach(
        &self,
        txn: &mut Transaction,
        parent: &BasicHandler,
        self_id: ContainerID,
    ) -> LoroResult<Self>;
    /// If a detached container is attached, this method will return its corresponding attached handler.
    fn get_attached(&self) -> Option<Self>;

    fn parent(&self) -> Option<Handler> {
        self.attached_handler().and_then(|x| x.parent())
    }

    fn idx(&self) -> ContainerIdx {
        self.attached_handler()
            .map(|x| x.container_idx)
            .unwrap_or_else(|| {
                ContainerIdx::from_index_and_type(ContainerIdx::INDEX_MASK, self.kind())
            })
    }

    fn id(&self) -> ContainerID {
        self.attached_handler()
            .map(|x| x.id.clone())
            .unwrap_or_else(|| ContainerID::new_normal(ID::NONE_ID, self.kind()))
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut State) -> LoroResult<R>) -> LoroResult<R> {
        let inner = attached_for_with_state(self.attached_handler())?;
        let state = inner.doc.state.clone();
        let mut guard = state.lock();
        guard.with_state_mut(inner.container_idx, f)
    }
}

#[cfg_attr(target_arch = "wasm32", inline(never))]
fn attached_for_with_state(inner: Option<&BasicHandler>) -> LoroResult<&BasicHandler> {
    let inner = inner.ok_or(LoroError::MisuseDetachedContainer {
        method: "with_state",
    })?;
    inner.doc.touch_access_tick();
    Ok(inner)
}

fn create_handler(inner: &BasicHandler, id: ContainerID) -> Handler {
    Handler::new_attached_with_doc(id, inner.doc.clone())
}

fn value_to_value_or_handler(inner: &BasicHandler, value: LoroValue) -> ValueOrHandler {
    match value {
        LoroValue::Container(container_id) => {
            ValueOrHandler::Handler(create_handler(inner, container_id))
        }
        value => ValueOrHandler::Value(value),
    }
}

fn value_to_shared_handler(
    inner: &BasicHandler,
    shared: &mut Option<BasicHandler>,
    value: LoroValue,
) -> ValueOrHandler {
    match value {
        LoroValue::Container(container_id) => {
            let shared = shared.get_or_insert_with(|| inner.shared_for_children());
            ValueOrHandler::Handler(create_handler(shared, container_id))
        }
        value => ValueOrHandler::Value(value),
    }
}

/// Reject inserting a container that is attached to another doc, either directly
/// or nested inside a detached container, or a copy that would need to create an
/// unknown container.
///
/// Attaching copies an attached container through its own doc, so a foreign
/// child would mix the source doc's arena with the target doc's transaction.
/// Callers must run this before applying any op so the target doc is untouched.
fn ensure_not_attached_to_other_doc<H: HandlerTrait>(child: &H, doc: &LoroDoc) -> LoroResult<()> {
    ensure_handler_not_attached_to_other_doc(&child.to_handler(), doc)
}

fn attach_new_child_with_txn<H: HandlerTrait>(
    inner: &BasicHandler,
    txn: &mut Transaction,
    child: H,
    build_op: impl FnOnce(LoroValue) -> LoroResult<(crate::op::RawOpContent<'static>, EventHint)>,
) -> LoroResult<H> {
    ensure_not_attached_to_other_doc(&child, &inner.doc)?;
    let container_id = ContainerID::new_normal(txn.next_id(), child.kind());
    let (op, hint) = build_op(LoroValue::Container(container_id.clone()))?;
    txn.apply_local_op(inner.container_idx, op, hint, &inner.doc)?;
    child.attach(txn, inner, container_id)
}

fn ensure_handler_not_attached_to_other_doc(handler: &Handler, doc: &LoroDoc) -> LoroResult<()> {
    if let Some(a) = handler.attached_handler() {
        if Arc::ptr_eq(&a.doc.inner, &doc.inner) {
            // Attaching a container of the same doc copies it
            return ensure_no_unknown_container_in_attached(handler);
        }

        return Err(LoroError::ArgErr(
            "Cannot insert a container attached to another LoroDoc".into(),
        ));
    }

    let check_values = |values: &mut dyn Iterator<Item = &ValueOrHandler>| {
        for v in values {
            if let ValueOrHandler::Handler(h) = v {
                ensure_handler_not_attached_to_other_doc(h, doc)?;
            }
        }
        Ok(())
    };

    match handler {
        Handler::Map(m) => match &m.inner {
            MaybeDetached::Detached(d) => check_values(&mut d.lock().value.values()),
            MaybeDetached::Attached(_) => Ok(()),
        },
        Handler::List(l) => match &l.inner {
            MaybeDetached::Detached(d) => check_values(&mut d.lock().value.iter()),
            MaybeDetached::Attached(_) => Ok(()),
        },
        Handler::MovableList(l) => match &l.inner {
            MaybeDetached::Detached(d) => check_values(&mut d.lock().value.iter()),
            MaybeDetached::Attached(_) => Ok(()),
        },
        Handler::Tree(t) => {
            for meta in t.detached_meta_maps() {
                ensure_handler_not_attached_to_other_doc(&Handler::Map(meta), doc)?;
            }
            Ok(())
        }
        Handler::Text(_) | Handler::Unknown(_) => Ok(()),
        #[cfg(feature = "counter")]
        Handler::Counter(_) => Ok(()),
    }
}

const UNKNOWN_CONTAINER_CREATION_ERR_SUFFIX: &str = ": the type is unknown to this version of Loro";

/// The error for operations that would create a container of a type this
/// version doesn't know ([ContainerType::Unknown], written by a newer Loro).
pub(crate) fn unknown_container_creation_err(kind: ContainerType) -> LoroError {
    LoroError::ArgErr(
        format!("Cannot create a container of type {kind}{UNKNOWN_CONTAINER_CREATION_ERR_SUFFIX}")
            .into_boxed_str(),
    )
}

/// Whether `e` is [`unknown_container_creation_err`].
pub(crate) fn is_unknown_container_creation_err(e: &LoroError) -> bool {
    matches!(e, LoroError::ArgErr(msg) if msg.ends_with(UNKNOWN_CONTAINER_CREATION_ERR_SUFFIX))
}

/// Attaching an attached container copies its content, which is impossible for
/// a container whose type this version doesn't know (created by a newer Loro).
fn ensure_no_unknown_container_in_attached(handler: &Handler) -> LoroResult<()> {
    let check_children = |value: LoroValue| -> LoroResult<()> {
        let children: Vec<ContainerID> = match value {
            LoroValue::Map(m) => m
                .values()
                .filter_map(|v| v.as_container().cloned())
                .collect(),
            LoroValue::List(l) => l.iter().filter_map(|v| v.as_container().cloned()).collect(),
            _ => Vec::new(),
        };
        let Some(doc) = handler.attached_handler().map(|a| a.doc()) else {
            return Ok(());
        };
        for id in children {
            ensure_no_unknown_container_in_attached(&Handler::new_attached(id, doc.clone()))?;
        }
        Ok(())
    };

    match handler {
        Handler::Unknown(u) => Err(unknown_container_creation_err(u.kind())),
        Handler::Map(m) => check_children(m.get_value()),
        Handler::List(l) => check_children(l.get_value()),
        Handler::MovableList(l) => check_children(l.get_value()),
        Handler::Tree(t) => {
            let mut pending = t.get_all_hierarchy_nodes_under(TreeParentId::Root);
            pending.reverse();
            while let Some(mut node) = pending.pop() {
                ensure_no_unknown_container_in_attached(&Handler::Map(t.get_meta(node.id)?))?;
                pending.extend(std::mem::take(&mut node.children).into_iter().rev());
            }
            Ok(())
        }
        Handler::Text(_) => Ok(()),
        #[cfg(feature = "counter")]
        Handler::Counter(_) => Ok(()),
    }
}

/// Flatten attributes that allow overlap
#[derive(Clone, Debug)]
pub struct BasicHandler {
    id: ContainerID,
    container_idx: ContainerIdx,
    doc: HandlerDoc,
}

#[derive(Clone, Debug)]
enum HandlerDoc {
    Direct(LoroDoc),
    Shared(Arc<LoroDoc>),
}

impl std::ops::Deref for HandlerDoc {
    type Target = LoroDoc;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Direct(doc) => doc,
            Self::Shared(doc) => doc,
        }
    }
}

struct DetachedInner<T> {
    value: T,
    /// If the handler attached later, this field will be filled.
    attached: Option<BasicHandler>,
}

impl<T> DetachedInner<T> {
    fn new(v: T) -> Self {
        Self {
            value: v,
            attached: None,
        }
    }
}

enum MaybeDetached<T> {
    Detached(Arc<Mutex<DetachedInner<T>>>),
    Attached(BasicHandler),
}

impl<T> Clone for MaybeDetached<T> {
    fn clone(&self) -> Self {
        match self {
            MaybeDetached::Detached(a) => MaybeDetached::Detached(Arc::clone(a)),
            MaybeDetached::Attached(a) => MaybeDetached::Attached(a.clone()),
        }
    }
}

impl<T> MaybeDetached<T> {
    fn new_detached(v: T) -> Self {
        MaybeDetached::Detached(Arc::new(Mutex::new(DetachedInner::new(v))))
    }

    fn is_attached(&self) -> bool {
        matches!(self, MaybeDetached::Attached(_))
    }

    fn attached_handler(&self) -> Option<&BasicHandler> {
        match self {
            MaybeDetached::Detached(_) => None,
            MaybeDetached::Attached(a) => Some(a),
        }
    }

    fn doc(&self) -> Option<LoroDoc> {
        self.attached_handler().map(BasicHandler::doc)
    }

    fn attached_basic(&self) -> Option<BasicHandler> {
        match self {
            MaybeDetached::Detached(d) => d.lock().attached.clone(),
            MaybeDetached::Attached(a) => Some(a.clone()),
        }
    }

    fn is_deleted(&self) -> bool {
        self.attached_handler()
            .is_some_and(BasicHandler::is_deleted)
    }

    fn try_attached_state(&self) -> LoroResult<&BasicHandler> {
        match self {
            MaybeDetached::Detached(_) => Err(LoroError::MisuseDetachedContainer {
                method: "inner_state",
            }),
            MaybeDetached::Attached(a) => Ok(a),
        }
    }

    fn edit_with_txn_arg<A, R>(
        &self,
        arg: A,
        on_detached: impl FnOnce(&mut T, A) -> LoroResult<R>,
        on_attached: impl FnOnce(&mut Transaction, A) -> LoroResult<R>,
    ) -> LoroResult<R> {
        match self {
            MaybeDetached::Detached(d) => on_detached(&mut d.lock().value, arg),
            MaybeDetached::Attached(a) => a.with_txn(|txn| on_attached(txn, arg)),
        }
    }

    fn edit_with_txn<R>(
        &self,
        on_detached: impl FnOnce(&mut T) -> LoroResult<R>,
        on_attached: impl FnOnce(&mut Transaction) -> LoroResult<R>,
    ) -> LoroResult<R> {
        self.edit_with_txn_arg((), |v, ()| on_detached(v), |txn, ()| on_attached(txn))
    }

    fn with_attached_state<R>(&self, default: R, f: impl FnOnce(&mut State) -> R) -> R {
        match self {
            MaybeDetached::Detached(_) => default,
            MaybeDetached::Attached(a) => a.with_state(f),
        }
    }

    fn get_deep_value_with_id(&self) -> LoroResult<LoroValue> {
        match self {
            MaybeDetached::Detached(_) => Err(LoroError::MisuseDetachedContainer {
                method: "get_deep_value_with_id",
            }),
            MaybeDetached::Attached(inner) => Ok(inner.with_doc_state(|state| {
                state.get_container_deep_value_with_id(inner.container_idx, None)
            })),
        }
    }
}

impl<T> From<BasicHandler> for MaybeDetached<T> {
    fn from(a: BasicHandler) -> Self {
        MaybeDetached::Attached(a)
    }
}

impl BasicHandler {
    pub(crate) fn doc(&self) -> LoroDoc {
        (*self.doc).clone()
    }

    fn shared_for_children(&self) -> Self {
        Self {
            id: self.id.clone(),
            container_idx: self.container_idx,
            doc: match &self.doc {
                HandlerDoc::Direct(doc) => HandlerDoc::Shared(Arc::new(doc.clone())),
                HandlerDoc::Shared(doc) => HandlerDoc::Shared(doc.clone()),
            },
        }
    }

    #[inline]
    fn with_doc_state<R>(&self, f: impl FnOnce(&mut DocState) -> R) -> R {
        self.doc.touch_access_tick();
        let mut guard = self.doc.state.lock();
        f(&mut guard)
    }

    fn with_txn<R>(
        &self,
        f: impl FnOnce(&mut Transaction) -> Result<R, LoroError>,
    ) -> Result<R, LoroError> {
        with_txn(&self.doc, f)
    }

    fn get_parent(&self) -> Option<Handler> {
        self.doc.touch_access_tick();
        let parent_idx = self.doc.arena.get_parent(self.container_idx)?;
        let parent_id = self.doc.arena.get_container_id(parent_idx).unwrap();
        Some(Handler::new_attached_inner(
            parent_id,
            parent_idx,
            self.doc.clone(),
        ))
    }

    pub fn get_value(&self) -> LoroValue {
        self.doc.touch_access_tick();
        self.doc.state.lock().get_value_by_idx(self.container_idx)
    }

    pub fn get_deep_value(&self) -> LoroValue {
        self.doc.touch_access_tick();
        self.doc
            .state
            .lock()
            .get_container_deep_value(self.container_idx)
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        self.doc.touch_access_tick();
        let mut guard = self.doc.state.lock();
        guard.with_state_mut(self.container_idx, f)
    }

    pub fn parent(&self) -> Option<Handler> {
        self.get_parent()
    }

    fn is_deleted(&self) -> bool {
        self.doc.touch_access_tick();
        self.doc.state.lock().is_deleted(self.container_idx)
    }

    fn has_decoded_state(&self) -> bool {
        self.with_doc_state(|state| state.has_decoded_container_state(self.container_idx))
    }
}

/// Flatten attributes that allow overlap
#[derive(Clone)]
pub struct TextHandler {
    inner: MaybeDetached<RichtextState>,
}

impl HandlerTrait for TextHandler {
    impl_handler_trait_common!(Text);

    fn attach(
        &self,
        txn: &mut Transaction,
        parent: &BasicHandler,
        self_id: ContainerID,
    ) -> LoroResult<Self> {
        match &self.inner {
            MaybeDetached::Detached(t) => {
                let mut t = t.lock();
                let inner = create_handler(parent, self_id);
                let text = inner.into_text().unwrap();
                let mut delta: Vec<TextDelta> = Vec::new();
                for span in t.value.iter() {
                    delta.push(TextDelta::Insert {
                        insert: span.text.to_string(),
                        attributes: span.attributes.to_option_map(),
                    });
                }

                text.apply_delta_with_txn(txn, &delta)?;
                t.attached = text.attached_handler().cloned();
                Ok(text)
            }
            MaybeDetached::Attached(a) => {
                let new_inner = create_handler(a, self_id);
                let ans = new_inner.into_text().unwrap();

                let delta = self.get_delta();
                ans.apply_delta_with_txn(txn, &delta)?;
                Ok(ans)
            }
        }
    }

    fn get_value(&self) -> LoroValue {
        match &self.inner {
            MaybeDetached::Detached(t) => {
                let t = t.lock();
                LoroValue::String((t.value.to_string()).into())
            }
            MaybeDetached::Attached(a) => a.get_value(),
        }
    }

    fn get_deep_value(&self) -> LoroValue {
        self.get_value()
    }
}

impl std::fmt::Debug for TextHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            MaybeDetached::Detached(_) => {
                write!(f, "TextHandler(Unattached)")
            }
            MaybeDetached::Attached(a) => {
                write!(f, "TextHandler({:?})", &a.id)
            }
        }
    }
}

#[derive(Debug, Clone, EnumAsInner, PartialEq)]
pub enum TextDelta {
    Retain {
        retain: usize,
        attributes: Option<FxHashMap<String, LoroValue>>,
    },
    Insert {
        insert: String,
        attributes: Option<FxHashMap<String, LoroValue>>,
    },
    Delete {
        delete: usize,
    },
}

impl Serialize for TextDelta {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            TextDelta::Retain { retain, attributes } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("retain", retain)?;
                map.serialize_entry("attributes", attributes)?;
                map.end()
            }
            TextDelta::Insert { insert, attributes } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("insert", insert)?;
                map.serialize_entry("attributes", attributes)?;
                map.end()
            }
            TextDelta::Delete { delete } => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("delete", delete)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for TextDelta {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, IgnoredAny, MapAccess, Visitor};

        enum Field {
            Retain,
            Insert,
            Delete,
            Attributes,
            Ignore,
        }

        impl<'de> Deserialize<'de> for Field {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct FieldVisitor;
                impl<'de> Visitor<'de> for FieldVisitor {
                    type Value = Field;
                    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                        f.write_str("a TextDelta field")
                    }
                    fn visit_str<E: Error>(self, v: &str) -> Result<Field, E> {
                        Ok(match v {
                            "retain" => Field::Retain,
                            "insert" => Field::Insert,
                            "delete" => Field::Delete,
                            "attributes" => Field::Attributes,
                            _ => Field::Ignore,
                        })
                    }
                }
                d.deserialize_identifier(FieldVisitor)
            }
        }

        struct TextDeltaVisitor;
        impl<'de> Visitor<'de> for TextDeltaVisitor {
            type Value = TextDelta;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a TextDelta object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<TextDelta, A::Error> {
                let mut retain: Option<usize> = None;
                let mut insert: Option<String> = None;
                let mut delete: Option<usize> = None;
                let mut attributes: Option<Option<FxHashMap<String, LoroValue>>> = None;

                while let Some(key) = map.next_key::<Field>()? {
                    match key {
                        Field::Retain => {
                            if retain.is_some() {
                                return Err(A::Error::duplicate_field("retain"));
                            }
                            retain = Some(map.next_value()?);
                        }
                        Field::Insert => {
                            if insert.is_some() {
                                return Err(A::Error::duplicate_field("insert"));
                            }
                            insert = Some(map.next_value()?);
                        }
                        Field::Delete => {
                            if delete.is_some() {
                                return Err(A::Error::duplicate_field("delete"));
                            }
                            delete = Some(map.next_value()?);
                        }
                        Field::Attributes => {
                            if attributes.is_some() {
                                return Err(A::Error::duplicate_field("attributes"));
                            }
                            attributes = Some(map.next_value()?);
                        }
                        Field::Ignore => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                if let Some(retain) = retain {
                    Ok(TextDelta::Retain {
                        retain,
                        attributes: attributes.flatten(),
                    })
                } else if let Some(insert) = insert {
                    Ok(TextDelta::Insert {
                        insert,
                        attributes: attributes.flatten(),
                    })
                } else if let Some(delete) = delete {
                    Ok(TextDelta::Delete { delete })
                } else {
                    Err(A::Error::custom(
                        "data did not match any variant of TextDelta",
                    ))
                }
            }
        }

        deserializer.deserialize_map(TextDeltaVisitor)
    }
}

impl TextDelta {
    pub fn from_text_diff<'a>(diff: impl Iterator<Item = &'a TextDiffItem>) -> Vec<TextDelta> {
        let mut ans = Vec::with_capacity(diff.size_hint().0);
        for iter in diff {
            match iter {
                loro_delta::DeltaItem::Retain { len, attr } => {
                    ans.push(TextDelta::Retain {
                        retain: *len,
                        attributes: if attr.0.is_empty() {
                            None
                        } else {
                            Some(attr.0.clone())
                        },
                    });
                }
                loro_delta::DeltaItem::Replace {
                    value,
                    attr,
                    delete,
                } => {
                    if value.rle_len() > 0 {
                        ans.push(TextDelta::Insert {
                            insert: value.to_string(),
                            attributes: if attr.0.is_empty() {
                                None
                            } else {
                                Some(attr.0.clone())
                            },
                        });
                    }
                    if *delete > 0 {
                        ans.push(TextDelta::Delete { delete: *delete });
                    }
                }
            }
        }

        ans
    }

    pub fn into_text_diff(vec: impl Iterator<Item = Self>) -> TextDiff {
        let mut delta = TextDiff::new();
        for item in vec {
            match item {
                TextDelta::Retain { retain, attributes } => {
                    delta.push_retain(retain, TextMeta(attributes.unwrap_or_default().clone()));
                }
                TextDelta::Insert { insert, attributes } => {
                    delta.push_insert(
                        StringSlice::from(insert.as_str()),
                        TextMeta(attributes.unwrap_or_default()),
                    );
                }
                TextDelta::Delete { delete } => {
                    delta.push_delete(delete);
                }
            }
        }

        delta
    }
}

#[derive(Clone)]
pub struct MapHandler {
    inner: MaybeDetached<FxHashMap<String, ValueOrHandler>>,
}

impl HandlerTrait for MapHandler {
    impl_handler_trait_common!(Map);

    fn get_value(&self) -> LoroValue {
        match &self.inner {
            MaybeDetached::Detached(m) => {
                let m = m.lock();
                let mut map = FxHashMap::default();
                for (k, v) in m.value.iter() {
                    map.insert(k.to_string(), v.to_value());
                }
                LoroValue::Map(map.into())
            }
            MaybeDetached::Attached(a) => a.get_value(),
        }
    }

    fn get_deep_value(&self) -> LoroValue {
        match &self.inner {
            MaybeDetached::Detached(m) => {
                let m = m.lock();
                let mut map = FxHashMap::default();
                for (k, v) in m.value.iter() {
                    map.insert(k.to_string(), v.to_deep_value());
                }
                LoroValue::Map(map.into())
            }
            MaybeDetached::Attached(a) => a.get_deep_value(),
        }
    }

    fn attach(
        &self,
        txn: &mut Transaction,
        parent: &BasicHandler,
        self_id: ContainerID,
    ) -> LoroResult<Self> {
        match &self.inner {
            MaybeDetached::Detached(m) => {
                let mut m = m.lock();
                let inner = create_handler(parent, self_id);
                let map = inner.into_map().unwrap();
                for (k, v) in m.value.iter() {
                    match v {
                        ValueOrHandler::Value(v) => {
                            map.insert_with_txn(txn, k, v.clone())?;
                        }
                        ValueOrHandler::Handler(h) => {
                            map.insert_container_with_txn(txn, k, h.clone())?;
                        }
                    }
                }
                m.attached = map.attached_handler().cloned();
                Ok(map)
            }
            MaybeDetached::Attached(a) => {
                let new_inner = create_handler(a, self_id);
                let ans = new_inner.into_map().unwrap();

                for (k, v) in self.get_value().into_map().unwrap().iter() {
                    if let LoroValue::Container(id) = v {
                        ans.insert_container_with_txn(txn, k, create_handler(a, id.clone()))?;
                    } else {
                        ans.insert_with_txn(txn, k, v.clone())?;
                    }
                }

                Ok(ans)
            }
        }
    }
}

impl_detached_debug!(MapHandler, "MapHandler");

#[derive(Clone)]
pub struct ListHandler {
    inner: MaybeDetached<Vec<ValueOrHandler>>,
}

#[derive(Clone)]
pub struct MovableListHandler {
    inner: MaybeDetached<Vec<ValueOrHandler>>,
}

macro_rules! impl_list_handler_trait {
    ($ty:ty, $variant:ident, $into_fn:ident) => {
        impl HandlerTrait for $ty {
            impl_handler_trait_common!($variant);

            fn get_value(&self) -> LoroValue {
                match &self.inner {
                    MaybeDetached::Detached(a) => {
                        let a = a.lock();
                        LoroValue::List(a.value.iter().map(|v| v.to_value()).collect())
                    }
                    MaybeDetached::Attached(a) => a.get_value(),
                }
            }

            fn get_deep_value(&self) -> LoroValue {
                match &self.inner {
                    MaybeDetached::Detached(a) => {
                        let a = a.lock();
                        LoroValue::List(a.value.iter().map(|v| v.to_deep_value()).collect())
                    }
                    MaybeDetached::Attached(a) => a.get_deep_value(),
                }
            }

            fn attach(
                &self,
                txn: &mut Transaction,
                parent: &BasicHandler,
                self_id: ContainerID,
            ) -> LoroResult<Self> {
                match &self.inner {
                    MaybeDetached::Detached(l) => {
                        let mut l = l.lock();
                        let list = create_handler(parent, self_id).$into_fn().unwrap();
                        for (index, v) in l.value.iter().enumerate() {
                            match v {
                                ValueOrHandler::Value(v) => {
                                    list.insert_with_txn(txn, index, v.clone())?;
                                }
                                ValueOrHandler::Handler(h) => {
                                    list.insert_container_with_txn(txn, index, h.clone())?;
                                }
                            }
                        }
                        l.attached = list.attached_handler().cloned();
                        Ok(list)
                    }
                    MaybeDetached::Attached(a) => {
                        let ans = create_handler(a, self_id).$into_fn().unwrap();

                        for (i, v) in self.get_value().into_list().unwrap().iter().enumerate() {
                            if let LoroValue::Container(id) = v {
                                ans.insert_container_with_txn(
                                    txn,
                                    i,
                                    create_handler(a, id.clone()),
                                )?;
                            } else {
                                ans.insert_with_txn(txn, i, v.clone())?;
                            }
                        }

                        Ok(ans)
                    }
                }
            }
        }
    };
}

impl_list_handler_trait!(MovableListHandler, MovableList, into_movable_list);
impl_list_handler_trait!(ListHandler, List, into_list);

impl std::fmt::Debug for MovableListHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MovableListHandler {}", self.id())
    }
}

impl_detached_debug!(ListHandler, "ListHandler");

#[derive(Clone)]
pub struct UnknownHandler {
    inner: BasicHandler,
}

impl Debug for UnknownHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UnknownHandler")
    }
}

impl UnknownHandler {
    pub fn is_deleted(&self) -> bool {
        self.inner.is_deleted()
    }

    pub fn clear(&self) -> LoroResult<()> {
        Ok(())
    }
}

impl HandlerTrait for UnknownHandler {
    fn is_attached(&self) -> bool {
        true
    }

    fn attached_handler(&self) -> Option<&BasicHandler> {
        Some(&self.inner)
    }

    fn get_value(&self) -> LoroValue {
        // The payload of an unknown container is opaque to this version of
        // Loro; expose it as `Null`, matching the public API convention in
        // `ValueOrContainer::get_deep_value` (crates/loro/src/lib.rs).
        LoroValue::Null
    }

    fn get_deep_value(&self) -> LoroValue {
        LoroValue::Null
    }

    fn kind(&self) -> ContainerType {
        self.inner.id.container_type()
    }

    fn to_handler(&self) -> Handler {
        Handler::Unknown(self.clone())
    }

    fn from_handler(h: Handler) -> Option<Self> {
        match h {
            Handler::Unknown(x) => Some(x),
            _ => None,
        }
    }

    fn attach(
        &self,
        _txn: &mut Transaction,
        _parent: &BasicHandler,
        self_id: ContainerID,
    ) -> LoroResult<Self> {
        let new_inner = create_handler(&self.inner, self_id);
        let ans = new_inner.into_unknown().unwrap();
        Ok(ans)
    }

    fn get_attached(&self) -> Option<Self> {
        Some(self.clone())
    }

    fn doc(&self) -> Option<LoroDoc> {
        Some(self.inner.doc())
    }
}

#[cfg_attr(not(all(target_arch = "wasm32", feature = "min")), derive(Debug))]
#[derive(Clone, EnumAsInner)]
pub enum Handler {
    Text(TextHandler),
    Map(MapHandler),
    List(ListHandler),
    MovableList(MovableListHandler),
    Tree(TreeHandler),
    #[cfg(feature = "counter")]
    Counter(counter::CounterHandler),
    Unknown(UnknownHandler),
}

#[cfg(all(target_arch = "wasm32", feature = "min"))]
impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("")
    }
}

impl HandlerTrait for Handler {
    fn is_attached(&self) -> bool {
        dispatch_handler!(self, |x| x.is_attached())
    }

    fn attached_handler(&self) -> Option<&BasicHandler> {
        dispatch_handler!(self, |x| x.attached_handler())
    }

    fn get_value(&self) -> LoroValue {
        dispatch_handler!(self, |x| x.get_value())
    }

    fn get_deep_value(&self) -> LoroValue {
        dispatch_handler!(self, |x| x.get_deep_value())
    }

    fn kind(&self) -> ContainerType {
        dispatch_handler!(self, |x| x.kind())
    }

    fn to_handler(&self) -> Handler {
        dispatch_handler!(self, |x| x.to_handler())
    }

    fn attach(
        &self,
        txn: &mut Transaction,
        parent: &BasicHandler,
        self_id: ContainerID,
    ) -> LoroResult<Self> {
        dispatch_handler!(self, map | x | x.attach(txn, parent, self_id))
    }

    fn get_attached(&self) -> Option<Self> {
        dispatch_handler!(self, opt_map | x | x.get_attached())
    }

    fn from_handler(h: Handler) -> Option<Self> {
        Some(h)
    }

    fn doc(&self) -> Option<LoroDoc> {
        dispatch_handler!(self, |x| x.doc())
    }
}

/// The parent map is already a mergeable container whose ancestors' names together reach
/// [`loro_common::MAX_MERGEABLE_ANCESTOR_NAME_BYTES`].
fn mergeable_too_deep_error(parent: &ContainerID) -> LoroError {
    LoroError::ArgErr(
        format!(
            "Cannot create a mergeable child of {parent}: mergeable containers are nested \
             too deeply (their names exceed {} bytes together)",
            loro_common::MAX_MERGEABLE_ANCESTOR_NAME_BYTES
        )
        .into_boxed_str(),
    )
}

impl Handler {
    fn apply_map_container_diff_value(
        map: &MapHandler,
        key: &str,
        old_id: ContainerID,
        on_container_remap: &mut dyn FnMut(ContainerID, ContainerID),
        full_state_targets: &mut FxHashSet<ContainerID>,
    ) -> LoroResult<()> {
        if old_id.is_mergeable() {
            let parent_id = map.id();
            let kind = old_id.container_type();
            let new_id = ContainerID::new_mergeable(&parent_id, key, kind);
            if !new_id.is_mergeable() {
                return Err(mergeable_too_deep_error(&parent_id));
            }
            let marker = loro_common::mergeable_marker(&parent_id, key, kind);
            map.insert_without_skipping(key, marker)?;
            // The deterministic cid may still hold hidden state, while the child's diff in
            // this batch is its full target state. Reconcile instead of appending.
            full_state_targets.insert(new_id.clone());
            on_container_remap(old_id, new_id);
            return Ok(());
        }

        let new_h = map.insert_container(key, Handler::new_unattached(old_id.container_type())?)?;
        let new_id = new_h.id();
        on_container_remap(old_id, new_id);
        Ok(())
    }

    pub(crate) fn new_attached(id: ContainerID, doc: LoroDoc) -> Self {
        Self::new_attached_with_doc(id, HandlerDoc::Direct(doc))
    }

    #[inline]
    pub(crate) fn new_attached_with_idx(
        id: ContainerID,
        container_idx: ContainerIdx,
        doc: LoroDoc,
    ) -> Self {
        Self::new_attached_inner(id, container_idx, HandlerDoc::Direct(doc))
    }

    fn new_attached_with_doc(id: ContainerID, doc: HandlerDoc) -> Self {
        let container_idx = doc.arena.register_container(&id);
        Self::new_attached_inner(id, container_idx, doc)
    }

    #[inline]
    fn new_attached_inner(id: ContainerID, container_idx: ContainerIdx, doc: HandlerDoc) -> Self {
        let kind = id.container_type();
        let handler = BasicHandler {
            container_idx,
            id,
            doc,
        };

        match kind {
            ContainerType::Map => Self::Map(MapHandler {
                inner: handler.into(),
            }),
            ContainerType::List => Self::List(ListHandler {
                inner: handler.into(),
            }),
            ContainerType::Tree => Self::Tree(TreeHandler {
                inner: handler.into(),
            }),
            ContainerType::Text => Self::Text(TextHandler {
                inner: handler.into(),
            }),
            ContainerType::MovableList => Self::MovableList(MovableListHandler {
                inner: handler.into(),
            }),
            #[cfg(feature = "counter")]
            ContainerType::Counter => Self::Counter(counter::CounterHandler {
                inner: handler.into(),
            }),
            ContainerType::Unknown(_) => Self::Unknown(UnknownHandler { inner: handler }),
        }
    }

    /// Errors on [ContainerType::Unknown]: this version cannot create a
    /// container of a type it doesn't know.
    pub(crate) fn new_unattached(kind: ContainerType) -> LoroResult<Self> {
        Ok(match kind {
            ContainerType::Text => Self::Text(TextHandler::new_detached()),
            ContainerType::Map => Self::Map(MapHandler::new_detached()),
            ContainerType::List => Self::List(ListHandler::new_detached()),
            ContainerType::Tree => Self::Tree(TreeHandler::new_detached()),
            ContainerType::MovableList => Self::MovableList(MovableListHandler::new_detached()),
            #[cfg(feature = "counter")]
            ContainerType::Counter => Self::Counter(counter::CounterHandler::new_detached()),
            ContainerType::Unknown(_) => return Err(unknown_container_creation_err(kind)),
        })
    }

    pub fn id(&self) -> ContainerID {
        dispatch_handler!(self, |x| x.id())
    }

    pub(crate) fn container_idx(&self) -> ContainerIdx {
        dispatch_handler!(self, |x| x.idx())
    }

    pub fn c_type(&self) -> ContainerType {
        self.kind()
    }

    /// `revived_full_state`: gets the metadata map of each node a tree `Create`
    /// finds in this doc, whose entry in the batch is then a full state to
    /// align with what the node kept. `None` for a batch of changes
    /// (`DiffBatchMode::Changes`), where such a node keeps its metadata as it is.
    pub(crate) fn apply_diff(
        &self,
        diff: Diff,
        container_remap: &mut FxHashMap<ContainerID, ContainerID>,
        full_state_targets: &mut FxHashSet<ContainerID>,
        mut revived_full_state: Option<&mut FxHashSet<ContainerID>>,
    ) -> LoroResult<()> {
        // In this method we will not clone the values of the containers if
        // they are remapped. It's the caller's duty to do so
        let on_container_remap = &mut |old_id, new_id| {
            if old_id != new_id {
                container_remap.insert(old_id, new_id);
            }
        };
        macro_rules! expect_diff {
            ($variant:ident, $name:literal) => {
                match diff {
                    crate::event::Diff::$variant(d) => d,
                    _ => {
                        return Err(LoroError::DecodeError(
                            concat!("Invalid diff type for ", $name, " container").into(),
                        ));
                    }
                }
            };
        }
        match self {
            Self::Map(x) => {
                let diff = expect_diff!(Map, "map");
                // In an undo/redo step each write restores what the entry's
                // op wrote, and is recorded so (`txn::RestoreRecorder`). Only
                // such a step applies changes with a recording transaction.
                let doc = revived_full_state.is_none().then(|| x.doc()).flatten();
                for (key, value) in diff.updated.into_iter() {
                    let restored =
                        (value.idlp.lamport != loro_common::Lamport::MAX).then_some(value.idlp);
                    let write = || match value.value {
                        Some(v) => match v.container_id() {
                            Some(old_id) => Self::apply_map_container_diff_value(
                                x,
                                &key,
                                old_id,
                                on_container_remap,
                                full_state_targets,
                            ),
                            None => x.insert_without_skipping(&key, v.into_value().unwrap()),
                        },
                        None => x.delete(&key),
                    };
                    match (&doc, restored) {
                        (Some(doc), Some(_)) => {
                            doc.with_undo_restores(crate::txn::Restores::value(restored), write)?
                        }
                        _ => write()?,
                    }
                }
            }
            Self::Text(x) => {
                let delta = expect_diff!(Text, "text");
                x.apply_delta(&TextDelta::from_text_diff(delta.iter()))?;
            }
            Self::List(x) => {
                let delta = expect_diff!(List, "list");
                x.apply_delta(delta, on_container_remap)?;
            }
            Self::MovableList(x) => {
                let delta = expect_diff!(List, "movable list");
                x.apply_delta(delta, container_remap)?;
            }
            Self::Tree(x) => {
                fn remap_tree_id(
                    id: &mut TreeID,
                    container_remap: &FxHashMap<ContainerID, ContainerID>,
                ) {
                    let (map_id, remapped) = crate::loro::resolve_container_remap(
                        id.associated_meta_container(),
                        container_remap,
                    );
                    if remapped {
                        let (peer, counter, _) = map_id.as_normal().unwrap();
                        *id = TreeID::new(*peer, *counter);
                    }
                }
                let tree_diff = expect_diff!(Tree, "tree");
                // In an undo/redo step a move that puts a node back restores
                // an earlier op's placement, and is recorded so.
                let undo_doc = revived_full_state.is_none().then(|| x.doc()).flatten();
                fn placing<R>(
                    doc: &Option<LoroDoc>,
                    node: TreeID,
                    write: impl FnOnce() -> LoroResult<R>,
                ) -> LoroResult<R> {
                    match doc {
                        Some(doc) => doc.with_undo_tree_restores(node, write),
                        None => write(),
                    }
                }
                for diff in tree_diff.diff {
                    // The node as the batch names it; `target` may become its copy.
                    let named = diff.target;
                    let mut target = diff.target;
                    let is_create = matches!(diff.action, TreeExternalDiff::Create { .. });
                    match diff.action {
                        TreeExternalDiff::Create {
                            mut parent,
                            position,
                            ..
                        }
                        | TreeExternalDiff::Move {
                            mut parent,
                            position,
                            ..
                        } => {
                            if let TreeParentId::Node(p) = &mut parent {
                                remap_tree_id(p, container_remap)
                            }
                            remap_tree_id(&mut target, container_remap);
                            if x.is_node_unexist(&target) {
                                let new_target = x.__internal__next_tree_id();
                                if placing(&undo_doc, named, || {
                                    x.create_at_with_target_for_apply_diff(
                                        parent, position, new_target,
                                    )
                                })? {
                                    container_remap.insert(
                                        target.associated_meta_container(),
                                        new_target.associated_meta_container(),
                                    );
                                }
                            } else if x.is_node_deleted(&target)? {
                                // The node was deleted: bring it back so it keeps its id,
                                // metadata and children (loro-dev/loro#1212).
                                // A `Move` does not carry metadata, so only `Create` marks
                                // the map as a full state (loro-dev/loro#1311).
                                if placing(&undo_doc, named, || {
                                    x.revive_for_apply_diff(parent, position, target)
                                })? && is_create
                                {
                                    if let Some(metas) = revived_full_state.as_deref_mut() {
                                        metas.insert(target.associated_meta_container());
                                    }
                                }
                            } else {
                                // Target is already alive (e.g., a concurrent move kept a
                                // deleted parent's child alive): move it back instead of
                                // creating a new node.
                                placing(&undo_doc, named, || {
                                    x.move_at_with_target_for_apply_diff(parent, position, target)
                                })?;
                                // A `Create` carries full metadata; align rather than append
                                // (loro-dev/loro#1361).
                                if is_create {
                                    if let Some(metas) = revived_full_state.as_deref_mut() {
                                        metas.insert(target.associated_meta_container());
                                    }
                                }
                            }
                        }
                        TreeExternalDiff::Delete { .. } => {
                            remap_tree_id(&mut target, container_remap);
                            if !x.is_node_deleted(&target)? {
                                x.delete(target)?;
                            }
                        }
                    }
                }
            }
            #[cfg(feature = "counter")]
            Self::Counter(x) => {
                let delta = expect_diff!(Counter, "counter");
                x.increment(delta)?;
            }
            Self::Unknown(_) => {
                // do nothing
            }
        }

        Ok(())
    }

    pub fn clear(&self) -> LoroResult<()> {
        dispatch_handler!(self, |x| x.clear())
    }
}

#[derive(Clone, EnumAsInner, Debug)]
pub enum ValueOrHandler {
    Value(LoroValue),
    Handler(Handler),
}

impl ValueOrHandler {
    pub(crate) fn from_value(value: LoroValue, doc: &Arc<LoroDocInner>) -> Self {
        if let LoroValue::Container(c) = value {
            ValueOrHandler::Handler(Handler::new_attached(c, LoroDoc::from_inner(doc.clone())))
        } else {
            ValueOrHandler::Value(value)
        }
    }

    pub(crate) fn container_id(&self) -> Option<ContainerID> {
        match self {
            Self::Value(LoroValue::Container(id)) => Some(id.clone()),
            Self::Handler(h) => Some(h.id()),
            Self::Value(_) => None,
        }
    }

    pub(crate) fn to_value(&self) -> LoroValue {
        match self {
            Self::Value(v) => v.clone(),
            Self::Handler(h) => LoroValue::Container(h.id().clone()),
        }
    }

    pub(crate) fn to_deep_value(&self) -> LoroValue {
        match self {
            Self::Value(v) => v.clone(),
            Self::Handler(h) => h.get_deep_value(),
        }
    }
}

impl From<LoroValue> for ValueOrHandler {
    fn from(value: LoroValue) -> Self {
        ValueOrHandler::Value(value)
    }
}

macro_rules! with_richtext_state {
    ($self:expr, |$s:ident| $body:expr) => {
        match &$self.inner {
            MaybeDetached::Detached(t) => {
                let t = t.lock();
                let $s = &t.value;
                $body
            }
            MaybeDetached::Attached(a) => a.with_state(|state| {
                let $s = state.as_richtext_state_mut().unwrap().inner_mut();
                $body
            }),
        }
    };
}

macro_rules! with_richtext_or_cached_str {
    ($self:expr, $force_state:expr, |$s:ident| $state_body:expr, |$a:ident| $cached_body:expr) => {
        match &$self.inner {
            MaybeDetached::Detached(t) => {
                let t = t.lock();
                let $s = &t.value;
                $state_body
            }
            MaybeDetached::Attached(a) if a.has_decoded_state() || $force_state => {
                a.with_state(|state| {
                    let $s = state.as_richtext_state_mut().unwrap().inner_mut();
                    $state_body
                })
            }
            MaybeDetached::Attached($a) => $cached_body,
        }
    };
}

impl TextHandler {
    /// Create a new container that is detached from the document.
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    pub fn new_detached() -> Self {
        Self {
            inner: MaybeDetached::new_detached(RichtextState::default()),
        }
    }

    /// Get the version id of the richtext
    ///
    /// This can be used to detect whether the richtext is changed
    pub fn version_id(&self) -> Option<usize> {
        self.inner.with_attached_state(None, |state| {
            Some(state.as_richtext_state().unwrap().get_version_id())
        })
    }

    pub fn get_richtext_value(&self) -> LoroValue {
        with_richtext_state!(self, |s| s.get_richtext_value())
    }

    pub fn is_empty(&self) -> bool {
        with_richtext_or_cached_str!(self, false, |s| s.is_empty(), |a| a
            .get_value()
            .as_string()
            .unwrap()
            .is_empty())
    }

    pub fn len_utf8(&self) -> usize {
        self.len(PosType::Bytes)
    }

    pub fn len_utf16(&self) -> usize {
        self.len(PosType::Utf16)
    }

    pub fn len_unicode(&self) -> usize {
        self.len(PosType::Unicode)
    }

    /// if `wasm` feature is enabled, it is a UTF-16 length
    /// otherwise, it is a Unicode length
    pub fn len_event(&self) -> usize {
        self.len(normalize_pos_type(PosType::Event))
    }

    fn len(&self, pos_type: PosType) -> usize {
        match &self.inner {
            MaybeDetached::Detached(t) => t.lock().value.len(pos_type),
            MaybeDetached::Attached(a) => {
                a.with_doc_state(|state| state.get_text_len(a.container_idx, pos_type))
            }
        }
    }

    fn validate_text_boundary(&self, pos: usize, pos_type: PosType) -> LoroResult<()> {
        with_richtext_or_cached_str!(self, false, |s| s.validate_boundary(pos, pos_type), |a| {
            let norm = normalize_pos_type(pos_type);
            if !matches!(norm, PosType::Bytes | PosType::Utf16) {
                return Ok(());
            }
            let value = a.get_value();
            let s = value.as_string().unwrap();
            let invalid = match norm {
                PosType::Bytes => pos <= s.len() && !s.is_char_boundary(pos),
                PosType::Utf16 => matches!(
                    str_pos_metrics(s, pos, PosType::Utf16),
                    Some(StrPosMetrics {
                        exact_boundary: false,
                        ..
                    })
                ),
                _ => unreachable!(),
            };
            if invalid {
                return Err(text_boundary_error(pos, norm));
            }
            Ok(())
        })
    }

    pub fn diagnose(&self) {
        with_richtext_state!(self, |s| s.diagnose());
    }

    pub fn iter(&self, mut callback: impl FnMut(&str) -> bool) {
        // Do not call user callbacks while holding the state lock; callbacks may re-enter Loro.
        let spans: Vec<String> = with_richtext_state!(self, |s| {
            s.iter_chunk()
                .filter_map(|span| match span {
                    RichtextStateChunk::Text(t) => Some(t.as_str().to_owned()),
                    RichtextStateChunk::Style { .. } => None,
                })
                .collect()
        });

        for span in spans {
            if !callback(span.as_str()) {
                return;
            }
        }
    }

    /// Get a character at `pos` in the coordinate system specified by `pos_type`.
    pub fn char_at(&self, pos: usize, pos_type: PosType) -> LoroResult<char> {
        let len = self.len(pos_type);
        if pos >= len {
            return Err(out_of_bound(pos, len));
        }
        with_richtext_or_cached_str!(
            self,
            pos_type == PosType::Entity,
            |s| {
                let event_pos = match pos_type {
                    PosType::Event => pos,
                    _ => s.index_to_event_index(pos, pos_type),
                };
                s.get_char_by_event_index(event_pos)
                    .map_err(|()| out_of_bound(pos, len))
            },
            |a| text_char_at(a.get_value().as_string().unwrap(), pos, pos_type)
        )
    }

    /// `start_index` and `end_index` are Event Index:
    ///
    /// - if feature="wasm", pos is a UTF-16 index
    /// - if feature!="wasm", pos is a Unicode index
    ///
    pub fn slice(
        &self,
        start_index: usize,
        end_index: usize,
        pos_type: PosType,
    ) -> LoroResult<String> {
        if end_index < start_index {
            return Err(LoroError::EndIndexLessThanStartIndex {
                start: start_index,
                end: end_index,
            });
        }
        if start_index == end_index {
            return Ok(String::new());
        }

        let oob = |pos, len| out_of_bound(pos, len);
        with_richtext_or_cached_str!(
            self,
            pos_type == PosType::Entity,
            |s| {
                let len = s.len(pos_type);
                if end_index > len {
                    Err(oob(end_index, len))
                } else {
                    let (start, end) = match pos_type {
                        PosType::Event => (start_index, end_index),
                        _ => (
                            s.index_to_event_index(start_index, pos_type),
                            s.index_to_event_index(end_index, pos_type),
                        ),
                    };
                    s.get_text_slice_by_event_index(start, end - start)
                }
            },
            |a| text_slice(
                a.get_value().as_string().unwrap(),
                start_index,
                end_index,
                pos_type,
            )
            .map_err(|err| match err {
                LoroError::OutOfBound { pos, len, .. } => oob(pos, len),
                err => err,
            })
        )
    }

    pub fn slice_utf16(&self, start_index: usize, end_index: usize) -> LoroResult<String> {
        self.slice(start_index, end_index, PosType::Utf16)
    }

    pub fn slice_delta(
        &self,
        start_index: usize,
        end_index: usize,
        pos_type: PosType,
    ) -> LoroResult<Vec<TextDelta>> {
        if end_index < start_index {
            return Err(LoroError::EndIndexLessThanStartIndex {
                start: start_index,
                end: end_index,
            });
        }
        if start_index == end_index {
            return Ok(Vec::new());
        }

        let len = self.len(pos_type);
        if end_index > len {
            return Err(out_of_bound(end_index, len));
        }
        self.validate_text_boundary(start_index, pos_type)?;
        self.validate_text_boundary(end_index, pos_type)?;

        let ans = with_richtext_state!(self, |s| s.slice_delta(start_index, end_index, pos_type))?;
        Ok(ans
            .into_iter()
            .map(|(s, a)| TextDelta::Insert {
                insert: s,
                attributes: a.to_option_map_without_null_value(),
            })
            .collect())
    }

    /// `pos` is a Event Index:
    ///
    /// - if feature="wasm", pos is a UTF-16 index
    /// - if feature!="wasm", pos is a Unicode index
    ///
    /// This method requires auto_commit to be enabled.
    pub fn splice(&self, pos: usize, len: usize, s: &str, pos_type: PosType) -> LoroResult<String> {
        let end = checked_range_end(pos, len, self.len(pos_type))?;
        let x = self.slice(pos, end, pos_type)?;
        self.delete(pos, len, pos_type)?;
        self.insert(pos, s, pos_type)?;
        Ok(x)
    }

    pub fn splice_utf8(&self, pos: usize, len: usize, s: &str) -> LoroResult<()> {
        // let x = self.slice(pos, pos + len)?;
        self.delete_utf8(pos, len)?;
        self.insert_utf8(pos, s)?;
        Ok(())
    }

    pub fn splice_utf16(&self, pos: usize, len: usize, s: &str) -> LoroResult<()> {
        self.delete(pos, len, PosType::Utf16)?;
        self.insert(pos, s, PosType::Utf16)?;
        Ok(())
    }

    /// Insert text at `pos` using the given `pos_type` coordinate system.
    ///
    /// This method requires auto_commit to be enabled.
    pub fn insert(&self, pos: usize, s: &str, pos_type: PosType) -> LoroResult<()> {
        match &self.inner {
            MaybeDetached::Detached(t) => {
                let mut t = t.lock();
                let len = t.value.len(pos_type);
                if pos > len {
                    return Err(out_of_bound(pos, len));
                }
                t.value.validate_boundary(pos, pos_type)?;
                let (index, _) = t
                    .value
                    .get_entity_index_for_text_insert(pos, pos_type)
                    .unwrap();
                t.value.insert_at_entity_index(
                    index,
                    BytesSlice::from_bytes(s.as_bytes()),
                    IdFull::NONE_ID,
                );
                Ok(())
            }
            MaybeDetached::Attached(a) => {
                if s.is_empty() {
                    let len = self.len(pos_type);
                    if pos > len {
                        return Err(out_of_bound(pos, len));
                    }
                    self.validate_text_boundary(pos, pos_type)?;
                    return Ok(());
                }

                a.with_txn(|txn| self.insert_with_txn(txn, pos, s, pos_type))
            }
        }
    }

    pub fn insert_utf8(&self, pos: usize, s: &str) -> LoroResult<()> {
        self.insert(pos, s, PosType::Bytes)
    }

    pub fn insert_utf16(&self, pos: usize, s: &str) -> LoroResult<()> {
        self.insert(pos, s, PosType::Utf16)
    }

    pub fn insert_unicode(&self, pos: usize, s: &str) -> LoroResult<()> {
        self.insert(pos, s, PosType::Unicode)
    }

    /// Insert text within an existing transaction using the provided `pos_type`.
    pub fn insert_with_txn(
        &self,
        txn: &mut Transaction,
        pos: usize,
        s: &str,
        pos_type: PosType,
    ) -> LoroResult<()> {
        self.insert_with_txn_and_attr(txn, pos, s, None, pos_type)?;
        Ok(())
    }

    pub fn insert_with_txn_utf8(
        &self,
        txn: &mut Transaction,
        pos: usize,
        s: &str,
    ) -> LoroResult<()> {
        self.insert_with_txn(txn, pos, s, PosType::Bytes)
    }

    /// Delete a span using the coordinate system described by `pos_type`.
    ///
    /// This method requires auto_commit to be enabled.
    pub fn delete(&self, pos: usize, len: usize, pos_type: PosType) -> LoroResult<()> {
        if len == 0 {
            return Ok(());
        }

        self.inner.edit_with_txn(
            |rt| {
                let end = checked_range_end(pos, len, rt.len(pos_type))?;
                rt.validate_boundary(pos, pos_type)?;
                rt.validate_boundary(end, pos_type)?;
                let ranges = rt.get_text_entity_ranges(pos, len, pos_type)?;
                for range in ranges.iter().rev() {
                    rt.drain_by_entity_index(range.entity_start, range.entity_len(), None);
                }
                Ok(())
            },
            |txn| self.delete_with_txn(txn, pos, len, pos_type),
        )
    }

    pub fn delete_utf8(&self, pos: usize, len: usize) -> LoroResult<()> {
        self.delete(pos, len, PosType::Bytes)
    }

    pub fn delete_utf16(&self, pos: usize, len: usize) -> LoroResult<()> {
        self.delete(pos, len, PosType::Utf16)
    }

    pub fn delete_unicode(&self, pos: usize, len: usize) -> LoroResult<()> {
        self.delete(pos, len, PosType::Unicode)
    }

    /// If attr is specified, it will be used as the attribute of the inserted text.
    /// It will override the existing attribute of the text.
    fn insert_with_txn_and_attr(
        &self,
        txn: &mut Transaction,
        pos: usize,
        s: &str,
        attr: Option<&FxHashMap<String, LoroValue>>,
        pos_type: PosType,
    ) -> Result<Vec<(InternalString, LoroValue)>, LoroError> {
        if s.is_empty() {
            return Ok(Vec::new());
        }

        let inner = self.inner.try_attached_state()?;
        let (entity_index, event_index, styles) = inner.with_state(|state| {
            let rt = state.as_richtext_state_mut().unwrap().inner_mut();

            // Bounds check
            if pos_type != PosType::Entity {
                let len = rt.len(pos_type);
                if pos > len {
                    return Err(out_of_bound(pos, len));
                }
            }

            // Boundary validation inside the same lock
            rt.validate_boundary(pos, pos_type)?;

            // Fast path: plain-text insert into a style-free document.
            if attr.is_none_or(|a| a.is_empty())
                && !rt.has_style_anchors()
                && normalize_pos_type(pos_type) == normalize_pos_type(PosType::Event)
            {
                if cfg!(not(feature = "wasm")) {
                    return Ok((pos, pos, StyleMeta::default()));
                }
                let (entity_index, _) = rt
                    .get_entity_index_for_text_insert(pos, pos_type)
                    .map_err(|_| LoroError::UTF16InUnicodeCodePoint { pos })?;
                return Ok((entity_index, pos, StyleMeta::default()));
            }

            let (entity_index, cursor) = rt
                .get_entity_index_for_text_insert(pos, pos_type)
                .map_err(|_| text_boundary_error(pos, pos_type))?;
            let event_index = if let Some(cursor) = cursor {
                if pos_type == PosType::Event {
                    debug_assert_eq!(
                        rt.cursor_to_event_index_cached(cursor),
                        pos,
                        "pos={} cursor={:?} state={:#?}",
                        pos,
                        cursor,
                        &rt
                    );
                    pos
                } else {
                    rt.cursor_to_event_index_cached(cursor)
                }
            } else {
                assert_eq!(entity_index, 0);
                0
            };
            let styles = rt.get_styles_at_entity_index_for_insert(entity_index);
            Ok((entity_index, event_index, styles))
        })?;

        let mut override_styles = Vec::new();
        if let Some(attr) = attr {
            // current styles
            let map: FxHashMap<_, _> = styles.iter().map(|x| (x.0.clone(), x.1.data)).collect();
            for (key, style) in map.iter() {
                match attr.get(key.deref()) {
                    Some(v) if v == style => {}
                    new_style_value => {
                        // need to override
                        let new_style_value = new_style_value.cloned().unwrap_or(LoroValue::Null);
                        override_styles.push((key.clone(), new_style_value));
                    }
                }
            }

            for (key, style) in attr.iter() {
                let key = key.as_str().into();
                if !map.contains_key(&key) {
                    override_styles.push((key, style.clone()));
                }
            }
        }

        let (unicode_len, utf16_len) = text_units(s);
        let event_len = if cfg!(feature = "wasm") {
            utf16_len
        } else {
            unicode_len
        };

        txn.apply_local_op(
            inner.container_idx,
            crate::op::RawOpContent::List(crate::container::list::list_op::ListOp::Insert {
                slice: ListSlice::RawStr {
                    str: Cow::Borrowed(s),
                    unicode_len,
                },
                pos: entity_index,
            }),
            EventHint::InsertText {
                pos: event_index as u32,
                styles,
                unicode_len: unicode_len as u32,
                event_len: event_len as u32,
            },
            &inner.doc,
        )?;

        Ok(override_styles)
    }

    /// Delete text within a transaction using the specified `pos_type`.
    pub fn delete_with_txn(
        &self,
        txn: &mut Transaction,
        pos: usize,
        len: usize,
        pos_type: PosType,
    ) -> LoroResult<()> {
        if len == 0 {
            return Ok(());
        }

        let inner = self.inner.try_attached_state()?;
        let pre_validated = !inner.has_decoded_state();
        if pre_validated {
            let text_len = self.len(pos_type);
            let end = checked_range_end(pos, len, text_len)
                .inspect_err(|_| error!("pos={} len={} len={}", pos, len, text_len))?;
            self.validate_text_boundary(pos, pos_type)?;
            self.validate_text_boundary(end, pos_type)?;
        }
        let mut event_pos = 0;
        let mut event_len = 0;
        let ranges = inner.with_state(|state| {
            let rt = state.as_richtext_state_mut().unwrap().inner_mut();
            let text_len = rt.len(pos_type);
            let end = checked_range_end(pos, len, text_len)
                .inspect_err(|_| error!("pos={} len={} len={}", pos, len, text_len))?;

            if !pre_validated {
                rt.validate_boundary(pos, pos_type)?;
                rt.validate_boundary(end, pos_type)?;
            }

            // On non-wasm, Event == Unicode; on wasm, Event == Utf16.
            // Style anchors have zero length in both coordinate systems.
            if normalize_pos_type(pos_type) == normalize_pos_type(PosType::Event) {
                event_pos = pos;
                event_len = len;
            } else {
                event_pos = rt.index_to_event_index(pos, pos_type);
                let event_end = rt.index_to_event_index(end, pos_type);
                event_len = event_end - event_pos;
            }

            rt.get_text_entity_ranges(event_pos, event_len, PosType::Event)
        })?;

        //debug_assert_eq!(ranges.iter().map(|x| x.event_len).sum::<usize>(), len);
        let pos = event_pos as isize;
        let len = event_len as isize;
        let mut event_end = pos + len;
        for range in ranges.iter().rev() {
            let event_start = event_end - range.event_len as isize;
            txn.apply_local_op(
                inner.container_idx,
                crate::op::RawOpContent::List(ListOp::Delete(DeleteSpanWithId::new(
                    range.id_start,
                    range.entity_start as isize,
                    range.entity_len() as isize,
                ))),
                EventHint::DeleteText {
                    span: DeleteSpan {
                        pos: event_start,
                        signed_len: range.event_len as isize,
                    },
                    unicode_len: range.entity_len(),
                },
                &inner.doc,
            )?;
            event_end = event_start;
        }

        Ok(())
    }

    /// `start` and `end` are interpreted using `pos_type`.
    ///
    /// This method requires auto_commit to be enabled.
    pub fn mark(
        &self,
        start: usize,
        end: usize,
        key: impl Into<InternalString>,
        value: LoroValue,
        pos_type: PosType,
    ) -> LoroResult<()> {
        self.inner.edit_with_txn_arg(
            (key, value),
            |rt, (key, value)| self.mark_for_detached(rt, key, &value, start, end, pos_type),
            |txn, (key, value)| self.mark_with_txn(txn, start, end, key, value, pos_type),
        )
    }

    fn mark_for_detached(
        &self,
        state: &mut RichtextState,
        key: impl Into<InternalString>,
        value: &LoroValue,
        start: usize,
        end: usize,
        pos_type: PosType,
    ) -> Result<(), LoroError> {
        let key: InternalString = key.into();
        let is_delete = matches!(value, &LoroValue::Null);
        if start >= end {
            return Err(loro_common::LoroError::ArgErr(
                "Start must be less than end".to_string().into_boxed_str(),
            ));
        }
        ensure_no_regular_container_value(value)?;

        let len = state.len(pos_type);
        if end > len {
            return Err(out_of_bound(end, len));
        }
        let (entity_range, styles) =
            state.get_entity_range_and_text_styles_at_range(start..end, pos_type);
        // `styles` is None when the range spans multiple style ranges; fall
        // back to scanning them so redundant marks are still skipped instead
        // of accumulating style anchors.
        let already_applied = styles.map(|styles| styles.has_key_value(&key, value));
        let already_applied = match already_applied {
            Some(applied) => applied,
            None => state.range_has_style_key_value(entity_range.clone(), &key, value),
        };
        if already_applied {
            return Ok(());
        }

        let missing_style_key = is_delete
            && !state.range_has_style_key(entity_range.clone(), &StyleKey::Key(key.clone()));

        if missing_style_key {
            return Ok(());
        }

        let style_op = Arc::new(StyleOp {
            lamport: 0,
            peer: 0,
            cnt: 0,
            key,
            value: value.clone(),
            // TODO: describe this behavior in the document
            info: if is_delete {
                TextStyleInfoFlag::BOLD.to_delete()
            } else {
                TextStyleInfoFlag::BOLD
            },
        });
        state.mark_with_entity_index(entity_range, style_op);
        Ok(())
    }

    /// `start` and `end` are interpreted using `pos_type`.
    pub fn unmark(
        &self,
        start: usize,
        end: usize,
        key: impl Into<InternalString>,
        pos_type: PosType,
    ) -> LoroResult<()> {
        self.mark(start, end, key, LoroValue::Null, pos_type)
    }

    /// `start` and `end` are interpreted using `pos_type`.
    pub fn mark_with_txn(
        &self,
        txn: &mut Transaction,
        start: usize,
        end: usize,
        key: impl Into<InternalString>,
        value: LoroValue,
        pos_type: PosType,
    ) -> LoroResult<()> {
        if start >= end {
            return Err(loro_common::LoroError::ArgErr(
                "Start must be less than end".to_string().into_boxed_str(),
            ));
        }
        ensure_no_regular_container_value(&value)?;

        let inner = self.inner.try_attached_state()?;
        let key: InternalString = key.into();
        let is_delete = matches!(&value, &LoroValue::Null);

        let mut doc_state = inner.doc.state.lock();
        let (entity_range, skip, missing_style_key, event_start, event_end) = doc_state
            .with_state_mut(inner.container_idx, |state| {
                let state = state.as_richtext_state_mut().unwrap().inner_mut();
                let len = state.len(pos_type);
                if end > len {
                    return Err(out_of_bound(end, len));
                }

                let event_start = state.index_to_event_index(start, pos_type);
                let event_end = state.index_to_event_index(end, pos_type);
                let (entity_range, styles) =
                    state.get_entity_range_and_text_styles_at_range(start..end, pos_type);

                // `styles` is None when the range spans multiple style
                // ranges; fall back to scanning them so redundant marks are
                // still skipped instead of accumulating style anchors.
                let skip = match styles.map(|styles| styles.has_key_value(&key, &value)) {
                    Some(skip) => skip,
                    None => state.range_has_style_key_value(entity_range.clone(), &key, &value),
                };
                let missing_style_key = is_delete
                    && !state
                        .range_has_style_key(entity_range.clone(), &StyleKey::Key(key.clone()));

                Ok((
                    entity_range,
                    skip,
                    missing_style_key,
                    event_start,
                    event_end,
                ))
            })?;

        if skip || missing_style_key {
            return Ok(());
        }

        let entity_start = entity_range.start;
        let entity_end = entity_range.end;
        let style_config = doc_state.config.text_style_config.read();
        let flag = if is_delete {
            style_config
                .get_style_flag_for_unmark(&key)
                .ok_or_else(|| LoroError::StyleConfigMissing(key.clone()))?
        } else {
            style_config
                .get_style_flag(&key)
                .ok_or_else(|| LoroError::StyleConfigMissing(key.clone()))?
        };

        drop(style_config);
        drop(doc_state);
        txn.apply_local_op(
            inner.container_idx,
            crate::op::RawOpContent::List(ListOp::StyleStart {
                start: entity_start as u32,
                end: entity_end as u32,
                key: key.clone(),
                value: value.clone(),
                info: flag,
            }),
            EventHint::Mark {
                start: event_start as u32,
                end: event_end as u32,
                style: crate::container::richtext::Style { key, data: value },
            },
            &inner.doc,
        )?;

        txn.apply_local_op(
            inner.container_idx,
            crate::op::RawOpContent::List(ListOp::StyleEnd),
            EventHint::MarkEnd,
            &inner.doc,
        )?;

        Ok(())
    }

    pub fn check(&self) {
        with_richtext_state!(self, |s| s
            .check_consistency_between_content_and_style_ranges());
    }

    pub fn apply_delta(&self, delta: &[TextDelta]) -> LoroResult<()> {
        self.inner.edit_with_txn(
            |_| {
                // TODO: implement
                Err(LoroError::NotImplemented(
                    "`apply_delta` on a detached text container",
                ))
            },
            |txn| self.apply_delta_with_txn(txn, delta),
        )
    }

    pub fn apply_delta_with_txn(
        &self,
        txn: &mut Transaction,
        delta: &[TextDelta],
    ) -> LoroResult<()> {
        let mut index: usize = 0;
        struct PendingMark {
            start: usize,
            end: usize,
            attributes: FxHashMap<InternalString, LoroValue>,
        }
        let mut marks: Vec<PendingMark> = Vec::new();
        let empty_attr: FxHashMap<String, LoroValue> = FxHashMap::default();
        let checked_delta_index_end = |index: usize, len: usize| -> LoroResult<usize> {
            index
                .checked_add(len)
                .ok_or_else(|| out_of_bound(usize::MAX, self.len_event()))
        };
        for d in delta {
            match d {
                TextDelta::Insert { insert, attributes } => {
                    let insert_len = event_len(insert.as_str());
                    if insert_len == 0 {
                        continue;
                    }

                    let attr_ref = attributes.as_ref().unwrap_or(&empty_attr);
                    let end = checked_delta_index_end(index, insert_len)?;
                    let override_styles = self.insert_with_txn_and_attr(
                        txn,
                        index,
                        insert.as_str(),
                        Some(attr_ref),
                        PosType::Event,
                    )?;

                    if !override_styles.is_empty() {
                        let mut pending_mark = PendingMark {
                            start: index,
                            end,
                            attributes: FxHashMap::with_capacity_and_hasher(
                                override_styles.len(),
                                Default::default(),
                            ),
                        };
                        for (key, value) in override_styles {
                            pending_mark.attributes.insert(key, value);
                        }
                        marks.push(pending_mark);
                    }
                    index = end;
                }
                TextDelta::Delete { delete } => {
                    self.delete_with_txn(txn, index, *delete, PosType::Event)?;
                }
                TextDelta::Retain { attributes, retain } => {
                    let end = checked_delta_index_end(index, *retain)?;
                    match attributes {
                        Some(attr) if !attr.is_empty() => {
                            let mut pending_mark = PendingMark {
                                start: index,
                                end,
                                attributes: FxHashMap::with_capacity_and_hasher(
                                    attr.len(),
                                    Default::default(),
                                ),
                            };
                            for (key, value) in attr {
                                pending_mark
                                    .attributes
                                    .insert(key.deref().into(), value.clone());
                            }
                            marks.push(pending_mark);
                        }
                        _ => {}
                    }
                    index = end;
                }
            }
        }

        if marks.is_empty() {
            return Ok(());
        }

        let mut len = with_richtext_state!(self, |s| s.len(PosType::Event));
        for pending_mark in marks {
            if pending_mark.start >= len {
                self.insert_with_txn(
                    txn,
                    len,
                    &"\n".repeat(pending_mark.start - len + 1),
                    PosType::Event,
                )?;
                len = pending_mark.start;
            }

            for (key, value) in pending_mark.attributes {
                self.mark_with_txn(
                    txn,
                    pending_mark.start,
                    pending_mark.end,
                    key.deref(),
                    value,
                    PosType::Event,
                )?;
            }
        }

        Ok(())
    }

    pub fn update(&self, text: &str, options: UpdateOptions) -> Result<(), UpdateTimeoutError> {
        let old_str = self.to_string();
        let new = text.chars().map(|x| x as u32).collect::<Vec<u32>>();
        let old = old_str.chars().map(|x| x as u32).collect::<Vec<u32>>();
        let mut proxy = OperateProxy::new(text_update::DiffHook::new(self, &new));
        let result = diff(&mut proxy, options, &old, &new);
        proxy.unwrap().finish(result)
    }

    pub fn update_by_line(
        &self,
        text: &str,
        options: UpdateOptions,
    ) -> Result<(), UpdateTimeoutError> {
        let hook = text_update::DiffHookForLine::new(self, text);
        let old_lines = hook.get_old_arr().to_vec();
        let new_lines = hook.get_new_arr().to_vec();
        let mut proxy = OperateProxy::new(hook);
        let result = diff(&mut proxy, options, &old_lines, &new_lines);
        proxy.unwrap().finish(result)
    }

    #[allow(clippy::inherent_to_string)]
    pub fn to_string(&self) -> String {
        match &self.inner {
            MaybeDetached::Detached(t) => t.lock().value.to_string(),
            MaybeDetached::Attached(a) => a.get_value().into_string().unwrap().unwrap(),
        }
    }

    /// Get the deep value of the text with its container id, as a
    /// `{ cid, value }` map where `value` is the text content.
    pub fn get_deep_value_with_id(&self) -> LoroResult<LoroValue> {
        self.inner.get_deep_value_with_id()
    }

    pub fn get_cursor(&self, event_index: usize, side: Side) -> Option<Cursor> {
        self.get_cursor_internal(event_index, side, true)
    }

    /// Get the stable position representation for the target pos
    pub(crate) fn get_cursor_internal(
        &self,
        index: usize,
        side: Side,
        get_by_event_index: bool,
    ) -> Option<Cursor> {
        match &self.inner {
            MaybeDetached::Detached(_) => None,
            MaybeDetached::Attached(a) => {
                let (id, len, origin_pos) = a.with_state(|s| {
                    let s = s.as_richtext_state_mut().unwrap().inner_mut();
                    let kind = if get_by_event_index {
                        PosType::Event
                    } else {
                        PosType::Unicode
                    };
                    (
                        s.get_stable_position_at_event_index(index, kind),
                        s.len(kind),
                        if get_by_event_index {
                            s.event_index_to_unicode_index(index)
                        } else {
                            index
                        },
                    )
                });

                build_cursor(self.id(), id, len, index, origin_pos, side)
            }
        }
    }

    pub(crate) fn convert_entity_index_to_event_index(&self, entity_index: usize) -> usize {
        with_richtext_state!(self, |s| s.entity_index_to_event_index(entity_index))
    }

    pub fn get_delta(&self) -> Vec<TextDelta> {
        with_richtext_state!(self, |s| s.to_text_delta())
    }

    pub fn is_deleted(&self) -> bool {
        self.inner.is_deleted()
    }

    pub fn push_str(&self, s: &str) -> LoroResult<()> {
        self.insert_utf8(self.len_utf8(), s)
    }

    pub fn clear(&self) -> LoroResult<()> {
        self.inner.edit_with_txn(
            |rt| {
                let len = rt.len_unicode();
                let ranges = rt.get_text_entity_ranges(0, len, PosType::Unicode)?;
                for range in ranges.iter().rev() {
                    rt.drain_by_entity_index(range.entity_start, range.entity_len(), None);
                }
                Ok(())
            },
            |txn| {
                let len = self.len_unicode();
                self.delete_with_txn(txn, 0, len, PosType::Unicode)
            },
        )
    }

    /// Convert a position `index` from one coordinate system to another.
    ///
    /// Supported `PosType` conversions: `Event`, `Unicode`, `Utf16`, and `Bytes`.
    /// Returns `None` if the index is out of bounds or the conversion is unsupported.
    pub fn convert_pos(&self, index: usize, from: PosType, to: PosType) -> Option<usize> {
        if from == to {
            return Some(index);
        }

        if matches!(from, PosType::Entity) || matches!(to, PosType::Entity) {
            return None;
        }

        // Map through event/unicode indices in a single lock acquisition.
        with_richtext_or_cached_str!(
            self,
            false,
            |s| {
                if index > s.len(from) {
                    None
                } else {
                    let event_index = if from == PosType::Event {
                        index
                    } else {
                        s.index_to_event_index(index, from)
                    };
                    match to {
                        PosType::Event => Some(event_index),
                        PosType::Unicode => Some(if from == PosType::Unicode {
                            index
                        } else {
                            s.event_index_to_unicode_index(event_index)
                        }),
                        // Map the event-index position onto the target coordinate via the
                        // rope's prefix caches (O(log n)).
                        PosType::Bytes | PosType::Utf16 => {
                            if event_index > s.len_event() {
                                None
                            } else {
                                Some(s.event_index_to_index(event_index, to))
                            }
                        }
                        PosType::Entity => None,
                    }
                }
            },
            |a| {
                let value = a.get_value();
                let s = value.as_string().unwrap();
                str_pos_metrics(s, index, from)?.pos(to)
            }
        )
    }
}

#[inline]
fn normalize_pos_type(pos_type: PosType) -> PosType {
    match pos_type {
        PosType::Event if cfg!(feature = "wasm") => PosType::Utf16,
        PosType::Event => PosType::Unicode,
        other => other,
    }
}

fn event_len(s: &str) -> usize {
    text_len(s, PosType::Event).unwrap()
}

fn text_len(s: &str, pos_type: PosType) -> Option<usize> {
    Some(match normalize_pos_type(pos_type) {
        PosType::Bytes => s.len(),
        PosType::Unicode => s.chars().count(),
        PosType::Utf16 => count_utf16_len(s.as_bytes()),
        PosType::Entity | PosType::Event => return None,
    })
}

struct StrPosMetrics {
    byte: usize,
    unicode: usize,
    utf16: usize,
    exact_boundary: bool,
}

impl StrPosMetrics {
    fn pos(&self, pos_type: PosType) -> Option<usize> {
        Some(match normalize_pos_type(pos_type) {
            PosType::Bytes => self.byte,
            PosType::Unicode => self.unicode,
            PosType::Utf16 => self.utf16,
            PosType::Entity | PosType::Event => return None,
        })
    }
}

/// Single-pass scan up to `pos` in `pos_type`, returning the floored scalar
/// boundary's byte/unicode/utf16 coordinates and whether `pos` landed on an
/// exact Unicode scalar boundary. Returns `None` if `pos` is out of bounds or
/// `pos_type` is `Entity`.
fn str_pos_metrics(s: &str, pos: usize, pos_type: PosType) -> Option<StrPosMetrics> {
    let norm = normalize_pos_type(pos_type);
    if matches!(norm, PosType::Entity | PosType::Event) {
        return None;
    }
    if pos == 0 {
        return Some(StrPosMetrics {
            byte: 0,
            unicode: 0,
            utf16: 0,
            exact_boundary: true,
        });
    }
    if norm == PosType::Bytes && pos > s.len() {
        return None;
    }

    let mut unicode = 0;
    let mut utf16 = 0;
    for (byte_pos, c) in s.char_indices() {
        let next_unicode = unicode + 1;
        let next_utf16 = utf16 + c.len_utf16();
        let next_byte = byte_pos + c.len_utf8();
        let next = match norm {
            PosType::Bytes => next_byte,
            PosType::Unicode => next_unicode,
            PosType::Utf16 => next_utf16,
            PosType::Entity | PosType::Event => unreachable!(),
        };
        if pos < next {
            return Some(StrPosMetrics {
                byte: byte_pos,
                unicode,
                utf16,
                exact_boundary: false,
            });
        }
        unicode = next_unicode;
        utf16 = next_utf16;
        if pos == next {
            return Some(StrPosMetrics {
                byte: next_byte,
                unicode,
                utf16,
                exact_boundary: true,
            });
        }
    }
    None
}

#[cfg_attr(not(all(target_arch = "wasm32", feature = "min")), track_caller)]
fn text_boundary_error(pos: usize, pos_type: PosType) -> LoroError {
    match normalize_pos_type(pos_type) {
        PosType::Bytes => LoroError::UTF8InUnicodeCodePoint { pos },
        PosType::Utf16 => LoroError::UTF16InUnicodeCodePoint { pos },
        _ => out_of_bound(pos, 0),
    }
}

// These read from the cached string value and only scan up to the requested
// positions. The full length is counted only to report an error.
#[cfg_attr(not(all(target_arch = "wasm32", feature = "min")), track_caller)]
fn text_char_at(s: &str, pos: usize, pos_type: PosType) -> LoroResult<char> {
    if let Some(m) = str_pos_metrics(s, pos, pos_type) {
        if let Some(c) = s[m.byte..].chars().next() {
            return Ok(c);
        }
    }
    Err(out_of_bound(pos, text_len(s, pos_type).unwrap_or(0)))
}

#[cfg_attr(not(all(target_arch = "wasm32", feature = "min")), track_caller)]
fn text_slice(s: &str, start: usize, end: usize, pos_type: PosType) -> LoroResult<String> {
    if end < start {
        return Err(LoroError::EndIndexLessThanStartIndex { start, end });
    }
    if start == end {
        return Ok(String::new());
    }

    let Some(start_m) = str_pos_metrics(s, start, pos_type) else {
        return Err(out_of_bound(end, text_len(s, pos_type).unwrap_or(0)));
    };
    let start_pos = start_m.pos(pos_type).unwrap();
    let Some(rel_end_m) = str_pos_metrics(&s[start_m.byte..], end - start_pos, pos_type) else {
        return Err(out_of_bound(end, text_len(s, pos_type).unwrap_or(0)));
    };
    Ok(s[start_m.byte..start_m.byte + rel_end_m.byte].to_string())
}

macro_rules! impl_list_handler_common {
    ($as_state:ident, $get_cursor_id:ident) => {
        /// Create a new container that is detached from the document.
        /// The edits on a detached container will not be persisted.
        /// To attach the container to the document, please insert it into an attached container.
        pub fn new_detached() -> Self {
            Self {
                inner: MaybeDetached::new_detached(Vec::new()),
            }
        }

        pub fn insert(&self, pos: usize, v: impl Into<LoroValue>) -> LoroResult<()> {
            self.inner.edit_with_txn_arg(
                v.into(),
                |list, value| {
                    let len = list.len();
                    if pos > len {
                        return Err(out_of_bound(pos, len));
                    }
                    ensure_no_regular_container_value(&value)?;
                    list.insert(pos, ValueOrHandler::Value(value));
                    Ok(())
                },
                |txn, value| self.insert_with_txn(txn, pos, value),
            )
        }

        pub fn push_with_txn(&self, txn: &mut Transaction, v: LoroValue) -> LoroResult<()> {
            let pos = self.len();
            self.insert_with_txn(txn, pos, v)
        }

        pub fn pop(&self) -> LoroResult<Option<LoroValue>> {
            self.inner.edit_with_txn(
                |list| Ok(list.pop().map(|v| v.to_value())),
                |txn| self.pop_with_txn(txn),
            )
        }

        pub fn pop_with_txn(&self, txn: &mut Transaction) -> LoroResult<Option<LoroValue>> {
            let len = self.len();
            if len == 0 {
                return Ok(None);
            }

            let v = self.get(len - 1);
            self.delete_with_txn(txn, len - 1, 1)?;
            Ok(v)
        }

        pub fn insert_container<H: HandlerTrait>(&self, pos: usize, child: H) -> LoroResult<H> {
            self.inner.edit_with_txn_arg(
                child,
                |list, child| {
                    if pos > list.len() {
                        return Err(out_of_bound(pos, list.len()));
                    }
                    list.insert(pos, ValueOrHandler::Handler(child.to_handler()));
                    Ok(child)
                },
                |txn, child| self.insert_container_with_txn(txn, pos, child),
            )
        }

        pub fn push_container<H: HandlerTrait>(&self, child: H) -> LoroResult<H> {
            self.insert_container(self.len(), child)
        }

        pub fn delete(&self, pos: usize, len: usize) -> LoroResult<()> {
            self.inner.edit_with_txn(
                |list| {
                    let end = checked_range_end(pos, len, list.len())?;
                    list.drain(pos..end);
                    Ok(())
                },
                |txn| self.delete_with_txn(txn, pos, len),
            )
        }

        pub fn get_child_handler(&self, index: usize) -> LoroResult<Handler> {
            let Some(value) = self.get_(index) else {
                return Err(out_of_bound(index, self.len()));
            };
            match value {
                ValueOrHandler::Handler(handler) => Ok(handler),
                ValueOrHandler::Value(_value) => Err(LoroError::ArgErr({
                    #[cfg(all(target_arch = "wasm32", feature = "min"))]
                    {
                        format!("Expected container at index {index}").into_boxed_str()
                    }
                    #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
                    {
                        format!("Expected container at index {}, but found {:?}", index, _value)
                            .into_boxed_str()
                    }
                })),
            }
        }

        pub fn len(&self) -> usize {
            match &self.inner {
                MaybeDetached::Detached(l) => l.lock().value.len(),
                MaybeDetached::Attached(a) => {
                    a.with_doc_state(|state| state.get_list_len(a.container_idx))
                }
            }
        }

        pub fn is_empty(&self) -> bool {
            self.len() == 0
        }

        pub fn get_deep_value_with_id(&self) -> LoroResult<LoroValue> {
            self.inner.get_deep_value_with_id()
        }

        /// Get the deep value of the elements in the range `[start, end)`.
        ///
        /// Child containers in the range are recursively resolved to `{ cid, value }`
        /// nodes. Out-of-range bounds are clamped to the list length; an empty or
        /// inverted range returns an empty list.
        pub fn get_slice_deep_value_with_id(
            &self,
            start: usize,
            end: usize,
        ) -> LoroResult<LoroValue> {
            let inner = self.inner.try_attached_state()?;
            Ok(inner.with_doc_state(|state| {
                state.get_list_range_deep_value(inner.container_idx, start, end, true)
            }))
        }

        /// Get the deep value of the elements in the range `[start, end)`.
        ///
        /// Child containers in the range are recursively resolved to their deep value.
        /// Out-of-range bounds are clamped to the list length; an empty or inverted
        /// range returns an empty list.
        pub fn get_slice_deep_value(&self, start: usize, end: usize) -> LoroResult<LoroValue> {
            let inner = self.inner.try_attached_state()?;
            Ok(inner.with_doc_state(|state| {
                state.get_list_range_deep_value(inner.container_idx, start, end, false)
            }))
        }

        pub fn get(&self, index: usize) -> Option<LoroValue> {
            match &self.inner {
                MaybeDetached::Detached(l) => l.lock().value.get(index).map(|x| x.to_value()),
                MaybeDetached::Attached(a) => {
                    a.with_doc_state(|state| state.get_list_value_at(a.container_idx, index))
                }
            }
        }

        /// Get value at given index, if it's a container, return a handler to the container
        pub fn get_(&self, index: usize) -> Option<ValueOrHandler> {
            match &self.inner {
                MaybeDetached::Detached(l) => l.lock().value.get(index).cloned(),
                MaybeDetached::Attached(inner) => {
                    let value = inner.with_doc_state(|state| {
                        state.get_list_value_at(inner.container_idx, index)
                    });
                    value.map(|value| value_to_value_or_handler(inner, value))
                }
            }
        }

        pub fn for_each<I>(&self, mut f: I)
        where
            I: FnMut(ValueOrHandler),
        {
            match &self.inner {
                MaybeDetached::Detached(l) => {
                    let l = l.lock();
                    for v in l.value.iter() {
                        f(v.clone())
                    }
                }
                MaybeDetached::Attached(inner) => {
                    let mut shared = None;
                    let temp = inner.with_doc_state(|state| {
                        let mut out = Vec::new();
                        state.for_each_list_value(inner.container_idx, |value| {
                            out.push(value_to_shared_handler(inner, &mut shared, value.clone()));
                        });
                        out
                    });
                    for v in temp.into_iter() {
                        f(v);
                    }
                }
            }
        }

        pub fn get_cursor(&self, pos: usize, side: Side) -> Option<Cursor> {
            match &self.inner {
                MaybeDetached::Detached(_) => None,
                MaybeDetached::Attached(a) => {
                    let (id, len) = a.with_state(|s| {
                        let l = s.$as_state().unwrap();
                        (l.$get_cursor_id(pos).map(|x| x.id()), l.len())
                    });
                    build_cursor(self.id(), id, len, pos, pos, side)
                }
            }
        }

        pub fn is_deleted(&self) -> bool {
            self.inner.is_deleted()
        }

        pub fn clear(&self) -> LoroResult<()> {
            self.inner.edit_with_txn(
                |list| {
                    list.clear();
                    Ok(())
                },
                |txn| self.clear_with_txn(txn),
            )
        }

        pub fn clear_with_txn(&self, txn: &mut Transaction) -> LoroResult<()> {
            self.delete_with_txn(txn, 0, self.len())
        }
    };
}

impl ListHandler {
    impl_list_handler_common!(as_list_state, get_id_at);

    pub fn insert_with_txn(
        &self,
        txn: &mut Transaction,
        pos: usize,
        v: LoroValue,
    ) -> LoroResult<()> {
        self.insert_batch_with_txn(txn, pos, vec![v])
    }

    fn insert_batch_with_txn(
        &self,
        txn: &mut Transaction,
        pos: usize,
        values: Vec<LoroValue>,
    ) -> LoroResult<()> {
        if values.is_empty() {
            return Ok(());
        }
        let len = self.len();
        if pos > len {
            return Err(out_of_bound(pos, len));
        }

        let inner = self.inner.try_attached_state()?;
        for v in &values {
            ensure_no_regular_container_value(v)?;
        }
        let batch_len = values.len() as u32;
        txn.apply_local_op(
            inner.container_idx,
            crate::op::RawOpContent::List(crate::container::list::list_op::ListOp::Insert {
                slice: ListSlice::RawData(Cow::Owned(values)),
                pos,
            }),
            EventHint::InsertList {
                len: batch_len,
                pos,
            },
            &inner.doc,
        )
    }

    pub fn push(&self, v: impl Into<LoroValue>) -> LoroResult<()> {
        self.inner.edit_with_txn_arg(
            v.into(),
            |list, value| {
                ensure_no_regular_container_value(&value)?;
                list.push(ValueOrHandler::Value(value));
                Ok(())
            },
            |txn, value| self.push_with_txn(txn, value),
        )
    }

    pub fn insert_container_with_txn<H: HandlerTrait>(
        &self,
        txn: &mut Transaction,
        pos: usize,
        child: H,
    ) -> LoroResult<H> {
        let len = self.len();
        if pos > len {
            return Err(out_of_bound(pos, len));
        }

        let inner = self.inner.try_attached_state()?;
        attach_new_child_with_txn(inner, txn, child, |v| {
            Ok((
                crate::op::RawOpContent::List(crate::container::list::list_op::ListOp::Insert {
                    slice: ListSlice::RawData(Cow::Owned(vec![v])),
                    pos,
                }),
                EventHint::InsertList { len: 1, pos },
            ))
        })
    }

    pub fn delete_with_txn(&self, txn: &mut Transaction, pos: usize, len: usize) -> LoroResult<()> {
        if len == 0 {
            return Ok(());
        }

        let inner = self.inner.try_attached_state()?;
        let runs: smallvec::SmallVec<[(ID, usize); 4]> = inner.with_state(|state| {
            let list = state.as_list_state().unwrap();
            let end = checked_range_end(pos, len, list.len())?;
            let mut runs: smallvec::SmallVec<[(ID, usize); 4]> = smallvec::SmallVec::new();
            for i in pos..end {
                let id = list.get_id_at(i).unwrap().id();
                match runs.last_mut() {
                    Some((start_id, run_len))
                        if start_id.peer == id.peer
                            && start_id
                                .counter
                                .checked_add(*run_len as loro_common::Counter)
                                == Some(id.counter) =>
                    {
                        *run_len += 1;
                    }
                    _ => runs.push((id, 1)),
                }
            }
            Ok::<_, LoroError>(runs)
        })?;

        for (id_start, run_len) in runs {
            txn.apply_local_op(
                inner.container_idx,
                crate::op::RawOpContent::List(ListOp::Delete(DeleteSpanWithId::new(
                    id_start,
                    pos as isize,
                    run_len as isize,
                ))),
                EventHint::DeleteList(DeleteSpan::new(pos as isize, run_len as isize)),
                &inner.doc,
            )?;
        }

        Ok(())
    }

    fn apply_delta(
        &self,
        delta: loro_delta::DeltaRope<
            loro_delta::array_vec::ArrayVec<ValueOrHandler, 8>,
            crate::event::ListDeltaMeta,
        >,
        on_container_remap: &mut dyn FnMut(ContainerID, ContainerID),
    ) -> LoroResult<()> {
        match &self.inner {
            MaybeDetached::Detached(_) => unimplemented!(),
            MaybeDetached::Attached(a) => a.with_txn(|txn| {
                let mut index = 0;
                let mut scalar_batch: Vec<LoroValue> = Vec::new();
                for item in delta.iter() {
                    match item {
                        loro_delta::DeltaItem::Retain { len, .. } => {
                            index += len;
                        }
                        loro_delta::DeltaItem::Replace { value, delete, .. } => {
                            if *delete > 0 {
                                self.delete_with_txn(txn, index, *delete)?;
                            }

                            let mut batch_start = index;
                            for v in value.iter() {
                                if let Some(old_id) = v.container_id() {
                                    if !scalar_batch.is_empty() {
                                        self.insert_batch_with_txn(
                                            txn,
                                            batch_start,
                                            std::mem::take(&mut scalar_batch),
                                        )?;
                                    }
                                    let new_h = self.insert_container_with_txn(
                                        txn,
                                        index,
                                        Handler::new_unattached(old_id.container_type())?,
                                    )?;
                                    let new_id = new_h.id();
                                    on_container_remap(old_id, new_id);
                                    index += 1;
                                    batch_start = index;
                                } else if let ValueOrHandler::Value(v) = v {
                                    if scalar_batch.is_empty() {
                                        batch_start = index;
                                    }
                                    scalar_batch.push(v.clone());
                                    index += 1;
                                }
                            }
                            if !scalar_batch.is_empty() {
                                self.insert_batch_with_txn(
                                    txn,
                                    batch_start,
                                    std::mem::take(&mut scalar_batch),
                                )?;
                            }
                        }
                    }
                }
                Ok(())
            }),
        }
    }

    pub fn get_id_at(&self, pos: usize) -> Option<ID> {
        self.inner.with_attached_state(None, |state| {
            state
                .as_list_state()
                .unwrap()
                .get_id_at(pos)
                .map(|x| x.id())
        })
    }
}

impl MovableListHandler {
    impl_list_handler_common!(as_movable_list_state, get_list_item_id_at);

    #[instrument(skip_all)]
    pub fn insert_with_txn(
        &self,
        txn: &mut Transaction,
        pos: usize,
        v: LoroValue,
    ) -> LoroResult<()> {
        let len = self.len();
        if pos > len {
            return Err(out_of_bound(pos, len));
        }

        ensure_no_regular_container_value(&v)?;

        let op_index = self.with_state(|state| {
            let list = state.as_movable_list_state().unwrap();
            Ok(list
                .convert_index(pos, IndexType::ForUser, IndexType::ForOp)
                .unwrap())
        })?;

        let inner = self.inner.try_attached_state()?;
        txn.apply_local_op(
            inner.container_idx,
            crate::op::RawOpContent::List(crate::container::list::list_op::ListOp::Insert {
                slice: ListSlice::RawData(Cow::Owned(vec![v.clone()])),
                pos: op_index,
            }),
            EventHint::InsertList { len: 1, pos },
            &inner.doc,
        )
    }

    #[inline]
    pub fn mov(&self, from: usize, to: usize) -> LoroResult<()> {
        self.inner.edit_with_txn(
            |list| {
                let len = list.len();
                if from >= len {
                    return Err(out_of_bound(from, len));
                }
                if to >= len {
                    return Err(out_of_bound(to, len));
                }
                let v = list.remove(from);
                list.insert(to, v);
                Ok(())
            },
            |txn| self.move_with_txn(txn, from, to),
        )
    }

    /// Move element from `from` to `to`. After this op, elem will be at pos `to`.
    #[instrument(skip_all)]
    pub fn move_with_txn(&self, txn: &mut Transaction, from: usize, to: usize) -> LoroResult<()> {
        if from == to {
            return Ok(());
        }

        let len = self.len();
        if from >= len {
            return Err(out_of_bound(from, len));
        }

        if to >= len {
            return Err(out_of_bound(to, len));
        }

        let (op_from, op_to, elem_id, value) = self.with_state(|state| {
            let list = state.as_movable_list_state().unwrap();
            let (elem_id, elem) = list
                .get_elem_at_given_pos(from, IndexType::ForUser)
                .unwrap();
            Ok((
                list.convert_index(from, IndexType::ForUser, IndexType::ForOp)
                    .unwrap(),
                list.convert_index(to, IndexType::ForUser, IndexType::ForOp)
                    .unwrap(),
                elem_id,
                elem.value().clone(),
            ))
        })?;

        let inner = self.inner.try_attached_state()?;
        txn.apply_local_op(
            inner.container_idx,
            crate::op::RawOpContent::List(crate::container::list::list_op::ListOp::Move {
                from: op_from as u32,
                to: op_to as u32,
                elem_id: elem_id.to_id(),
            }),
            EventHint::Move {
                value,
                from: from as u32,
                to: to as u32,
            },
            &inner.doc,
        )
    }

    pub fn push(&self, v: LoroValue) -> LoroResult<()> {
        self.inner.edit_with_txn_arg(
            v,
            |list, v| {
                list.push(v.into());
                Ok(())
            },
            |txn, v| self.push_with_txn(txn, v),
        )
    }

    pub fn pop_(&self) -> LoroResult<Option<ValueOrHandler>> {
        match &self.inner {
            MaybeDetached::Detached(d) => {
                let mut d = d.lock();
                Ok(d.value.pop())
            }
            MaybeDetached::Attached(a) => {
                if self.is_empty() {
                    return Ok(None);
                }
                let last = self.len() - 1;
                let ans = self.get_(last);
                a.with_txn(|txn| self.pop_with_txn(txn))?;
                Ok(ans)
            }
        }
    }

    pub fn insert_container_with_txn<H: HandlerTrait>(
        &self,
        txn: &mut Transaction,
        pos: usize,
        child: H,
    ) -> LoroResult<H> {
        let len = self.len();
        if pos > len {
            return Err(out_of_bound(pos, len));
        }

        let inner = self.inner.try_attached_state()?;
        let op_index = inner.with_state(|state| {
            state
                .as_movable_list_state()
                .unwrap()
                .convert_index(pos, IndexType::ForUser, IndexType::ForOp)
                .unwrap()
        });
        attach_new_child_with_txn(inner, txn, child, |v| {
            Ok((
                crate::op::RawOpContent::List(crate::container::list::list_op::ListOp::Insert {
                    slice: ListSlice::RawData(Cow::Owned(vec![v])),
                    pos: op_index,
                }),
                EventHint::InsertList { len: 1, pos },
            ))
        })
    }

    pub fn set(&self, index: usize, value: impl Into<LoroValue>) -> LoroResult<()> {
        self.inner.edit_with_txn_arg(
            value.into(),
            |list, value| {
                let len = list.len();
                if index >= len {
                    return Err(out_of_bound(index, len));
                }
                ensure_no_regular_container_value(&value)?;
                list[index] = ValueOrHandler::Value(value);
                Ok(())
            },
            |txn, value| self.set_with_txn(txn, index, value),
        )
    }

    pub fn set_with_txn(
        &self,
        txn: &mut Transaction,
        index: usize,
        value: LoroValue,
    ) -> LoroResult<()> {
        let len = self.len();
        if index >= len {
            return Err(out_of_bound(index, len));
        }

        let inner = self.inner.try_attached_state()?;
        let Some(elem_id) = self.with_state(|state| {
            let list = state.as_movable_list_state().unwrap();
            Ok(list.get_elem_id_at(index, IndexType::ForUser))
        })?
        else {
            unreachable!()
        };
        ensure_no_regular_container_value(&value)?;

        let op = crate::op::RawOpContent::List(crate::container::list::list_op::ListOp::Set {
            elem_id: elem_id.to_id(),
            value: value.clone(),
        });

        let hint = EventHint::SetList { index, value };
        txn.apply_local_op(inner.container_idx, op, hint, &inner.doc)
    }

    pub fn set_container<H: HandlerTrait>(&self, pos: usize, child: H) -> LoroResult<H> {
        self.inner.edit_with_txn_arg(
            child,
            |list, child| {
                let len = list.len();
                if pos >= len {
                    return Err(out_of_bound(pos, len));
                }
                list[pos] = ValueOrHandler::Handler(child.to_handler());
                Ok(child)
            },
            |txn, child| self.set_container_with_txn(txn, pos, child),
        )
    }

    pub fn set_container_with_txn<H: HandlerTrait>(
        &self,
        txn: &mut Transaction,
        pos: usize,
        child: H,
    ) -> LoroResult<H> {
        let inner = self.inner.try_attached_state()?;
        attach_new_child_with_txn(inner, txn, child, |v| {
            let elem_id = inner.with_state(|state| {
                let list = state.as_movable_list_state().unwrap();
                list.get_elem_id_at(pos, IndexType::ForUser)
                    .ok_or_else(|| out_of_bound(pos, list.len()))
            })?;
            Ok((
                crate::op::RawOpContent::List(crate::container::list::list_op::ListOp::Set {
                    elem_id: elem_id.to_id(),
                    value: v.clone(),
                }),
                EventHint::SetList {
                    index: pos,
                    value: v,
                },
            ))
        })
    }

    #[instrument(skip_all)]
    pub fn delete_with_txn(&self, txn: &mut Transaction, pos: usize, len: usize) -> LoroResult<()> {
        if len == 0 {
            return Ok(());
        }

        let end = checked_range_end(pos, len, self.len())?;

        let (ids, new_poses) = self.with_state(|state| {
            let list = state.as_movable_list_state().unwrap();
            let ids: Vec<_> = (pos..end)
                .map(|i| list.get_list_id_at(i, IndexType::ForUser).unwrap())
                .collect();
            let poses: Vec<_> = (pos..end)
                // need to -i because we delete the previous ones
                .map(|user_index| {
                    let op_index = list
                        .convert_index(user_index, IndexType::ForUser, IndexType::ForOp)
                        .unwrap();
                    assert!(op_index >= user_index);
                    op_index - (user_index - pos)
                })
                .collect();
            Ok((ids, poses))
        })?;

        loro_common::info!(?pos, ?len, ?ids, ?new_poses, "delete_with_txn");
        let user_pos = pos;
        let inner = self.inner.try_attached_state()?;
        for (id, op_pos) in ids.into_iter().zip(new_poses.into_iter()) {
            txn.apply_local_op(
                inner.container_idx,
                crate::op::RawOpContent::List(ListOp::Delete(DeleteSpanWithId::new(
                    id,
                    op_pos as isize,
                    1,
                ))),
                EventHint::DeleteList(DeleteSpan::new(user_pos as isize, 1)),
                &inner.doc,
            )?;
        }

        Ok(())
    }

    pub fn log_internal_state(&self) -> String {
        match &self.inner {
            MaybeDetached::Detached(d) => {
                let d = d.lock();
                format!("{:#?}", &d.value)
            }
            MaybeDetached::Attached(a) => a.with_state(|state| {
                let a = state.as_movable_list_state().unwrap();
                format!("{a:#?}")
            }),
        }
    }

    pub(crate) fn op_pos_to_user_pos(&self, new_pos: usize) -> usize {
        self.inner.with_attached_state(new_pos, |s| {
            let l = s.as_movable_list_state().unwrap();
            l.convert_index(new_pos, IndexType::ForOp, IndexType::ForUser)
                .unwrap_or(l.len())
        })
    }

    /// Id of the element currently visible at `pos`.
    ///
    /// The id is assigned from the insert op and does not change when the
    /// element is moved or its value is set.
    ///
    /// This is not the slot id a cursor anchors. [`Self::get_cursor`] anchors
    /// the list item at a position (`{ peer, counter }`), which is the same
    /// kind of id [`crate::handler::ListHandler::get_id_at`] returns for a
    /// list. A move allocates a new list item and leaves this element id in
    /// place.
    ///
    /// Returns `None` when the container is not attached to a document, or when
    /// `pos` is past the last visible element. Does not panic.
    pub fn get_elem_id_at(&self, pos: usize) -> Option<IdLp> {
        self.inner.with_attached_state(None, |state| {
            let list = state.as_movable_list_state().unwrap();
            // The length query treats `len` as the end cursor and can
            // land on the last leaf. A user index is only valid below `len`.
            if pos >= list.len() {
                return None;
            }
            list.get_elem_id_at(pos, IndexType::ForUser)
                .map(|id| id.to_id())
        })
    }

    /// User index of the visible element `id`, if it is in the current state.
    ///
    /// `id` is an element id, not the slot id from [`Self::get_cursor`] or
    /// [`crate::handler::ListHandler::get_id_at`]. An unknown id, a deleted
    /// element's id, and an id that cannot be a lamport id
    /// (`lamport == u32::MAX`) return `None`. A detached container has no
    /// element ids and returns `None`. Does not panic.
    pub fn get_index_of_elem_id(&self, id: IdLp) -> Option<usize> {
        let elem_id = CompactIdLp::try_from(id).ok()?;
        self.inner.with_attached_state(None, |state| {
            state
                .as_movable_list_state()
                .unwrap()
                .get_index_of_elem(elem_id)
        })
    }

    /// Element ids of the values visible in the current state, in user order.
    ///
    /// A document checked out to an old version, a detached document, a
    /// state-only snapshot, and a shallow document all report the elements
    /// visible at the version their state is on. A detached container is not
    /// in a document and returns an empty vec. Does not panic. These are
    /// element ids, not the slot ids [`Self::get_cursor`] anchors or
    /// [`crate::handler::ListHandler::get_id_at`] returns.
    pub fn get_elem_ids(&self) -> Vec<IdLp> {
        self.inner.with_attached_state(Vec::new(), |state| {
            let list = state.as_movable_list_state().unwrap();
            (0..list.len())
                .filter_map(|index| {
                    list.get_elem_id_at(index, IndexType::ForUser)
                        .map(|id| id.to_id())
                })
                .collect()
        })
    }

    pub fn get_creator_at(&self, pos: usize) -> Option<PeerID> {
        self.inner.with_attached_state(None, |state| {
            state.as_movable_list_state().unwrap().get_creator_at(pos)
        })
    }

    pub fn get_last_mover_at(&self, pos: usize) -> Option<PeerID> {
        self.inner.with_attached_state(None, |state| {
            state
                .as_movable_list_state()
                .unwrap()
                .get_last_mover_at(pos)
        })
    }

    pub fn get_last_editor_at(&self, pos: usize) -> Option<PeerID> {
        self.inner.with_attached_state(None, |state| {
            state
                .as_movable_list_state()
                .unwrap()
                .get_last_editor_at(pos)
        })
    }
}

#[inline]
fn translate_map_value(parent_id: &ContainerID, key: &str, value: &LoroValue) -> LoroValue {
    if matches!(value, LoroValue::Binary(_)) {
        loro_common::translate_mergeable_marker_value(parent_id, key, value.clone())
    } else {
        value.clone()
    }
}

fn snapshot_attached_map<T>(
    inner: &BasicHandler,
    mut map_entry: impl FnMut(&str, ValueOrHandler) -> T,
) -> Vec<T> {
    let mut shared = None;
    inner.with_doc_state(|state| {
        let mut out = Vec::new();
        state.for_each_map_entry(inner.container_idx, |key, value| {
            let translated = translate_map_value(&inner.id, key, value);
            out.push(map_entry(
                key,
                value_to_shared_handler(inner, &mut shared, translated),
            ));
        });
        out
    })
}

impl MapHandler {
    /// Create a new container that is detached from the document.
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    pub fn new_detached() -> Self {
        Self {
            inner: MaybeDetached::new_detached(Default::default()),
        }
    }

    pub fn insert(&self, key: &str, value: impl Into<LoroValue>) -> LoroResult<()> {
        self.insert_inner(key, value.into(), true)
    }

    /// This method will insert the value even if the same value is already in the given entry.
    fn insert_without_skipping(&self, key: &str, value: impl Into<LoroValue>) -> LoroResult<()> {
        self.insert_inner(key, value.into(), false)
    }

    fn insert_inner(&self, key: &str, value: LoroValue, skip_if_same: bool) -> LoroResult<()> {
        self.inner.edit_with_txn_arg(
            value,
            |map, value| {
                ensure_no_regular_container_value(&value)?;
                map.insert(key.into(), ValueOrHandler::Value(value));
                Ok(())
            },
            |txn, value| self.insert_with_txn_inner(txn, key, value, skip_if_same),
        )
    }

    pub fn insert_with_txn(
        &self,
        txn: &mut Transaction,
        key: &str,
        value: LoroValue,
    ) -> LoroResult<()> {
        self.insert_with_txn_inner(txn, key, value, true)
    }

    fn insert_with_txn_inner(
        &self,
        txn: &mut Transaction,
        key: &str,
        value: LoroValue,
        skip_if_same: bool,
    ) -> LoroResult<()> {
        ensure_no_regular_container_value(&value)?;
        let inner = self.inner.try_attached_state()?;
        let op = crate::op::RawOpContent::Map(crate::container::map::MapSet {
            key: key.into(),
            value: Some(value.clone()),
        });
        let hint = EventHint::Map {
            key: key.into(),
            value: Some(value),
        };
        if skip_if_same {
            txn.apply_local_map_insert(inner.container_idx, op, hint, &inner.doc)
        } else {
            txn.apply_local_op(inner.container_idx, op, hint, &inner.doc)
        }
    }

    pub fn insert_container<T: HandlerTrait>(&self, key: &str, handler: T) -> LoroResult<T> {
        self.inner.edit_with_txn_arg(
            handler,
            |map, handler| {
                map.insert(key.into(), ValueOrHandler::Handler(handler.to_handler()));
                Ok(handler)
            },
            |txn, handler| self.insert_container_with_txn(txn, key, handler),
        )
    }

    pub fn insert_container_with_txn<H: HandlerTrait>(
        &self,
        txn: &mut Transaction,
        key: &str,
        child: H,
    ) -> LoroResult<H> {
        let inner = self.inner.try_attached_state()?;
        attach_new_child_with_txn(inner, txn, child, |v| {
            Ok((
                crate::op::RawOpContent::Map(crate::container::map::MapSet {
                    key: key.into(),
                    value: Some(v.clone()),
                }),
                EventHint::Map {
                    key: key.into(),
                    value: Some(v),
                },
            ))
        })
    }

    pub fn delete(&self, key: &str) -> LoroResult<()> {
        self.inner.edit_with_txn(
            |map| {
                map.remove(key);
                Ok(())
            },
            |txn| self.delete_with_txn(txn, key),
        )
    }

    pub fn delete_with_txn(&self, txn: &mut Transaction, key: &str) -> LoroResult<()> {
        let inner = self.inner.try_attached_state()?;
        txn.apply_local_op(
            inner.container_idx,
            crate::op::RawOpContent::Map(crate::container::map::MapSet {
                key: key.into(),
                value: None,
            }),
            EventHint::Map {
                key: key.into(),
                value: None,
            },
            &inner.doc,
        )
    }

    pub fn for_each<I>(&self, mut f: I)
    where
        I: FnMut(&str, ValueOrHandler),
    {
        match &self.inner {
            MaybeDetached::Detached(m) => {
                let m = m.lock();
                for (k, v) in m.value.iter() {
                    f(k, v.clone());
                }
            }
            MaybeDetached::Attached(inner) => {
                let temp = snapshot_attached_map(inner, |key, value| (key.to_string(), value));
                for (k, v) in temp {
                    f(&k, v);
                }
            }
        }
    }

    /// Snapshot map values for JSONPath without allocating owned key strings.
    /// Keep key-bound marker translation and release the state lock before callbacks.
    #[cfg(feature = "jsonpath")]
    pub(crate) fn for_each_value_for_path<I>(&self, mut f: I)
    where
        I: FnMut(ValueOrHandler),
    {
        match &self.inner {
            // Detached callbacks retain the public iterator's original lock behavior.
            MaybeDetached::Detached(_) => self.for_each(|_, value| f(value)),
            MaybeDetached::Attached(inner) => {
                let temp = snapshot_attached_map(inner, |_, value| value);
                for value in temp {
                    f(value);
                }
            }
        }
    }

    pub fn get_child_handler(&self, key: &str) -> LoroResult<Handler> {
        match &self.inner {
            MaybeDetached::Detached(m) => {
                let m = m.lock();
                let value = m.value.get(key).unwrap();
                match value {
                    ValueOrHandler::Value(_v) => Err(LoroError::ArgErr({
                        #[cfg(all(target_arch = "wasm32", feature = "min"))]
                        {
                            "Expected Handler".into()
                        }
                        #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
                        {
                            format!("Expected Handler but found {:?}", _v).into_boxed_str()
                        }
                    })),
                    ValueOrHandler::Handler(h) => Ok(h.clone()),
                }
            }
            MaybeDetached::Attached(_) => {
                let Some(value) = self.get_(key) else {
                    return Err(LoroError::ArgErr(
                        format!("Key {key} does not exist").into_boxed_str(),
                    ));
                };
                match value {
                    ValueOrHandler::Handler(handler) => Ok(handler),
                    ValueOrHandler::Value(_value) => Err(LoroError::ArgErr({
                        #[cfg(all(target_arch = "wasm32", feature = "min"))]
                        {
                            "Expected Handler".into()
                        }
                        #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
                        {
                            format!("Expected Handler but found {:?}", _value).into_boxed_str()
                        }
                    })),
                }
            }
        }
    }

    pub fn get_deep_value_with_id(&self) -> LoroResult<LoroValue> {
        self.inner.get_deep_value_with_id()
    }

    pub fn get(&self, key: &str) -> Option<LoroValue> {
        match &self.inner {
            MaybeDetached::Detached(m) => {
                let m = m.lock();
                m.value.get(key).map(|v| v.to_value())
            }
            MaybeDetached::Attached(inner) => {
                let value = inner
                    .with_doc_state(|state| state.get_map_value_by_key(inner.container_idx, key))?;
                Some(loro_common::translate_mergeable_marker_value(
                    &inner.id, key, value,
                ))
            }
        }
    }

    /// Get the value at given key, if value is a container, return a handler to the container
    pub fn get_(&self, key: &str) -> Option<ValueOrHandler> {
        match &self.inner {
            MaybeDetached::Detached(m) => {
                let m = m.lock();
                m.value.get(key).cloned()
            }
            MaybeDetached::Attached(inner) => {
                let value = inner
                    .with_doc_state(|state| state.get_map_value_by_key(inner.container_idx, key))?;
                let value = loro_common::translate_mergeable_marker_value(&inner.id, key, value);
                Some(value_to_value_or_handler(inner, value))
            }
        }
    }

    /// Get or create a regular child container at `key`.
    ///
    /// This legacy method creates regular op-id child containers when the key is empty or `null`.
    /// It is not mergeable: concurrent first creation at the same map key can fork child state and
    /// leave one branch hidden by map conflict resolution. Prefer `ensure_mergeable_*` for lazy
    /// map-key child creation.
    #[deprecated(
        note = "use ensure_mergeable_map/list/movable_list/text/tree/counter for lazy map-key child creation; this method creates regular op-id children"
    )]
    pub fn get_or_create_container<C: HandlerTrait>(&self, key: &str, child: C) -> LoroResult<C> {
        if let Some(ans) = self.get_(key) {
            if let ValueOrHandler::Handler(h) = ans {
                let kind = h.kind();
                return C::from_handler(h).ok_or_else(move || {
                    LoroError::ArgErr({
                        #[cfg(all(target_arch = "wasm32", feature = "min"))]
                        {
                            format!("Expected value type {} but found {}", child.kind(), kind)
                                .into_boxed_str()
                        }
                        #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
                        {
                            format!("Expected value type {} but found {:?}", child.kind(), kind)
                                .into_boxed_str()
                        }
                    })
                });
            } else if let ValueOrHandler::Value(LoroValue::Null) = ans {
                // do nothing
            } else {
                return Err(LoroError::ArgErr({
                    #[cfg(all(target_arch = "wasm32", feature = "min"))]
                    {
                        format!("Expected value type {}", child.kind()).into_boxed_str()
                    }
                    #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
                    {
                        format!("Expected value type {} but found {:?}", child.kind(), ans)
                            .into_boxed_str()
                    }
                }));
            }
        }

        self.insert_container(key, child)
    }

    /// Shared implementation for all `ensure_mergeable_*` methods.
    ///
    /// Computes a deterministic [`ContainerID::Root`] in the mergeable namespace from
    /// `(parent.id, key, child.kind())` and constructs the handler from it. Two peers calling this
    /// with the same `(parent, key, kind)` receive handlers with identical container ids, which is
    /// what makes the child container mergeable on concurrent first-write.
    ///
    /// # Errors
    ///
    /// Returns [`LoroError::MisuseDetachedContainer`] when called on a detached handler. The
    /// deterministic cid is computed from the parent's cid, which a detached parent does not have
    /// yet; falling back to a non-deterministic regular child would silently drop the mergeable
    /// guarantee at attach time. Detached callers must attach the parent first.
    ///
    /// Returns [`LoroError::ArgErr`] if the parent slot already holds a non-mergeable value, or if
    /// `C::from_handler` rejects the handler built from the deterministic cid (unreachable by
    /// construction; guards against future drift between `from_handler` and `kind`).
    #[inline(never)]
    fn ensure_mergeable_handler(&self, key: &str, kind: ContainerType) -> LoroResult<Handler> {
        let MaybeDetached::Attached(parent) = &self.inner else {
            return Err(LoroError::MisuseDetachedContainer {
                method: "ensure_mergeable_container",
            });
        };

        // Compare against the raw marker bytes (skipping `MapHandler::get`'s user-facing
        // marker → Container translation) so the non-mergeable-occupant guard sees the real
        // slot value and the same-kind idempotent-skip can match.
        let existing_raw =
            parent.with_doc_state(|state| state.get_map_value_by_key(parent.container_idx, key));

        // A non-mergeable occupant (scalar, arbitrary binary, regular child container) would be
        // silently clobbered by the marker write, so reject rather than overwrite under a
        // `get_`-named API. Only the exact binary marker for this `(parent, key, kind)` is
        // accepted as an existing mergeable occupant.
        if let Some(existing) = &existing_raw {
            if !matches!(existing, LoroValue::Null)
                && loro_common::parse_mergeable_marker(&parent.id, key, existing).is_none()
            {
                return Err(LoroError::ArgErr(
                    format!(
                        "Cannot create a mergeable {} at key {key:?}: the key already holds a non-mergeable value",
                        kind
                    )
                    .into_boxed_str(),
                ));
            }
        }

        let cid = ContainerID::new_mergeable(&parent.id, key, kind);
        if !cid.is_mergeable() {
            return Err(mergeable_too_deep_error(&parent.id));
        }
        let marker = loro_common::mergeable_marker(&parent.id, key, kind);

        // Idempotent-skip on same marker: `MapHandler::get` translates markers to Container, so
        // `insert_with_txn`'s equality check can't see this collision — do it directly.
        // A different-kind marker is a deliberate kind change; let the insert through.
        if existing_raw.as_ref() != Some(&marker) {
            self.insert(key, marker)?;
        }

        Ok(create_handler(parent, cid))
    }

    fn ensure_mergeable_container<C: HandlerTrait>(&self, key: &str, child: C) -> LoroResult<C> {
        let expected_kind = child.kind();
        let h = self.ensure_mergeable_handler(key, expected_kind)?;
        let actual_kind = h.kind();
        C::from_handler(h).ok_or_else(|| {
            LoroError::ArgErr(
                format!("Expected value type {} but found {}", expected_kind, actual_kind)
                    .into_boxed_str(),
            )
        })
    }

    #[cfg(feature = "counter")]
    /// Ensure a mergeable Counter child exists under `key` and return its handler.
    ///
    /// Returns [`LoroError::MisuseDetachedContainer`] when called on a detached map.
    /// Returns [`LoroError::ArgErr`] if the parent slot already holds a non-mergeable value.
    /// Repeated same-kind calls are idempotent; different mergeable kinds deliberately rewrite
    /// the active marker while preserving each mergeable child's deterministic state.
    pub fn ensure_mergeable_counter(&self, key: &str) -> LoroResult<counter::CounterHandler> {
        self.ensure_mergeable_container(key, counter::CounterHandler::new_detached())
    }

    /// Ensure a mergeable Map child exists under `key` and return its handler.
    ///
    /// Returns [`LoroError::MisuseDetachedContainer`] when called on a detached map.
    /// Returns [`LoroError::ArgErr`] if the parent slot already holds a non-mergeable value.
    /// Repeated same-kind calls are idempotent; different mergeable kinds deliberately rewrite
    /// the active marker while preserving each mergeable child's deterministic state.
    ///
    /// Prefer to avoid very deep mergeable-map chains: mergeable cids encode their flattened
    /// logical path, so cid size still grows with depth and rides through every op/snapshot
    /// reference to it. See [`MERGEABLE_NAMESPACE_PREFIX`](loro_common::MERGEABLE_NAMESPACE_PREFIX).
    pub fn ensure_mergeable_map(&self, key: &str) -> LoroResult<MapHandler> {
        self.ensure_mergeable_container(key, MapHandler::new_detached())
    }

    /// Ensure a mergeable List child exists under `key` and return its handler.
    ///
    /// Returns [`LoroError::MisuseDetachedContainer`] when called on a detached map.
    /// Returns [`LoroError::ArgErr`] if the parent slot already holds a non-mergeable value.
    /// Repeated same-kind calls are idempotent; different mergeable kinds deliberately rewrite
    /// the active marker while preserving each mergeable child's deterministic state.
    pub fn ensure_mergeable_list(&self, key: &str) -> LoroResult<ListHandler> {
        self.ensure_mergeable_container(key, ListHandler::new_detached())
    }

    /// Ensure a mergeable MovableList child exists under `key` and return its handler.
    ///
    /// Returns [`LoroError::MisuseDetachedContainer`] when called on a detached map.
    /// Returns [`LoroError::ArgErr`] if the parent slot already holds a non-mergeable value.
    /// Repeated same-kind calls are idempotent; different mergeable kinds deliberately rewrite
    /// the active marker while preserving each mergeable child's deterministic state.
    pub fn ensure_mergeable_movable_list(&self, key: &str) -> LoroResult<MovableListHandler> {
        self.ensure_mergeable_container(key, MovableListHandler::new_detached())
    }

    /// Ensure a mergeable Text child exists under `key` and return its handler.
    ///
    /// Returns [`LoroError::MisuseDetachedContainer`] when called on a detached map.
    /// Returns [`LoroError::ArgErr`] if the parent slot already holds a non-mergeable value.
    /// Repeated same-kind calls are idempotent; different mergeable kinds deliberately rewrite
    /// the active marker while preserving each mergeable child's deterministic state.
    pub fn ensure_mergeable_text(&self, key: &str) -> LoroResult<TextHandler> {
        self.ensure_mergeable_container(key, TextHandler::new_detached())
    }

    /// Ensure a mergeable Tree child exists under `key` and return its handler.
    ///
    /// Returns [`LoroError::MisuseDetachedContainer`] when called on a detached map.
    /// Returns [`LoroError::ArgErr`] if the parent slot already holds a non-mergeable value.
    /// Repeated same-kind calls are idempotent; different mergeable kinds deliberately rewrite
    /// the active marker while preserving each mergeable child's deterministic state.
    pub fn ensure_mergeable_tree(&self, key: &str) -> LoroResult<TreeHandler> {
        self.ensure_mergeable_container(key, TreeHandler::new_detached())
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn len(&self) -> usize {
        match &self.inner {
            MaybeDetached::Detached(m) => m.lock().value.len(),
            MaybeDetached::Attached(a) => {
                a.with_doc_state(|state| state.get_map_len(a.container_idx))
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_deleted(&self) -> bool {
        self.inner.is_deleted()
    }

    pub fn clear(&self) -> LoroResult<()> {
        self.inner.edit_with_txn(
            |map| {
                map.clear();
                Ok(())
            },
            |txn| self.clear_with_txn(txn),
        )
    }

    pub fn clear_with_txn(&self, txn: &mut Transaction) -> LoroResult<()> {
        let keys: Vec<InternalString> = self.inner.try_attached_state()?.with_state(|state| {
            state
                .as_map_state()
                .unwrap()
                .iter()
                .map(|(k, _)| k.clone())
                .collect()
        });

        for key in keys {
            self.delete_with_txn(txn, &key)?;
        }

        Ok(())
    }

    pub fn keys(&self) -> impl Iterator<Item = InternalString> + '_ {
        let keys: Vec<InternalString> = match &self.inner {
            MaybeDetached::Detached(m) => {
                let m = m.lock();
                m.value.keys().map(|x| x.as_str().into()).collect()
            }
            MaybeDetached::Attached(a) => {
                a.with_doc_state(|state| state.get_map_keys(a.container_idx))
            }
        };

        keys.into_iter()
    }

    pub fn values(&self) -> impl Iterator<Item = ValueOrHandler> + '_ {
        let values: Vec<ValueOrHandler> = match &self.inner {
            MaybeDetached::Detached(m) => {
                let m = m.lock();
                m.value.values().cloned().collect()
            }
            MaybeDetached::Attached(a) => snapshot_attached_map(a, |_, value| value),
        };

        values.into_iter()
    }

    pub fn get_last_editor(&self, key: &str) -> Option<PeerID> {
        self.inner.with_attached_state(None, |state| {
            state.as_map_state().unwrap().get_last_edit_peer(key)
        })
    }
}

#[cfg_attr(target_arch = "wasm32", inline(never))]
fn lock_or_start_txn<'a>(
    doc: &'a LoroDoc,
) -> LoroResult<crate::lock::LoroMutexGuard<'a, Option<Transaction>>> {
    let mut txn = doc.txn.lock();
    loop {
        if txn.is_some() {
            return Ok(txn);
        } else if !doc.can_edit() {
            return Err(LoroError::AutoCommitNotStarted);
        } else {
            drop(txn);
            #[cfg(loom)]
            loom::thread::yield_now();
            doc.try_start_auto_commit()?;
            txn = doc.txn.lock();
        }
    }
}

fn with_txn<R>(doc: &LoroDoc, f: impl FnOnce(&mut Transaction) -> LoroResult<R>) -> LoroResult<R> {
    let mut txn = lock_or_start_txn(doc)?;
    f(txn.as_mut().unwrap())
}

#[cfg(feature = "counter")]
pub mod counter {

    use loro_common::LoroResult;

    use crate::{
        txn::{EventHint, Transaction},
        HandlerTrait,
    };

    use super::{create_handler, MaybeDetached};

    #[derive(Clone)]
    pub struct CounterHandler {
        pub(super) inner: MaybeDetached<f64>,
    }

    impl CounterHandler {
        pub fn new_detached() -> Self {
            Self {
                inner: MaybeDetached::new_detached(0.),
            }
        }

        pub fn increment(&self, n: f64) -> LoroResult<()> {
            self.inner.edit_with_txn(
                |v| {
                    *v += n;
                    Ok(())
                },
                |txn| self.increment_with_txn(txn, n),
            )
        }

        pub fn decrement(&self, n: f64) -> LoroResult<()> {
            self.increment(-n)
        }

        fn increment_with_txn(&self, txn: &mut Transaction, n: f64) -> LoroResult<()> {
            let inner = self.inner.try_attached_state()?;
            txn.apply_local_op(
                inner.container_idx,
                crate::op::RawOpContent::Counter(n),
                EventHint::Counter(n),
                &inner.doc,
            )
        }

        pub fn is_deleted(&self) -> bool {
            self.inner.is_deleted()
        }

        pub fn clear(&self) -> LoroResult<()> {
            self.decrement(self.get_value().into_double().unwrap())
        }
    }

    impl_detached_debug!(CounterHandler, "CounterHandler");

    impl HandlerTrait for CounterHandler {
        impl_handler_trait_common!(Counter);

        fn get_value(&self) -> loro_common::LoroValue {
            match &self.inner {
                MaybeDetached::Detached(t) => {
                    let t = t.lock();
                    t.value.into()
                }
                MaybeDetached::Attached(a) => a.get_value(),
            }
        }

        fn get_deep_value(&self) -> loro_common::LoroValue {
            self.get_value()
        }

        fn attach(
            &self,
            txn: &mut crate::txn::Transaction,
            parent: &crate::BasicHandler,
            self_id: loro_common::ContainerID,
        ) -> loro_common::LoroResult<Self> {
            match &self.inner {
                MaybeDetached::Detached(v) => {
                    let mut v = v.lock();
                    let inner = create_handler(parent, self_id);
                    let c = inner.into_counter().unwrap();

                    c.increment_with_txn(txn, v.value)?;

                    v.attached = c.attached_handler().cloned();
                    Ok(c)
                }
                MaybeDetached::Attached(a) => {
                    let new_inner = create_handler(a, self_id);
                    let ans = new_inner.into_counter().unwrap();
                    let delta = *self.get_value().as_double().unwrap();
                    ans.increment_with_txn(txn, delta)?;
                    Ok(ans)
                }
            }
        }
    }
}

#[cfg(test)]
mod test {
    use std::borrow::Cow;

    use super::{
        Handler, HandlerTrait, ListHandler, MapHandler, MovableListHandler, TextDelta, TextHandler,
        ValueOrHandler,
    };
    use crate::container::list::list_op::ListOp;
    use crate::cursor::PosType;
    use crate::loro::ExportMode;
    use crate::op::ListSlice;
    use crate::state::TreeParentId;
    use crate::txn::EventHint;
    use crate::version::Frontiers;
    use crate::LoroDoc;
    use crate::{fx_map, ToJson};
    use loro_common::{ContainerID, ContainerType, LoroError, LoroValue, ID};
    use serde_json::json;

    #[test]
    fn scalar_iteration_does_not_add_document_owners() {
        let doc = LoroDoc::new_auto_commit();
        let list = doc.get_list("list");
        let movable = doc.get_movable_list("movable");
        for value in 0..8 {
            list.push(value).unwrap();
            movable.push(value.into()).unwrap();
        }
        doc.commit_then_renew();
        let count_owners = || doc.user_handles.load(std::sync::atomic::Ordering::Relaxed);
        let owners = count_owners();
        let mut visited = 0;
        list.for_each(|value| {
            assert!(matches!(value, ValueOrHandler::Value(_)));
            assert_eq!(count_owners(), owners);
            visited += 1;
        });
        movable.for_each(|value| {
            assert!(matches!(value, ValueOrHandler::Value(_)));
            assert_eq!(count_owners(), owners);
            visited += 1;
        });
        assert_eq!(visited, 16);
    }

    fn recheck_fast_blob(mut bytes: Vec<u8>) -> Vec<u8> {
        let checksum = xxhash_rust::xxh32::xxh32(&bytes[20..], u32::from_le_bytes(*b"LORO"));
        bytes[16..20].copy_from_slice(&checksum.to_le_bytes());
        bytes
    }

    fn replace_fast_snapshot_state_bytes(mut snapshot: Vec<u8>, state_bytes: &[u8]) -> Vec<u8> {
        let mut body = &snapshot[22..];
        let oplog_len = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
        body = &body[4 + oplog_len..];
        let old_state_len = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
        let state_len_pos = 22 + 4 + oplog_len;
        let state_start = state_len_pos + 4;
        let state_end = state_start + old_state_len;
        snapshot[state_len_pos..state_start]
            .copy_from_slice(&(state_bytes.len() as u32).to_le_bytes());
        snapshot.splice(state_start..state_end, state_bytes.iter().copied());
        recheck_fast_blob(snapshot)
    }

    fn insert_many_with_single_list_op(
        txn: &mut crate::txn::Transaction,
        list: &crate::handler::ListHandler,
        pos: usize,
        values: Vec<LoroValue>,
    ) {
        let len = values.len();
        let inner = list.inner.try_attached_state().unwrap();
        txn.apply_local_op(
            inner.container_idx,
            crate::op::RawOpContent::List(ListOp::Insert {
                slice: ListSlice::RawData(Cow::Owned(values)),
                pos,
            }),
            EventHint::InsertList {
                len: len as u32,
                pos,
            },
            &inner.doc,
        )
        .unwrap();
    }

    #[test]
    fn richtext_handler() {
        let loro = LoroDoc::new();
        loro.set_peer_id(1).unwrap();
        let loro2 = LoroDoc::new();
        loro2.set_peer_id(2).unwrap();

        let mut txn = loro.txn().unwrap();
        let text = txn.get_text("hello");
        text.insert_with_txn(&mut txn, 0, "hello", PosType::Unicode)
            .unwrap();
        txn.commit().unwrap();
        let exported = loro.export(ExportMode::all_updates()).unwrap();

        loro2.import(&exported).unwrap();
        let mut txn = loro2.txn().unwrap();
        let text = txn.get_text("hello");
        assert_eq!(&**text.get_value().as_string().unwrap(), "hello");
        text.insert_with_txn(&mut txn, 5, " world", PosType::Unicode)
            .unwrap();
        assert_eq!(&**text.get_value().as_string().unwrap(), "hello world");
        txn.commit().unwrap();

        loro.import(&loro2.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        let txn = loro.txn().unwrap();
        let text = txn.get_text("hello");
        assert_eq!(&**text.get_value().as_string().unwrap(), "hello world");
        txn.commit().unwrap();

        // test checkout
        loro.checkout(&Frontiers::from_id(ID::new(2, 1))).unwrap();
        assert_eq!(&**text.get_value().as_string().unwrap(), "hello w");
    }

    #[test]
    fn richtext_handler_concurrent() {
        let loro = LoroDoc::new();
        let mut txn = loro.txn().unwrap();
        let handler = loro.get_text("richtext");
        handler
            .insert_with_txn(&mut txn, 0, "hello", PosType::Unicode)
            .unwrap();
        txn.commit().unwrap();
        for i in 0..100 {
            let new_loro = LoroDoc::new();
            new_loro
                .import(&loro.export(ExportMode::all_updates()).unwrap())
                .unwrap();
            let mut txn = new_loro.txn().unwrap();
            let handler = new_loro.get_text("richtext");
            handler
                .insert_with_txn(&mut txn, i % 5, &i.to_string(), PosType::Unicode)
                .unwrap();
            txn.commit().unwrap();
            loro.import(
                &new_loro
                    .export(ExportMode::updates(&loro.oplog_vv()))
                    .unwrap(),
            )
            .unwrap();
        }
    }

    #[test]
    fn cross_doc_txn_is_rejected() {
        // `insert_with_txn`/`delete_with_txn` are public API, so a transaction
        // from one document can be fed to another document's handler. That must
        // be rejected with `UnmatchedContext` rather than silently stamping the
        // target doc's state/oplog with the wrong peer+counter. Regression test
        // for the always-on (release included) context check in
        // `Transaction::apply_local_op`.
        let doc_a = LoroDoc::new();
        doc_a.set_peer_id(1).unwrap();
        let doc_b = LoroDoc::new();
        doc_b.set_peer_id(2).unwrap();

        // Seed doc_b so it has real state we can prove stays untouched.
        {
            let mut txn_b = doc_b.txn().unwrap();
            doc_b
                .get_text("text")
                .insert_with_txn(&mut txn_b, 0, "ok", PosType::Unicode)
                .unwrap();
            txn_b.commit().unwrap();
        }
        let vv_before = doc_b.oplog_vv();

        // Feed doc_a's transaction to doc_b's handler.
        let mut txn_a = doc_a.txn().unwrap();
        let text_b = doc_b.get_text("text");
        let insert_err = text_b
            .insert_with_txn(&mut txn_a, 0, "x", PosType::Unicode)
            .unwrap_err();
        assert!(matches!(insert_err, LoroError::UnmatchedContext { .. }));
        let delete_err = text_b
            .delete_with_txn(&mut txn_a, 0, 1, PosType::Unicode)
            .unwrap_err();
        assert!(matches!(delete_err, LoroError::UnmatchedContext { .. }));
        txn_a.commit().unwrap();

        // doc_b is unchanged: content and version vector identical.
        assert_eq!(&**text_b.get_value().as_string().unwrap(), "ok");
        assert_eq!(doc_b.oplog_vv(), vv_before);
    }

    #[test]
    fn list_import_batch_stays_consistent_after_repeated_tail_splits() {
        let doc_a = LoroDoc::new();
        doc_a.set_peer_id(1).unwrap();
        let mut txn = doc_a.txn().unwrap();
        let list_a = txn.get_list("list");
        insert_many_with_single_list_op(
            &mut txn,
            &list_a,
            0,
            (0..300).map(LoroValue::I64).collect(),
        );
        txn.commit().unwrap();

        let doc_b = LoroDoc::new();
        doc_b.set_peer_id(2).unwrap();
        doc_b
            .import(&doc_a.export(ExportMode::all_updates()).unwrap())
            .unwrap();

        let list_b = doc_b.get_list("list");
        let mut vv = doc_a.oplog_vv();
        let mut updates = Vec::new();
        for (i, pos) in [100, 201, 252, 278].into_iter().enumerate() {
            list_b.insert(pos, 1000 + i as i64).unwrap();
            updates.push(doc_b.export(ExportMode::updates(&vv)).unwrap());
            vv = doc_b.oplog_vv();
        }

        doc_a.import_batch(&updates).unwrap();
        doc_a.check_state_diff_calc_consistency_slow();
        doc_b.check_state_diff_calc_consistency_slow();
        assert_eq!(doc_a.get_deep_value(), doc_b.get_deep_value());
    }

    #[test]
    fn richtext_handler_mark() {
        let loro = LoroDoc::new_auto_commit();
        let handler = loro.get_text("richtext");
        handler.insert(0, "hello world", PosType::Unicode).unwrap();
        handler
            .mark(0, 5, "bold", true.into(), PosType::Event)
            .unwrap();
        loro.commit_then_renew();

        // assert has bold
        let value = handler.get_richtext_value();
        assert_eq!(value[0]["insert"], "hello".into());
        let meta = value[0]["attributes"].as_map().unwrap();
        assert_eq!(meta.len(), 1);
        meta.get("bold").unwrap();

        let loro2 = LoroDoc::new_auto_commit();
        loro2
            .import(&loro.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        let handler2 = loro2.get_text("richtext");
        assert_eq!(&**handler2.get_value().as_string().unwrap(), "hello world");

        // assert has bold
        let value = handler2.get_richtext_value();
        assert_eq!(value[0]["insert"], "hello".into());
        let meta = value[0]["attributes"].as_map().unwrap();
        assert_eq!(meta.len(), 1);
        meta.get("bold").unwrap();

        // insert after bold should be bold
        {
            handler2.insert(5, " new", PosType::Unicode).unwrap();
            let value = handler2.get_richtext_value();
            assert_eq!(
                value.to_json_value(),
                serde_json::json!([
                    {"insert": "hello new", "attributes": {"bold": true}},
                    {"insert": " world"}
                ])
            );
        }
    }

    #[test]
    fn richtext_snapshot() {
        let loro = LoroDoc::new();
        let mut txn = loro.txn().unwrap();
        let handler = loro.get_text("richtext");
        handler
            .insert_with_txn(&mut txn, 0, "hello world", PosType::Unicode)
            .unwrap();
        handler
            .mark_with_txn(&mut txn, 0, 5, "bold", true.into(), PosType::Event)
            .unwrap();
        txn.commit().unwrap();

        let loro2 = LoroDoc::new();
        loro2
            .import(&loro.export(ExportMode::snapshot()).unwrap())
            .unwrap();
        let handler2 = loro2.get_text("richtext");
        assert_eq!(
            handler2.get_richtext_value().to_json_value(),
            serde_json::json!([
                {"insert": "hello", "attributes": {"bold": true}},
                {"insert": " world"}
            ])
        );
    }

    #[test]
    fn text_snapshot_string_queries_do_not_decode_state() {
        let loro = LoroDoc::new_auto_commit();
        let text = loro.get_text("text");
        text.insert(0, "a😀文", PosType::Unicode).unwrap();
        text.mark(1, 3, "bold", true.into(), PosType::Unicode)
            .unwrap();

        let restored = LoroDoc::new();
        restored
            .import(&loro.export(ExportMode::snapshot()).unwrap())
            .unwrap();
        let text = restored.get_text("text");
        assert!(!text.attached_handler().unwrap().has_decoded_state());

        assert_eq!(text.len_unicode(), 3);
        assert_eq!(text.len_utf16(), 4);
        assert_eq!(text.len_utf8(), "a😀文".len());
        assert_eq!(text.char_at(1, PosType::Unicode).unwrap(), '😀');
        assert_eq!(text.slice(1, 3, PosType::Unicode).unwrap(), "😀文");
        assert_eq!(
            text.convert_pos(2, PosType::Unicode, PosType::Utf16),
            Some(3)
        );
        assert!(matches!(
            text.delete_utf16(2, 1),
            Err(LoroError::UTF16InUnicodeCodePoint { pos: 2 })
        ));
        assert!(matches!(
            text.delete_utf8(2, 1),
            Err(LoroError::UTF8InUnicodeCodePoint { pos: 2 })
        ));
        assert!(matches!(
            text.slice_delta(2, 3, PosType::Utf16),
            Err(LoroError::UTF16InUnicodeCodePoint { pos: 2 })
        ));
        assert!(matches!(
            text.slice_delta(2, 3, PosType::Bytes),
            Err(LoroError::UTF8InUnicodeCodePoint { pos: 2 })
        ));
        assert!(!text.attached_handler().unwrap().has_decoded_state());

        assert_eq!(text.get_delta().len(), 2);
        assert!(text.attached_handler().unwrap().has_decoded_state());
    }

    #[test]
    fn text_lazy_event_queries_match_decoded_state() {
        let loro = LoroDoc::new_auto_commit();
        let text = loro.get_text("text");
        text.insert(0, "ab😀cd", PosType::Unicode).unwrap();
        text.mark(1, 4, "bold", true.into(), PosType::Unicode)
            .unwrap();
        text.mark(2, 3, "link", "x".into(), PosType::Unicode)
            .unwrap();

        let lazy_doc = LoroDoc::new();
        lazy_doc
            .import(&loro.export(ExportMode::snapshot()).unwrap())
            .unwrap();
        let lazy_text = lazy_doc.get_text("text");

        let decoded_doc = LoroDoc::new();
        decoded_doc
            .import(&loro.export(ExportMode::snapshot()).unwrap())
            .unwrap();
        let decoded_text = decoded_doc.get_text("text");
        decoded_text.get_delta();

        assert!(!lazy_text.attached_handler().unwrap().has_decoded_state());
        assert!(decoded_text.attached_handler().unwrap().has_decoded_state());

        for pos_type in [
            PosType::Event,
            PosType::Unicode,
            PosType::Utf16,
            PosType::Bytes,
        ] {
            assert_eq!(lazy_text.len(pos_type), decoded_text.len(pos_type));
            for pos in 0..=decoded_text.len(pos_type) {
                assert_eq!(
                    lazy_text.convert_pos(pos, pos_type, PosType::Unicode),
                    decoded_text.convert_pos(pos, pos_type, PosType::Unicode),
                    "convert {pos_type:?} pos {pos} to unicode"
                );
                assert_eq!(
                    lazy_text.convert_pos(pos, pos_type, PosType::Event),
                    decoded_text.convert_pos(pos, pos_type, PosType::Event),
                    "convert {pos_type:?} pos {pos} to event"
                );
                if pos < decoded_text.len(pos_type) {
                    assert_eq!(
                        lazy_text.char_at(pos, pos_type),
                        decoded_text.char_at(pos, pos_type),
                        "char_at {pos_type:?} pos {pos}"
                    );
                }
                for end in pos..=decoded_text.len(pos_type) {
                    assert_eq!(
                        lazy_text.slice(pos, end, pos_type),
                        decoded_text.slice(pos, end, pos_type),
                        "slice {pos_type:?} {pos}..{end}"
                    );
                }
            }
        }
    }

    #[test]
    fn deep_value_with_id_uses_lazy_values_for_snapshot_roots() {
        let loro = LoroDoc::new_auto_commit();
        let text = loro.get_text("text");
        text.insert(0, "hello", PosType::Unicode).unwrap();
        let map = loro.get_map("map");
        map.insert("key", "value").unwrap();
        let list = loro.get_list("list");
        list.push("item").unwrap();

        let restored = LoroDoc::new();
        restored
            .import(&loro.export(ExportMode::snapshot()).unwrap())
            .unwrap();
        let text = restored.get_text("text");
        let map = restored.get_map("map");
        let list = restored.get_list("list");

        let value = restored.get_deep_value_with_id();
        assert_eq!(value["text"]["value"], "hello".into());
        assert_eq!(value["map"]["value"]["key"], "value".into());
        assert_eq!(value["list"]["value"][0], "item".into());
        assert!(!text.attached_handler().unwrap().has_decoded_state());
        assert!(!map.attached_handler().unwrap().has_decoded_state());
        assert!(!list.attached_handler().unwrap().has_decoded_state());
    }

    #[test]
    fn lazy_value_reads_do_not_write_stale_snapshot_after_mutation() {
        let loro = LoroDoc::new_auto_commit();
        let map = loro.get_map("map");
        map.insert("key", "old").unwrap();
        let child = map
            .insert_container("child", MapHandler::new_detached())
            .unwrap();
        child.insert("nested", "old").unwrap();
        let list = loro.get_list("list");
        list.push("old").unwrap();
        let child_list = list.push_container(ListHandler::new_detached()).unwrap();
        child_list.push("nested-old").unwrap();

        let restored = LoroDoc::new();
        restored
            .import(&loro.export(ExportMode::snapshot()).unwrap())
            .unwrap();
        let map = restored.get_map("map");
        let list = restored.get_list("list");

        assert_eq!(map.get("key").unwrap(), "old".into());
        assert_eq!(list.get(0).unwrap(), "old".into());
        let child = match map.get_("child").unwrap() {
            ValueOrHandler::Handler(handler) => handler.into_map().unwrap(),
            ValueOrHandler::Value(value) => panic!("expected child map, got {value:?}"),
        };
        let child_list = match list.get_(1).unwrap() {
            ValueOrHandler::Handler(handler) => handler.into_list().unwrap(),
            ValueOrHandler::Value(value) => panic!("expected child list, got {value:?}"),
        };

        map.insert("key", "new").unwrap();
        child.insert("nested", "new").unwrap();
        list.delete(0, 1).unwrap();
        list.insert(0, "new").unwrap();
        child_list.delete(0, 1).unwrap();
        child_list.insert(0, "nested-new").unwrap();
        restored.commit_then_renew();

        let roundtrip = LoroDoc::new();
        roundtrip
            .import(&restored.export(ExportMode::snapshot()).unwrap())
            .unwrap();
        assert_eq!(
            roundtrip.get_deep_value().to_json_value(),
            serde_json::json!({
                "map": { "key": "new", "child": { "nested": "new" } },
                "list": ["new", ["nested-new"]]
            })
        );
    }

    #[test]
    fn fast_snapshot_with_trailing_bytes_is_rejected_on_import() {
        let loro = LoroDoc::new_auto_commit();
        let map = loro.get_map("map");
        map.insert("key", "value").unwrap();
        let mut snapshot = loro.export(ExportMode::snapshot()).unwrap();
        snapshot.push(0xff);
        let corrupted = recheck_fast_blob(snapshot);

        let doc = LoroDoc::new();
        assert!(doc.import(&corrupted).is_err());
    }

    #[test]
    fn fast_snapshot_with_trailing_bytes_is_rejected_by_meta_decoder() {
        let loro = LoroDoc::new_auto_commit();
        let map = loro.get_map("map");
        map.insert("key", "value").unwrap();
        let mut snapshot = loro.export(ExportMode::snapshot()).unwrap();
        snapshot.push(0xff);
        let corrupted = recheck_fast_blob(snapshot);

        assert!(LoroDoc::decode_import_blob_meta(&corrupted, true).is_err());
    }

    #[test]
    fn fast_snapshot_empty_sstable_meta_is_rejected_on_import() {
        let loro = LoroDoc::new_auto_commit();
        let map = loro.get_map("map");
        map.insert("key", "value").unwrap();
        let snapshot = loro.export(ExportMode::snapshot()).unwrap();

        let mut malformed_state = Vec::new();
        malformed_state.extend_from_slice(b"LORO");
        malformed_state.push(0);
        malformed_state.extend_from_slice(&0u32.to_le_bytes());
        let checksum = xxhash_rust::xxh32::xxh32(&[], u32::from_le_bytes(*b"LORO"));
        malformed_state.extend_from_slice(&checksum.to_le_bytes());
        malformed_state.extend_from_slice(&5u32.to_le_bytes());
        let corrupted = replace_fast_snapshot_state_bytes(snapshot, &malformed_state);

        let doc = LoroDoc::new();
        assert!(doc.import(&corrupted).is_err());
    }

    #[test]
    fn tree_meta() {
        let loro = LoroDoc::new_auto_commit();
        loro.set_peer_id(1).unwrap();
        let tree = loro.get_tree("root");
        let id = tree.create(TreeParentId::Root).unwrap();
        let meta = tree.get_meta(id).unwrap();
        meta.insert("a", 123).unwrap();
        loro.commit_then_renew();
        let meta = tree.get_meta(id).unwrap();
        assert_eq!(meta.get("a").unwrap(), 123.into());
        assert_eq!(
            json!([{"parent":null,"meta":{"a":123},"id":"0@1","index":0,"children":[],"fractional_index":"80"}]),
            tree.get_deep_value().to_json_value()
        );
        let bytes = loro.export(ExportMode::snapshot()).unwrap();
        let loro2 = LoroDoc::new();
        loro2.import(&bytes).unwrap();
    }

    #[test]
    fn tree_meta_event() {
        use std::sync::Arc;
        let loro = LoroDoc::new_auto_commit();
        let tree = loro.get_tree("root");
        let text = loro.get_text("text");

        let id = tree.create(TreeParentId::Root).unwrap();
        let meta = tree.get_meta(id).unwrap();
        meta.insert("a", 1).unwrap();
        text.insert(0, "abc", PosType::Unicode).unwrap();
        let _id2 = tree.create(TreeParentId::Root).unwrap();
        meta.insert("b", 2).unwrap();

        let loro2 = LoroDoc::new_auto_commit();
        let _g = loro2.subscribe_root(Arc::new(|e| {
            println!("{} {:?} ", e.event_meta.by, e.event_meta.diff)
        }));
        loro2
            .import(&loro.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        assert_eq!(loro.get_deep_value(), loro2.get_deep_value());
    }

    #[test]
    fn richtext_apply_delta() {
        let loro = LoroDoc::new_auto_commit();
        let text = loro.get_text("text");
        text.apply_delta(&[TextDelta::Insert {
            insert: "Hello World!".into(),
            attributes: None,
        }])
        .unwrap();
        dbg!(text.get_richtext_value());
        text.apply_delta(&[
            TextDelta::Retain {
                retain: 6,
                attributes: Some(fx_map!("italic".into() => loro_common::LoroValue::Bool(true))),
            },
            TextDelta::Insert {
                insert: "New ".into(),
                attributes: Some(fx_map!("bold".into() => loro_common::LoroValue::Bool(true))),
            },
        ])
        .unwrap();
        dbg!(text.get_richtext_value());
        loro.commit_then_renew();
        assert_eq!(
            text.get_richtext_value().to_json_value(),
            json!([
                {"insert": "Hello ", "attributes": {"italic": true}},
                {"insert": "New ", "attributes": {"bold": true}},
                {"insert": "World!"}

            ])
        )
    }

    #[test]
    fn richtext_apply_delta_marks_without_growth() {
        let loro = LoroDoc::new_auto_commit();
        let text = loro.get_text("text");
        text.insert(0, "abc", PosType::Unicode).unwrap();

        text.apply_delta(&[TextDelta::Retain {
            retain: 3,
            attributes: Some(fx_map!("bold".into() => LoroValue::Bool(true))),
        }])
        .unwrap();
        loro.commit_then_renew();

        assert_eq!(text.to_string(), "abc");
        assert_eq!(
            text.get_richtext_value().to_json_value(),
            json!([{"insert": "abc", "attributes": {"bold": true}}])
        );
    }

    #[test]
    fn richtext_apply_delta_grows_for_mark_gap() {
        let loro = LoroDoc::new_auto_commit();
        let text = loro.get_text("text");

        text.apply_delta(&[TextDelta::Retain {
            retain: 1,
            attributes: Some(fx_map!("bold".into() => LoroValue::Bool(true))),
        }])
        .unwrap();
        loro.commit_then_renew();

        assert_eq!(text.to_string(), "\n");
        assert_eq!(
            text.get_richtext_value().to_json_value(),
            json!([{"insert": "\n", "attributes": {"bold": true}}])
        );
    }

    #[test]
    fn richtext_apply_delta_ignores_empty_inserts() {
        let loro = LoroDoc::new_auto_commit();
        let text = loro.get_text("text");
        text.insert(0, "seed", PosType::Unicode).unwrap();

        text.apply_delta(&[TextDelta::Insert {
            insert: "".into(),
            attributes: Some(fx_map!("bold".into() => LoroValue::Bool(true))),
        }])
        .unwrap();
        loro.commit_then_renew();

        assert_eq!(text.to_string(), "seed");
        assert_eq!(
            text.get_richtext_value().to_json_value(),
            json!([{"insert": "seed"}])
        );
    }

    #[test]
    fn handler_trait_dispatch_reports_attached_container_identity() {
        let loro = LoroDoc::new_auto_commit();
        let handlers = [
            (loro.get_text("text").to_handler(), ContainerType::Text),
            (loro.get_map("map").to_handler(), ContainerType::Map),
            (loro.get_list("list").to_handler(), ContainerType::List),
            (
                loro.get_movable_list("movable").to_handler(),
                ContainerType::MovableList,
            ),
            (loro.get_tree("tree").to_handler(), ContainerType::Tree),
        ];

        for (handler, expected_type) in handlers {
            assert!(handler.is_attached());
            assert!(handler.attached_handler().is_some());
            assert!(handler.doc().is_some());
            assert!(handler.get_attached().is_some());
            assert_eq!(handler.kind(), expected_type);
            assert_eq!(handler.c_type(), expected_type);
            assert_eq!(handler.id().container_type(), expected_type);
            assert_eq!(
                Handler::from_handler(handler.clone()).unwrap().c_type(),
                expected_type
            );

            handler.get_value();
            handler.get_deep_value();
            handler.clear().unwrap();
        }
    }

    #[test]
    fn handler_trait_dispatch_reports_detached_container_identity() {
        let handlers = [
            (
                Handler::new_unattached(ContainerType::Text).unwrap(),
                ContainerType::Text,
            ),
            (
                Handler::new_unattached(ContainerType::Map).unwrap(),
                ContainerType::Map,
            ),
            (
                Handler::new_unattached(ContainerType::List).unwrap(),
                ContainerType::List,
            ),
            (
                Handler::new_unattached(ContainerType::MovableList).unwrap(),
                ContainerType::MovableList,
            ),
            (
                Handler::new_unattached(ContainerType::Tree).unwrap(),
                ContainerType::Tree,
            ),
        ];

        for (handler, expected_type) in handlers {
            assert!(!handler.is_attached());
            assert!(handler.attached_handler().is_none());
            assert!(handler.doc().is_none());
            assert!(handler.get_attached().is_none());
            assert_eq!(handler.kind(), expected_type);
            assert_eq!(handler.c_type(), expected_type);
            assert_eq!(handler.id().container_type(), expected_type);
            assert_eq!(handler.idx().get_type(), expected_type);
            assert_eq!(
                Handler::from_handler(handler.clone()).unwrap().c_type(),
                expected_type
            );
        }
    }

    #[test]
    fn attaching_detached_handlers_sets_parent_and_attached_back_reference() {
        let loro = LoroDoc::new_auto_commit();

        let map = loro.get_map("map");
        let detached_text = TextHandler::new_detached();
        detached_text
            .insert(0, "detached", PosType::Unicode)
            .unwrap();
        let attached_text = map.insert_container("text", detached_text.clone()).unwrap();
        assert!(attached_text.is_attached());
        assert_eq!(attached_text.to_string(), "detached");
        assert_eq!(attached_text.parent().unwrap().c_type(), ContainerType::Map);
        assert_eq!(
            detached_text.get_attached().unwrap().id(),
            attached_text.id()
        );

        let list = loro.get_list("list");
        let detached_map = MapHandler::new_detached();
        detached_map.insert("k", 1_i64).unwrap();
        let attached_map = list.insert_container(0, detached_map.clone()).unwrap();
        assert!(attached_map.is_attached());
        assert_eq!(attached_map.parent().unwrap().c_type(), ContainerType::List);
        assert_eq!(detached_map.get_attached().unwrap().id(), attached_map.id());

        let movable = loro.get_movable_list("movable");
        let detached_list = ListHandler::new_detached();
        detached_list.push("item").unwrap();
        let attached_list = movable.insert_container(0, detached_list.clone()).unwrap();
        assert!(attached_list.is_attached());
        assert_eq!(
            attached_list.parent().unwrap().c_type(),
            ContainerType::MovableList
        );
        assert_eq!(
            detached_list.get_attached().unwrap().id(),
            attached_list.id()
        );

        let nested = attached_map
            .insert_container("movable", MovableListHandler::new_detached())
            .unwrap();
        assert_eq!(nested.parent().unwrap().id(), attached_map.id());
    }

    #[test]
    fn unknown_handler_reports_identity_without_materializing_value() {
        let loro = LoroDoc::new_auto_commit();
        let id = ContainerID::Root {
            name: "unknown".into(),
            container_type: ContainerType::Unknown(7),
        };
        let handler = Handler::new_attached(id.clone(), loro.clone());
        let unknown = handler.as_unknown().unwrap();

        assert!(unknown.is_attached());
        assert_eq!(unknown.kind(), ContainerType::Unknown(7));
        assert_eq!(unknown.id(), id);
        assert_eq!(unknown.to_handler().c_type(), ContainerType::Unknown(7));
        assert!(unknown.doc().is_some());
        assert!(!unknown.is_deleted());
        assert_eq!(format!("{unknown:?}"), "UnknownHandler");
        assert!(unknown.get_attached().is_some());
        assert!(super::UnknownHandler::from_handler(handler.clone()).is_some());

        // This version cannot create or copy a container of an unknown type
        assert!(matches!(
            Handler::new_unattached(ContainerType::Unknown(7)),
            Err(LoroError::ArgErr(_))
        ));
        let map = loro.get_map("map");
        assert!(matches!(
            map.insert_container("k", handler),
            Err(LoroError::ArgErr(_))
        ));
        assert!(map.is_empty());
    }

    #[test]
    fn deep_value_with_id_cid_matches_container_id_string() {
        let loro = LoroDoc::new_auto_commit();
        let map = loro.get_map("map");
        map.insert("key", "value").unwrap();
        let child = map
            .insert_container("child", ListHandler::new_detached())
            .unwrap();
        child.push("item").unwrap();

        let value = loro.get_deep_value_with_id();
        assert_eq!(
            value["map"]["cid"].to_json_value(),
            json!(map.id().to_string())
        );
        assert_eq!(
            value["map"]["cid"].to_json_value(),
            json!("cid:root-map:Map")
        );
        let child_cid = value["map"]["value"]["child"]["cid"].to_json_value();
        assert_eq!(child_cid, json!(child.id().to_string()));
        let child_cid = child_cid.as_str().unwrap();
        assert!(child_cid.starts_with("cid:"), "unexpected cid: {child_cid}");
        assert!(!child_cid.contains("idx:"), "unexpected cid: {child_cid}");

        // The per-container handler API emits the same node shape
        let map_value = map.get_deep_value_with_id().unwrap();
        assert_eq!(
            map_value["cid"].to_json_value(),
            json!(map.id().to_string())
        );
        assert_eq!(
            map_value["value"]["child"]["cid"].to_json_value(),
            json!(child.id().to_string())
        );
        assert_eq!(
            map_value["value"]["child"]["value"][0].to_json_value(),
            json!("item")
        );
    }

    #[test]
    fn text_and_tree_deep_value_with_id() {
        let loro = LoroDoc::new_auto_commit();
        let text = loro.get_text("text");
        text.insert(0, "hello", PosType::Unicode).unwrap();
        let text_value = text.get_deep_value_with_id().unwrap();
        assert_eq!(
            text_value.to_json_value(),
            json!({"cid": text.id().to_string(), "value": "hello"})
        );

        let tree = loro.get_tree("tree");
        let node = tree.create(TreeParentId::Root).unwrap();
        tree.get_meta(node).unwrap().insert("name", "root").unwrap();
        let tree_value = tree.get_deep_value_with_id().unwrap();
        assert_eq!(
            tree_value["cid"].to_json_value(),
            json!(tree.id().to_string())
        );
        assert_eq!(
            tree_value["value"][0]["meta"]["name"].to_json_value(),
            json!("root")
        );

        // Detached containers must error rather than panic
        let detached_text = TextHandler::new_detached();
        assert!(matches!(
            detached_text.get_deep_value_with_id(),
            Err(LoroError::MisuseDetachedContainer { .. })
        ));
        let detached_tree = crate::handler::TreeHandler::new_detached();
        assert!(matches!(
            detached_tree.get_deep_value_with_id(),
            Err(LoroError::MisuseDetachedContainer { .. })
        ));
    }

    #[test]
    fn list_slice_deep_value() {
        let loro = LoroDoc::new_auto_commit();
        let list = loro.get_list("list");
        list.push("a").unwrap();
        list.push("b").unwrap();
        let child = list.push_container(MapHandler::new_detached()).unwrap();
        child.insert("k", "v").unwrap();
        list.push("d").unwrap();

        // Full range with ids: containers become { cid, value } nodes
        let all = list.get_slice_deep_value_with_id(0, 4).unwrap();
        assert_eq!(all[0].to_json_value(), json!("a"));
        assert_eq!(
            all[2].to_json_value(),
            json!({"cid": child.id().to_string(), "value": {"k": "v"}})
        );

        // Sub-range without ids: containers become their plain deep value
        let mid = list.get_slice_deep_value(1, 3).unwrap();
        assert_eq!(mid.to_json_value(), json!(["b", {"k": "v"}]));

        // Bounds are clamped to the list length
        let clamped = list.get_slice_deep_value_with_id(2, 100).unwrap();
        assert_eq!(clamped.to_json_value().as_array().unwrap().len(), 2);
        let clamped_start = list.get_slice_deep_value_with_id(100, 200).unwrap();
        assert_eq!(clamped_start.to_json_value(), json!([]));

        // Empty and inverted ranges return an empty list
        assert_eq!(
            list.get_slice_deep_value(2, 2).unwrap().to_json_value(),
            json!([])
        );
        assert_eq!(
            list.get_slice_deep_value(3, 1).unwrap().to_json_value(),
            json!([])
        );

        // Detached lists must error rather than panic
        let detached = ListHandler::new_detached();
        assert!(matches!(
            detached.get_slice_deep_value_with_id(0, 1),
            Err(LoroError::MisuseDetachedContainer { .. })
        ));
        assert!(matches!(
            detached.get_slice_deep_value(0, 1),
            Err(LoroError::MisuseDetachedContainer { .. })
        ));
    }

    #[test]
    fn movable_list_slice_deep_value() {
        let loro = LoroDoc::new_auto_commit();
        let list = loro.get_movable_list("list");
        list.push("a".into()).unwrap();
        let child = list.push_container(ListHandler::new_detached()).unwrap();
        child.push("x").unwrap();
        list.push("b".into()).unwrap();

        let all = list.get_slice_deep_value_with_id(0, 3).unwrap();
        assert_eq!(
            all[1].to_json_value(),
            json!({"cid": child.id().to_string(), "value": ["x"]})
        );

        let plain = list.get_slice_deep_value(0, 2).unwrap();
        assert_eq!(plain.to_json_value(), json!(["a", ["x"]]));

        // Whole-container deep value with id errors on detached containers
        let attached = list.get_deep_value_with_id().unwrap();
        assert_eq!(
            attached["cid"].to_json_value(),
            json!(list.id().to_string())
        );
        let detached = MovableListHandler::new_detached();
        assert!(matches!(
            detached.get_deep_value_with_id(),
            Err(LoroError::MisuseDetachedContainer { .. })
        ));
        assert!(matches!(
            detached.get_slice_deep_value_with_id(0, 1),
            Err(LoroError::MisuseDetachedContainer { .. })
        ));
        assert!(matches!(
            detached.get_slice_deep_value(0, 1),
            Err(LoroError::MisuseDetachedContainer { .. })
        ));
    }
}
