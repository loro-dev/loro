#![doc = include_str!("../README.md")]
#![allow(clippy::uninlined_format_args)]
#![warn(missing_docs)]
#![warn(missing_debug_implementations)]
/// Re-export of the [`bytes`](https://docs.rs/bytes) crate used by
/// [`LoroDoc::from_snapshot_bytes`], so callers can build a matching
/// [`bytes::Bytes`] without depending on a compatible `bytes` version themselves.
pub use bytes;
use event::DiffBatch;
use event::{DiffEvent, Subscriber};
pub use loro_common::InternalString;
pub use loro_internal::cursor::CannotFindRelativePosition;
use loro_internal::cursor::Cursor;
use loro_internal::cursor::PosQueryResult;
use loro_internal::cursor::Side;
pub use loro_internal::encoding::{ImportBatchDetail, ImportBlobOutcome, ImportStatus};
use loro_internal::handler::{HandlerTrait, ValueOrHandler};
pub use loro_internal::loro::ChangeTravelError;
pub use loro_internal::pre_commit::{
    ChangeModifier, FirstCommitFromPeerCallback, FirstCommitFromPeerPayload, PreCommitCallback,
    PreCommitCallbackPayload,
};
pub use loro_internal::sync;
pub use loro_internal::undo::{OnPop, UndoItemMeta, UndoOrRedo};
use loro_internal::version::shrink_frontiers;
pub use loro_internal::version::ImVersionVector;
use loro_internal::DocState;
use loro_internal::LoroDoc as InnerLoroDoc;
use loro_internal::OpLog;
use loro_internal::{
    handler::Handler as InnerHandler, ListHandler as InnerListHandler,
    MapHandler as InnerMapHandler, MovableListHandler as InnerMovableListHandler,
    TextHandler as InnerTextHandler, TreeHandler as InnerTreeHandler,
    UnknownHandler as InnerUnknownHandler,
};
use rustc_hash::FxHashSet;
use std::cmp::Ordering;
use std::ops::ControlFlow;
use std::ops::Deref;
use std::ops::Range;
use std::sync::Arc;
use tracing::info;

pub use loro_internal::diff::diff_impl::UpdateOptions;
pub use loro_internal::diff::diff_impl::UpdateTimeoutError;
pub use loro_internal::subscription::LocalUpdateCallback;
pub use loro_internal::subscription::PeerIdUpdateCallback;
pub use loro_internal::ChangeMeta;
pub use loro_internal::LORO_VERSION;
pub mod event;
pub use loro_internal::awareness;
pub use loro_internal::change::Timestamp;
pub use loro_internal::configure::Configure;
pub use loro_internal::configure::{StyleConfig, StyleConfigMap};
pub use loro_internal::container::richtext::ExpandType;
pub use loro_internal::container::{ContainerID, ContainerType, IntoContainerId};
pub use loro_internal::cursor;
pub use loro_internal::delta::{TreeDeltaItem, TreeDiff, TreeDiffItem, TreeExternalDiff};
pub use loro_internal::encoding::ImportBlobMetadata;
pub use loro_internal::encoding::{EncodedBlobMode, ExportMode};
pub use loro_internal::event::{EventTriggerKind, Index};
pub use loro_internal::handler::TextDelta;
pub use loro_internal::json;
pub use loro_internal::json::{
    FutureOp as JsonFutureOp, FutureOpWrapper as JsonFutureOpWrapper, JsonChange, JsonOp,
    JsonOpContent, JsonSchema, ListOp as JsonListOp, MapOp as JsonMapOp,
    MovableListOp as JsonMovableListOp, TextOp as JsonTextOp, TreeOp as JsonTreeOp,
};
#[cfg(not(target_arch = "wasm32"))]
pub use loro_internal::kv_store::FileKvStore;
pub use loro_internal::kv_store::{KvStore, MemKvStore};
pub use loro_internal::loro::CommitOptions;
pub use loro_internal::loro::DocAnalysis;
pub use loro_internal::oplog::FrontiersNotIncluded;
pub use loro_internal::undo;
pub use loro_internal::version::{Frontiers, VersionRange, VersionVector, VersionVectorDiff};
pub use loro_internal::ApplyDiff;
pub use loro_internal::Subscription;
pub use loro_internal::UndoManager as InnerUndoManager;
pub use loro_internal::{
    global_memory_budget, global_memory_stats, reclaim_global_memory, set_global_memory_budget,
    try_reclaim_global_to_budget, wasm_linear_memory_exceeded, DocMemoryStats, GlobalMemoryBudget,
    GlobalMemoryStats, MemoryBudget,
};
pub use loro_internal::{loro_value, to_value};
pub use loro_internal::{
    Counter, CounterSpan, FractionalIndex, IdLp, IdSpan, Lamport, PeerID, TreeID, TreeParentId, ID,
};
pub use loro_internal::{
    LoroBinaryValue, LoroEncodeError, LoroError, LoroListValue, LoroMapValue, LoroResult,
    LoroStringValue, LoroTreeError, LoroValue, MemoryLimitExceeded, MemoryLimitKind, ToJson,
};
pub use loro_kv_store as kv_store;

#[cfg(feature = "jsonpath")]
pub use loro_internal::jsonpath;
#[cfg(feature = "jsonpath")]
pub use loro_internal::jsonpath::SubscribeJsonPathCallback;

#[cfg(feature = "counter")]
mod counter;
#[cfg(feature = "counter")]
pub use counter::LoroCounter;

/// How overlapping op ids are compared during import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ImportHistoryMode {
    /// Reject op-id reuse unless the overlapping ops are identical.
    #[default]
    Exact,
    /// Accept only the equivalences JSON export/import is known to introduce:
    /// I64/I64 or I64/Double that match as f64 when at least one integer is outside ±2^53;
    /// Binary vs a same-length list of I64/Double bytes;
    /// non-finite Double vs Null;
    /// a string that parses as a Loro container marker vs any Container (peer compression can rewrite the peer, so the id is not compared);
    /// unknown payloads skipped.
    /// Finite doubles still use ==. Distinct ops that merely look like these conversions are accepted; callers must opt in.
    JsonLossy,
}

/// `LoroDoc` is the entry for the whole document.
/// When it's dropped, all the associated [`Container`]s will be invalidated.
///
/// **Important:** Loro is a pure library and does not handle network protocols.
/// It is the responsibility of the user to manage the storage, loading, and synchronization
/// of the bytes exported by Loro in a manner suitable for their specific environment.
#[derive(Debug)]
pub struct LoroDoc {
    doc: InnerLoroDoc,
    // This field is here to prevent some weird issues in debug mode
    #[cfg(debug_assertions)]
    _temp: u8,
}

impl Default for LoroDoc {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for LoroDoc {
    /// This creates a reference clone, not a deep clone. The cloned doc will share the same
    /// underlying doc as the original one.
    ///
    /// For deep clone, please use the `.fork()` method.
    fn clone(&self) -> Self {
        let doc = self.doc.clone();
        LoroDoc::_new(doc)
    }
}

impl LoroDoc {
    #[inline(always)]
    fn _new(doc: InnerLoroDoc) -> Self {
        Self {
            doc,
            #[cfg(debug_assertions)]
            _temp: 0,
        }
    }

    /// Create a new `LoroDoc` instance.
    #[inline]
    pub fn new() -> Self {
        let doc = InnerLoroDoc::default();
        doc.start_auto_commit();

        LoroDoc::_new(doc)
    }

    /// Duplicate the document with a different PeerID.
    ///
    /// The fork inherits an independent copy of the document memory budget.
    ///
    /// The time complexity and space complexity of this operation are both O(n),
    ///
    /// When called in detached mode, it will fork at the current state frontiers.
    /// It will have the same effect as `fork_at(&self.state_frontiers())`.
    #[inline]
    pub fn fork(&self) -> Self {
        let doc = self.doc.fork();
        LoroDoc::_new(doc)
    }

    /// Fork the document at the given frontiers.
    ///
    /// The created doc will only contain the history before the specified frontiers.
    /// It inherits an independent copy of the document memory budget.
    pub fn fork_at(&self, frontiers: &Frontiers) -> LoroResult<LoroDoc> {
        let new_doc = self.doc.fork_at(frontiers)?;
        new_doc.start_auto_commit();
        Ok(LoroDoc::_new(new_doc))
    }

    /// Get the configurations of the document.
    #[inline]
    pub fn config(&self) -> &Configure {
        self.doc.config()
    }

    /// Maximum number of lazily loaded container values retained by handler reads.
    /// The default is 2048.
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
    /// such as [`Self::get_deep_value`] do not populate this cache.
    ///
    /// The setting is local to this document, is copied independently by forks,
    /// and is not encoded in snapshots or updates.
    pub fn set_decoded_value_cache_limit(&self, limit: usize) {
        self.doc.set_decoded_value_cache_limit(limit);
    }

    /// Get `Change` at the given id.
    ///
    /// `Change` is a grouped continuous operations that share the same id, timestamp, commit message.
    ///
    /// - The id of the `Change` is the id of its first op.
    /// - The second op's id is `{ peer: change.id.peer, counter: change.id.counter + 1 }`
    ///
    /// The same applies on `Lamport`:
    ///
    /// - The lamport of the `Change` is the lamport of its first op.
    /// - The second op's lamport is `change.lamport + 1`
    ///
    /// The length of the `Change` is how many operations it contains
    pub fn get_change(&self, id: ID) -> Option<ChangeMeta> {
        let change = self.doc.oplog().lock().get_change_at(id)?;
        Some(ChangeMeta::from_change(&change))
    }

    /// Reads change metadata, reporting unreadable history instead of an absent change.
    pub fn try_get_change(&self, id: ID) -> LoroResult<Option<ChangeMeta>> {
        self.doc.try_get_change(id)
    }

    /// Decodes the metadata for an imported blob from the provided bytes.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, ExportMode};
    ///
    /// let doc = LoroDoc::new();
    /// doc.get_text("t").insert(0, "Hello").unwrap();
    /// let updates = doc.export(ExportMode::all_updates()).unwrap();
    /// let meta = LoroDoc::decode_import_blob_meta(&updates, true).unwrap();
    /// assert!(meta.change_num >= 1);
    /// ```
    #[inline]
    pub fn decode_import_blob_meta(
        bytes: &[u8],
        check_checksum: bool,
    ) -> LoroResult<ImportBlobMetadata> {
        InnerLoroDoc::decode_import_blob_meta(bytes, check_checksum)
    }

    /// Like [`Self::decode_import_blob_meta`], taking owned ref-counted [`bytes::Bytes`]
    /// to avoid copying the payload buffer while decoding metadata.
    #[inline]
    pub fn decode_import_blob_meta_bytes(
        bytes: bytes::Bytes,
        check_checksum: bool,
    ) -> LoroResult<ImportBlobMetadata> {
        InnerLoroDoc::decode_import_blob_meta_bytes(bytes, check_checksum)
    }

    /// Set whether to record the timestamp of each change. Default is `false`.
    ///
    /// If enabled, the Unix timestamp will be recorded for each change automatically.
    /// You can also set a timestamp explicitly via [`set_next_commit_timestamp`].
    ///
    /// Important: this is a runtime configuration. It is not serialized into updates or
    /// snapshots. You must reapply it for each new `LoroDoc` you create or load.
    ///
    /// NOTE: Timestamps are forced to be in ascending order. If you commit a new change with
    /// a timestamp earlier than the latest, the largest existing timestamp will be used instead.
    ///
    /// # Example
    /// ```
    /// use loro::LoroDoc;
    /// let doc = LoroDoc::new();
    /// doc.set_record_timestamp(true);
    /// doc.get_text("t").insert(0, "hi").unwrap();
    /// doc.commit();
    /// ```
    #[inline]
    pub fn set_record_timestamp(&self, record: bool) {
        self.doc.set_record_timestamp(record);
    }

    /// Enables editing in detached mode, which is disabled by default.
    ///
    /// The doc enter detached mode after calling `detach` or checking out a non-latest version.
    ///
    /// # Important Notes:
    ///
    /// - This mode uses a different PeerID for each checkout.
    /// - Ensure no concurrent operations share the same PeerID if set manually. While
    ///   the PeerID has ops after the current version, writes return
    ///   [`LoroError::ConcurrentOpsWithSamePeerID`]; use another PeerID or check out
    ///   another version to write again.
    /// - Importing does not affect the document's state or version; changes are
    ///   recorded in the [OpLog] only. Call `checkout` to apply changes.
    ///
    /// # Example
    /// ```
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let v0 = doc.state_frontiers();
    /// // Make some edits…
    /// doc.get_text("t").insert(0, "Hello").unwrap();
    /// doc.commit();
    ///
    /// // Travel back and enable detached editing
    /// doc.checkout(&v0).unwrap();
    /// assert!(doc.is_detached());
    /// doc.set_detached_editing(true);
    /// doc.get_text("t").insert(0, "old").unwrap();
    /// // Later, re-attach to see latest again
    /// doc.try_attach().unwrap();
    /// ```
    #[inline]
    pub fn set_detached_editing(&self, enable: bool) {
        self.doc.set_detached_editing(enable);
    }

    /// Whether editing the doc in detached mode is allowed, which is disabled by
    /// default.
    ///
    /// The doc enter detached mode after calling `detach` or checking out a non-latest version.
    ///
    /// # Important Notes:
    ///
    /// - This mode uses a different PeerID for each checkout.
    /// - Ensure no concurrent operations share the same PeerID if set manually. While
    ///   the PeerID has ops after the current version, writes return
    ///   [`LoroError::ConcurrentOpsWithSamePeerID`]; use another PeerID or check out
    ///   another version to write again.
    /// - Importing does not affect the document's state or version; changes are
    ///   recorded in the [OpLog] only. Call `checkout` to apply changes.
    #[inline]
    pub fn is_detached_editing_enabled(&self) -> bool {
        self.doc.is_detached_editing_enabled()
    }

    /// Set the interval of mergeable changes, **in seconds**.
    ///
    /// If two continuous local changes are within the interval, they will be merged into one change.
    /// The default value is 1000 seconds.
    ///
    /// By default, we record timestamps in seconds for each change. So if the merge interval is 1, and changes A and B
    /// have timestamps of 3 and 4 respectively, then they will be merged into one change.
    #[inline]
    pub fn set_change_merge_interval(&self, interval: i64) {
        self.doc.set_change_merge_interval(interval);
    }

    /// Set the rich text format configuration of the document.
    ///
    /// Configure the `expand` behavior for marks used by [`LoroText::mark`]/[`LoroText::unmark`].
    /// This controls how marks grow when text is inserted at their boundaries.
    ///
    /// - `after` (default): inserts just after the range expand the mark
    /// - `before`: inserts just before the range expand the mark
    /// - `both`: inserts on either side expand the mark
    /// - `none`: do not expand at boundaries
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, StyleConfigMap, StyleConfig, ExpandType};
    /// let doc = LoroDoc::new();
    /// let mut styles = StyleConfigMap::new();
    /// styles.insert("bold".into(), StyleConfig { expand: ExpandType::After });
    /// doc.config_text_style(styles);
    /// ```
    #[inline]
    pub fn config_text_style(&self, text_style: StyleConfigMap) {
        self.doc.config_text_style(text_style)
    }

    /// Configures the default text style for the document.
    ///
    /// This method sets the default text style configuration for the document when using LoroText.
    /// If `None` is provided, the default style is reset.
    ///
    /// # Parameters
    ///
    /// - `text_style`: The style configuration to set as the default. `None` to reset.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, StyleConfig, ExpandType};
    /// let doc = LoroDoc::new();
    /// doc.config_default_text_style(Some(StyleConfig { expand: ExpandType::After }));
    /// ```
    pub fn config_default_text_style(&self, text_style: Option<StyleConfig>) {
        self.doc.config_default_text_style(text_style);
    }

    /// Attach the document state to the latest known version.
    ///
    /// > The document becomes detached during a `checkout` operation.
    /// > Being `detached` implies that the `DocState` is not synchronized with the latest version of the `OpLog`.
    /// > In a detached state, the document is not editable, and any `import` operations will be
    /// > recorded in the `OpLog` without being applied to the `DocState`.
    ///
    /// # Panics
    ///
    /// When the latest version cannot be checked out, once no lock is held, so the doc
    /// stays usable. Use [`try_attach`](Self::try_attach), which returns the error.
    #[inline]
    #[deprecated(
        since = "1.18.0",
        note = "use `try_attach`, which returns the error instead of panicking"
    )]
    pub fn attach(&self) {
        self.doc.attach()
    }

    /// Attach the document state to the latest known version, as
    /// [`try_checkout_to_latest`](Self::try_checkout_to_latest).
    #[inline]
    pub fn try_attach(&self) -> LoroResult<()> {
        self.doc.try_attach()
    }

    /// Checkout the `DocState` to a specific version.
    ///
    /// The document becomes detached during a `checkout` operation.
    /// Being `detached` implies that the `DocState` is not synchronized with the latest version of the `OpLog`.
    /// In a detached state, the document is not editable, and any `import` operations will be
    /// recorded in the `OpLog` without being applied to the `DocState`.
    ///
    /// You should call [`try_attach`](Self::try_attach) (or [`try_checkout_to_latest`](Self::try_checkout_to_latest))
    /// to reattach the `DocState` to the latest version of `OpLog`.
    /// If you need to edit while detached, enable [`set_detached_editing(true)`], but note it uses a different
    /// PeerID per checkout.
    ///
    /// Returns [`LoroError::TransactionError`] while a transaction opened through
    /// [`inner`](Self::inner) is still uncommitted.
    #[inline]
    pub fn checkout(&self, frontiers: &Frontiers) -> LoroResult<()> {
        self.doc.checkout(frontiers)
    }

    /// Checkout the `DocState` to the latest version.
    ///
    /// > The document becomes detached during a `checkout` operation.
    /// > Being `detached` implies that the `DocState` is not synchronized with the latest version of the `OpLog`.
    /// > In a detached state, the document is not editable, and any `import` operations will be
    /// > recorded in the `OpLog` without being applied to the `DocState`.
    ///
    /// This has the same effect as `attach`.
    ///
    /// # Panics
    ///
    /// When the latest version cannot be checked out, once no lock is held, so the doc
    /// stays usable. Use [`try_checkout_to_latest`](Self::try_checkout_to_latest), which
    /// returns the error.
    #[inline]
    #[deprecated(
        since = "1.18.0",
        note = "use `try_checkout_to_latest`, which returns the error instead of panicking"
    )]
    pub fn checkout_to_latest(&self) {
        self.doc.checkout_to_latest()
    }

    /// Checkout the `DocState` to the latest version and attach it.
    ///
    /// A detached import does not check ops against the state, so the op log can hold
    /// history the state rejects, such as a list insert past the end from a forged
    /// update. Checking it out then fails, and the doc stays detached at its version and
    /// usable. It also fails while a transaction opened through [`inner`](Self::inner)
    /// is uncommitted.
    #[inline]
    pub fn try_checkout_to_latest(&self) -> LoroResult<()> {
        self.doc.try_checkout_to_latest()
    }

    /// Compare the frontiers with the current OpLog's version.
    ///
    /// If `other` contains any version that's not contained in the current OpLog, return [Ordering::Less].
    #[inline]
    pub fn cmp_with_frontiers(&self, other: &Frontiers) -> Ordering {
        self.doc.cmp_with_frontiers(other)
    }

    /// Compare two frontiers.
    ///
    /// If the frontiers are not included in the document, return [`FrontiersNotIncluded`].
    #[inline]
    pub fn cmp_frontiers(
        &self,
        a: &Frontiers,
        b: &Frontiers,
    ) -> Result<Option<Ordering>, FrontiersNotIncluded> {
        self.doc.cmp_frontiers(a, b)
    }

    /// Force the document enter the detached mode.
    ///
    /// In this mode, importing new updates only records them in the OpLog; the [loro_internal::DocState] is not updated until you reattach.
    ///
    /// Learn more at https://loro.dev/docs/advanced/doc_state_and_oplog#attacheddetached-status
    #[inline]
    pub fn detach(&self) {
        self.doc.detach()
    }

    /// Import a batch of updates/snapshot.
    ///
    /// The data can be in arbitrary order. The import result will be the same.
    /// Auto-commit: same as [`import`], this finalizes the current transaction first.
    ///
    /// # Partial success
    ///
    /// A batch is not all-or-nothing. When a blob fails on its own, for example with
    /// [`LoroError::UsedOpID`] or bytes that do not decode, the other blobs are still
    /// imported and stay in the document, including a dependency that lets pending
    /// updates apply. The batch then returns the error of one failed blob. So an `Err`
    /// does not mean that nothing was applied, and it does not say which blob failed.
    /// Use [`import_batch_detailed`](Self::import_batch_detailed) to get the result of
    /// each blob.
    ///
    /// An `Err` leaves the document unchanged only when the batch failed as a whole:
    ///
    /// - [`LoroError::ImportWhenInTxn`]: the call was refused before any blob was tried.
    /// - A blob whose metadata does not decode
    ///   ([`decode_import_blob_meta`](Self::decode_import_blob_meta)) fails the batch
    ///   before anything is imported.
    /// - The closing checkout, which applies the batch to the state, failed and rolled
    ///   the whole batch back.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, ExportMode};
    /// let a = LoroDoc::new();
    /// a.get_text("t").insert(0, "A").unwrap();
    /// let u1 = a.export(ExportMode::all_updates()).unwrap();
    /// a.get_text("t").insert(1, "B").unwrap();
    /// let u2 = a.export(ExportMode::all_updates()).unwrap();
    ///
    /// let b = LoroDoc::new();
    /// let status = b.import_batch(&[u2, u1]).unwrap(); // arbitrary order
    /// assert!(status.pending.is_none());
    /// ```
    #[inline]
    pub fn import_batch(&self, bytes: &[Vec<u8>]) -> LoroResult<ImportStatus> {
        self.doc.import_batch(bytes)
    }

    /// Like [`Self::import_batch`], taking owned ref-counted [`bytes::Bytes`]
    /// buffers and dropping each buffer right after its blob finishes importing.
    #[inline]
    pub fn import_batch_bytes(&self, bytes: Vec<bytes::Bytes>) -> LoroResult<ImportStatus> {
        self.doc.import_batch_bytes(bytes)
    }

    /// Like [`import_batch`], with the same history mode as [`import_with_history_mode`].
    ///
    /// The existing [`import_batch`] signature stays exact.
    #[inline]
    pub fn import_batch_with_history_mode(
        &self,
        bytes: &[Vec<u8>],
        mode: ImportHistoryMode,
    ) -> LoroResult<ImportStatus> {
        self.doc
            .import_batch_with_history_mode(bytes, mode == ImportHistoryMode::JsonLossy)
    }

    /// Like [`Self::import_batch_with_history_mode`], taking owned [`bytes::Bytes`] buffers.
    #[inline]
    pub fn import_batch_with_history_mode_bytes(
        &self,
        bytes: Vec<bytes::Bytes>,
        mode: ImportHistoryMode,
    ) -> LoroResult<ImportStatus> {
        self.doc
            .import_batch_with_history_mode_bytes(bytes, mode == ImportHistoryMode::JsonLossy)
    }

    /// Import a batch of updates/snapshot and report what happened to each blob.
    ///
    /// It imports as [`import_batch`](Self::import_batch) does: any order, one state
    /// update and one event for the whole batch, and the same partial success. Where
    /// `import_batch` returns the error of one blob, this returns an
    /// [`ImportBatchDetail`]:
    ///
    /// - `blobs[i]` is the [`ImportBlobOutcome`] of `bytes[i]`:
    ///   - `Imported(status)`: the blob is in the document. `status` is what its import
    ///     returned at its turn. Its `pending` changes wait for a dependency, which a
    ///     later blob of the same batch may have brought.
    ///   - `Failed(error)`: the blob failed on its own, and the others were imported
    ///     without it.
    ///   - `RolledBack`: see below.
    /// - `status` is the batch as a whole: `success` is everything its blobs imported,
    ///   and `pending` is everything the document still waits for when the batch ends.
    /// - `rollback_error` is `None` unless the whole batch was rolled back.
    ///
    /// # When the whole batch is rolled back
    ///
    /// The blobs of a batch reach the state together, in one closing checkout. When
    /// the state rejects it, such as a list insert past the end from a forged update,
    /// the whole batch is rolled back: the document is as it was before the call and
    /// stays attached, and no event is emitted. Then:
    ///
    /// - `rollback_error` is `Some` with the error of that checkout,
    /// - every blob that had imported is `RolledBack`, so no blob is `Imported`,
    /// - a blob that failed on its own keeps its `Failed(error)`,
    /// - `status.success` is empty.
    ///
    /// The checkout checks the batch as a whole and cannot say which blob it rejected.
    /// To find it, import the `RolledBack` blobs one by one.
    ///
    /// # Errors
    ///
    /// `Err` means the call was refused and no blob was tried:
    /// [`LoroError::ImportWhenInTxn`] while a transaction opened through
    /// [`inner`](Self::inner) is uncommitted, or when called from an event or
    /// pre-commit callback of this document. A blob that fails is not an `Err`.
    ///
    /// # Differences from `import_batch`
    ///
    /// - A blob whose metadata does not decode
    ///   ([`decode_import_blob_meta`](Self::decode_import_blob_meta)) is `Failed`, and the
    ///   others are imported. `import_batch` returns that error before it imports anything.
    ///   When every blob fails this way, nothing is imported and the document is left as
    ///   it was, including an uncommitted local change.
    /// - A batch of one blob is a plain [`import`](Self::import) in both, which the
    ///   state checks at once. Its failure is `Failed`, never a rollback.
    /// - A detached document has no closing checkout, so nothing is rolled back there.
    ///
    /// # Example
    /// ```
    /// use loro::{ExportMode, ImportBlobOutcome, LoroDoc};
    /// let a = LoroDoc::new();
    /// a.get_text("t").insert(0, "A").unwrap();
    /// let update = a.export(ExportMode::all_updates()).unwrap();
    ///
    /// let b = LoroDoc::new();
    /// let detail = b.import_batch_detailed(&[update, b"not an update".to_vec()]).unwrap();
    /// assert!(matches!(detail.blobs[0], ImportBlobOutcome::Imported(_)));
    /// assert!(matches!(detail.blobs[1], ImportBlobOutcome::Failed(_)));
    /// assert!(detail.rollback_error.is_none());
    /// assert_eq!(b.get_text("t").to_string(), "A");
    /// ```
    #[inline]
    pub fn import_batch_detailed(&self, bytes: &[Vec<u8>]) -> LoroResult<ImportBatchDetail> {
        self.doc.import_batch_detailed(bytes)
    }

    /// Like [`Self::import_batch_detailed`], taking owned [`bytes::Bytes`]
    /// buffers and dropping each buffer right after its blob finishes importing.
    #[inline]
    pub fn import_batch_detailed_bytes(
        &self,
        bytes: Vec<bytes::Bytes>,
    ) -> LoroResult<ImportBatchDetail> {
        self.doc.import_batch_detailed_bytes(bytes)
    }

    /// Like [`import_batch_detailed`](Self::import_batch_detailed), with the same history
    /// mode as [`import_with_history_mode`](Self::import_with_history_mode).
    #[inline]
    pub fn import_batch_detailed_with_history_mode(
        &self,
        bytes: &[Vec<u8>],
        mode: ImportHistoryMode,
    ) -> LoroResult<ImportBatchDetail> {
        self.doc
            .import_batch_detailed_with_history_mode(bytes, mode == ImportHistoryMode::JsonLossy)
    }

    /// Like [`Self::import_batch_detailed_with_history_mode`], taking owned
    /// [`bytes::Bytes`] buffers.
    #[inline]
    pub fn import_batch_detailed_with_history_mode_bytes(
        &self,
        bytes: Vec<bytes::Bytes>,
        mode: ImportHistoryMode,
    ) -> LoroResult<ImportBatchDetail> {
        self.doc.import_batch_detailed_with_history_mode_bytes(
            bytes,
            mode == ImportHistoryMode::JsonLossy,
        )
    }

    /// Get a [Container] by container id.
    #[inline]
    pub fn get_container(&self, id: ContainerID) -> Option<Container> {
        self.doc.get_handler(id).map(Container::from_handler)
    }

    /// Get a [LoroMovableList] by container id.
    ///
    /// If the provided id is string, it will be converted into a root container id with the name of the string.
    ///
    /// Panics if the container does not exist. Use [`try_get_movable_list`] for a safe alternative.
    #[inline]
    pub fn get_movable_list<I: IntoContainerId>(&self, id: I) -> LoroMovableList {
        LoroMovableList {
            handler: self.doc.get_movable_list(id),
        }
    }

    /// Try to get a [LoroMovableList] by container id.
    ///
    /// Returns `None` if the container does not exist in the document.
    #[inline]
    pub fn try_get_movable_list<I: IntoContainerId>(&self, id: I) -> Option<LoroMovableList> {
        self.doc
            .try_get_movable_list(id)
            .map(|handler| LoroMovableList { handler })
    }

    /// Get a [LoroList] by container id.
    ///
    /// If the provided id is string, it will be converted into a root container id with the name of the string.
    /// Note: creating/accessing a root container does not record history; creating nested
    /// containers (e.g., `Map::insert_container`) does.
    ///
    /// Panics if the container does not exist. Use [`try_get_list`] for a safe alternative.
    #[inline]
    pub fn get_list<I: IntoContainerId>(&self, id: I) -> LoroList {
        LoroList {
            handler: self.doc.get_list(id),
        }
    }

    /// Try to get a [LoroList] by container id.
    ///
    /// Returns `None` if the container does not exist in the document.
    #[inline]
    pub fn try_get_list<I: IntoContainerId>(&self, id: I) -> Option<LoroList> {
        self.doc
            .try_get_list(id)
            .map(|handler| LoroList { handler })
    }

    /// Get a [LoroMap] by container id.
    ///
    /// If the provided id is string, it will be converted into a root container id with the name of the string.
    /// Note: creating/accessing a root container does not record history; creating nested
    /// containers (e.g., `Map::insert_container`) does.
    ///
    /// Panics if the container does not exist. Use [`try_get_map`] for a safe alternative.
    #[inline]
    pub fn get_map<I: IntoContainerId>(&self, id: I) -> LoroMap {
        LoroMap {
            handler: self.doc.get_map(id),
        }
    }

    /// Try to get a [LoroMap] by container id.
    ///
    /// Returns `None` if the container does not exist in the document.
    #[inline]
    pub fn try_get_map<I: IntoContainerId>(&self, id: I) -> Option<LoroMap> {
        self.doc.try_get_map(id).map(|handler| LoroMap { handler })
    }

    /// Get a [LoroText] by container id.
    ///
    /// If the provided id is string, it will be converted into a root container id with the name of the string.
    /// Note: creating/accessing a root container does not record history; creating nested
    /// containers (e.g., `Map::insert_container`) does.
    ///
    /// Panics if the container does not exist. Use [`try_get_text`] for a safe alternative.
    #[inline]
    pub fn get_text<I: IntoContainerId>(&self, id: I) -> LoroText {
        LoroText {
            handler: self.doc.get_text(id),
        }
    }

    /// Try to get a [LoroText] by container id.
    ///
    /// Returns `None` if the container does not exist in the document.
    #[inline]
    pub fn try_get_text<I: IntoContainerId>(&self, id: I) -> Option<LoroText> {
        self.doc
            .try_get_text(id)
            .map(|handler| LoroText { handler })
    }

    /// Get a [LoroTree] by container id.
    ///
    /// If the provided id is string, it will be converted into a root container id with the name of the string.
    /// Note: creating/accessing a root container does not record history; creating nested
    /// containers (e.g., `Map::insert_container`) does.
    ///
    /// Panics if the container does not exist. Use [`try_get_tree`] for a safe alternative.
    #[inline]
    pub fn get_tree<I: IntoContainerId>(&self, id: I) -> LoroTree {
        LoroTree {
            handler: self.doc.get_tree(id),
        }
    }

    /// Try to get a [LoroTree] by container id.
    ///
    /// Returns `None` if the container does not exist in the document.
    #[inline]
    pub fn try_get_tree<I: IntoContainerId>(&self, id: I) -> Option<LoroTree> {
        self.doc
            .try_get_tree(id)
            .map(|handler| LoroTree { handler })
    }

    #[cfg(feature = "counter")]
    /// Get a [LoroCounter] by container id.
    ///
    /// If the provided id is string, it will be converted into a root container id with the name of the string.
    ///
    /// Panics if the container does not exist. Use [`try_get_counter`] for a safe alternative.
    #[inline]
    pub fn get_counter<I: IntoContainerId>(&self, id: I) -> LoroCounter {
        LoroCounter {
            handler: self.doc.get_counter(id),
        }
    }

    #[cfg(feature = "counter")]
    /// Try to get a [LoroCounter] by container id.
    ///
    /// Returns `None` if the container does not exist in the document.
    #[inline]
    pub fn try_get_counter<I: IntoContainerId>(&self, id: I) -> Option<LoroCounter> {
        self.doc
            .try_get_counter(id)
            .map(|handler| LoroCounter { handler })
    }

    /// Commit the cumulative auto commit transaction.
    ///
    /// There is a transaction behind every operation.
    /// The events will be emitted after a transaction is committed. A transaction is committed when:
    ///
    /// - `doc.commit()` is called.
    /// - `doc.export(mode)` is called.
    /// - `doc.import(data)` is called.
    /// - `doc.checkout(version)` is called.
    ///
    /// Note: Loro transactions are not ACID database transactions. There is no rollback or
    /// isolation; they are a grouping mechanism for events/history. For interactive undo/redo,
    /// use [`UndoManager`].
    ///
    /// Empty-commit behavior: this method is an explicit commit. If the pending
    /// transaction is empty, any previously set next-commit options (message/timestamp/origin)
    /// are swallowed and will not carry over.
    #[inline]
    pub fn commit(&self) {
        self.doc.commit_then_renew();
    }

    /// Commit the cumulative auto commit transaction with custom options.
    ///
    /// There is a transaction behind every operation.
    /// It will automatically commit when users invoke export or import.
    /// The event will be sent after a transaction is committed
    ///
    /// See also: [`set_next_commit_message`], [`set_next_commit_origin`],
    /// [`set_next_commit_timestamp`]. Commit messages are persisted and replicate to peers;
    /// origins are local-only metadata.
    ///
    /// Empty-commit behavior: this method is an explicit commit. If the pending
    /// transaction is empty, the provided options are swallowed and will not carry over.
    /// For implicit commits triggered by `export`/`checkout` (commit barriers),
    /// message/timestamp/origin from an empty transaction are preserved for the next commit.
    #[inline]
    pub fn commit_with(&self, options: CommitOptions) {
        self.doc.commit_with(options);
    }

    /// Commit the pending auto-commit transaction, enforcing [`MemoryBudget::max_doc_bytes`].
    ///
    /// If committing would exceed `max_doc_bytes` after cache and cold-state reclamation,
    /// uncommitted operations since the budget was armed are rolled back atomically without
    /// firing subscribers and [`LoroError::MemoryLimitExceeded`] is returned.
    #[inline]
    pub fn try_commit(&self) -> LoroResult<()> {
        self.doc.try_commit()
    }

    /// Commit the pending auto-commit transaction with options, enforcing [`MemoryBudget::max_doc_bytes`].
    #[inline]
    pub fn try_commit_with(&self, options: CommitOptions) -> LoroResult<()> {
        self.doc.try_commit_with(options)
    }

    /// Set commit message for the current uncommitted changes
    ///
    /// It will be persisted.
    pub fn set_next_commit_message(&self, msg: &str) {
        self.doc.set_next_commit_message(msg)
    }

    /// Set `origin` for the current uncommitted changes, it can be used to track the source of changes in an event.
    ///
    /// It will NOT be persisted.
    pub fn set_next_commit_origin(&self, origin: &str) {
        self.doc.set_next_commit_origin(origin)
    }

    /// Set the timestamp of the next commit.
    ///
    /// It will be persisted and stored in the `OpLog`.
    /// You can get the timestamp from the [`Change`] type.
    pub fn set_next_commit_timestamp(&self, timestamp: Timestamp) {
        self.doc.set_next_commit_timestamp(timestamp)
    }

    /// Set the options of the next commit.
    ///
    /// It will be used when the next commit is performed.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, CommitOptions};
    /// let doc = LoroDoc::new();
    /// doc.set_next_commit_options(CommitOptions::new().origin("ui").commit_msg("tagged"));
    /// doc.get_text("t").insert(0, "x").unwrap();
    /// doc.commit();
    /// ```
    pub fn set_next_commit_options(&self, options: CommitOptions) {
        self.doc.set_next_commit_options(options);
    }

    /// Clear the options of the next commit.
    pub fn clear_next_commit_options(&self) {
        self.doc.clear_next_commit_options();
    }

    /// Whether the document is in detached mode, where the [loro_internal::DocState] is not
    /// synchronized with the latest version of the [loro_internal::OpLog].
    #[inline]
    pub fn is_detached(&self) -> bool {
        self.doc.is_detached()
    }

    /// Create a new `LoroDoc` from a snapshot.
    ///
    /// The snapshot is created via [`LoroDoc::export`] with [`ExportMode::Snapshot`].
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, ExportMode};
    ///
    /// let doc = LoroDoc::new();
    /// let text = doc.get_text("text");
    /// text.insert(0, "Hello").unwrap();
    /// let snapshot = doc.export(ExportMode::Snapshot).unwrap();
    ///
    /// let restored = LoroDoc::from_snapshot(&snapshot).unwrap();
    /// assert_eq!(restored.get_deep_value(), doc.get_deep_value());
    /// ```
    pub fn from_snapshot(bytes: &[u8]) -> LoroResult<Self> {
        let inner = InnerLoroDoc::from_snapshot(bytes)?;
        inner.start_auto_commit();
        Ok(Self::_new(inner))
    }

    /// Create a new `LoroDoc` from a snapshot without copying it.
    ///
    /// The document retains shared ownership of `bytes`, allowing it to use an
    /// owned buffer or memory-mapped snapshot without an additional full-buffer
    /// copy. Container state is decoded lazily where possible.
    ///
    /// Import still scans the snapshot to verify its integrity, so a
    /// memory-mapped snapshot is read during import even if its containers are
    /// not accessed. Decoding may allocate additional memory.
    ///
    /// # Buffer lifetime
    ///
    /// The returned document may keep slices of `bytes` alive for its whole
    /// lifetime, even after the containers stored there are deleted. Lazy reads trust bytes that were
    /// checksum-verified during import, so the underlying memory must not
    /// change while any slice is alive. When `bytes` wraps a memory-mapped
    /// file, do not truncate or rewrite that file in place while the document
    /// is alive (doing so can raise `SIGBUS` or corrupt reads, and Windows
    /// refuses to replace a mapped file); write a new file and rename it over
    /// the old path instead. To release the buffer, drop the document, or
    /// export a snapshot and import it with [`LoroDoc::from_snapshot`].
    ///
    /// ```
    /// use loro::{bytes::Bytes, ExportMode, LoroDoc};
    ///
    /// let doc = LoroDoc::new();
    /// doc.get_text("text").insert(0, "Hello").unwrap();
    /// let snapshot = Bytes::from(doc.export(ExportMode::Snapshot).unwrap());
    /// let restored = LoroDoc::from_snapshot_bytes(snapshot).unwrap();
    /// assert_eq!(restored.get_text("text").to_string(), "Hello");
    /// ```
    pub fn from_snapshot_bytes(bytes: bytes::Bytes) -> LoroResult<Self> {
        let inner = InnerLoroDoc::from_snapshot_bytes(bytes)?;
        inner.start_auto_commit();
        Ok(Self::_new(inner))
    }

    /// Import data exported by [`LoroDoc::export`] or [`LoroDoc::export_pending_updates`].
    ///
    /// Use [`ExportMode::Snapshot`] for full-state snapshots, or
    /// [`ExportMode::all_updates`] / [`ExportMode::updates`] for updates.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, ExportMode};
    ///
    /// let a = LoroDoc::new();
    /// a.get_text("text").insert(0, "Hello").unwrap();
    /// let updates = a.export(ExportMode::all_updates()).unwrap();
    ///
    /// let b = LoroDoc::new();
    /// b.import(&updates).unwrap();
    /// assert_eq!(a.get_deep_value(), b.get_deep_value());
    /// ```
    /// Pitfalls:
    /// - Missing dependencies: check the returned [`ImportStatus`]. If `pending` is non-empty,
    ///   fetch those missing ranges (e.g., using `export(ExportMode::updates(&doc.oplog_vv()))`) and re-import.
    /// - Auto-commit: `import` finalizes the current transaction before applying incoming data.
    /// - Reused peer ids: when `bytes` differ from this doc's ops with the same ids, the
    ///   import returns [`LoroError::UsedOpID`] and changes nothing, even if it brings no
    ///   new op. Repeating what this doc already has is a no-op.
    #[inline]
    pub fn import(&self, bytes: &[u8]) -> Result<ImportStatus, LoroError> {
        self.doc.import_with(bytes, "".into())
    }

    /// Like [`Self::import`], taking owned ref-counted [`bytes::Bytes`] to avoid
    /// copying the input buffer during decoding.
    #[inline]
    pub fn import_bytes(&self, bytes: bytes::Bytes) -> Result<ImportStatus, LoroError> {
        self.doc.import_with_bytes(bytes, "".into())
    }

    /// Import data exported by [`LoroDoc::export`] and mark it with a custom origin.
    ///
    /// The `origin` string will be attached to the ensuing change event, which is handy
    /// for telemetry or filtering.
    /// Pitfalls:
    /// - Same as [`import`]: verify `ImportStatus.pending` and fetch dependencies if needed.
    /// - Known-history comparison is [`ImportHistoryMode::Exact`]. Bytes that already
    ///   passed through JSON need [`import_with_history_mode`].
    #[inline]
    pub fn import_with(&self, bytes: &[u8], origin: &str) -> Result<ImportStatus, LoroError> {
        self.doc.import_with(bytes, origin.into())
    }

    /// Like [`Self::import_with`], taking owned ref-counted [`bytes::Bytes`].
    #[inline]
    pub fn import_with_bytes(
        &self,
        bytes: bytes::Bytes,
        origin: &str,
    ) -> Result<ImportStatus, LoroError> {
        self.doc.import_with_bytes(bytes, origin.into())
    }

    /// Import binary bytes, choosing how overlapping op ids are compared.
    ///
    /// [`import`] and [`import_with`] stay [`ImportHistoryMode::Exact`].
    /// [`ImportHistoryMode::JsonLossy`] is for bytes whose values may have been
    /// degraded by an earlier JSON hop. [`import_json_updates`] already uses that mode.
    #[inline]
    pub fn import_with_history_mode(
        &self,
        bytes: &[u8],
        origin: &str,
        mode: ImportHistoryMode,
    ) -> Result<ImportStatus, LoroError> {
        self.doc.import_with_history_mode(
            bytes,
            origin.into(),
            mode == ImportHistoryMode::JsonLossy,
        )
    }

    /// Like [`Self::import_with_history_mode`], taking owned ref-counted [`bytes::Bytes`].
    #[inline]
    pub fn import_with_history_mode_bytes(
        &self,
        bytes: bytes::Bytes,
        origin: &str,
        mode: ImportHistoryMode,
    ) -> Result<ImportStatus, LoroError> {
        self.doc.import_with_history_mode_bytes(
            bytes,
            origin.into(),
            mode == ImportHistoryMode::JsonLossy,
        )
    }

    /// Import the json schema updates.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, VersionVector};
    /// let a = LoroDoc::new();
    /// a.get_text("t").insert(0, "hi").unwrap();
    /// a.commit();
    /// let json = a.export_json_updates(&VersionVector::default(), &a.oplog_vv()).unwrap();
    ///
    /// let b = LoroDoc::new();
    /// b.import_json_updates(json).unwrap();
    /// assert_eq!(a.get_deep_value(), b.get_deep_value());
    /// ```
    #[inline]
    pub fn import_json_updates<T: TryInto<JsonSchema>>(
        &self,
        json: T,
    ) -> Result<ImportStatus, LoroError> {
        self.doc.import_json_updates(json)
    }

    /// Export the current state with json-string format of the document.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, VersionVector};
    /// let doc = LoroDoc::new();
    /// let start = VersionVector::default();
    /// let end = doc.oplog_vv();
    /// let json = doc.export_json_updates(&start, &end).unwrap();
    /// ```
    ///
    /// Returns [`LoroError::DecodeError`] when the range has to read a change
    /// block that cannot be parsed.
    #[inline]
    pub fn export_json_updates(
        &self,
        start_vv: &VersionVector,
        end_vv: &VersionVector,
    ) -> LoroResult<JsonSchema> {
        self.try_export_json_updates(start_vv, end_vv)
    }

    /// [`export_json_updates`](Self::export_json_updates).
    #[inline]
    pub fn try_export_json_updates(
        &self,
        start_vv: &VersionVector,
        end_vv: &VersionVector,
    ) -> LoroResult<JsonSchema> {
        self.doc.try_export_json_updates(start_vv, end_vv, true)
    }

    /// Export the current state with json-string format of the document, without peer compression.
    ///
    /// Compared to [`export_json_updates`], this method does not compress the peer IDs in the updates.
    /// So the operations are easier to be processed by application code.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, VersionVector};
    /// let doc = LoroDoc::new();
    /// let start = VersionVector::default();
    /// let end = doc.oplog_vv();
    /// let json = doc.export_json_updates_without_peer_compression(&start, &end).unwrap();
    /// ```
    #[inline]
    pub fn export_json_updates_without_peer_compression(
        &self,
        start_vv: &VersionVector,
        end_vv: &VersionVector,
    ) -> LoroResult<JsonSchema> {
        self.doc.try_export_json_updates(start_vv, end_vv, false)
    }

    /// Exports changes within the specified ID span to JSON schema format.
    ///
    /// The JSON schema format produced by this method is identical to the one generated by `export_json_updates`.
    /// It ensures deterministic output, making it ideal for hash calculations and integrity checks.
    ///
    /// This method can also export pending changes from the uncommitted transaction that have not yet been applied to the OpLog.
    ///
    /// This method will NOT trigger a new commit implicitly.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, IdSpan};
    ///
    /// let doc = LoroDoc::new();
    /// doc.set_peer_id(0).unwrap();
    /// doc.get_text("text").insert(0, "a").unwrap();
    /// doc.commit();
    /// let doc_clone = doc.clone();
    /// let _sub = doc.subscribe_pre_commit(Box::new(move |e| {
    ///     let changes = doc_clone.export_json_in_id_span(IdSpan::new(
    ///         0,
    ///         0,
    ///         e.change_meta.id.counter + e.change_meta.len as i32,
    ///     ));
    ///     // 2 because commit one and the uncommit one
    ///     assert_eq!(changes.len(), 2);
    ///     true
    /// }));
    /// doc.get_text("text").insert(0, "b").unwrap();
    /// let changes = doc.export_json_in_id_span(IdSpan::new(0, 0, 2));
    /// assert_eq!(changes.len(), 1);
    /// doc.commit();
    /// // change merged
    /// assert_eq!(changes.len(), 1);
    /// ```
    pub fn export_json_in_id_span(&self, id_span: IdSpan) -> Vec<JsonChange> {
        self.doc.export_json_in_id_span(id_span)
    }

    /// Convert `Frontiers` into `VersionVector`
    ///
    /// Returns `None` if the frontiers are not included by this doc's OpLog.
    ///
    /// # Example
    /// ```
    /// use loro::LoroDoc;
    /// let doc = LoroDoc::new();
    /// let f = doc.state_frontiers();
    /// let vv = doc.frontiers_to_vv(&f);
    /// assert!(vv.is_some());
    /// ```
    #[inline]
    pub fn frontiers_to_vv(&self, frontiers: &Frontiers) -> Option<VersionVector> {
        self.doc.frontiers_to_vv(frontiers)
    }

    /// Minimize the frontiers by removing the unnecessary entries.
    ///
    /// Returns `Err(ID)` if any frontier is not included by this doc's history.
    ///
    /// # Example
    /// ```
    /// use loro::LoroDoc;
    /// let doc = LoroDoc::new();
    /// let f = doc.state_frontiers();
    /// let _minimized = doc.minimize_frontiers(&f).unwrap();
    /// ```
    pub fn minimize_frontiers(&self, frontiers: &Frontiers) -> Result<Frontiers, ID> {
        self.with_oplog(|oplog| shrink_frontiers(frontiers, oplog.dag()))
    }

    /// Convert `VersionVector` into `Frontiers`
    ///
    /// Ops this doc does not have cannot be minimized, so the last id of every peer
    /// is returned as it is, and using those frontiers reports them. Use
    /// [`try_vv_to_frontiers`](Self::try_vv_to_frontiers) to get the error here.
    #[inline]
    pub fn vv_to_frontiers(&self, vv: &VersionVector) -> Frontiers {
        self.doc.vv_to_frontiers(vv)
    }

    /// Converts frontiers to a version vector, reporting unreadable history.
    pub fn try_frontiers_to_vv(&self, frontiers: &Frontiers) -> LoroResult<Option<VersionVector>> {
        self.doc.try_frontiers_to_vv(frontiers)
    }

    /// Converts a version vector to frontiers, reporting unreadable history.
    pub fn try_vv_to_frontiers(&self, vv: &VersionVector) -> LoroResult<Frontiers> {
        self.doc.try_vv_to_frontiers(vv)
    }

    /// Removes redundant frontiers, reporting unreadable history or an absent id.
    pub fn try_minimize_frontiers(&self, frontiers: &Frontiers) -> LoroResult<Frontiers> {
        self.doc.try_minimize_frontiers(frontiers)
    }

    /// Access the `OpLog`.
    ///
    /// NOTE: The API in `OpLog` is unstable. Keep the closure short; avoid calling methods
    /// that might re-enter the document while holding the lock.
    #[inline]
    pub fn with_oplog<R>(&self, f: impl FnOnce(&OpLog) -> R) -> R {
        let oplog = self.doc.oplog().lock();
        f(&oplog)
    }

    /// Access the `DocState`.
    ///
    /// NOTE: The API in `DocState` is unstable. Keep the closure short; avoid calling methods
    /// that might re-enter the document while holding the lock.
    #[inline]
    pub fn with_state<R>(&self, f: impl FnOnce(&mut DocState) -> R) -> R {
        let mut state = self.doc.app_state().lock();
        f(&mut state)
    }

    /// Get the `VersionVector` version of `OpLog`
    #[inline]
    pub fn oplog_vv(&self) -> VersionVector {
        self.doc.oplog_vv()
    }

    /// Get the `VersionVector` version of `DocState`.
    ///
    /// When the state is at the op-log frontiers this clones the cached op-log
    /// version vector and does not parse change blocks. Otherwise it walks the
    /// frontiers.
    ///
    /// # Panics
    ///
    /// Panics if the state's version cannot be resolved from the document history.
    /// Use [`Self::try_state_vv`] to handle unreadable history as an error.
    #[inline]
    pub fn state_vv(&self) -> VersionVector {
        self.doc.state_vv()
    }

    /// Get the `VersionVector` version of `DocState`, returning an error if the
    /// required history cannot be read or a state frontier is missing.
    /// Unreadable history produces [`LoroError::DecodeError`].
    #[inline]
    pub fn try_state_vv(&self) -> LoroResult<VersionVector> {
        self.doc.try_state_vv()
    }

    /// The doc only contains the history since this version
    ///
    /// This is empty if the doc is not shallow.
    ///
    /// The ops included by the shallow history start version vector are not in the doc.
    #[inline]
    pub fn shallow_since_vv(&self) -> ImVersionVector {
        self.doc.shallow_since_vv()
    }

    /// The doc only contains the history since this version
    ///
    /// This is empty if the doc is not shallow.
    ///
    /// The ops included by the shallow history start frontiers are not in the doc.
    #[inline]
    pub fn shallow_since_frontiers(&self) -> Frontiers {
        self.doc.shallow_since_frontiers()
    }

    /// Get the total number of operations in the `OpLog`
    #[inline]
    pub fn len_ops(&self) -> usize {
        self.doc.len_ops()
    }

    /// Get the total number of changes in the `OpLog`
    #[inline]
    pub fn len_changes(&self) -> usize {
        self.doc.len_changes()
    }

    /// Get the shallow value of the document.
    #[inline]
    pub fn get_value(&self) -> LoroValue {
        self.doc.get_value()
    }

    /// Get the entire state of the current DocState
    #[inline]
    pub fn get_deep_value(&self) -> LoroValue {
        self.doc.get_deep_value()
    }

    /// Get the entire state of the current DocState with container id
    pub fn get_deep_value_with_id(&self) -> LoroValue {
        self.doc.app_state().lock().get_deep_value_with_id()
    }

    /// Get the `Frontiers` version of `OpLog`.
    #[inline]
    pub fn oplog_frontiers(&self) -> Frontiers {
        self.doc.oplog_frontiers()
    }

    /// Get the `Frontiers` version of `DocState`.
    ///
    /// When detached or during checkout, `state_frontiers()` may differ from `oplog_frontiers()`.
    /// Learn more about [`Frontiers`](https://loro.dev/docs/advanced/version_deep_dive).
    ///
    /// # Example
    /// ```
    /// use loro::LoroDoc;
    /// let doc = LoroDoc::new();
    /// let before = doc.state_frontiers();
    /// doc.get_text("t").insert(0, "x").unwrap();
    /// let after = doc.state_frontiers();
    /// assert_ne!(before, after);
    /// ```
    #[inline]
    pub fn state_frontiers(&self) -> Frontiers {
        self.doc.state_frontiers()
    }

    /// Get the PeerID
    #[inline]
    pub fn peer_id(&self) -> PeerID {
        self.doc.peer_id()
    }

    /// Change the PeerID
    ///
    /// Pitfalls:
    /// - Never reuse the same PeerID across concurrent writers (multiple tabs/devices). Duplicate
    ///   PeerIDs can produce conflicting OpIDs and corrupt the document.
    /// - Do not assign a fixed PeerID to a user or device without strict single-ownership locking.
    ///   Prefer the default random PeerID per process/session.
    #[inline]
    pub fn set_peer_id(&self, peer: PeerID) -> LoroResult<()> {
        self.doc.set_peer_id(peer)
    }

    /// Subscribe the events of a container.
    ///
    /// The callback will be invoked after a transaction that change the container.
    /// Returns a subscription that can be used to unsubscribe.
    ///
    /// The events will be emitted after a transaction is committed. A transaction is committed when:
    ///
    /// - `doc.commit()` is called.
    /// - `doc.export(mode)` is called.
    /// - `doc.import(data)` is called.
    /// - `doc.checkout(version)` is called.
    ///
    /// # Example
    ///
    /// ```
    /// # use loro::LoroDoc;
    /// # use loro::ContainerTrait;
    /// # use std::sync::{atomic::AtomicBool, Arc};
    /// # use loro::{event::DiffEvent, LoroResult, TextDelta};
    /// #
    /// let doc = LoroDoc::new();
    /// let text = doc.get_text("text");
    /// let ran = Arc::new(AtomicBool::new(false));
    /// let ran2 = ran.clone();
    /// let sub = doc.subscribe(
    ///     &text.id(),
    ///     Arc::new(move |event| {
    ///         assert!(event.triggered_by.is_local());
    ///         for event in event.events {
    ///             let delta = event.diff.as_text().unwrap();
    ///             let d = TextDelta::Insert {
    ///                 insert: "123".into(),
    ///                 attributes: Default::default(),
    ///             };
    ///             assert_eq!(delta, &vec![d]);
    ///             ran2.store(true, std::sync::atomic::Ordering::Relaxed);
    ///         }
    ///     }),
    /// );
    /// text.insert(0, "123").unwrap();
    /// doc.commit();
    /// assert!(ran.load(std::sync::atomic::Ordering::Relaxed));
    /// // unsubscribe
    /// sub.unsubscribe();
    /// ```
    #[inline]
    pub fn subscribe(&self, container_id: &ContainerID, callback: Subscriber) -> Subscription {
        self.doc.subscribe(
            container_id,
            Arc::new(move |e| {
                callback(DiffEvent::from(e));
            }),
        )
    }

    /// Subscribe all the events.
    ///
    /// The callback will be invoked when any part of the [loro_internal::DocState] is changed.
    /// Returns a subscription that can be used to unsubscribe.
    ///
    /// The events will be emitted after a transaction is committed. A transaction is committed when:
    ///
    /// - `doc.commit()` is called.
    /// - `doc.export(mode)` is called.
    /// - `doc.import(data)` is called.
    /// - `doc.checkout(version)` is called.
    #[inline]
    pub fn subscribe_root(&self, callback: Subscriber) -> Subscription {
        // self.doc.subscribe_root(callback)
        self.doc.subscribe_root(Arc::new(move |e| {
            callback(DiffEvent::from(e));
        }))
    }

    /// Subscribe to local document updates.
    ///
    /// The callback receives encoded update bytes whenever local changes are committed.
    /// This is useful for syncing changes to other document instances or persisting updates.
    ///
    /// **Auto-unsubscription**: If the callback returns `false`, the subscription will be
    /// automatically removed, providing a convenient way to implement one-time or conditional
    /// subscriptions in Rust.
    ///
    /// # Parameters
    /// - `callback`: Function that receives `&Vec<u8>` (encoded updates) and returns `bool`
    ///   - Return `true` to keep the subscription active
    ///   - Return `false` to automatically unsubscribe
    ///
    /// # Example
    /// ```rust
    /// use loro::LoroDoc;
    /// use std::sync::{Arc, Mutex};
    ///
    /// let doc = LoroDoc::new();
    /// let updates = Arc::new(Mutex::new(Vec::new()));
    /// let updates_clone = updates.clone();
    /// let count = Arc::new(Mutex::new(0));
    /// let count_clone = count.clone();
    ///
    /// // Subscribe and collect first 3 updates, then auto-unsubscribe
    /// let sub = doc.subscribe_local_update(Box::new(move |bytes| {
    ///     updates_clone.lock().unwrap().push(bytes.clone());
    ///     let mut c = count_clone.lock().unwrap();
    ///     *c += 1;
    ///     *c < 3  // Auto-unsubscribe after 3 updates
    /// }));
    ///
    /// doc.get_text("text").insert(0, "hello").unwrap();
    /// doc.commit();
    /// ```
    pub fn subscribe_local_update(&self, callback: LocalUpdateCallback) -> Subscription {
        self.doc.subscribe_local_update(callback)
    }

    /// Subscribe to peer ID changes in the document.
    ///
    /// The callback is triggered whenever the document's peer ID is modified.
    /// This is useful for tracking identity changes and updating related state accordingly.
    ///
    /// **Auto-unsubscription**: If the callback returns `false`, the subscription will be
    /// automatically removed, providing a convenient way to implement one-time or conditional
    /// subscriptions in Rust.
    ///
    /// # Parameters
    /// - `callback`: Function that receives `&ID` (the new peer ID) and returns `bool`
    ///   - Return `true` to keep the subscription active
    ///   - Return `false` to automatically unsubscribe
    ///
    /// # Example
    /// ```rust
    /// use loro::LoroDoc;
    /// use std::sync::{Arc, Mutex};
    ///
    /// let doc = LoroDoc::new();
    /// let peer_changes = Arc::new(Mutex::new(Vec::new()));
    /// let changes_clone = peer_changes.clone();
    ///
    /// let sub = doc.subscribe_peer_id_change(Box::new(move |new_peer_id| {
    ///     changes_clone.lock().unwrap().push(*new_peer_id);
    ///     true  // Keep subscription active
    /// }));
    ///
    /// doc.set_peer_id(42).unwrap();
    /// doc.set_peer_id(100).unwrap();
    /// ```
    pub fn subscribe_peer_id_change(&self, callback: PeerIdUpdateCallback) -> Subscription {
        self.doc.subscribe_peer_id_change(callback)
    }

    /// Check the correctness of the document state by comparing it with the state
    /// calculated by applying all the history.
    #[inline]
    pub fn check_state_correctness_slow(&self) {
        self.doc.check_state_diff_calc_consistency_slow()
    }

    /// Get the value or container by the logical path.
    ///
    /// Mergeable child containers are addressed through their visible map keys in
    /// the logical path, not through the binary marker stored in the parent map slot.
    #[inline]
    pub fn get_by_path(&self, path: &[Index]) -> Option<ValueOrContainer> {
        self.doc.get_by_path(path).map(ValueOrContainer::from)
    }

    /// Get the handler by the string path.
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
    /// - Mergeable child containers also use their logical map keys in paths.
    ///
    /// For tree structures, index-based paths follow depth-first traversal order.
    /// The indices start from 0 and represent the position of a node among its siblings.
    ///
    /// # Examples
    /// ```
    /// # use loro::{LoroDoc, LoroValue};
    /// let doc = LoroDoc::new();
    ///
    /// // Tree example
    /// let tree = doc.get_tree("tree");
    /// let root = tree.create(None).unwrap();
    /// tree.get_meta(root).unwrap().insert("name", "root").unwrap();
    /// // Access tree by ID or index
    /// let name1 = doc.get_by_str_path(&format!("tree/{}/name", root)).unwrap().into_value().unwrap();
    /// let name2 = doc.get_by_str_path("tree/0/name").unwrap().into_value().unwrap();
    /// assert_eq!(name1, name2);
    ///
    /// // List example
    /// let list = doc.get_list("list");
    /// list.insert(0, "first").unwrap();
    /// list.insert(1, "second").unwrap();
    /// // Access list by index
    /// let item = doc.get_by_str_path("list/0");
    /// assert_eq!(item.unwrap().into_value().unwrap().into_string().unwrap(), "first".into());
    ///
    /// // Map example
    /// let map = doc.get_map("map");
    /// map.insert("key", "value").unwrap();
    /// // Access map by key
    /// let value = doc.get_by_str_path("map/key");
    /// assert_eq!(value.unwrap().into_value().unwrap().into_string().unwrap(), "value".into());
    ///
    /// // MovableList example
    /// let mlist = doc.get_movable_list("mlist");
    /// mlist.insert(0, "item").unwrap();
    /// // Access movable list by index
    /// let item = doc.get_by_str_path("mlist/0");
    /// assert_eq!(item.unwrap().into_value().unwrap().into_string().unwrap(), "item".into());
    /// ```
    #[inline]
    pub fn get_by_str_path(&self, path: &str) -> Option<ValueOrContainer> {
        self.doc.get_by_str_path(path).map(ValueOrContainer::from)
    }

    /// Get the absolute position of the given cursor.
    ///
    /// # Example
    ///
    /// ```
    /// # use loro::{LoroDoc, ToJson};
    /// let doc = LoroDoc::new();
    /// let text = &doc.get_text("text");
    /// text.insert(0, "01234").unwrap();
    /// let pos = text.get_cursor(5, Default::default()).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&pos).unwrap().current.pos, 5);
    /// text.insert(0, "01234").unwrap();
    /// assert_eq!(doc.get_cursor_pos(&pos).unwrap().current.pos, 10);
    /// text.delete(0, 10).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&pos).unwrap().current.pos, 0);
    /// text.insert(0, "01234").unwrap();
    /// assert_eq!(doc.get_cursor_pos(&pos).unwrap().current.pos, 5);
    /// ```
    #[inline]
    pub fn get_cursor_pos(
        &self,
        cursor: &Cursor,
    ) -> Result<PosQueryResult, CannotFindRelativePosition> {
        self.doc.query_pos(cursor)
    }

    /// [`get_cursor_pos`](Self::get_cursor_pos), preserving a decode error.
    ///
    /// [`get_cursor_pos`](Self::get_cursor_pos) maps an unreadable change block to
    /// [`CannotFindRelativePosition::HistoryUnreadable`]. This method returns the
    /// [`LoroError::DecodeError`] itself.
    #[inline]
    pub fn try_get_cursor_pos(&self, cursor: &Cursor) -> LoroResult<PosQueryResult> {
        self.doc.try_get_cursor_pos(cursor)
    }

    /// Get the inner LoroDoc ref.
    #[inline]
    pub fn inner(&self) -> &InnerLoroDoc {
        &self.doc
    }

    /// Whether the history cache is built.
    #[inline]
    pub fn has_history_cache(&self) -> bool {
        self.doc.has_history_cache()
    }

    /// Free the history cache that is used for making checkout faster.
    ///
    /// If you use checkout that switching to an old/concurrent version, the history cache will be built.
    /// You can free it by calling this method.
    #[inline]
    pub fn free_history_cache(&self) {
        self.doc.free_history_cache()
    }

    /// Free the cached diff calculator that is used for checkout.
    #[inline]
    pub fn free_diff_calculator(&self) {
        self.doc.free_diff_calculator()
    }

    /// Encoded all ops and history cache to bytes and store them in the kv store.
    ///
    /// This will free up the memory that used by parsed ops
    #[inline]
    pub fn compact_change_store(&self) {
        self.doc.compact_change_store()
    }

    /// Configure memory watermarks, cache caps, and hard quotas for this document.
    #[inline]
    pub fn set_memory_budget(&self, budget: MemoryBudget) {
        self.doc.set_memory_budget(budget);
    }

    /// Like [`Self::set_memory_budget`], but if moving the document to a new
    /// `spill_dir` fails (the directory cannot be created or the spilled tables
    /// cannot be written), returns the error and changes nothing. The plain
    /// setter logs that failure, keeps the current storage and the previous
    /// `spill_dir`, and applies the other settings; setting the same directory
    /// again retries.
    #[inline]
    pub fn try_set_memory_budget(&self, budget: MemoryBudget) -> LoroResult<()> {
        self.doc.try_set_memory_budget(budget)
    }

    /// Get a snapshot of this document's current [`MemoryBudget`] configuration.
    #[inline]
    pub fn memory_budget(&self) -> MemoryBudget {
        self.doc.memory_budget()
    }

    /// Get estimated RAM and spilled byte usage across this document's subsystems.
    #[inline]
    pub fn memory_stats(&self) -> DocMemoryStats {
        self.doc.memory_stats()
    }

    /// Takes the first failure to write spilled tables to the
    /// [`MemoryBudget::spill_dir`] since the previous call, or `None`.
    ///
    /// Such a failure keeps the tables in memory (no data is lost), so the
    /// document's memory grows instead of moving to disk. Always `None` without
    /// a spill directory, and on `wasm32`.
    #[inline]
    pub fn take_spill_error(&self) -> Option<String> {
        self.doc.take_spill_error()
    }

    /// Aggressively reclaim caches and demote cold container states, returning estimated freed bytes.
    #[inline]
    pub fn reclaim_memory(&self) -> usize {
        self.doc.reclaim_memory()
    }

    /// Reclaim memory and fail with [`LoroError::MemoryLimitExceeded`] if usage still exceeds [`MemoryBudget::max_doc_bytes`].
    #[inline]
    pub fn try_reclaim_to_budget(&self) -> LoroResult<DocMemoryStats> {
        self.doc.try_reclaim_to_budget()
    }

    /// Export the document in the given mode.
    ///
    /// Common modes:
    /// - [`ExportMode::Snapshot`]: full state + applied history
    /// - [`ExportMode::all_updates()`]: all applied ops
    /// - [`ExportMode::updates(&VersionVector)`]: ops since a specific version
    /// - [`ExportMode::shallow_snapshot(..)`]: GC’d snapshot starting at frontiers
    /// - [`ExportMode::updates_in_range(..)`]: ops in specific ID spans
    ///
    /// Important notes:
    /// - Auto-commit: `export` finalizes the current transaction before producing bytes.
    /// - Shallow snapshots: peers cannot import updates from before the shallow start.
    /// - Performance: exporting fresh snapshots periodically can reduce import time for new peers.
    /// - Remote changes waiting for missing dependencies are excluded. Persist them
    ///   separately with [`LoroDoc::export_pending_updates`].
    ///
    /// # Examples
    /// ```
    /// use loro::{ExportMode, LoroDoc};
    ///
    /// let doc = LoroDoc::new();
    /// doc.get_text("text").insert(0, "Hello").unwrap();
    ///
    /// // 1) Full snapshot
    /// let snapshot = doc.export(ExportMode::Snapshot).unwrap();
    ///
    /// // 2) All updates
    /// let all = doc.export(ExportMode::all_updates()).unwrap();
    ///
    /// // 3) Updates from another peer’s version vector
    /// let vv = doc.oplog_vv();
    /// let delta = doc.export(ExportMode::updates(&vv)).unwrap();
    /// assert!(!delta.is_empty());
    /// ```
    pub fn export(&self, mode: ExportMode) -> Result<Vec<u8>, LoroEncodeError> {
        self.doc.export(mode)
    }

    /// Export imported remote updates that are waiting for missing causal dependencies.
    ///
    /// These updates were received through the import APIs but cannot yet be
    /// applied because causal predecessors are missing. They are distinct from
    /// uncommitted local operations, which are excluded from this export.
    /// Returns `Ok(None)` when no received remote operations remain pending, or
    /// `Ok(Some(bytes))` in the ordinary updates format. The bytes are semantically
    /// equivalent to the pending operations, not necessarily the original input blob.
    ///
    /// This method is read-only: it does not consume pending updates, commit a local
    /// transaction, emit events, or advance the applied version vector/frontiers.
    /// Ordinary snapshot/update exports through [`LoroDoc::export`] exclude remote
    /// pending updates; a snapshot export still commits local edits as usual.
    ///
    /// # Persistence and limits
    ///
    /// Capture a normal snapshot and this pending sidecar while preventing document
    /// mutations/imports: the two export calls do not form an atomic pair. Persist
    /// or replace both as one consistent checkpoint (for example, one transaction
    /// or versioned generation). If the new result is `None`, the new checkpoint
    /// must remove or record the absence of any older pending sidecar; merely
    /// skipping its write would retain stale data. Replace the previous checkpoint
    /// only after both exports succeed; an export error is not `None`.
    ///
    /// Restore the snapshot first, then pass any sidecar bytes to ordinary
    /// [`LoroDoc::import`]. Restored operations remain pending until their actual
    /// missing dependencies are imported. This method neither fetches nor invents
    /// predecessors that were never received from a remote peer.
    ///
    /// This API does not define or advance a transport cursor, nor establish that
    /// a document is synced. `None` only describes this document's current remote
    /// pending queue; it says nothing about updates that have not been received.
    ///
    /// # Example
    /// ```
    /// use loro::{ExportMode, LoroDoc};
    ///
    /// struct Checkpoint {
    ///     snapshot: Vec<u8>,
    ///     pending: Option<Vec<u8>>,
    /// }
    ///
    /// let source = LoroDoc::new();
    /// source.set_peer_id(1).unwrap();
    /// let text = source.get_text("text");
    /// text.insert(0, "base|").unwrap();
    /// let base = source.export(ExportMode::Snapshot).unwrap();
    /// let before_a = source.oplog_vv();
    /// text.insert(5, "A").unwrap();
    /// let a = source.export(ExportMode::updates(&before_a)).unwrap();
    /// let before_b = source.oplog_vv();
    /// text.insert(6, "B").unwrap();
    /// let b = source.export(ExportMode::updates(&before_b)).unwrap();
    ///
    /// let receiver = LoroDoc::new();
    /// receiver.import(&base).unwrap();
    /// receiver.import(&b).unwrap(); // A has not arrived, so B stays pending.
    /// // No document mutations/imports may interleave these two exports.
    /// let mut saved = Checkpoint {
    ///     snapshot: receiver.export(ExportMode::Snapshot).unwrap(),
    ///     pending: receiver.export_pending_updates().unwrap(),
    /// };
    /// assert!(saved.pending.is_some());
    /// // Persist both fields as one checkpoint in the application's storage.
    ///
    /// let restored = LoroDoc::new();
    /// restored.import(&saved.snapshot).unwrap();
    /// if let Some(bytes) = saved.pending.as_deref() {
    ///     restored.import(bytes).unwrap();
    /// }
    /// assert_eq!(restored.get_text("text").to_string(), "base|");
    /// assert!(restored.export_pending_updates().unwrap().is_some());
    /// restored.import(&a).unwrap(); // The actual missing dependency arrives.
    /// assert_eq!(restored.get_text("text").to_string(), "base|AB");
    ///
    /// // Replace the stored checkpoint, including clearing its older sidecar.
    /// saved = Checkpoint {
    ///     snapshot: restored.export(ExportMode::Snapshot).unwrap(),
    ///     pending: restored.export_pending_updates().unwrap(),
    /// };
    /// assert!(saved.pending.is_none());
    /// ```
    pub fn export_pending_updates(&self) -> Result<Option<Vec<u8>>, LoroEncodeError> {
        self.doc.export_pending_updates()
    }

    /// Analyze the container info of the doc
    ///
    /// This is used for development and debugging. It can be slow.
    pub fn analyze(&self) -> DocAnalysis {
        self.doc.analyze()
    }

    /// Get the logical path from the root to the container.
    ///
    /// For mergeable child containers, the path resolves through the parent map
    /// key that activates the child. It does not expose the binary marker value
    /// stored in the map slot.
    pub fn get_path_to_container(&self, id: &ContainerID) -> Option<Vec<(ContainerID, Index)>> {
        self.doc.get_path_to_container(id)
    }

    /// Evaluate a JSONPath expression on the document and return matching values or handlers.
    ///
    /// This method allows querying the document structure using JSONPath syntax.
    /// It returns a vector of `ValueOrHandler` which can represent either primitive values
    /// or container handlers, depending on what the JSONPath expression matches.
    ///
    /// # Arguments
    ///
    /// * `path` - A string slice containing the JSONPath expression to evaluate.
    ///
    /// # Returns
    ///
    /// A `Result` containing either:
    /// - `Ok(Vec<ValueOrHandler>)`: A vector of matching values or handlers.
    /// - `Err(String)`: An error message if the JSONPath expression is invalid or evaluation fails.
    ///
    /// # Example
    ///
    /// ```
    /// # use loro::{LoroDoc, ToJson};
    ///
    /// let doc = LoroDoc::new();
    /// let map = doc.get_map("users");
    /// map.insert("alice", 30).unwrap();
    /// map.insert("bob", 25).unwrap();
    ///
    /// let result = doc.jsonpath("$.users.alice").unwrap();
    /// assert_eq!(result.len(), 1);
    /// assert_eq!(result[0].as_value().unwrap().to_json_value(), serde_json::json!(30));
    /// ```
    #[inline]
    #[cfg(feature = "jsonpath")]
    pub fn jsonpath(&self, path: &str) -> Result<Vec<ValueOrContainer>, JsonPathError> {
        self.doc
            .jsonpath(path)
            .map(|vec| vec.into_iter().map(ValueOrContainer::from).collect())
    }

    /// Evaluate a previously parsed JSONPath query against the current document.
    ///
    /// Parse once with [`jsonpath::ParsedJsonPath::parse`] when executing the same
    /// query repeatedly. The query retains syntax only: it can be reused across
    /// documents and observes their current values on every call. Results retain
    /// the same ordering and duplicates as [`Self::jsonpath`].
    ///
    /// ```
    /// use loro::{jsonpath::ParsedJsonPath, LoroDoc};
    ///
    /// let query = ParsedJsonPath::parse("$.users.alice").unwrap();
    /// let doc = LoroDoc::new();
    /// doc.get_map("users").insert("alice", 30).unwrap();
    /// assert_eq!(doc.jsonpath_parsed(&query).len(), 1);
    /// ```
    #[inline]
    #[cfg(feature = "jsonpath")]
    pub fn jsonpath_parsed(&self, query: &jsonpath::ParsedJsonPath) -> Vec<ValueOrContainer> {
        self.doc
            .jsonpath_parsed(query)
            .into_iter()
            .map(ValueOrContainer::from)
            .collect()
    }

    /// Subscribe to updates that might affect the given JSONPath query.
    ///
    /// The callback:
    /// - may fire **false positives** (never false negatives) to stay lightweight;
    /// - does **not** include the query result so the caller can debounce/throttle
    ///   and run JSONPath themselves if desired;
    /// - can be debounced/throttled before executing an expensive JSONPath read.
    #[cfg(feature = "jsonpath")]
    pub fn subscribe_jsonpath(
        &self,
        jsonpath: &str,
        callback: SubscribeJsonPathCallback,
    ) -> LoroResult<Subscription> {
        self.doc.subscribe_jsonpath(jsonpath, callback)
    }

    /// Get the number of operations in the pending transaction.
    ///
    /// The pending transaction is the one that is not committed yet. It will be committed
    /// after calling `doc.commit()`, `doc.export(mode)` or `doc.checkout(version)`.
    pub fn get_pending_txn_len(&self) -> usize {
        self.doc.get_pending_txn_len()
    }

    /// Traverses the ancestors of the Change containing the given ID, including itself.
    ///
    /// This method visits all ancestors in causal order, from the latest to the oldest,
    /// based on their Lamport timestamps.
    ///
    /// # Arguments
    ///
    /// * `ids` - The IDs of the Change to start the traversal from.
    /// * `f` - A mutable function that is called for each ancestor. It can return `ControlFlow::Break(())` to stop the traversal.
    pub fn travel_change_ancestors(
        &self,
        ids: &[ID],
        f: &mut dyn FnMut(ChangeMeta) -> ControlFlow<()>,
    ) -> Result<(), ChangeTravelError> {
        self.doc.travel_change_ancestors(ids, f)
    }

    /// Check if the doc contains the full history.
    pub fn is_shallow(&self) -> bool {
        self.doc.is_shallow()
    }

    /// Gets container IDs modified in the given ID range.
    ///
    /// Pitfalls:
    /// - This method will implicitly commit the current transaction to ensure the change range is finalized.
    ///
    /// This method can be used in conjunction with `doc.travel_change_ancestors()` to traverse
    /// the history and identify all changes that affected specific containers.
    ///
    /// # Arguments
    ///
    /// * `id` - The starting ID of the change range
    /// * `len` - The length of the change range to check
    pub fn get_changed_containers_in(&self, id: ID, len: usize) -> FxHashSet<ContainerID> {
        self.doc.get_changed_containers_in(id, len)
    }

    /// Find the operation id spans that between the `from` version and the `to` version.
    ///
    /// Useful for exporting just the changes in a range, e.g., in response to a subscription.
    ///
    /// # Example
    /// ```
    /// use loro::LoroDoc;
    /// let doc = LoroDoc::new();
    /// let a = doc.state_frontiers();
    /// doc.get_text("t").insert(0, "x").unwrap();
    /// doc.commit();
    /// let b = doc.state_frontiers();
    /// let spans = doc.find_id_spans_between(&a, &b);
    /// assert!(!spans.forward.is_empty());
    /// ```
    ///
    /// # Panics
    ///
    /// When a version is not in this doc, or is before its shallow root. The doc
    /// stays usable. Use [`try_find_id_spans_between`](Self::try_find_id_spans_between)
    /// for such input.
    #[inline]
    #[deprecated(
        since = "1.18.0",
        note = "use `try_find_id_spans_between`, which returns the error instead of panicking"
    )]
    pub fn find_id_spans_between(&self, from: &Frontiers, to: &Frontiers) -> VersionVectorDiff {
        self.doc.find_id_spans_between(from, to)
    }

    /// Finds operation spans between versions, reporting unreadable history, a version
    /// that is not in this doc, or one before its shallow root.
    ///
    /// Retained suffix queries on a shallow document do not require the pruned history.
    pub fn try_find_id_spans_between(
        &self,
        from: &Frontiers,
        to: &Frontiers,
    ) -> LoroResult<VersionVectorDiff> {
        self.doc.try_find_id_spans_between(from, to)
    }

    /// Gets modified container IDs, reporting unreadable history.
    pub fn try_get_changed_containers_in(
        &self,
        id: ID,
        len: usize,
    ) -> LoroResult<FxHashSet<ContainerID>> {
        self.doc.try_get_changed_containers_in(id, len)
    }

    /// Revert the current document state back to the target version
    ///
    /// Internally, it will generate a series of local operations that can revert the
    /// current doc to the target version. It will calculate the diff between the current
    /// state and the target state, and apply the diff to the current state.
    ///
    /// Pitfalls:
    /// - The target frontiers must be included by the document's history. If the document
    ///   is shallow and the target is before the shallow start, revert will fail.
    ///
    /// # Example
    /// ```
    /// use loro::LoroDoc;
    /// let doc = LoroDoc::new();
    /// let t = doc.get_text("text");
    /// t.insert(0, "Hello").unwrap();
    /// let v0 = doc.state_frontiers();
    /// t.insert(5, ", world").unwrap();
    /// doc.commit();
    /// doc.revert_to(&v0).unwrap();
    /// assert_eq!(t.to_string(), "Hello");
    /// ```
    #[inline]
    pub fn revert_to(&self, version: &Frontiers) -> LoroResult<()> {
        self.doc.revert_to(version)
    }

    /// Apply a diff to the current document state.
    ///
    /// Internally, it will apply the diff to the current state.
    ///
    /// A mergeable child that the batch makes visible again is handled according to
    /// [`DiffBatch::is_full_state`]. Batches from [`LoroDoc::diff`] carry the child's full state
    /// and are aligned with whatever hidden state this doc keeps for it, so they apply to any
    /// doc. Other batches (e.g. built from events) are applied as increments, which is right
    /// when this doc shares the source's hidden state.
    #[inline]
    pub fn apply_diff(&self, diff: DiffBatch) -> LoroResult<()> {
        diff.validate_for_apply()?;
        self.doc.apply_diff(diff.into())
    }

    /// Calculate the diff between two versions.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc};
    /// let doc = LoroDoc::new();
    /// let t = doc.get_text("text");
    /// let a = doc.state_frontiers();
    /// t.insert(0, "a").unwrap();
    /// let b = doc.state_frontiers();
    /// let diff = doc.diff(&a, &b).unwrap();
    /// assert!(diff.iter().next().is_some());
    /// ```
    #[inline]
    pub fn diff(&self, a: &Frontiers, b: &Frontiers) -> LoroResult<DiffBatch> {
        self.doc.diff(a, b).map(|x| x.into())
    }

    /// Check if the doc contains the target container.
    ///
    /// A root container always exists, while a normal container exists if it has
    /// ever been created on the doc. Mergeable child ids are encoded as synthetic
    /// root-shaped ids, but they are not ordinary roots: they exist only after
    /// the mergeable child has materialized state. Parent map marker visibility
    /// and child state existence are tracked separately.
    ///
    /// A mergeable container (created via `LoroMap::ensure_mergeable_*`) exists once it
    /// has been ensured — even before any op is written into it — for as long as the
    /// parent map's child ref is alive, or once it has state of its own. A mergeable cid
    /// that was never ensured on this doc does not exist.
    ///
    /// # Examples
    /// ```
    /// use loro::{LoroDoc, LoroText, LoroList, ExportMode};
    ///
    /// let doc = LoroDoc::new();
    /// doc.set_peer_id(1);
    /// let map = doc.get_map("map");
    /// map.insert_container("text", LoroText::new()).unwrap();
    /// map.insert_container("list", LoroList::new()).unwrap();
    ///
    /// // Root map container exists
    /// assert!(doc.has_container(&"cid:root-map:Map".try_into().unwrap()));
    /// // Text container exists
    /// assert!(doc.has_container(&"cid:0@1:Text".try_into().unwrap()));
    /// // List container exists
    /// assert!(doc.has_container(&"cid:1@1:List".try_into().unwrap()));
    ///
    /// let doc2 = LoroDoc::new();
    /// // Containers exist as long as the history or doc state includes them
    /// doc.detach();
    /// doc2.import(&doc.export(ExportMode::all_updates()).unwrap()).unwrap();
    /// assert!(doc2.has_container(&"cid:root-map:Map".try_into().unwrap()));
    /// assert!(doc2.has_container(&"cid:0@1:Text".try_into().unwrap()));
    /// assert!(doc2.has_container(&"cid:1@1:List".try_into().unwrap()));
    /// ```
    pub fn has_container(&self, container_id: &ContainerID) -> bool {
        self.doc.has_container(container_id)
    }

    /// Subscribe to the first commit from a peer. Operations performed on the `LoroDoc` within this callback
    /// will be merged into the current commit.
    ///
    /// Subscribe to the first commit event from each peer.
    ///
    /// The callback is triggered only once per peer when they make their first commit to the document locally.
    /// This is particularly useful for managing peer-to-user mappings or initialization logic.
    ///
    /// **Auto-unsubscription**: If the callback returns `false`, the subscription will be
    /// automatically removed, providing a convenient way to implement one-time or conditional
    /// subscriptions in Rust.
    ///
    /// # Parameters
    /// - `callback`: Function that receives `&FirstCommitFromPeerPayload` and returns `bool`
    ///   - Return `true` to keep the subscription active
    ///   - Return `false` to automatically unsubscribe
    ///
    /// # Use Cases
    /// - Initialize peer-specific data structures
    /// - Map peer IDs to user information
    ///
    /// # Example
    /// ```rust
    /// use loro::LoroDoc;
    /// use std::sync::{Arc, Mutex};
    ///
    /// let doc = LoroDoc::new();
    /// doc.set_peer_id(0).unwrap();
    ///
    /// let new_peers = Arc::new(Mutex::new(Vec::new()));
    /// let peers_clone = new_peers.clone();
    /// let peer_count = Arc::new(Mutex::new(0));
    /// let count_clone = peer_count.clone();
    ///
    /// // Track first 5 new peers, then auto-unsubscribe
    /// let sub = doc.subscribe_first_commit_from_peer(Box::new(move |payload| {
    ///     peers_clone.lock().unwrap().push(payload.peer);
    ///     let mut count = count_clone.lock().unwrap();
    ///     *count += 1;
    ///     *count < 5  // Auto-unsubscribe after tracking 5 peers
    /// }));
    ///
    /// // This will trigger the callback for peer 0
    /// doc.get_text("text").insert(0, "hello").unwrap();
    /// doc.commit();
    ///
    /// // Switch to a new peer and commit - triggers callback again
    /// doc.set_peer_id(1).unwrap();
    /// doc.get_text("text").insert(0, "world").unwrap();
    /// doc.commit();
    /// ```
    pub fn subscribe_first_commit_from_peer(
        &self,
        callback: FirstCommitFromPeerCallback,
    ) -> Subscription {
        self.doc.subscribe_first_commit_from_peer(callback)
    }

    /// Subscribe to pre-commit events.
    ///
    /// The callback is triggered when changes are about to be committed but before they're
    /// applied to the OpLog. This allows you to modify commit metadata such as timestamps
    /// and messages, or perform validation before changes are finalized.
    ///
    /// **Auto-unsubscription**: If the callback returns `false`, the subscription will be
    /// automatically removed, providing a convenient way to implement one-time or conditional
    /// subscriptions in Rust.
    ///
    /// Pitfall: `commit()` can be triggered implicitly by `import`, `export`, and `checkout`.
    /// This hook still runs for those commits, which is helpful for annotating metadata
    /// even for implicit commits.
    ///
    /// # Parameters
    /// - `callback`: Function that receives `&PreCommitCallbackPayload` and returns `bool`
    ///   - Return `true` to keep the subscription active
    ///   - Return `false` to automatically unsubscribe
    /// - The payload contains:
    ///   - `change_meta`: Metadata about the commit
    ///   - `modifier`: Interface to modify commit properties
    ///
    /// # Use Cases
    /// - Add commit message prefixes or formatting
    /// - Adjust timestamps for consistent ordering
    /// - Log or audit commit operations
    /// - Implement commit validation or approval workflows
    ///
    /// # Example
    /// ```rust
    /// use loro::LoroDoc;
    /// use std::sync::{Arc, Mutex};
    ///
    /// let doc = LoroDoc::new();
    /// let commit_count = Arc::new(Mutex::new(0));
    /// let count_clone = commit_count.clone();
    ///
    /// // Add timestamps and auto-unsubscribe after 5 commits
    /// let sub = doc.subscribe_pre_commit(Box::new(move |payload| {
    ///     // Add a prefix to commit messages
    ///     let new_message = format!("Auto: {}", payload.change_meta.message());
    ///     payload.modifier.set_message(&new_message);
    ///
    ///     let mut count = count_clone.lock().unwrap();
    ///     *count += 1;
    ///     *count < 5  // Auto-unsubscribe after 5 commits
    /// }));
    ///
    /// doc.get_text("text").insert(0, "hello").unwrap();
    /// doc.commit();
    /// ```
    pub fn subscribe_pre_commit(&self, callback: PreCommitCallback) -> Subscription {
        self.doc.subscribe_pre_commit(callback)
    }

    /// Delete all content from a root container and hide it from the document.
    ///
    /// When a root container is empty and hidden:
    /// - It won't show up in `get_deep_value()` results
    /// - It won't be included in document snapshots
    ///
    /// Only works on root containers (containers without parents).
    pub fn delete_root_container(&self, cid: ContainerID) {
        self.doc.delete_root_container(cid);
    }

    /// Set whether to hide empty root containers.
    ///
    /// # Example
    /// ```
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let map = doc.get_map("map");
    /// dbg!(doc.get_deep_value()); // {"map": {}}
    /// doc.set_hide_empty_root_containers(true);
    /// dbg!(doc.get_deep_value()); // {}
    /// ```
    pub fn set_hide_empty_root_containers(&self, hide: bool) {
        self.doc.set_hide_empty_root_containers(hide);
    }
}

/// It's used to prevent the user from implementing the trait directly.
#[allow(private_bounds)]
trait SealedTrait {}

/// The common trait for all the containers.
/// It's used internally, you can't implement it directly.
#[allow(private_bounds)]
pub trait ContainerTrait: SealedTrait {
    /// The handler of the container.
    type Handler: HandlerTrait;
    /// Get the ID of the container.
    fn id(&self) -> ContainerID;
    /// Convert the container to a [Container].
    fn to_container(&self) -> Container;
    /// Convert the container to a handler.
    fn to_handler(&self) -> Self::Handler;
    /// Convert the handler to a container.
    fn from_handler(handler: Self::Handler) -> Self;
    /// Try to convert the container to the handler.
    fn try_from_container(container: Container) -> Option<Self>
    where
        Self: Sized;
    /// Whether the container is attached to a document.
    fn is_attached(&self) -> bool;
    /// If a detached container is attached, this method will return its corresponding attached handler.
    fn get_attached(&self) -> Option<Self>
    where
        Self: Sized;
    /// Whether the container is deleted.
    fn is_deleted(&self) -> bool;
    /// Get the doc of the container.
    fn doc(&self) -> Option<LoroDoc>;
    /// Subscribe to the container.
    ///
    /// If the Container is detached, this method will return `None`.
    fn subscribe(&self, callback: Subscriber) -> Option<Subscription> {
        self.doc().map(|doc| doc.subscribe(&self.id(), callback))
    }
}

/// LoroList container. It's used to model arrays.
///
/// It can have sub containers.
///
/// Important: choose the right structure.
/// - Use `LoroList` for ordered collections where elements are appended/inserted/deleted.
/// - Use `LoroMovableList` when frequent reordering (drag-and-drop) is needed.
/// - Use `LoroMap` for keyed records and coordinates.
///
/// ```no_run
/// // Bad: coordinates in a list can diverge under concurrency
/// // let coord = doc.get_list("coord");
/// // coord.insert(0, 10).unwrap(); // x
/// // coord.insert(1, 20).unwrap(); // y
///
/// // Good: use a map for labeled fields
/// // let coord = doc.get_map("coord");
/// // coord.insert("x", 10).unwrap();
/// // coord.insert("y", 20).unwrap();
/// ```
///
/// ```
/// # use loro::{LoroDoc, ContainerType, ToJson};
/// # use serde_json::json;
/// let doc = LoroDoc::new();
/// let list = doc.get_list("list");
/// list.insert(0, 123).unwrap();
/// list.insert(1, "h").unwrap();
/// assert_eq!(
///     doc.get_deep_value().to_json_value(),
///     json!({
///         "list": [123, "h"]
///     })
/// );
/// ```
#[derive(Clone, Debug)]
pub struct LoroList {
    handler: InnerListHandler,
}

impl SealedTrait for LoroList {}
impl ContainerTrait for LoroList {
    type Handler = InnerListHandler;

    fn id(&self) -> ContainerID {
        self.handler.id()
    }

    fn to_container(&self) -> Container {
        Container::List(self.clone())
    }

    fn to_handler(&self) -> Self::Handler {
        self.handler.clone()
    }

    fn from_handler(handler: Self::Handler) -> Self {
        Self { handler }
    }

    fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    fn get_attached(&self) -> Option<Self> {
        self.handler.get_attached().map(Self::from_handler)
    }

    fn try_from_container(container: Container) -> Option<Self> {
        container.into_list().ok()
    }

    fn is_deleted(&self) -> bool {
        self.handler.is_deleted()
    }

    fn doc(&self) -> Option<LoroDoc> {
        self.handler.doc().map(|doc| {
            doc.start_auto_commit();
            LoroDoc::_new(doc)
        })
    }
}

impl LoroList {
    /// Create a new container that is detached from the document.
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    pub fn new() -> Self {
        Self {
            handler: InnerListHandler::new_detached(),
        }
    }

    /// Whether the container is attached to a document
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    pub fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    /// Insert a value at the given position.
    pub fn insert(&self, pos: usize, v: impl Into<LoroValue>) -> LoroResult<()> {
        self.handler.insert(pos, v)
    }

    /// Delete values at the given position.
    #[inline]
    pub fn delete(&self, pos: usize, len: usize) -> LoroResult<()> {
        self.handler.delete(pos, len)
    }

    /// Get the value at the given position.
    #[inline]
    pub fn get(&self, index: usize) -> Option<ValueOrContainer> {
        self.handler.get_(index).map(ValueOrContainer::from)
    }

    /// Get the deep value of the container.
    #[inline]
    pub fn get_deep_value(&self) -> LoroValue {
        self.handler.get_deep_value()
    }

    /// Get the shallow value of the container.
    ///
    /// This does not convert the state of sub-containers; instead, it represents them as [LoroValue::Container].
    #[inline]
    pub fn get_value(&self) -> LoroValue {
        self.handler.get_value()
    }

    /// Pop the last element of the list.
    #[inline]
    pub fn pop(&self) -> LoroResult<Option<LoroValue>> {
        self.handler.pop()
    }

    /// Push a value to the list.
    #[inline]
    pub fn push(&self, v: impl Into<LoroValue>) -> LoroResult<()> {
        self.handler.push(v.into())
    }

    /// Push a container to the list.
    #[inline]
    pub fn push_container<C: ContainerTrait>(&self, child: C) -> LoroResult<C> {
        let pos = self.handler.len();
        Ok(C::from_handler(
            self.handler.insert_container(pos, child.to_handler())?,
        ))
    }

    /// Iterate over the elements of the list.
    pub fn for_each<I>(&self, mut f: I)
    where
        I: FnMut(ValueOrContainer),
    {
        self.handler.for_each(&mut |v| {
            f(ValueOrContainer::from(v));
        })
    }

    /// Get the length of the list.
    #[inline]
    pub fn len(&self) -> usize {
        self.handler.len()
    }

    /// Whether the list is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.handler.is_empty()
    }

    /// Insert a container with the given type at the given index.
    ///
    /// # Example
    ///
    /// ```
    /// # use loro::{LoroDoc, ContainerType, LoroText, ToJson};
    /// # use serde_json::json;
    /// let doc = LoroDoc::new();
    /// let list = doc.get_list("m");
    /// let text = list.insert_container(0, LoroText::new()).unwrap();
    /// text.insert(0, "12");
    /// text.insert(0, "0");
    /// assert_eq!(doc.get_deep_value().to_json_value(), json!({"m": ["012"]}));
    /// ```
    #[inline]
    pub fn insert_container<C: ContainerTrait>(&self, pos: usize, child: C) -> LoroResult<C> {
        Ok(C::from_handler(
            self.handler.insert_container(pos, child.to_handler())?,
        ))
    }

    /// Get the cursor at the given position.
    ///
    /// Using "index" to denote cursor positions can be unstable, as positions may
    /// shift with document edits. To reliably represent a position or range within
    /// a document, it is more effective to leverage the unique ID of each item/character
    /// in a List CRDT or Text CRDT.
    ///
    /// Loro optimizes State metadata by not storing the IDs of deleted elements. This
    /// approach complicates tracking cursors since they rely on these IDs. The solution
    /// recalculates position by replaying relevant history to update stable positions
    /// accurately. To minimize the performance impact of history replay, the system
    /// updates cursor info to reference only the IDs of currently present elements,
    /// thereby reducing the need for replay.
    ///
    /// # Example
    ///
    /// ```
    /// use loro::LoroDoc;
    /// use loro_internal::cursor::Side;
    ///
    /// let doc = LoroDoc::new();
    /// let list = doc.get_list("list");
    /// list.insert(0, 0).unwrap();
    /// let cursor = list.get_cursor(0, Side::Middle).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 0);
    /// list.insert(0, 0).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 1);
    /// list.insert(0, 0).unwrap();
    /// list.insert(0, 0).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 3);
    /// list.insert(4, 0).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 3);
    /// ```
    pub fn get_cursor(&self, pos: usize, side: Side) -> Option<Cursor> {
        self.handler.get_cursor(pos, side)
    }

    /// Converts the LoroList to a Vec of LoroValue.
    ///
    /// This method unwraps the internal Arc and clones the data if necessary,
    /// returning a Vec containing all the elements of the LoroList as LoroValue.
    ///
    /// # Returns
    ///
    /// A Vec<LoroValue> containing all elements of the LoroList.
    ///
    /// # Example
    ///
    /// ```
    /// use loro::{LoroDoc, LoroValue};
    ///
    /// let doc = LoroDoc::new();
    /// let list = doc.get_list("my_list");
    /// list.insert(0, 1).unwrap();
    /// list.insert(1, "hello").unwrap();
    /// list.insert(2, true).unwrap();
    ///
    /// let vec = list.to_vec();
    /// ```
    pub fn to_vec(&self) -> Vec<LoroValue> {
        self.get_value().into_list().unwrap().unwrap()
    }

    /// Delete all elements in the list.
    pub fn clear(&self) -> LoroResult<()> {
        self.handler.clear()
    }

    /// Get the ID of the list item at the given position.
    pub fn get_id_at(&self, pos: usize) -> Option<ID> {
        self.handler.get_id_at(pos)
    }
}

impl Default for LoroList {
    fn default() -> Self {
        Self::new()
    }
}

/// LoroMap container.
///
/// It's LWW(Last-Write-Win) Map. It can support Multi-Value Map in the future.
///
/// # Mergeable child containers
///
/// The `ensure_mergeable_*` methods create deterministic child containers under a
/// map key. If two peers independently call the same method with the same
/// `(parent map, key, container type)`, they get the same child container id and
/// their subsequent edits merge in that child.
///
/// Internally, activation writes a specially constructed `LoroValue::Binary`
/// marker into the parent map slot. String values do not activate mergeable
/// children. If the key already holds a non-mergeable value, `ensure_mergeable_*`
/// returns an error and leaves the value unchanged.
/// Calling `ensure_mergeable_*` with a different container type at an existing
/// mergeable key is a deliberate kind change: the map slot activates the new
/// type, while the state of the other mergeable child remains preserved under
/// its deterministic id.
///
/// Deleting the map key clears the ref and hides the mergeable child, but the
/// child's state remains addressable by its deterministic id. Calling the same
/// `ensure_mergeable_*` method again writes the ref back and resurfaces the
/// preserved child state.
/// Undoing the key's deletion also restores this identity, provided the parent
/// map keeps its identity. See [`UndoManager`] for the difference from regular
/// child containers and for entity modeling recommendations.
///
/// # Example
/// ```
/// # use loro::{LoroDoc, ToJson, ExpandType, LoroValue};
/// # use serde_json::json;
/// let doc = LoroDoc::new();
/// let map = doc.get_map("map");
/// map.insert("key", "value").unwrap();
/// map.insert("true", true).unwrap();
/// map.insert("null", LoroValue::Null).unwrap();
/// map.insert("deleted", LoroValue::Null).unwrap();
/// map.delete("deleted").unwrap();
/// let text = map.ensure_mergeable_text("text").unwrap();
/// text.insert(0, "Hello world!").unwrap();
/// assert_eq!(
///     doc.get_deep_value().to_json_value(),
///     json!({
///        "map": {
///            "key": "value",
///            "true": true,
///            "null": null,
///            "text": "Hello world!"
///        }
///    })
/// );
/// ```
#[derive(Clone, Debug)]
pub struct LoroMap {
    handler: InnerMapHandler,
}

impl SealedTrait for LoroMap {}
impl ContainerTrait for LoroMap {
    type Handler = InnerMapHandler;

    fn id(&self) -> ContainerID {
        self.handler.id()
    }

    fn to_container(&self) -> Container {
        Container::Map(self.clone())
    }

    fn to_handler(&self) -> Self::Handler {
        self.handler.clone()
    }

    fn from_handler(handler: Self::Handler) -> Self {
        Self { handler }
    }

    fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    fn get_attached(&self) -> Option<Self> {
        self.handler.get_attached().map(Self::from_handler)
    }

    fn try_from_container(container: Container) -> Option<Self> {
        container.into_map().ok()
    }

    fn is_deleted(&self) -> bool {
        self.handler.is_deleted()
    }

    fn doc(&self) -> Option<LoroDoc> {
        self.handler.doc().map(|doc| {
            doc.start_auto_commit();
            LoroDoc::_new(doc)
        })
    }
}

impl LoroMap {
    /// Create a new container that is detached from the document.
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    pub fn new() -> Self {
        Self {
            handler: InnerMapHandler::new_detached(),
        }
    }

    /// Whether the container is attached to a document.
    pub fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    /// Delete a key-value pair from the map.
    pub fn delete(&self, key: &str) -> LoroResult<()> {
        self.handler.delete(key)
    }

    /// Iterate over the key-value pairs of the map.
    pub fn for_each<I>(&self, mut f: I)
    where
        I: FnMut(&str, ValueOrContainer),
    {
        self.handler.for_each(|k, v| {
            f(k, ValueOrContainer::from(v));
        })
    }

    /// Insert a key-value pair into the map.
    ///
    /// > **Note**: When calling `map.set(key, value)` on a LoroMap, if `map.get(key)` already returns `value`,
    /// > the operation will be a no-op (no operation recorded) to avoid unnecessary updates.
    pub fn insert(&self, key: &str, value: impl Into<LoroValue>) -> LoroResult<()> {
        self.handler.insert(key, value)
    }

    /// Get the length of the map.
    pub fn len(&self) -> usize {
        self.handler.len()
    }

    /// Whether the map is empty.
    pub fn is_empty(&self) -> bool {
        self.handler.is_empty()
    }

    /// Get the value of the map with the given key.
    pub fn get(&self, key: &str) -> Option<ValueOrContainer> {
        self.handler.get_(key).map(ValueOrContainer::from)
    }

    /// Insert a regular child container with the given type at the given key.
    ///
    /// The inserted child receives a regular op-created container id. Use this
    /// for replacement semantics or when each creation should produce a distinct
    /// child. Use [`ensure_mergeable_map`](Self::ensure_mergeable_map),
    /// [`ensure_mergeable_list`](Self::ensure_mergeable_list),
    /// [`ensure_mergeable_movable_list`](Self::ensure_mergeable_movable_list),
    /// [`ensure_mergeable_text`](Self::ensure_mergeable_text),
    /// [`ensure_mergeable_tree`](Self::ensure_mergeable_tree), or
    /// [`ensure_mergeable_counter`](Self::ensure_mergeable_counter) when peers
    /// may lazily initialize the same logical child under a map key.
    ///
    /// # Example
    ///
    /// ```
    /// # use loro::{LoroDoc, LoroText, ContainerType, ToJson};
    /// # use serde_json::json;
    /// let doc = LoroDoc::new();
    /// let map = doc.get_map("m");
    /// let text = map.insert_container("t", LoroText::new()).unwrap();
    /// text.insert(0, "12");
    /// text.insert(0, "0");
    /// assert_eq!(doc.get_deep_value().to_json_value(), json!({"m": {"t": "012"}}));
    /// ```
    ///
    /// Pitfalls:
    /// - Concurrently inserting different containers at the same map key on different peers
    ///   can result in one overwriting the other rather than merging. Prefer
    ///   `ensure_mergeable_*` when the child should be identified by `(parent map, key, type)`.
    pub fn insert_container<C: ContainerTrait>(&self, key: &str, child: C) -> LoroResult<C> {
        Ok(C::from_handler(
            self.handler.insert_container(key, child.to_handler())?,
        ))
    }

    /// Get the shallow value of the map.
    ///
    /// It will not convert the state of sub-containers, but represent them as [LoroValue::Container].
    pub fn get_value(&self) -> LoroValue {
        self.handler.get_value()
    }

    /// Get the deep value of the map.
    ///
    /// It will convert the state of sub-containers into a nested JSON value.
    pub fn get_deep_value(&self) -> LoroValue {
        self.handler.get_deep_value()
    }

    /// Get or create a regular child container with the given key.
    ///
    /// This legacy method creates regular op-id child containers when the key is
    /// empty or `null`. It is not mergeable: concurrent first creation at the
    /// same map key can fork child state and leave one branch hidden by map
    /// conflict resolution.
    ///
    /// Pitfalls:
    /// - If other peers concurrently create a different container at the same key, their state
    ///   may be overwritten. Prefer `ensure_mergeable_*` for lazy map-key child creation.
    #[deprecated(
        note = "use ensure_mergeable_map/list/movable_list/text/tree/counter for lazy map-key child creation; this method creates regular op-id children"
    )]
    #[allow(deprecated)]
    pub fn get_or_create_container<C: ContainerTrait>(&self, key: &str, child: C) -> LoroResult<C> {
        Ok(C::from_handler(
            self.handler
                .get_or_create_container(key, child.to_handler())?,
        ))
    }

    /// Ensure a mergeable Counter exists at this map key and return it.
    ///
    /// See [`LoroMap`]'s [mergeable child containers](#mergeable-child-containers)
    /// section for merge semantics.
    ///
    /// Returns [`LoroError::ArgErr`] if the key already holds a non-mergeable value; the existing
    /// value is left unchanged.
    /// Returns [`LoroError::MisuseDetachedContainer`] if this map is detached.
    #[cfg(feature = "counter")]
    pub fn ensure_mergeable_counter(&self, key: &str) -> LoroResult<LoroCounter> {
        Ok(LoroCounter::from_handler(
            self.handler.ensure_mergeable_counter(key)?,
        ))
    }

    /// Ensure a mergeable Map exists at this map key and return it.
    ///
    /// See [`LoroMap`]'s [mergeable child containers](#mergeable-child-containers)
    /// section for merge semantics.
    ///
    /// Returns [`LoroError::ArgErr`] if the key already holds a non-mergeable value; the existing
    /// value is left unchanged.
    /// Returns [`LoroError::MisuseDetachedContainer`] if this map is detached.
    pub fn ensure_mergeable_map(&self, key: &str) -> LoroResult<LoroMap> {
        Ok(LoroMap::from_handler(
            self.handler.ensure_mergeable_map(key)?,
        ))
    }

    /// Ensure a mergeable List exists at this map key and return it.
    ///
    /// See [`LoroMap`]'s [mergeable child containers](#mergeable-child-containers)
    /// section for merge semantics.
    ///
    /// Returns [`LoroError::ArgErr`] if the key already holds a non-mergeable value; the existing
    /// value is left unchanged.
    /// Returns [`LoroError::MisuseDetachedContainer`] if this map is detached.
    pub fn ensure_mergeable_list(&self, key: &str) -> LoroResult<LoroList> {
        Ok(LoroList::from_handler(
            self.handler.ensure_mergeable_list(key)?,
        ))
    }

    /// Ensure a mergeable MovableList exists at this map key and return it.
    ///
    /// See [`LoroMap`]'s [mergeable child containers](#mergeable-child-containers)
    /// section for merge semantics.
    ///
    /// Returns [`LoroError::ArgErr`] if the key already holds a non-mergeable value; the existing
    /// value is left unchanged.
    /// Returns [`LoroError::MisuseDetachedContainer`] if this map is detached.
    pub fn ensure_mergeable_movable_list(&self, key: &str) -> LoroResult<LoroMovableList> {
        Ok(LoroMovableList::from_handler(
            self.handler.ensure_mergeable_movable_list(key)?,
        ))
    }

    /// Ensure a mergeable Text exists at this map key and return it.
    ///
    /// See [`LoroMap`]'s [mergeable child containers](#mergeable-child-containers)
    /// section for merge semantics.
    ///
    /// Returns [`LoroError::ArgErr`] if the key already holds a non-mergeable value; the existing
    /// value is left unchanged.
    /// Returns [`LoroError::MisuseDetachedContainer`] if this map is detached.
    pub fn ensure_mergeable_text(&self, key: &str) -> LoroResult<LoroText> {
        Ok(LoroText::from_handler(
            self.handler.ensure_mergeable_text(key)?,
        ))
    }

    /// Ensure a mergeable Tree exists at this map key and return it.
    ///
    /// See [`LoroMap`]'s [mergeable child containers](#mergeable-child-containers)
    /// section for merge semantics.
    ///
    /// Returns [`LoroError::ArgErr`] if the key already holds a non-mergeable value; the existing
    /// value is left unchanged.
    /// Returns [`LoroError::MisuseDetachedContainer`] if this map is detached.
    pub fn ensure_mergeable_tree(&self, key: &str) -> LoroResult<LoroTree> {
        Ok(LoroTree::from_handler(
            self.handler.ensure_mergeable_tree(key)?,
        ))
    }

    /// Delete all key-value pairs in the map.
    pub fn clear(&self) -> LoroResult<()> {
        self.handler.clear()
    }

    /// Get the keys of the map.
    pub fn keys(&self) -> impl Iterator<Item = InternalString> + '_ {
        self.handler.keys()
    }

    /// Get the values of the map.
    pub fn values(&self) -> impl Iterator<Item = ValueOrContainer> + '_ {
        self.handler.values().map(ValueOrContainer::from)
    }

    /// Get the peer id of the last editor on the given entry
    pub fn get_last_editor(&self, key: &str) -> Option<PeerID> {
        self.handler.get_last_editor(key)
    }
}

impl Default for LoroMap {
    fn default() -> Self {
        Self::new()
    }
}

/// LoroText container. It's used to model plaintext/richtext.
///
/// Indexing and lengths:
/// - Rust APIs default to Unicode scalar positions for `insert`/`delete` and `slice`.
/// - For byte-based integration, use `insert_utf8`/`delete_utf8`.
/// - For UTF-16 code unit offsets (e.g., integrating with JavaScript), use
///   `insert_utf16`/`delete_utf16`/`slice_utf16` and related helpers.
/// - You can inspect `len_unicode`, `len_utf8`, and `len_utf16` depending on your needs.
///
/// # Example (emoji)
/// ```
/// use loro::LoroDoc;
/// let doc = LoroDoc::new();
/// let text = doc.get_text("text");
/// text.insert(0, "Hello 😀 World").unwrap();
/// assert_eq!(text.len_unicode(), 13); // visible characters
/// assert!(text.len_utf16() >= text.len_unicode()); // emoji may count as 2 in UTF-16
/// // Delete the emoji safely by Unicode indices
/// let start = 6; // after "Hello "
/// text.delete(start, 1).unwrap();
/// assert_eq!(text.to_string(), "Hello  World");
/// ```
#[derive(Clone, Debug)]
pub struct LoroText {
    handler: InnerTextHandler,
}

impl SealedTrait for LoroText {}
impl ContainerTrait for LoroText {
    type Handler = InnerTextHandler;

    fn id(&self) -> ContainerID {
        self.handler.id()
    }

    fn to_container(&self) -> Container {
        Container::Text(self.clone())
    }

    fn to_handler(&self) -> Self::Handler {
        self.handler.clone()
    }

    fn from_handler(handler: Self::Handler) -> Self {
        Self { handler }
    }

    fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    fn get_attached(&self) -> Option<Self> {
        self.handler.get_attached().map(Self::from_handler)
    }

    fn try_from_container(container: Container) -> Option<Self> {
        container.into_text().ok()
    }

    fn is_deleted(&self) -> bool {
        self.handler.is_deleted()
    }

    fn doc(&self) -> Option<LoroDoc> {
        self.handler.doc().map(|doc| {
            doc.start_auto_commit();
            LoroDoc::_new(doc)
        })
    }
}

impl LoroText {
    /// Create a new container that is detached from the document.
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    pub fn new() -> Self {
        Self {
            handler: InnerTextHandler::new_detached(),
        }
    }

    /// Whether the container is attached to a document
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    pub fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    /// Iterate over contiguous text chunks.
    ///
    /// The callback function will be called for each contiguous text segment (internal span),
    /// not necessarily a single character. If you need per-character iteration, iterate the
    /// returned `&str` within the callback.
    /// If the callback returns `false`, the iteration will stop.
    ///
    /// The current text chunks are snapshotted before callbacks run, so the callback
    /// may read or mutate the document without re-entering internal state locks.
    pub fn iter(&self, callback: impl FnMut(&str) -> bool) {
        self.handler.iter(callback);
    }

    /// Insert a string at the given unicode position.
    pub fn insert(&self, pos: usize, s: &str) -> LoroResult<()> {
        self.handler.insert_unicode(pos, s)
    }

    /// Insert a string at the given utf-8 position.
    pub fn insert_utf8(&self, pos: usize, s: &str) -> LoroResult<()> {
        self.handler.insert_utf8(pos, s)
    }

    /// Insert a string at the given UTF-16 code unit position.
    ///
    /// This is useful when working with JavaScript or other UTF-16-based index systems.
    pub fn insert_utf16(&self, pos: usize, s: &str) -> LoroResult<()> {
        self.handler.insert_utf16(pos, s)
    }

    /// Delete a range of text at the given unicode position with unicode length.
    pub fn delete(&self, pos: usize, len: usize) -> LoroResult<()> {
        self.handler.delete_unicode(pos, len)
    }

    /// Delete a range of text at the given utf-8 position with utf-8 length.
    pub fn delete_utf8(&self, pos: usize, len: usize) -> LoroResult<()> {
        self.handler.delete_utf8(pos, len)
    }

    /// Delete a range of text at the given UTF-16 code unit position with UTF-16 length.
    pub fn delete_utf16(&self, pos: usize, len: usize) -> LoroResult<()> {
        self.handler.delete_utf16(pos, len)
    }

    /// Get a string slice at the given Unicode range
    pub fn slice(&self, start_index: usize, end_index: usize) -> LoroResult<String> {
        self.handler
            .slice(start_index, end_index, cursor::PosType::Unicode)
    }

    /// Get a string slice using UTF-16 code unit offsets.
    pub fn slice_utf16(&self, start_index: usize, end_index: usize) -> LoroResult<String> {
        self.handler.slice_utf16(start_index, end_index)
    }

    /// Get the rich-text delta within a range.
    ///
    /// The range is expressed in the coordinate system selected by `pos_type`:
    /// Unicode scalar indices (`PosType::Unicode`), UTF-8 bytes, UTF-16 units, etc.
    /// The returned [`TextDelta`] segments contain only inserts and preserve the
    /// attributes active inside the slice.
    ///
    /// # Errors
    /// Returns [`LoroError::OutOfBound`](crate::LoroError::OutOfBound) when the range
    /// exceeds the current text length in the chosen coordinate system, or
    /// [`LoroError::EndIndexLessThanStartIndex`](crate::LoroError::EndIndexLessThanStartIndex)
    /// if `end < start`.
    ///
    /// # Examples
    /// ```
    /// use loro::{LoroDoc, TextDelta};
    /// use loro::cursor::PosType;
    ///
    /// let doc = LoroDoc::new();
    /// let text = doc.get_text("text");
    /// text.insert(0, "A😀BC").unwrap();
    /// text.mark(0..2, "bold", true).unwrap(); // A and 😀
    ///
    /// let delta = text.slice_delta(1, 3, PosType::Unicode).unwrap();
    /// assert_eq!(delta.len(), 2);
    /// if let TextDelta::Insert { insert, attributes } = &delta[0] {
    ///     assert_eq!(insert, "😀");
    ///     assert_eq!(attributes.as_ref().unwrap().get("bold").unwrap(), &true.into());
    /// } else {
    ///     unreachable!();
    /// }
    /// if let TextDelta::Insert { insert, attributes } = &delta[1] {
    ///     assert_eq!(insert, "B");
    ///     assert!(attributes.is_none());
    /// } else {
    ///     unreachable!();
    /// }
    /// ```
    pub fn slice_delta(
        &self,
        start: usize,
        end: usize,
        pos_type: cursor::PosType,
    ) -> LoroResult<Vec<TextDelta>> {
        self.handler.slice_delta(start, end, pos_type)
    }

    /// Get the characters at given unicode position.
    pub fn char_at(&self, pos: usize) -> LoroResult<char> {
        self.handler.char_at(pos, cursor::PosType::Unicode)
    }

    /// Delete specified character and insert string at the same position at given unicode position.
    pub fn splice(&self, pos: usize, len: usize, s: &str) -> LoroResult<String> {
        self.handler.splice(pos, len, s, cursor::PosType::Unicode)
    }

    /// Delete specified range and insert a string at the same UTF-16 position.
    pub fn splice_utf16(&self, pos: usize, len: usize, s: &str) -> LoroResult<()> {
        self.handler.splice_utf16(pos, len, s)
    }

    /// Whether the text container is empty.
    pub fn is_empty(&self) -> bool {
        self.handler.is_empty()
    }

    /// Get the length of the text container in UTF-8.
    pub fn len_utf8(&self) -> usize {
        self.handler.len_utf8()
    }

    /// Get the length of the text container in Unicode.
    pub fn len_unicode(&self) -> usize {
        self.handler.len_unicode()
    }

    /// Get the length of the text container in UTF-16.
    pub fn len_utf16(&self) -> usize {
        self.handler.len_utf16()
    }

    /// Update the current text based on the provided text.
    ///
    /// It will calculate the minimal difference and apply it to the current text.
    /// It uses Myers' diff algorithm to compute the optimal difference.
    ///
    /// This could take a long time for large texts (e.g. > 50_000 characters).
    /// In that case, you should use `updateByLine` instead.
    ///
    /// # Example
    /// ```rust
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let text = doc.get_text("text");
    /// text.insert(0, "Hello").unwrap();
    /// text.update("Hello World", Default::default()).unwrap();
    /// assert_eq!(text.to_string(), "Hello World");
    /// ```
    ///
    /// Returns [`UpdateTimeoutError::Timeout`] when `options.timeout_ms` passes, and
    /// [`UpdateTimeoutError::Loro`] with the error of the edit when it cannot be
    /// applied, for example because the container is deleted.
    pub fn update(&self, text: &str, options: UpdateOptions) -> Result<(), UpdateTimeoutError> {
        self.handler.update(text, options)
    }

    /// Update the current text based on the provided text.
    ///
    /// This update calculation is line-based, which will be more efficient but less precise.
    /// Errors are the same as [`update`](Self::update).
    pub fn update_by_line(
        &self,
        text: &str,
        options: UpdateOptions,
    ) -> Result<(), UpdateTimeoutError> {
        self.handler.update_by_line(text, options)
    }

    /// Apply a [delta](https://quilljs.com/docs/delta/) to the text container.
    pub fn apply_delta(&self, delta: &[TextDelta]) -> LoroResult<()> {
        self.handler.apply_delta(delta)
    }

    /// Mark a range of text with a key-value pair.
    ///
    /// The range uses Unicode scalar indices; use [`mark_utf8`] for UTF-8 byte offsets.
    ///
    /// You can use it to create a highlight, make a range of text bold, or add a link to a range of text.
    ///
    /// You can specify the `expand` option to set the behavior when inserting text at the boundary of the range.
    ///
    /// - `after`(default): when inserting text right after the given range, the mark will be expanded to include the inserted text
    /// - `before`: when inserting text right before the given range, the mark will be expanded to include the inserted text
    /// - `none`: the mark will not be expanded to include the inserted text at the boundaries
    /// - `both`: when inserting text either right before or right after the given range, the mark will be expanded to include the inserted text
    ///
    /// *You should make sure that a key is always associated with the same expand type.*
    pub fn mark(
        &self,
        range: Range<usize>,
        key: &str,
        value: impl Into<LoroValue>,
    ) -> LoroResult<()> {
        self.handler.mark(
            range.start,
            range.end,
            key,
            value.into(),
            cursor::PosType::Unicode,
        )
    }

    /// Mark a range of text with a key-value pair using UTF-8 byte offsets.
    pub fn mark_utf8(
        &self,
        range: Range<usize>,
        key: &str,
        value: impl Into<LoroValue>,
    ) -> LoroResult<()> {
        self.handler.mark(
            range.start,
            range.end,
            key,
            value.into(),
            cursor::PosType::Bytes,
        )
    }

    /// Mark a range of text with a key-value pair using UTF-16 code unit offsets.
    pub fn mark_utf16(
        &self,
        range: Range<usize>,
        key: &str,
        value: impl Into<LoroValue>,
    ) -> LoroResult<()> {
        self.handler.mark(
            range.start,
            range.end,
            key,
            value.into(),
            cursor::PosType::Utf16,
        )
    }

    /// Unmark a range of text with a key and a value.
    ///
    /// You can use it to remove highlights, bolds or links
    ///
    /// You can specify the `expand` option to set the behavior when inserting text at the boundary of the range.
    ///
    /// **Note: You should specify the same expand type as when you mark the text.**
    ///
    /// - `after`(default): when inserting text right after the given range, the mark will be expanded to include the inserted text
    /// - `before`: when inserting text right before the given range, the mark will be expanded to include the inserted text
    /// - `none`: the mark will not be expanded to include the inserted text at the boundaries
    /// - `both`: when inserting text either right before or right after the given range, the mark will be expanded to include the inserted text
    ///
    /// *You should make sure that a key is always associated with the same expand type.*
    ///
    /// Note: you cannot delete unmergeable annotations like comments by this method.
    pub fn unmark(&self, range: Range<usize>, key: &str) -> LoroResult<()> {
        self.handler
            .unmark(range.start, range.end, key, cursor::PosType::Unicode)
    }

    /// Unmark a range of text with a key and a value using UTF-16 code unit offsets.
    pub fn unmark_utf16(&self, range: Range<usize>, key: &str) -> LoroResult<()> {
        self.handler
            .unmark(range.start, range.end, key, cursor::PosType::Utf16)
    }

    /// Get the text in [Delta](https://quilljs.com/docs/delta/) format.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, ToJson, ExpandType, TextDelta};
    /// use serde_json::json;
    /// use rustc_hash::FxHashMap;
    ///
    /// let doc = LoroDoc::new();
    /// let text = doc.get_text("text");
    /// text.insert(0, "Hello world!").unwrap();
    /// text.mark(0..5, "bold", true).unwrap();
    /// assert_eq!(
    ///     text.to_delta(),
    ///     vec![
    ///         TextDelta::Insert {
    ///             insert: "Hello".to_string(),
    ///             attributes: Some(FxHashMap::from_iter([("bold".to_string(), true.into())])),
    ///         },
    ///         TextDelta::Insert {
    ///             insert: " world!".to_string(),
    ///             attributes: None,
    ///         },
    ///     ]
    /// );
    /// text.unmark(3..5, "bold").unwrap();
    /// assert_eq!(
    ///     text.to_delta(),
    ///     vec![
    ///         TextDelta::Insert {
    ///             insert: "Hel".to_string(),
    ///             attributes: Some(FxHashMap::from_iter([("bold".to_string(), true.into())])),
    ///         },
    ///         TextDelta::Insert {
    ///             insert: "lo world!".to_string(),
    ///             attributes: None,
    ///         },
    ///     ]
    /// );
    /// ```
    pub fn to_delta(&self) -> Vec<TextDelta> {
        let delta = self.handler.get_richtext_value().into_list().unwrap();
        delta
            .iter()
            .map(|x| {
                let map = x.as_map().unwrap();
                let insert = map.get("insert").unwrap().as_string().unwrap().to_string();
                let attributes = map
                    .get("attributes")
                    .map(|v| v.as_map().unwrap().deref().clone());
                TextDelta::Insert { insert, attributes }
            })
            .collect()
    }

    /// Get the rich text value in [Delta](https://quilljs.com/docs/delta/) format.
    ///
    /// # Example
    /// ```
    /// # use loro::{LoroDoc, ToJson, ExpandType, TextDelta};
    /// # use serde_json::json;
    ///
    /// let doc = LoroDoc::new();
    /// let text = doc.get_text("text");
    /// text.insert(0, "Hello world!").unwrap();
    /// text.mark(0..5, "bold", true).unwrap();
    /// assert_eq!(
    ///     text.get_richtext_value().to_json_value(),
    ///     json!([
    ///         { "insert": "Hello", "attributes": {"bold": true} },
    ///         { "insert": " world!" },
    ///     ])
    /// );
    /// text.unmark(3..5, "bold").unwrap();
    /// assert_eq!(
    ///     text.get_richtext_value().to_json_value(),
    ///     json!([
    ///         { "insert": "Hel", "attributes": {"bold": true} },
    ///         { "insert": "lo world!" },
    ///    ])
    /// );
    /// ```
    pub fn get_richtext_value(&self) -> LoroValue {
        self.handler.get_richtext_value()
    }

    /// Get the text content of the text container.
    #[allow(clippy::inherent_to_string)]
    pub fn to_string(&self) -> String {
        self.handler.to_string()
    }

    /// Get the cursor at the given position in the given Unicode position.
    ///
    /// Using "index" to denote cursor positions can be unstable, as positions may
    /// shift with document edits. To reliably represent a position or range within
    /// a document, it is more effective to leverage the unique ID of each item/character
    /// in a List CRDT or Text CRDT.
    ///
    /// Loro optimizes State metadata by not storing the IDs of deleted elements. This
    /// approach complicates tracking cursors since they rely on these IDs. The solution
    /// recalculates position by replaying relevant history to update stable positions
    /// accurately. To minimize the performance impact of history replay, the system
    /// updates cursor info to reference only the IDs of currently present elements,
    /// thereby reducing the need for replay.
    ///
    /// # Example
    ///
    /// ```
    /// # use loro::{LoroDoc, ToJson};
    /// let doc = LoroDoc::new();
    /// let text = &doc.get_text("text");
    /// text.insert(0, "01234").unwrap();
    /// let pos = text.get_cursor(5, Default::default()).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&pos).unwrap().current.pos, 5);
    /// text.insert(0, "01234").unwrap();
    /// assert_eq!(doc.get_cursor_pos(&pos).unwrap().current.pos, 10);
    /// text.delete(0, 10).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&pos).unwrap().current.pos, 0);
    /// text.insert(0, "01234").unwrap();
    /// assert_eq!(doc.get_cursor_pos(&pos).unwrap().current.pos, 5);
    /// ```
    pub fn get_cursor(&self, pos: usize, side: Side) -> Option<Cursor> {
        self.handler.get_cursor(pos, side)
    }

    /// Whether the text container is deleted.
    pub fn is_deleted(&self) -> bool {
        self.handler.is_deleted()
    }

    /// Convert a position between coordinate systems (Unicode, UTF-16, UTF-8 bytes, Event).
    ///
    /// Returns `None` when the position is out of bounds or the conversion isn't supported.
    pub fn convert_pos(
        &self,
        index: usize,
        from: cursor::PosType,
        to: cursor::PosType,
    ) -> Option<usize> {
        self.handler.convert_pos(index, from, to)
    }

    /// Push a string to the end of the text container.
    pub fn push_str(&self, s: &str) -> LoroResult<()> {
        self.handler.push_str(s)
    }

    /// Get the editor of the text at the given position.
    ///
    /// Returns `None` if the position is out of bounds or attribution is unavailable.
    ///
    /// # Example
    /// ```
    /// use loro::LoroDoc;
    /// let doc = LoroDoc::new();
    /// let t = doc.get_text("t");
    /// t.insert(0, "hi").unwrap();
    /// let who = t.get_editor_at_unicode_pos(0);
    /// assert!(who.is_some());
    /// ```
    pub fn get_editor_at_unicode_pos(&self, pos: usize) -> Option<PeerID> {
        self.handler
            .get_cursor(pos, Side::Middle)
            .and_then(|x| x.id.map(|id| id.peer))
    }
}

impl Default for LoroText {
    fn default() -> Self {
        Self::new()
    }
}

/// LoroTree container. It's used to model movable trees.
///
/// You may use it to model directories, outline or other movable hierarchical data.
///
/// Learn more at https://loro.dev/docs/tutorial/tree
#[derive(Clone, Debug)]
pub struct LoroTree {
    handler: InnerTreeHandler,
}

impl SealedTrait for LoroTree {}
impl ContainerTrait for LoroTree {
    type Handler = InnerTreeHandler;

    fn id(&self) -> ContainerID {
        self.handler.id()
    }

    fn to_container(&self) -> Container {
        Container::Tree(self.clone())
    }

    fn to_handler(&self) -> Self::Handler {
        self.handler.clone()
    }

    fn from_handler(handler: Self::Handler) -> Self {
        Self { handler }
    }

    fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    fn get_attached(&self) -> Option<Self> {
        self.handler.get_attached().map(Self::from_handler)
    }

    fn try_from_container(container: Container) -> Option<Self> {
        container.into_tree().ok()
    }

    fn is_deleted(&self) -> bool {
        self.handler.is_deleted()
    }
    fn doc(&self) -> Option<LoroDoc> {
        self.handler.doc().map(|doc| {
            doc.start_auto_commit();
            LoroDoc::_new(doc)
        })
    }
}

/// A tree node in the [LoroTree].
#[derive(Debug, Clone)]
pub struct TreeNode {
    /// ID of the tree node.
    pub id: TreeID,
    /// ID of the parent tree node.
    /// If the node is deleted this value is TreeParentId::Deleted.
    /// If you checkout to a version before the node is created, this value is TreeParentId::Unexist.
    pub parent: TreeParentId,
    /// Fraction index of the node
    pub fractional_index: FractionalIndex,
    /// The current index of the node in its parent's children list.
    pub index: usize,
}

impl LoroTree {
    /// Create a new container that is detached from the document.
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    pub fn new() -> Self {
        Self {
            handler: InnerTreeHandler::new_detached(),
        }
    }

    /// Whether the container is attached to a document
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    pub fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    /// Create a new tree node and return the [`TreeID`].
    ///
    /// If the `parent` is `None`, the created node is the root of a tree.
    /// Otherwise, the created node is a child of the parent tree node.
    ///
    /// # Example
    ///
    /// ```rust
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let tree = doc.get_tree("tree");
    /// // create a root
    /// let root = tree.create(None).unwrap();
    /// // create a new child
    /// let child = tree.create(root).unwrap();
    /// ```
    pub fn create<T: Into<TreeParentId>>(&self, parent: T) -> LoroResult<TreeID> {
        self.handler.create(parent.into())
    }

    /// Get the root nodes of the forest.
    pub fn roots(&self) -> Vec<TreeID> {
        self.handler.roots()
    }

    /// Create a new tree node at the given index and return the [`TreeID`].
    ///
    /// If the `parent` is `None`, the created node is the root of a tree.
    /// If the `index` is greater than the number of children of the parent, error will be returned.
    ///
    /// # Example
    ///
    /// ```rust
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let tree = doc.get_tree("tree");
    /// // enable generate fractional index
    /// tree.enable_fractional_index(0);
    /// // create a root
    /// let root = tree.create(None).unwrap();
    /// // create a new child at index 0
    /// let child = tree.create_at(root, 0).unwrap();
    /// ```
    pub fn create_at<T: Into<TreeParentId>>(&self, parent: T, index: usize) -> LoroResult<TreeID> {
        if !self.handler.is_fractional_index_enabled() {
            return Err(LoroTreeError::FractionalIndexNotEnabled.into());
        }
        self.handler.create_at(parent.into(), index)
    }

    /// Move the `target` node to be a child of the `parent` node.
    ///
    /// If the `parent` is `None`, the `target` node will be a root.
    ///
    /// # Example
    ///
    /// ```rust
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let tree = doc.get_tree("tree");
    /// let root = tree.create(None).unwrap();
    /// let root2 = tree.create(None).unwrap();
    /// // move `root2` to be a child of `root`.
    /// tree.mov(root2, root).unwrap();
    /// ```
    pub fn mov<T: Into<TreeParentId>>(&self, target: TreeID, parent: T) -> LoroResult<()> {
        self.handler.mov(target, parent.into())
    }

    /// Move the `target` node to be a child of the `parent` node at the given index.
    /// If the `parent` is `None`, the `target` node will be a root.
    ///
    /// # Example
    ///
    /// ```rust
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let tree = doc.get_tree("tree");
    /// // enable generate fractional index
    /// tree.enable_fractional_index(0);
    /// let root = tree.create(None).unwrap();
    /// let root2 = tree.create(None).unwrap();
    /// // move `root2` to be a child of `root` at index 0.
    /// tree.mov_to(root2, root, 0).unwrap();
    /// ```
    pub fn mov_to<T: Into<TreeParentId>>(
        &self,
        target: TreeID,
        parent: T,
        to: usize,
    ) -> LoroResult<()> {
        if !self.handler.is_fractional_index_enabled() {
            return Err(LoroTreeError::FractionalIndexNotEnabled.into());
        }
        self.handler.move_to(target, parent.into(), to)
    }

    /// Move the `target` node to be a child after the `after` node with the same parent.
    ///
    /// # Example
    ///
    /// ```rust
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let tree = doc.get_tree("tree");
    /// // enable generate fractional index
    /// tree.enable_fractional_index(0);
    /// let root = tree.create(None).unwrap();
    /// let root2 = tree.create(None).unwrap();
    /// // move `root` to be a child after `root2`.
    /// tree.mov_after(root, root2).unwrap();
    /// ```
    pub fn mov_after(&self, target: TreeID, after: TreeID) -> LoroResult<()> {
        if !self.handler.is_fractional_index_enabled() {
            return Err(LoroTreeError::FractionalIndexNotEnabled.into());
        }
        self.handler.mov_after(target, after)
    }

    /// Move the `target` node to be a child before the `before` node with the same parent.
    ///
    /// # Example
    ///
    /// ```rust
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let tree = doc.get_tree("tree");
    /// // enable generate fractional index
    /// tree.enable_fractional_index(0);
    /// let root = tree.create(None).unwrap();
    /// let root2 = tree.create(None).unwrap();
    /// // move `root` to be a child before `root2`.
    /// tree.mov_before(root, root2).unwrap();
    /// ```
    pub fn mov_before(&self, target: TreeID, before: TreeID) -> LoroResult<()> {
        if !self.handler.is_fractional_index_enabled() {
            return Err(LoroTreeError::FractionalIndexNotEnabled.into());
        }
        self.handler.mov_before(target, before)
    }

    /// Delete a tree node.
    ///
    /// Note: If the deleted node has children, the children do not appear in the state
    /// rather than actually being deleted.
    ///
    /// # Example
    ///
    /// ```rust
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let tree = doc.get_tree("tree");
    /// let root = tree.create(None).unwrap();
    /// tree.delete(root).unwrap();
    /// ```
    pub fn delete(&self, target: TreeID) -> LoroResult<()> {
        self.handler.delete(target)
    }

    /// Get the associated metadata map handler of a tree node.
    ///
    /// # Example
    /// ```rust
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let tree = doc.get_tree("tree");
    /// let root = tree.create(None).unwrap();
    /// let root_meta = tree.get_meta(root).unwrap();
    /// root_meta.insert("color", "red");
    /// ```
    pub fn get_meta(&self, target: TreeID) -> LoroResult<LoroMap> {
        self.handler
            .get_meta(target)
            .map(|h| LoroMap { handler: h })
    }

    /// Return the parent of target node.
    ///
    /// - If the target node does not exist, return `None`.
    /// - If the target node is a root node, return `Some(None)`.
    pub fn parent(&self, target: TreeID) -> Option<TreeParentId> {
        self.handler.get_node_parent(&target)
    }

    /// Return whether target node exists. including deleted node.
    pub fn contains(&self, target: TreeID) -> bool {
        self.handler.contains(target)
    }

    /// Return whether target node is deleted.
    ///
    /// # Errors
    ///
    /// - If the target node does not exist, return `LoroTreeError::TreeNodeNotExist`.
    pub fn is_node_deleted(&self, target: &TreeID) -> LoroResult<bool> {
        self.handler.is_node_deleted(target)
    }

    /// Return all nodes, including deleted nodes
    pub fn nodes(&self) -> Vec<TreeID> {
        self.handler.nodes()
    }

    /// Return all nodes, if `with_deleted` is true, the deleted nodes will be included.
    pub fn get_nodes(&self, with_deleted: bool) -> Vec<TreeNode> {
        let mut ans = self.handler.get_nodes_under(TreeParentId::Root);
        if with_deleted {
            ans.extend(self.handler.get_nodes_under(TreeParentId::Deleted));
        }
        ans.into_iter()
            .map(|x| TreeNode {
                id: x.id,
                parent: x.parent,
                fractional_index: x.fractional_index,
                index: x.index,
            })
            .collect()
    }

    /// Return all children of the target node.
    ///
    /// If the parent node does not exist, return `None`.
    pub fn children<T: Into<TreeParentId>>(&self, parent: T) -> Option<Vec<TreeID>> {
        self.handler.children(&parent.into())
    }

    /// Return the number of children of the target node.
    pub fn children_num<T: Into<TreeParentId>>(&self, parent: T) -> Option<usize> {
        let parent: TreeParentId = parent.into();
        self.handler.children_num(&parent)
    }

    /// Return the fractional index of the target node with hex format.
    pub fn fractional_index(&self, target: TreeID) -> Option<String> {
        self.handler
            .get_position_by_tree_id(&target)
            .map(|x| x.to_string())
    }

    /// Return the hierarchy array of the forest.
    ///
    /// Note: the metadata will be not resolved. So if you don't only care about hierarchy
    /// but also the metadata, you should use [TreeHandler::get_value_with_meta()].
    pub fn get_value(&self) -> LoroValue {
        self.handler.get_value()
    }

    /// Return the hierarchy array of the forest, each node is with metadata.
    pub fn get_value_with_meta(&self) -> LoroValue {
        self.handler.get_deep_value()
    }

    // This method is used for testing only.
    #[doc(hidden)]
    #[allow(non_snake_case)]
    pub fn __internal__next_tree_id(&self) -> TreeID {
        self.handler.__internal__next_tree_id()
    }

    /// Whether the fractional index is enabled.
    pub fn is_fractional_index_enabled(&self) -> bool {
        self.handler.is_fractional_index_enabled()
    }

    /// Enable fractional index for Tree Position.
    ///
    /// The jitter is used to avoid conflicts when multiple users are creating the node at the same position.
    /// value 0 is default, which means no jitter, any value larger than 0 will enable jitter.
    ///
    /// Generally speaking, jitter will affect the growth rate of document size.
    /// [Read more about it](https://www.loro.dev/blog/movable-tree#implementation-and-encoding-size)
    #[inline]
    pub fn enable_fractional_index(&self, jitter: u8) {
        self.handler.enable_fractional_index(jitter);
    }

    /// Disable the fractional index generation when you don't need the Tree's siblings to be sorted.
    /// The fractional index will always be set to the same default value 0.
    ///
    /// After calling this, you cannot use `tree.moveTo()`, `tree.moveBefore()`, `tree.moveAfter()`,
    /// and `tree.createAt()`.
    #[inline]
    pub fn disable_fractional_index(&self) {
        self.handler.disable_fractional_index();
    }

    /// Whether the tree is empty.
    ///
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.handler.is_empty()
    }

    /// Get the last move id of the target node.
    pub fn get_last_move_id(&self, target: &TreeID) -> Option<ID> {
        self.handler.get_last_move_id(target)
    }
}

impl Default for LoroTree {
    fn default() -> Self {
        Self::new()
    }
}

/// [LoroMovableList container](https://loro.dev/docs/tutorial/list)
///
/// It is used to model movable ordered lists.
///
/// Using a combination of insert and delete operations, one can simulate set and move
/// operations on a List. However, this approach fails in concurrent editing scenarios.
/// For example, if the same element is set or moved concurrently, the simulation would
/// result in the deletion of the original element and the insertion of two new elements,
/// which does not meet expectations.
#[derive(Clone, Debug)]
pub struct LoroMovableList {
    handler: InnerMovableListHandler,
}

impl SealedTrait for LoroMovableList {}
impl ContainerTrait for LoroMovableList {
    type Handler = InnerMovableListHandler;

    fn id(&self) -> ContainerID {
        self.handler.id()
    }

    fn to_container(&self) -> Container {
        Container::MovableList(self.clone())
    }

    fn to_handler(&self) -> Self::Handler {
        self.handler.clone()
    }

    fn from_handler(handler: Self::Handler) -> Self {
        Self { handler }
    }

    fn try_from_container(container: Container) -> Option<Self>
    where
        Self: Sized,
    {
        match container {
            Container::MovableList(x) => Some(x),
            _ => None,
        }
    }

    fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    fn get_attached(&self) -> Option<Self>
    where
        Self: Sized,
    {
        self.handler.get_attached().map(Self::from_handler)
    }

    fn is_deleted(&self) -> bool {
        self.handler.is_deleted()
    }

    fn doc(&self) -> Option<LoroDoc> {
        self.handler.doc().map(|doc| {
            doc.start_auto_commit();
            LoroDoc::_new(doc)
        })
    }
}

impl LoroMovableList {
    /// Create a new container that is detached from the document.
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    pub fn new() -> LoroMovableList {
        Self {
            handler: InnerMovableListHandler::new_detached(),
        }
    }

    /// Whether the container is attached to a document
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    pub fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    /// Insert a value at the given position.
    pub fn insert(&self, pos: usize, v: impl Into<LoroValue>) -> LoroResult<()> {
        self.handler.insert(pos, v)
    }

    /// Delete the value at the given position.
    pub fn delete(&self, pos: usize, len: usize) -> LoroResult<()> {
        self.handler.delete(pos, len)
    }

    /// Get the value at the given position.
    pub fn get(&self, index: usize) -> Option<ValueOrContainer> {
        self.handler.get_(index).map(ValueOrContainer::from)
    }

    /// Get the length of the list.
    pub fn len(&self) -> usize {
        self.handler.len()
    }

    /// Whether the list is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Get the shallow value of the list.
    ///
    /// It will not convert the state of sub-containers, but represent them as [LoroValue::Container].
    pub fn get_value(&self) -> LoroValue {
        self.handler.get_value()
    }

    /// Get the deep value of the list.
    ///
    /// It will convert the state of sub-containers into a nested JSON value.
    pub fn get_deep_value(&self) -> LoroValue {
        self.handler.get_deep_value()
    }

    /// Pop the last element of the list.
    pub fn pop(&self) -> LoroResult<Option<ValueOrContainer>> {
        let ans = self.handler.pop_()?.map(ValueOrContainer::from);
        Ok(ans)
    }

    /// Push a value to the end of the list.
    pub fn push(&self, v: impl Into<LoroValue>) -> LoroResult<()> {
        self.handler.push(v.into())
    }

    /// Push a container to the end of the list.
    pub fn push_container<C: ContainerTrait>(&self, child: C) -> LoroResult<C> {
        let pos = self.handler.len();
        Ok(C::from_handler(
            self.handler.insert_container(pos, child.to_handler())?,
        ))
    }

    /// Set the value at the given position.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, ToJson};
    /// use serde_json::json;
    /// let doc = LoroDoc::new();
    /// let ml = doc.get_movable_list("ml");
    /// ml.insert(0, "a").unwrap();
    /// ml.set(0, "b").unwrap();
    /// assert_eq!(ml.get_deep_value().to_json_value(), json!(["b"]));
    /// ```
    pub fn set(&self, pos: usize, value: impl Into<LoroValue>) -> LoroResult<()> {
        self.handler.set(pos, value.into())
    }

    /// Move the value at the given position to the given position.
    ///
    /// # Example
    /// ```
    /// use loro::{LoroDoc, ToJson};
    /// use serde_json::json;
    /// let doc = LoroDoc::new();
    /// let ml = doc.get_movable_list("ml");
    /// ml.insert(0, "a").unwrap();
    /// ml.insert(1, "b").unwrap();
    /// ml.insert(2, "c").unwrap();
    /// ml.mov(0, 2).unwrap();
    /// assert_eq!(ml.get_deep_value().to_json_value(), json!(["b","c","a"]));
    /// ```
    pub fn mov(&self, from: usize, to: usize) -> LoroResult<()> {
        self.handler.mov(from, to)
    }

    /// Insert a container at the given position.
    pub fn insert_container<C: ContainerTrait>(&self, pos: usize, child: C) -> LoroResult<C> {
        Ok(C::from_handler(
            self.handler.insert_container(pos, child.to_handler())?,
        ))
    }

    /// Set the container at the given position.
    pub fn set_container<C: ContainerTrait>(&self, pos: usize, child: C) -> LoroResult<C> {
        Ok(C::from_handler(
            self.handler.set_container(pos, child.to_handler())?,
        ))
    }

    /// Log the internal state of the list.
    pub fn log_internal_state(&self) {
        info!(
            "movable_list internal state: {}",
            self.handler.log_internal_state()
        )
    }

    /// Get the cursor at the given position.
    ///
    /// Using "index" to denote cursor positions can be unstable, as positions may
    /// shift with document edits. To reliably represent a position or range within
    /// a document, it is more effective to leverage the unique ID of each item/character
    /// in a List CRDT or Text CRDT.
    ///
    /// Loro optimizes State metadata by not storing the IDs of deleted elements. This
    /// approach complicates tracking cursors since they rely on these IDs. The solution
    /// recalculates position by replaying relevant history to update stable positions
    /// accurately. To minimize the performance impact of history replay, the system
    /// updates cursor info to reference only the IDs of currently present elements,
    /// thereby reducing the need for replay.
    ///
    /// # Example
    ///
    /// ```
    /// use loro::LoroDoc;
    /// use loro_internal::cursor::Side;
    ///
    /// let doc = LoroDoc::new();
    /// let list = doc.get_movable_list("list");
    /// list.insert(0, 0).unwrap();
    /// let cursor = list.get_cursor(0, Side::Middle).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 0);
    /// list.insert(0, 0).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 1);
    /// list.insert(0, 0).unwrap();
    /// list.insert(0, 0).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 3);
    /// list.insert(4, 0).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 3);
    /// ```
    pub fn get_cursor(&self, pos: usize, side: Side) -> Option<Cursor> {
        self.handler.get_cursor(pos, side)
    }

    /// Get the elements of the list as a vector of LoroValues.
    ///
    /// This method returns a vector containing all the elements in the list as LoroValues.
    /// It provides a convenient way to access the entire contents of the LoroMovableList
    /// as a standard Rust vector.
    ///
    /// # Returns
    ///
    /// A `Vec<LoroValue>` containing all elements of the list.
    ///
    /// # Example
    ///
    /// ```
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let list = doc.get_movable_list("mylist");
    /// list.insert(0, 1).unwrap();
    /// list.insert(1, "hello").unwrap();
    /// list.insert(2, true).unwrap();
    ///
    /// let vec = list.to_vec();
    /// assert_eq!(vec.len(), 3);
    /// assert_eq!(vec[0], 1.into());
    /// assert_eq!(vec[1], "hello".into());
    /// assert_eq!(vec[2], true.into());
    /// ```
    pub fn to_vec(&self) -> Vec<LoroValue> {
        self.get_value().into_list().unwrap().unwrap()
    }

    /// Delete all elements in the list.
    pub fn clear(&self) -> LoroResult<()> {
        self.handler.clear()
    }

    /// Iterate over the elements of the list.
    pub fn for_each<I>(&self, mut f: I)
    where
        I: FnMut(ValueOrContainer),
    {
        self.handler.for_each(&mut |v| {
            f(ValueOrContainer::from(v));
        })
    }

    /// Get the creator of the list item at the given position.
    pub fn get_creator_at(&self, pos: usize) -> Option<PeerID> {
        self.handler.get_creator_at(pos)
    }

    /// Get the last mover of the list item at the given position.
    pub fn get_last_mover_at(&self, pos: usize) -> Option<PeerID> {
        self.handler.get_last_mover_at(pos)
    }

    /// Get the last editor of the list item at the given position.
    pub fn get_last_editor_at(&self, pos: usize) -> Option<PeerID> {
        self.handler.get_last_editor_at(pos)
    }

    /// Id of the element currently visible at `index`.
    ///
    /// The id is the [`IdLp`] of the op that inserted the element
    /// (`L{lamport}@{peer}`). [`mov`](Self::mov) and [`set`](Self::set) do not
    /// change it, so the same element keeps one id after it moves and after
    /// concurrent moves converge.
    ///
    /// This is not the slot id a cursor anchors. [`get_cursor`](Self::get_cursor)
    /// anchors the list item at a position (`{ peer, counter }`).
    /// [`LoroList::get_id_at`] returns that same kind of slot id for a list.
    /// A move allocates a new list item and leaves this element id in place.
    ///
    /// The result is taken from the document state at its current version:
    ///
    /// - After [`LoroDoc::checkout`], or while the document is
    ///   [detached](LoroDoc::detach), the ids are the elements visible at
    ///   that version. Imports into a detached document stay in the oplog
    ///   until the state is attached again.
    /// - A document loaded from [`ExportMode::state_only`] or a shallow
    ///   snapshot returns the ids stored for the elements visible in that
    ///   state, including when the insert op is no longer in the oplog.
    /// - A container created with [`new`](Self::new) and not inserted into a
    ///   document has no ops, so every index returns `None`.
    ///
    /// An index past the last visible element returns `None`. This method does
    /// not panic.
    ///
    /// # Example
    ///
    /// ```
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let list = doc.get_movable_list("ml");
    /// list.push("a").unwrap();
    /// list.push("b").unwrap();
    /// let id = list.get_elem_id_at(0).unwrap();
    /// list.mov(0, 1).unwrap();
    /// assert_eq!(list.get_elem_id_at(1), Some(id));
    /// assert_eq!(list.get_index_of_elem_id(id), Some(1));
    /// assert_eq!(list.get_elem_ids()[1], id);
    /// assert_eq!(list.get_elem_id_at(2), None);
    /// ```
    pub fn get_elem_id_at(&self, index: usize) -> Option<IdLp> {
        self.handler.get_elem_id_at(index)
    }

    /// User index of the visible element `id`, if the current state contains it.
    ///
    /// See [`get_elem_id_at`](Self::get_elem_id_at) for which version's elements
    /// are visible. An unknown id, the id of an element that is deleted at this
    /// version, and an id with `lamport == u32::MAX` return `None`. This
    /// method does not panic. `id` is an element id, not the slot id from
    /// [`get_cursor`](Self::get_cursor) or [`LoroList::get_id_at`].
    pub fn get_index_of_elem_id(&self, id: IdLp) -> Option<usize> {
        self.handler.get_index_of_elem_id(id)
    }

    /// Element ids of the values visible in the current state, in user order.
    ///
    /// `get_elem_ids()[i]` is `get_elem_id_at(i)` for every in-range `i`. See
    /// [`get_elem_id_at`](Self::get_elem_id_at) for checkout, detached documents,
    /// state-only snapshots, and shallow documents. A detached container
    /// returns an empty vector. This method does not panic. These are element
    /// ids, not the slot ids [`get_cursor`](Self::get_cursor) anchors or
    /// [`LoroList::get_id_at`] returns.
    pub fn get_elem_ids(&self) -> Vec<IdLp> {
        self.handler.get_elem_ids()
    }
}

impl Default for LoroMovableList {
    fn default() -> Self {
        Self::new()
    }
}

/// Unknown container.
#[derive(Clone, Debug)]
pub struct LoroUnknown {
    handler: InnerUnknownHandler,
}

impl SealedTrait for LoroUnknown {}
impl ContainerTrait for LoroUnknown {
    type Handler = InnerUnknownHandler;

    fn id(&self) -> ContainerID {
        self.handler.id()
    }

    fn to_container(&self) -> Container {
        Container::Unknown(self.clone())
    }

    fn to_handler(&self) -> Self::Handler {
        self.handler.clone()
    }

    fn from_handler(handler: Self::Handler) -> Self {
        Self { handler }
    }

    fn try_from_container(container: Container) -> Option<Self>
    where
        Self: Sized,
    {
        match container {
            Container::Unknown(x) => Some(x),
            _ => None,
        }
    }

    fn is_attached(&self) -> bool {
        self.handler.is_attached()
    }

    fn get_attached(&self) -> Option<Self>
    where
        Self: Sized,
    {
        self.handler.get_attached().map(Self::from_handler)
    }

    fn is_deleted(&self) -> bool {
        self.handler.is_deleted()
    }

    fn doc(&self) -> Option<LoroDoc> {
        self.handler.doc().map(|doc| {
            doc.start_auto_commit();
            LoroDoc::_new(doc)
        })
    }
}

use enum_as_inner::EnumAsInner;
#[cfg(feature = "jsonpath")]
use loro_internal::jsonpath::jsonpath_impl::JsonPathError;

/// All the CRDT containers supported by Loro.
#[derive(Clone, Debug, EnumAsInner)]
pub enum Container {
    /// [LoroList container](https://loro.dev/docs/tutorial/list)
    List(LoroList),
    /// [LoroMap container](https://loro.dev/docs/tutorial/map)
    Map(LoroMap),
    /// [LoroText container](https://loro.dev/docs/tutorial/text)
    Text(LoroText),
    /// [LoroTree container]
    Tree(LoroTree),
    /// [LoroMovableList container](https://loro.dev/docs/tutorial/list)
    MovableList(LoroMovableList),
    #[cfg(feature = "counter")]
    /// [LoroCounter container]
    Counter(counter::LoroCounter),
    /// Unknown container
    Unknown(LoroUnknown),
}

impl SealedTrait for Container {}
impl ContainerTrait for Container {
    type Handler = loro_internal::handler::Handler;

    fn id(&self) -> ContainerID {
        match self {
            Container::List(x) => x.id(),
            Container::Map(x) => x.id(),
            Container::Text(x) => x.id(),
            Container::Tree(x) => x.id(),
            Container::MovableList(x) => x.id(),
            #[cfg(feature = "counter")]
            Container::Counter(x) => x.id(),
            Container::Unknown(x) => x.id(),
        }
    }

    fn to_container(&self) -> Container {
        self.clone()
    }

    fn to_handler(&self) -> Self::Handler {
        match self {
            Container::List(x) => Self::Handler::List(x.to_handler()),
            Container::Map(x) => Self::Handler::Map(x.to_handler()),
            Container::Text(x) => Self::Handler::Text(x.to_handler()),
            Container::Tree(x) => Self::Handler::Tree(x.to_handler()),
            Container::MovableList(x) => Self::Handler::MovableList(x.to_handler()),
            #[cfg(feature = "counter")]
            Container::Counter(x) => Self::Handler::Counter(x.to_handler()),
            Container::Unknown(x) => Self::Handler::Unknown(x.to_handler()),
        }
    }

    fn from_handler(handler: Self::Handler) -> Self {
        match handler {
            InnerHandler::Text(x) => Container::Text(LoroText { handler: x }),
            InnerHandler::Map(x) => Container::Map(LoroMap { handler: x }),
            InnerHandler::List(x) => Container::List(LoroList { handler: x }),
            InnerHandler::MovableList(x) => Container::MovableList(LoroMovableList { handler: x }),
            InnerHandler::Tree(x) => Container::Tree(LoroTree { handler: x }),
            #[cfg(feature = "counter")]
            InnerHandler::Counter(x) => Container::Counter(counter::LoroCounter { handler: x }),
            InnerHandler::Unknown(x) => Container::Unknown(LoroUnknown { handler: x }),
        }
    }

    fn is_attached(&self) -> bool {
        match self {
            Container::List(x) => x.is_attached(),
            Container::Map(x) => x.is_attached(),
            Container::Text(x) => x.is_attached(),
            Container::Tree(x) => x.is_attached(),
            Container::MovableList(x) => x.is_attached(),
            #[cfg(feature = "counter")]
            Container::Counter(x) => x.is_attached(),
            Container::Unknown(x) => x.is_attached(),
        }
    }

    fn get_attached(&self) -> Option<Self> {
        match self {
            Container::List(x) => x.get_attached().map(Container::List),
            Container::MovableList(x) => x.get_attached().map(Container::MovableList),
            Container::Map(x) => x.get_attached().map(Container::Map),
            Container::Text(x) => x.get_attached().map(Container::Text),
            Container::Tree(x) => x.get_attached().map(Container::Tree),
            #[cfg(feature = "counter")]
            Container::Counter(x) => x.get_attached().map(Container::Counter),
            Container::Unknown(x) => x.get_attached().map(Container::Unknown),
        }
    }

    fn try_from_container(container: Container) -> Option<Self>
    where
        Self: Sized,
    {
        Some(container)
    }

    fn is_deleted(&self) -> bool {
        match self {
            Container::List(x) => x.is_deleted(),
            Container::Map(x) => x.is_deleted(),
            Container::Text(x) => x.is_deleted(),
            Container::Tree(x) => x.is_deleted(),
            Container::MovableList(x) => x.is_deleted(),
            #[cfg(feature = "counter")]
            Container::Counter(x) => x.is_deleted(),
            Container::Unknown(x) => x.is_deleted(),
        }
    }
    fn doc(&self) -> Option<LoroDoc> {
        match self {
            Container::List(x) => x.doc(),
            Container::Map(x) => x.doc(),
            Container::Text(x) => x.doc(),
            Container::Tree(x) => x.doc(),
            Container::MovableList(x) => x.doc(),
            #[cfg(feature = "counter")]
            Container::Counter(x) => x.doc(),
            Container::Unknown(x) => x.doc(),
        }
    }
}

impl Container {
    /// Create a detached container of the given type.
    ///
    /// A detached container is a container that is not attached to a document.
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    pub fn new(kind: ContainerType) -> Self {
        match kind {
            ContainerType::List => Container::List(LoroList::new()),
            ContainerType::MovableList => Container::MovableList(LoroMovableList::new()),
            ContainerType::Map => Container::Map(LoroMap::new()),
            ContainerType::Text => Container::Text(LoroText::new()),
            ContainerType::Tree => Container::Tree(LoroTree::new()),
            #[cfg(feature = "counter")]
            ContainerType::Counter => Container::Counter(counter::LoroCounter::new()),
            ContainerType::Unknown(_) => {
                panic!("Cannot create a detached container of type Unknown");
            }
        }
    }

    /// Get the type of the container.
    pub fn get_type(&self) -> ContainerType {
        match self {
            Container::List(_) => ContainerType::List,
            Container::MovableList(_) => ContainerType::MovableList,
            Container::Map(_) => ContainerType::Map,
            Container::Text(_) => ContainerType::Text,
            Container::Tree(_) => ContainerType::Tree,
            #[cfg(feature = "counter")]
            Container::Counter(_) => ContainerType::Counter,
            Container::Unknown(x) => x.handler.id().container_type(),
        }
    }
}

impl From<InnerHandler> for Container {
    fn from(value: InnerHandler) -> Self {
        match value {
            InnerHandler::Text(x) => Container::Text(LoroText { handler: x }),
            InnerHandler::Map(x) => Container::Map(LoroMap { handler: x }),
            InnerHandler::List(x) => Container::List(LoroList { handler: x }),
            InnerHandler::Tree(x) => Container::Tree(LoroTree { handler: x }),
            InnerHandler::MovableList(x) => Container::MovableList(LoroMovableList { handler: x }),
            #[cfg(feature = "counter")]
            InnerHandler::Counter(x) => Container::Counter(counter::LoroCounter { handler: x }),
            InnerHandler::Unknown(x) => Container::Unknown(LoroUnknown { handler: x }),
        }
    }
}

/// It's a type that can be either a value or a container.
#[derive(Debug, Clone, EnumAsInner)]
pub enum ValueOrContainer {
    /// A value.
    Value(LoroValue),
    /// A container.
    Container(Container),
}

impl ValueOrContainer {
    /// Get the deep value of the value or container.
    pub fn get_deep_value(&self) -> LoroValue {
        match self {
            ValueOrContainer::Value(v) => v.clone(),
            ValueOrContainer::Container(c) => match c {
                Container::List(c) => c.get_deep_value(),
                Container::Map(c) => c.get_deep_value(),
                Container::Text(c) => c.to_string().into(),
                Container::Tree(c) => c.get_value(),
                Container::MovableList(c) => c.get_deep_value(),
                #[cfg(feature = "counter")]
                Container::Counter(c) => c.get_value().into(),
                Container::Unknown(_) => LoroValue::Null,
            },
        }
    }

    pub(crate) fn into_value_or_handler(self) -> ValueOrHandler {
        match self {
            ValueOrContainer::Value(v) => ValueOrHandler::Value(v),
            ValueOrContainer::Container(c) => ValueOrHandler::Handler(c.to_handler()),
        }
    }
}

/// UndoManager can be used to undo and redo the changes made to the document with a certain peer.
///
/// Notes & pitfalls:
/// - Local-only: undo/redo affects only local operations from the bound peer; it does not revert
///   remote operations. Restoring a deleted child can change which content is visible (see below).
///   For global rollback, use time travel (`checkout`/`revert_to`).
/// - Peer identity: keep the `peer_id` stable while an `UndoManager` is in use. Changing peer IDs
///   can disrupt undo grouping/semantics.
/// - Grouping: you may want to tune the merge interval and exclude origins to group related edits.
///
/// # Undoing deletion of a map child
///
/// For a regular child created with [`LoroMap::insert_container`], undo reconstructs
/// the deleted content in a **new container with a new ID**. Handles and IDs obtained
/// before deletion still refer to the original child. Concurrent remote edits to that
/// original child are not redirected to the reconstructed child, whether imported
/// before or after undo. For example, if the deleted child held `{"base": 1}` and a
/// remote peer adds `"remote": 2` to its original ID, the restored visible child holds
/// only `{"base": 1}`. The remote operation still belongs to the original container.
/// The undo manager's ID remapping is used for undo/redo, not for incoming CRDT operations.
///
/// For a mergeable child created with [`LoroMap::ensure_mergeable_map`] or another
/// `ensure_mergeable_*` method, undoing the key's deletion restores the marker for the
/// **same parent/key/type identity**. Retained state, including concurrent edits to
/// that child, becomes visible again in either import order. This requires the parent
/// map to keep its ID: reconstructing a regular ancestor also changes the IDs of its
/// mergeable descendants.
///
/// Use mergeable children when the same map slot represents the same logical entity.
/// Reusing that parent/key/type resurfaces retained state; it does not create an empty
/// replacement. For distinct entity lifetimes, use distinct entity keys. If deletion
/// must be undoable without changing identity, keep the entity's container attached
/// and undo a visibility or `deleted` field instead of removing the container's map key.
#[derive(Debug)]
#[repr(transparent)]
pub struct UndoManager(InnerUndoManager);

impl UndoManager {
    /// Create a new UndoManager.
    pub fn new(doc: &LoroDoc) -> Self {
        let inner = InnerUndoManager::new(&doc.doc);
        inner.set_max_undo_steps(100);
        Self(inner)
    }

    /// Undo the last change made by the peer.
    ///
    /// Undo reverts this peer's own changes that are still in effect. Where a
    /// collaborator's change now decides a map key, a movable-list element's
    /// value or position, a text style or a tree node's position (or deleted
    /// that element or node), undo leaves that part as it is. Where this
    /// peer's change had won over a collaborator's concurrent one, undoing it
    /// shows the collaborator's value; a tree node is the exception and goes
    /// back to where it was before this peer's move.
    ///
    /// Each call performs one step that still has an effect: a step that
    /// lost all effect to remote changes (collaborators deleted all the text
    /// it inserted, another peer's write won every key it set, the node or
    /// element it moved was deleted or moved again by another peer) is
    /// removed from the stack when those changes arrive, not by a call to
    /// `undo`. [`Self::can_undo`] reflects that, within the limits listed
    /// there; whatever an import left unchecked is checked by this call
    /// before it picks its step.
    ///
    /// Consumes at most one history item, as defined by grouping and the merge
    /// interval. Returns whether local operations were generated. `Ok(false)`
    /// means the stack was empty, or the item is one Loro could not check in
    /// advance (text style marks, some mixed or very large steps; or what it
    /// would restore is already there): it is consumed without undoing
    /// earlier items. Use [`Self::can_undo`] to check whether history remains.
    ///
    /// An application error rolls back the inverse and preserves the item for
    /// retry, without emitting events or changing either stack. Pending user
    /// edits are checkpointed before the attempt.
    ///
    /// Returns `Err(LoroError::ArgErr)` without changing the doc if the step
    /// would have to recreate a container of a type unknown to this version
    /// (written by a newer Loro). That step is dropped and its edits stay; the
    /// next call undoes the step before it, rebased over the dropped step's
    /// edits like over a remote peer's.
    pub fn undo(&mut self) -> LoroResult<bool> {
        self.0.undo()
    }

    /// Redo the last change made by the peer.
    ///
    /// Redo puts back the changes its undo removed, under the same rule as
    /// [`Self::undo`]: what a collaborator changed after the undo is left as
    /// it is.
    ///
    /// Like [`Self::undo`], each call performs one step that still has an
    /// effect: a redo step that remote changes left with nothing to put back
    /// is removed from the stack when they arrive.
    ///
    /// Consumes at most one history item, including a no-op. Returns whether
    /// local operations were generated; `Ok(false)` does not imply the redo
    /// stack is empty. See [`Self::can_redo`].
    ///
    /// Application errors roll back and preserve the item for retry, as in
    /// [`Self::undo`].
    ///
    /// Fails like [`UndoManager::undo`] on steps that would recreate a
    /// container of an unknown type.
    pub fn redo(&mut self) -> LoroResult<bool> {
        self.0.redo()
    }

    /// Record a new checkpoint.
    pub fn record_new_checkpoint(&mut self) -> LoroResult<()> {
        self.0.record_new_checkpoint()
    }

    /// Whether the undo manager can undo.
    ///
    /// The step on top of the undo stack is one whose undo changes the
    /// document: a step that remote changes left with no effect is removed
    /// when the changes are imported, so this can turn `false` without a
    /// call to [`Self::undo`].
    ///
    /// This is exact once the top step has been checked. A step with no
    /// effect can still be on top, so this is `true` although only such steps
    /// are left, when:
    ///
    /// - one import left more steps with no effect than it may check: at
    ///   most 16 steps and 64 KiB of recorded steps per import, for all undo
    ///   managers of the document together. The following imports that
    ///   change something visible each check as many again (an import that
    ///   changes nothing visible does not), and the next
    ///   `undo`/`redo`/[`Self::resume`] finishes for its manager;
    /// - other peers changed an element of the top step's movable list more
    ///   than 64 times without leaving the step dead, or the step touched
    ///   more than 32 containers: Loro stops re-checking it on import;
    /// - the document is detached (checked out, or in detached editing):
    ///   nothing is removed until it is attached again, also not by local
    ///   edits the manager does not record;
    /// - the step is one Loro cannot check in advance (see [`Self::undo`]).
    ///
    /// In the first two cases the next [`Self::undo`] checks first and performs
    /// the first step that has an effect; if none is left it returns
    /// `Ok(false)` and this turns `false`. While the document is detached, and
    /// for a step that cannot be checked, it consumes the step and returns
    /// `Ok(false)`, as before.
    ///
    /// A step inside a container that is only hidden is kept, because the
    /// container can come back with the same id: below a deleted tree node
    /// or movable-list element (a concurrent move revives it), or below a
    /// mergeable map whose key was deleted (ensuring it again restores it).
    /// Undoing such a step while the container is away returns `Ok(false)`.
    pub fn can_undo(&self) -> bool {
        self.0.can_undo()
    }

    /// Whether the undo manager can redo. Like [`Self::can_undo`], for the
    /// redo stack.
    pub fn can_redo(&self) -> bool {
        self.0.can_redo()
    }

    /// How many steps are on the undo stack. A step with no effect that
    /// lies under one that has an effect is counted until it reaches the top,
    /// where it is removed.
    pub fn undo_count(&self) -> usize {
        self.0.undo_count()
    }

    /// How many steps are on the redo stack. See [`Self::undo_count`].
    pub fn redo_count(&self) -> usize {
        self.0.redo_count()
    }

    /// If a local event's origin matches the given prefix, it will not be recorded in the
    /// undo stack.
    pub fn add_exclude_origin_prefix(&mut self, prefix: &str) {
        self.0.add_exclude_origin_prefix(prefix)
    }

    /// Set the maximum number of undo steps. The default value is 100.
    pub fn set_max_undo_steps(&mut self, size: usize) {
        self.0.set_max_undo_steps(size)
    }

    /// Set the maximum retained bytes across the undo/redo stacks.
    pub fn set_max_undo_bytes(&mut self, max_bytes: usize) {
        self.0.set_max_undo_bytes(max_bytes)
    }

    /// Get the maximum retained bytes configured on this undo manager.
    pub fn max_undo_bytes(&self) -> usize {
        self.0.max_undo_bytes()
    }

    /// Get the current estimated RAM usage in bytes of the undo/redo stacks.
    pub fn used_bytes(&self) -> usize {
        self.0.used_bytes()
    }

    /// Set the merge interval in ms. The default value is 0, which means no merge.
    pub fn set_merge_interval(&mut self, interval: i64) {
        self.0.set_merge_interval(interval)
    }

    /// Set the listener for push events.
    /// The listener will be called when a new undo/redo item is pushed into the stack.
    pub fn set_on_push(&mut self, on_push: Option<OnPush>) {
        if let Some(on_push) = on_push {
            self.0.set_on_push(Some(Box::new(move |u, c, e| {
                on_push(u, c, e.map(|x| x.into()))
            })));
        } else {
            self.0.set_on_push(None);
        }
    }

    /// Set the listener for pop events.
    /// The listener will be called when an undo/redo item is popped from the stack.
    ///
    /// It is not called for an item that leaves the stack without an
    /// undo/redo call: one evicted by the stack limits, or one removed
    /// because remote changes left it with no effect (see [`Self::undo`]).
    pub fn set_on_pop(&mut self, on_pop: Option<OnPop>) {
        self.0.set_on_pop(on_pop);
    }

    /// Clear the undo stack and the redo stack
    pub fn clear(&self) {
        self.0.clear();
    }

    /// Will start a new group of changes, all subsequent changes will be merged
    /// into a new item on the undo stack. If we receive remote changes, we determine
    /// wether or not they are conflicting. If the remote changes are conflicting
    /// we split the undo item and close the group. If there are no conflict
    /// in changed container ids we continue the group merge.
    pub fn group_start(&mut self) -> LoroResult<()> {
        self.0.group_start()
    }

    /// Ends the current group, calling UndoManager::undo() after this will
    /// undo all changes that occurred during the group.
    pub fn group_end(&mut self) {
        self.0.group_end();
    }

    /// Get the peer id of the undo manager.
    pub fn peer(&self) -> PeerID {
        self.0.peer()
    }

    /// Get the metadata of the top undo stack item, if any.
    pub fn top_undo_meta(&self) -> Option<UndoItemMeta> {
        self.0.top_undo_meta()
    }

    /// Get the metadata of the top redo stack item, if any.
    pub fn top_redo_meta(&self) -> Option<UndoItemMeta> {
        self.0.top_redo_meta()
    }

    /// Get the value associated with the top undo stack item, if any.
    pub fn top_undo_value(&self) -> Option<LoroValue> {
        self.0.top_undo_value()
    }

    /// Get the value associated with the top redo stack item, if any.
    pub fn top_redo_value(&self) -> Option<LoroValue> {
        self.0.top_redo_value()
    }

    /// Pause the UndoManager so that local edits and checkout events are ignored.
    ///
    /// While paused, local edits are not recorded as undo steps and checkout
    /// events do not clear the stacks. Import events (remote changes) are still
    /// processed so that the stacks remain correctly transformed against
    /// concurrent edits.
    ///
    /// Use this before temporary checkouts (e.g. read-only history preview) that
    /// should not disturb undo/redo history. Close any open group (via
    /// [`Self::group_end`]) before pausing.
    ///
    /// Call [`Self::resume`] after returning the document to its original state.
    pub fn pause(&self) {
        self.0.pause();
    }

    /// Resume the UndoManager after a [`Self::pause`].
    pub fn resume(&self) {
        self.0.resume();
    }

    /// Returns whether the UndoManager is currently paused.
    pub fn is_paused(&self) -> bool {
        self.0.is_paused()
    }
}
/// When a undo/redo item is pushed, the undo manager will call the on_push callback to get the meta data of the undo item.
/// The returned cursors will be recorded for a new pushed undo item.
pub type OnPush =
    Box<dyn for<'a> Fn(UndoOrRedo, CounterSpan, Option<DiffEvent>) -> UndoItemMeta + Send + Sync>;
