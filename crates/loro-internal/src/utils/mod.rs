pub(crate) mod kv_wrapper;
pub(crate) mod lazy;
pub(crate) mod query_by_len;
pub mod string_slice;
pub(crate) mod subscription;
pub(crate) mod utf16;

use bytes::Bytes;

/// Largest KV value that [`detach_small_kv_value`] copies.
///
/// A value read from the KV store is a slice of a decoded block of about 4 KiB, so
/// keeping it keeps the whole block alive. A value of at most 3 KiB costs less to
/// copy than the block it can pin; a larger value fills most of its block, or has a
/// block of its own.
pub(crate) const DETACH_KV_VALUE_MAX_LEN: usize = 3072;

/// Copy a small KV value before a long-lived structure keeps it.
///
/// Use only where the value outlives the read: lazy container wrappers resident in
/// `InnerStore` pages and change blocks kept in `ChangeStore::mem_parsed_kv`. Reads
/// that drop the value right away stay zero-copy. See `context/memory-analysis.md`,
/// "Small KV values are copied when retained".
pub(crate) fn detach_small_kv_value(bytes: Bytes) -> Bytes {
    if bytes.len() <= DETACH_KV_VALUE_MAX_LEN {
        Bytes::copy_from_slice(&bytes)
    } else {
        bytes
    }
}
