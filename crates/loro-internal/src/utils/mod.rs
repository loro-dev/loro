pub(crate) mod kv_wrapper;
pub(crate) mod lazy;
pub(crate) mod query_by_len;
pub mod string_slice;
pub(crate) mod subscription;
pub(crate) mod utf16;

use bytes::Bytes;

#[cfg(not(all(target_arch = "wasm32", feature = "min")))]
#[inline(never)]
pub(crate) fn source_position_info_impl(file: &str, line: u32) -> Box<str> {
    format!("Position: {file}:{line}").into_boxed_str()
}

#[cfg(all(target_arch = "wasm32", feature = "min"))]
macro_rules! source_position_info {
    ($file:expr, $line:expr) => {
        Box::<str>::default()
    };
}

#[cfg(not(all(target_arch = "wasm32", feature = "min")))]
macro_rules! source_position_info {
    ($file:expr, $line:expr) => {
        $crate::utils::source_position_info_impl($file, $line)
    };
}

pub(crate) use source_position_info;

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
        #[cfg(test)]
        DETACHED_KV_COPIES.with(|n| n.set(n.get() + 1));
        Bytes::copy_from_slice(&bytes)
    } else {
        bytes
    }
}

#[cfg(test)]
thread_local! {
    /// Copies made by [`detach_small_kv_value`] on this thread, so tests can check that
    /// a read which keeps nothing makes none.
    pub(crate) static DETACHED_KV_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn detach_copies_values_up_to_the_limit_and_shares_larger_ones() {
        let block = Bytes::from(vec![7u8; 4096]);

        let small = block.slice(..DETACH_KV_VALUE_MAX_LEN);
        let detached = detach_small_kv_value(small.clone());
        assert_ne!(
            detached.as_ptr(),
            small.as_ptr(),
            "a 3072-byte value is copied"
        );
        assert_eq!(detached, small);

        let large = block.slice(..DETACH_KV_VALUE_MAX_LEN + 1);
        let kept = detach_small_kv_value(large.clone());
        assert_eq!(kept.as_ptr(), large.as_ptr(), "a 3073-byte value is shared");
    }
}
