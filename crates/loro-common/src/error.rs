#[cfg(not(target_arch = "wasm32"))]
use std::backtrace::{Backtrace, BacktraceStatus};
#[cfg(not(all(target_arch = "wasm32", feature = "min")))]
use std::panic::Location;

use serde_columnar::ColumnarError;
use thiserror::Error;

use crate::{ContainerID, InternalString, PeerID, TreeID, ID};

pub type LoroResult<T> = Result<T, LoroError>;

#[cfg_attr(not(all(target_arch = "wasm32", feature = "min")), derive(Debug))]
#[derive(Error, PartialEq)]
pub enum LoroError {
    #[error("Context's client_id({found}) does not match Container's client_id({expected})")]
    UnmatchedContext { expected: PeerID, found: PeerID },
    #[error("Decode error: Version vector error. Please provide correct version.")]
    DecodeVersionVectorError,
    #[error("Decode error: ({0})")]
    DecodeError(Box<str>),
    #[error(
        // This should not happen after v1.0.0
        "Decode error: The data is either corrupted or originates from an older version that is incompatible due to a breaking change."
    )]
    DecodeDataCorruptionError,
    #[error("Decode error: Checksum mismatch. The data is corrupted.")]
    DecodeChecksumMismatchError,
    #[error("Decode error: Encoding version \"{0}\" is incompatible. Loro's encoding is backward compatible but not forward compatible. Please upgrade the version of Loro to support this version of the exported data.")]
    IncompatibleFutureEncodingError(usize),
    #[error("Js error ({0})")]
    JsError(Box<str>),
    #[error("Cannot get lock or the lock is poisoned")]
    LockError,
    #[error("Each AppState can only have one transaction at a time")]
    DuplicatedTransactionError,
    #[error("Cannot find ({0})")]
    NotFoundError(Box<str>),
    #[error("Transaction error ({0})")]
    TransactionError(Box<str>),
    #[error("Index out of bound. The given pos is {pos}, but the length is {len}. {info}")]
    OutOfBound {
        pos: usize,
        len: usize,
        info: Box<str>,
    },
    #[error("Every op id should be unique. ID {id} has been used. You should use a new PeerID to edit the content. ")]
    UsedOpID { id: ID },
    #[error("Concurrent ops with the same peer id is not allowed. PeerID: {peer}, LastCounter: {last_counter}, CurrentCounter: {current}")]
    ConcurrentOpsWithSamePeerID {
        peer: PeerID,
        last_counter: i32,
        current: i32,
    },
    #[error("Movable Tree Error: {0}")]
    TreeError(#[from] LoroTreeError),
    #[error("Invalid argument ({0})")]
    ArgErr(Box<str>),
    #[error("Auto commit has not started. The doc is readonly when detached and detached editing is not enabled.")]
    AutoCommitNotStarted,
    #[error("Style configuration missing for \"({})\". Please provide the style configuration using `configTextStyle` on your Loro doc.", format_style_key(.0))]
    StyleConfigMissing(InternalString),
    #[error("Unknown Error ({0})")]
    Unknown(Box<str>),
    #[error("The given ID ({0}) is not contained by the doc")]
    FrontiersNotFound(ID),
    #[error("Cannot import when the doc is in a transaction")]
    ImportWhenInTxn,
    #[error("The given method ({method}) is not allowed when the container is detached. You should insert the container to the doc first.")]
    MisuseDetachedContainer { method: &'static str },
    #[error("Not implemented: {0}")]
    NotImplemented(&'static str),
    #[error("Reattach a container that is already attached")]
    ReattachAttachedContainer,
    #[error("Edit is not allowed when the doc is in the detached mode.")]
    EditWhenDetached,
    #[error("The given ID ({0}) is not contained by the doc")]
    UndoInvalidIdSpan(ID),
    #[error("PeerID cannot be changed. Expected: {expected}, Actual: {actual}")]
    UndoWithDifferentPeerId { expected: PeerID, actual: PeerID },
    #[error("There is already an active undo group, call `group_end` first")]
    UndoGroupAlreadyStarted,
    #[error("There is no active undo group, call `group_start` first")]
    InvalidJsonSchema,
    #[error("Cannot insert or delete utf-8 in the middle of the codepoint in Unicode")]
    UTF8InUnicodeCodePoint { pos: usize },
    #[error("Cannot insert or delete utf-16 in the middle of the codepoint in Unicode")]
    UTF16InUnicodeCodePoint { pos: usize },
    #[error("The end index cannot be less than the start index")]
    EndIndexLessThanStartIndex { start: usize, end: usize },
    #[error("Invalid root container name! Don't include '/' or '\\0'")]
    InvalidRootContainerName,
    #[error("Import Failed: The dependencies of the importing updates are not included in the shallow history of the doc.")]
    ImportUpdatesThatDependsOnOutdatedVersion,
    #[error(
        "You cannot switch a document to a version before the shallow history's start version."
    )]
    SwitchToVersionBeforeShallowRoot,
    #[error(
        "The container {container} is deleted. You cannot apply the op on a deleted container."
    )]
    ContainerDeleted { container: Box<ContainerID> },
    #[error("You cannot set the `PeerID` with `PeerID::MAX`, which is an internal specific value")]
    InvalidPeerID,
    #[error("The containers {} are not found in the doc", format_containers_list(containers))]
    ContainersNotFound { containers: Box<Vec<ContainerID>> },
    #[error("Import failed: Deprecated encoding mode")]
    ImportUnsupportedEncodingMode,
}

/// The category of memory limit exceeded by an operation when a `MemoryBudget`
/// is configured on a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryLimitKind {
    ImportBlob,
    PendingPool,
    DocBudget,
    GlobalBudget,
}

impl MemoryLimitKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ImportBlob => "import_blob",
            Self::PendingPool => "pending_pool",
            Self::DocBudget => "doc_budget",
            Self::GlobalBudget => "global_budget",
        }
    }

    pub fn js_name(&self) -> &'static str {
        match self {
            Self::ImportBlob => "ImportBlob",
            Self::PendingPool => "PendingPool",
            Self::DocBudget => "DocBudget",
            Self::GlobalBudget => "GlobalBudget",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "import_blob" | "ImportBlob" => Some(Self::ImportBlob),
            "pending_pool" | "PendingPool" => Some(Self::PendingPool),
            "doc_budget" | "DocBudget" => Some(Self::DocBudget),
            "global_budget" | "GlobalBudget" => Some(Self::GlobalBudget),
            _ => None,
        }
    }
}

/// Structured details about a rejected operation due to a configured memory limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLimitExceeded {
    pub kind: MemoryLimitKind,
    pub used_bytes: usize,
    pub limit_bytes: usize,
}

impl LoroError {
    #[cfg_attr(not(all(target_arch = "wasm32", feature = "min")), track_caller)]
    pub fn internal(message: impl Into<String>) -> Self {
        #[cfg(all(target_arch = "wasm32", feature = "min"))]
        {
            Self::Unknown(message.into().into_boxed_str())
        }
        #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
        {
            Self::Unknown(format_internal_error_message(
                message.into(),
                Location::caller(),
            ))
        }
    }

    /// Construct a memory-limit error without adding a breaking enum variant to
    /// `LoroError` (which is not `#[non_exhaustive]`).
    pub fn memory_limit_exceeded(
        kind: MemoryLimitKind,
        used_bytes: usize,
        limit_bytes: usize,
    ) -> Self {
        Self::Unknown(
            format!(
                "MemoryLimitExceeded:kind={},used={},limit={}",
                kind.as_str(),
                used_bytes,
                limit_bytes
            )
            .into_boxed_str(),
        )
    }

    /// Returns `true` if this error represents a memory-budget or import-limit rejection.
    pub fn is_memory_limit_exceeded(&self) -> bool {
        self.memory_limit_info().is_some()
    }

    /// Parses structured memory-limit details when `self` was created via
    /// [`Self::memory_limit_exceeded`].
    pub fn memory_limit_info(&self) -> Option<MemoryLimitExceeded> {
        let Self::Unknown(msg) = self else {
            return None;
        };
        let rest = msg.strip_prefix("MemoryLimitExceeded:")?;
        let mut kind = None;
        let mut used_bytes = None;
        let mut limit_bytes = None;
        for part in rest.split(',') {
            let (k, v) = part.split_once('=')?;
            match k {
                "kind" => kind = MemoryLimitKind::parse(v),
                "used" => used_bytes = v.parse::<usize>().ok(),
                "limit" => limit_bytes = v.parse::<usize>().ok(),
                _ => return None,
            }
        }
        Some(MemoryLimitExceeded {
            kind: kind?,
            used_bytes: used_bytes?,
            limit_bytes: limit_bytes?,
        })
    }
}

#[derive(Error, Debug, PartialEq)]
pub enum LoroTreeError {
    #[error("`Cycle move` occurs when moving tree nodes.")]
    CyclicMoveError,
    #[error("The provided parent id is invalid")]
    InvalidParent,
    #[error("The parent of tree node is not found {0:?}")]
    TreeNodeParentNotFound(TreeID),
    #[error("TreeID {0:?} doesn't exist")]
    TreeNodeNotExist(TreeID),
    #[error("The index({index}) should be <= the length of children ({len})")]
    IndexOutOfBound { len: usize, index: usize },
    #[error("Fractional index is not enabled, you should enable it first by `LoroTree::set_enable_fractional_index`")]
    FractionalIndexNotEnabled,
    #[error("TreeID {0:?} is deleted or does not exist")]
    TreeNodeDeletedOrNotExist(TreeID),
}

fn format_style_key(key: &InternalString) -> String {
    #[cfg(all(target_arch = "wasm32", feature = "min"))]
    {
        key.as_str().to_owned()
    }
    #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
    {
        format!("{key:?}")
    }
}

fn format_containers_list(containers: &[ContainerID]) -> String {
    #[cfg(all(target_arch = "wasm32", feature = "min"))]
    {
        let mut out = String::from("[");
        for (i, c) in containers.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&c.to_string());
        }
        out.push(']');
        out
    }
    #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
    {
        format!("{containers:?}")
    }
}

#[cfg(all(target_arch = "wasm32", feature = "min"))]
impl std::fmt::Debug for LoroError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("")
    }
}

#[non_exhaustive]
#[cfg_attr(not(all(target_arch = "wasm32", feature = "min")), derive(Debug))]
#[derive(Error, PartialEq)]
pub enum LoroEncodeError {
    #[error("The frontiers are not found in this doc: {0}")]
    FrontiersNotFound(String),
    #[error("Shallow snapshot incompatible with old snapshot format. Use new snapshot format or avoid shallow snapshots for storage.")]
    ShallowSnapshotIncompatibleWithOldFormat,
    #[error("Cannot export shallow snapshot with unknown container type. Please upgrade the Loro version.")]
    UnknownContainer,
    #[error("Decode error: ({0})")]
    DecodeError(Box<str>),
    #[error("Export failed: {0}")]
    InternalError(Box<str>),
}

#[cfg(all(target_arch = "wasm32", feature = "min"))]
impl std::fmt::Debug for LoroEncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("")
    }
}

impl LoroEncodeError {
    #[cfg_attr(not(all(target_arch = "wasm32", feature = "min")), track_caller)]
    pub fn internal(message: impl Into<String>) -> Self {
        #[cfg(all(target_arch = "wasm32", feature = "min"))]
        {
            Self::InternalError(message.into().into_boxed_str())
        }
        #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
        {
            Self::InternalError(format_internal_error_message(
                message.into(),
                Location::caller(),
            ))
        }
    }
}

#[cfg(feature = "wasm")]
pub mod wasm {
    use wasm_bindgen::JsValue;

    use crate::{LoroEncodeError, LoroError};

    impl From<LoroError> for JsValue {
        fn from(value: LoroError) -> Self {
            if let Some(info) = value.memory_limit_info() {
                let err = js_sys::Error::new(&value.to_string());
                err.set_name("MemoryLimitExceededError");
                let err_val: JsValue = err.into();
                let _ = js_sys::Reflect::set(
                    &err_val,
                    &JsValue::from_str("code"),
                    &JsValue::from_str("MemoryLimitExceeded"),
                );
                let _ = js_sys::Reflect::set(
                    &err_val,
                    &JsValue::from_str("kind"),
                    &JsValue::from_str(info.kind.js_name()),
                );
                let _ = js_sys::Reflect::set(
                    &err_val,
                    &JsValue::from_str("usedBytes"),
                    &JsValue::from_f64(info.used_bytes as f64),
                );
                let _ = js_sys::Reflect::set(
                    &err_val,
                    &JsValue::from_str("limitBytes"),
                    &JsValue::from_f64(info.limit_bytes as f64),
                );
                return err_val;
            }
            JsValue::from_str(&value.to_string())
        }
    }

    impl From<LoroEncodeError> for JsValue {
        fn from(value: LoroEncodeError) -> Self {
            JsValue::from_str(&value.to_string())
        }
    }

    impl From<JsValue> for LoroError {
        fn from(v: JsValue) -> Self {
            Self::JsError(
                v.as_string()
                    .unwrap_or_else(|| "unknown error".to_owned())
                    .into_boxed_str(),
            )
        }
    }
}

impl From<ColumnarError> for LoroError {
    fn from(e: ColumnarError) -> Self {
        match e {
            ColumnarError::ColumnarDecodeError(_)
            | ColumnarError::RleEncodeError(_)
            | ColumnarError::RleDecodeError(_)
            | ColumnarError::OverflowError => {
                LoroError::DecodeError(format!("Failed to decode Columnar: {e}").into_boxed_str())
            }
            e => LoroError::Unknown(e.to_string().into_boxed_str()),
        }
    }
}

impl From<LoroEncodeError> for LoroError {
    fn from(value: LoroEncodeError) -> Self {
        match value {
            LoroEncodeError::FrontiersNotFound(frontiers) => {
                LoroError::NotFoundError(frontiers.into_boxed_str())
            }
            LoroEncodeError::ShallowSnapshotIncompatibleWithOldFormat
            | LoroEncodeError::UnknownContainer => {
                LoroError::Unknown(value.to_string().into_boxed_str())
            }
            LoroEncodeError::DecodeError(msg) => LoroError::DecodeError(msg),
            LoroEncodeError::InternalError(msg) => LoroError::Unknown(msg),
        }
    }
}

impl From<LoroError> for LoroEncodeError {
    fn from(value: LoroError) -> Self {
        match value {
            LoroError::FrontiersNotFound(id) => {
                #[cfg(all(target_arch = "wasm32", feature = "min"))]
                let s = format!("{id}");
                #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
                let s = format!("{id:?}");
                LoroEncodeError::FrontiersNotFound(s)
            }
            LoroError::NotFoundError(msg) => LoroEncodeError::FrontiersNotFound(msg.into()),
            LoroError::DecodeError(msg) => LoroEncodeError::DecodeError(msg),
            LoroError::Unknown(msg) => LoroEncodeError::InternalError(msg),
            other => LoroEncodeError::InternalError(other.to_string().into_boxed_str()),
        }
    }
}

#[cfg(not(all(target_arch = "wasm32", feature = "min")))]
fn format_internal_error_message(
    message: String,
    location: &'static Location<'static>,
) -> Box<str> {
    #[cfg_attr(target_arch = "wasm32", allow(unused_mut))]
    let mut formatted = format!(
        "{message} at {}:{}:{}",
        location.file(),
        location.line(),
        location.column()
    );
    #[cfg(not(target_arch = "wasm32"))]
    {
        let backtrace = Backtrace::capture();
        if backtrace.status() == BacktraceStatus::Captured {
            formatted.push_str("\nBacktrace:\n");
            formatted.push_str(&backtrace.to_string());
        }
    }

    formatted.into_boxed_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_loro_error_contains_caller_location() {
        let err = LoroError::internal("boom");
        let LoroError::Unknown(msg) = err else {
            panic!("expected unknown error");
        };
        assert!(msg.contains("boom"));
        assert!(msg.contains(file!()));
    }

    #[test]
    fn internal_encode_error_contains_caller_location() {
        let err = LoroEncodeError::internal("boom");
        let LoroEncodeError::InternalError(msg) = err else {
            panic!("expected internal encode error");
        };
        assert!(msg.contains("boom"));
        assert!(msg.contains(file!()));
    }

    #[test]
    fn memory_limit_error_roundtrip() {
        for kind in [
            MemoryLimitKind::ImportBlob,
            MemoryLimitKind::PendingPool,
            MemoryLimitKind::DocBudget,
            MemoryLimitKind::GlobalBudget,
        ] {
            let err = LoroError::memory_limit_exceeded(kind, 2048, 1024);
            assert!(err.is_memory_limit_exceeded());
            assert_eq!(
                err.memory_limit_info(),
                Some(MemoryLimitExceeded {
                    kind,
                    used_bytes: 2048,
                    limit_bytes: 1024,
                })
            );
        }
        assert!(!LoroError::Unknown("other".into()).is_memory_limit_exceeded());
        assert!(LoroError::DecodeDataCorruptionError
            .memory_limit_info()
            .is_none());
    }
}
