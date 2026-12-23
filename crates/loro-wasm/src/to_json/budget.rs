use loro_internal::{
    container::idx::ContainerIdx,
    loro_common::{ContainerID, ContainerType, InternalString, LoroError, LoroValue},
    ContainerShallowValue, DocState, LoroDoc as InnerLoroDoc,
};

use super::{
    walker::{
        walk_budgeted_container, walk_budgeted_doc_roots, walk_budgeted_plain, ContainerData,
    },
    ScalarRef,
};

/// Cap the transient UTF-8 JSON staging buffer when a global memory budget is active
/// so a read-only `toJSON()` cannot grow WASM linear memory past the configured limit
/// before falling back to the streaming object builder.
///
/// Uses the O(1) atomic allocator / linear-memory counters directly instead of
/// `global_memory_stats()` so per-container reads never walk all live documents.
#[inline]
pub(super) fn fast_path_byte_cap() -> usize {
    let budget = loro_internal::global_memory_budget();
    if budget.max_wasm_linear_bytes.is_none() && budget.max_heap_bytes.is_none() {
        return usize::MAX;
    }
    let mut cap = usize::MAX;
    if let Some(max_lin) = budget.max_wasm_linear_bytes {
        // Divide by 8 so Vec doubling (old + 2x new) and allocator page rounding
        // never push WASM linear memory past `max_wasm_linear_bytes`.
        let headroom =
            max_lin.saturating_sub(loro_internal::memory::wasm_linear_memory_bytes()) / 8;
        cap = cap.min(usize::try_from(headroom).unwrap_or(usize::MAX));
    }
    if let Some(max_heap) = budget.max_heap_bytes {
        let headroom =
            max_heap.saturating_sub(loro_internal::memory::tracked_allocated_heap_bytes()) / 8;
        cap = cap.min(usize::try_from(headroom).unwrap_or(usize::MAX));
    }
    cap
}

/// Signifies that the budgeted UTF-8 JSON fast path must yield to the JS object builder
/// (byte/container cap reached, binary payload, or non-finite float).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BudgetFallback {
    BudgetExceeded,
    NonJsonValue,
}

#[derive(Debug)]
pub(super) enum JsonStreamErr {
    Fallback(BudgetFallback),
    Loro(LoroError),
}

impl From<BudgetFallback> for JsonStreamErr {
    #[inline]
    fn from(reason: BudgetFallback) -> Self {
        JsonStreamErr::Fallback(reason)
    }
}

#[derive(Debug)]
pub(super) enum JsonFastPath {
    Done { json: String, visited: usize },
    NonJsonValue,
    TooLarge,
}

impl From<LoroError> for JsonStreamErr {
    fn from(e: LoroError) -> Self {
        JsonStreamErr::Loro(e)
    }
}

#[derive(Clone, Copy)]
enum JsonFrame {
    Array { has_item: bool },
    Map { has_item: bool },
}

/// Memory-budgeted UTF-8 JSON streaming sink. Every write checks capacity against
/// `max` before growing `out`, returning [`BudgetFallback`] cleanly rather
/// than growing WASM linear memory past the configured global limit.
pub(super) struct BudgetedJsonSink {
    out: Vec<u8>,
    max: Option<usize>,
    frames: Vec<JsonFrame>,
}

impl BudgetedJsonSink {
    #[inline]
    fn new(initial_cap: usize, max: Option<usize>) -> Self {
        Self {
            out: Vec::with_capacity(initial_cap),
            max,
            frames: Vec::with_capacity(16),
        }
    }

    #[inline]
    fn into_string(self) -> Result<String, LoroError> {
        debug_assert!(self.frames.is_empty());
        String::from_utf8(self.out)
            .map_err(|_| LoroError::DecodeError("invalid UTF-8 in toJSON".into()))
    }

    #[inline]
    fn remaining_bytes(&self) -> Option<usize> {
        self.max.map(|max| max.saturating_sub(self.out.len()))
    }

    #[inline]
    fn check_min_bytes(&self, min_bytes: usize) -> Result<(), BudgetFallback> {
        if let Some(max) = self.max {
            if min_bytes > max.saturating_sub(self.out.len()) {
                return Err(BudgetFallback::BudgetExceeded);
            }
        }
        Ok(())
    }

    #[inline]
    fn reserve(&mut self, extra: usize) -> Result<(), BudgetFallback> {
        let needed = self
            .out
            .len()
            .checked_add(extra)
            .ok_or(BudgetFallback::BudgetExceeded)?;
        if let Some(max) = self.max {
            if needed > max {
                return Err(BudgetFallback::BudgetExceeded);
            }
            if self.out.capacity() < needed {
                let target = self.out.capacity().saturating_mul(2).max(needed).min(max);
                self.out.reserve_exact(target - self.out.len());
            }
        } else if self.out.capacity() < needed {
            self.out.reserve(extra);
        }
        Ok(())
    }

    #[inline]
    fn push_byte(&mut self, b: u8) -> Result<(), BudgetFallback> {
        self.reserve(1)?;
        self.out.push(b);
        Ok(())
    }

    #[inline]
    fn extend_bytes(&mut self, bytes: &[u8]) -> Result<(), BudgetFallback> {
        self.reserve(bytes.len())?;
        self.out.extend_from_slice(bytes);
        Ok(())
    }

    #[inline]
    fn extend_bytes_unit(&mut self, bytes: &[u8]) -> Result<(), ()> {
        self.extend_bytes(bytes).map_err(|_| ())
    }

    #[inline]
    fn write_str(&mut self, s: &str) -> Result<(), BudgetFallback> {
        let bytes = s.as_bytes();
        let min_len = bytes
            .len()
            .checked_add(2)
            .ok_or(BudgetFallback::BudgetExceeded)?;
        self.check_min_bytes(min_len)?;
        if bytes.iter().all(|&b| b >= 0x20 && b != b'"' && b != b'\\') {
            self.reserve(min_len)?;
            self.out.push(b'"');
            self.out.extend_from_slice(bytes);
            self.out.push(b'"');
            Ok(())
        } else {
            crate::json_write::write_json_str(s, &mut |chunk| self.extend_bytes_unit(chunk))
                .map_err(|()| BudgetFallback::BudgetExceeded)
        }
    }

    #[inline]
    fn write_scalar_ref(&mut self, value: ScalarRef<'_>) -> Result<(), BudgetFallback> {
        match value {
            ScalarRef::Null => self.extend_bytes(b"null"),
            ScalarRef::Bool(true) => self.extend_bytes(b"true"),
            ScalarRef::Bool(false) => self.extend_bytes(b"false"),
            ScalarRef::I64(i) => {
                crate::json_write::write_json_i64(i, &mut |chunk| self.extend_bytes_unit(chunk))
                    .map_err(|()| BudgetFallback::BudgetExceeded)
            }
            ScalarRef::F64(f) => {
                if !f.is_finite() {
                    return Err(BudgetFallback::NonJsonValue);
                }
                crate::json_write::write_json_f64(f, &mut |chunk| self.extend_bytes_unit(chunk))
                    .map_err(|()| BudgetFallback::BudgetExceeded)
            }
            ScalarRef::Str(s) => self.write_str(s),
            ScalarRef::Container(id) => self.write_str(&id.to_string()),
            ScalarRef::Binary(_) => Err(BudgetFallback::NonJsonValue),
        }
    }

    #[inline]
    fn before_value(&mut self) -> Result<(), BudgetFallback> {
        if let Some(JsonFrame::Array { has_item }) = self.frames.last_mut() {
            let need_comma = *has_item;
            *has_item = true;
            if need_comma {
                self.push_byte(b',')?;
            }
        }
        Ok(())
    }

    /// Estimate bytes required for a hashbrown table allocation of `cap` entries
    /// (tripled when doubling capacity during a rehash).
    #[inline]
    pub(super) fn hash_table_bytes<K, V>(cap: usize, doubling: bool) -> usize {
        cap.saturating_mul(std::mem::size_of::<(K, V)>() + 2)
            .saturating_mul(if doubling { 3 } else { 1 })
    }
}

impl BudgetedJsonSink {
    #[inline]
    pub(super) fn start(&mut self, is_map: bool, len: usize) -> Result<(), BudgetFallback> {
        self.before_value()?;
        self.check_min_bytes(len.saturating_mul(if is_map { 5 } else { 2 }))?;
        self.push_byte(if is_map { b'{' } else { b'[' })?;
        self.check_frames(self.frames.len())?;
        self.frames.push(if is_map {
            JsonFrame::Map { has_item: false }
        } else {
            JsonFrame::Array { has_item: false }
        });
        Ok(())
    }

    #[inline]
    pub(super) fn end(&mut self, is_map: bool) -> Result<(), BudgetFallback> {
        let popped = self.frames.pop();
        debug_assert!(matches!(
            (is_map, popped),
            (true, Some(JsonFrame::Map { .. })) | (false, Some(JsonFrame::Array { .. }))
        ));
        self.push_byte(if is_map { b'}' } else { b']' })?;
        Ok(())
    }

    #[inline]
    pub(super) fn key(&mut self, key: &str) -> Result<(), BudgetFallback> {
        if let Some(top) = self.frames.last_mut() {
            let JsonFrame::Map { has_item } = top else {
                debug_assert!(false, "BudgetedJsonSink::key called inside array");
                return Err(BudgetFallback::BudgetExceeded);
            };
            let need_comma = *has_item;
            *has_item = true;
            if need_comma {
                self.push_byte(b',')?;
            }
        }
        self.write_str(key)?;
        self.push_byte(b':')?;
        Ok(())
    }

    #[inline]
    pub(super) fn scalar(&mut self, value: ScalarRef<'_>) -> Result<(), BudgetFallback> {
        self.before_value()?;
        self.write_scalar_ref(value)
    }

    #[inline]
    pub(super) fn refresh_cap(&mut self) -> Result<(), BudgetFallback> {
        if let Some(max) = &mut self.max {
            *max = (*max).min(fast_path_byte_cap());
            if self.out.capacity() > *max {
                return Err(BudgetFallback::BudgetExceeded);
            }
        }
        Ok(())
    }

    #[inline]
    pub(super) fn check_frames(&self, frames_bytes: usize) -> Result<(), BudgetFallback> {
        if self.max.is_some_and(|max| frames_bytes > max) {
            return Err(BudgetFallback::BudgetExceeded);
        }
        Ok(())
    }

    #[inline]
    pub(super) fn check_worklist(&self, stack_cap_bytes: usize) -> Result<(), BudgetFallback> {
        if self.max.is_some_and(|max| {
            self.out.capacity().saturating_add(stack_cap_bytes) > max.saturating_mul(2)
        }) {
            return Err(BudgetFallback::BudgetExceeded);
        }
        Ok(())
    }

    #[inline]
    pub(super) fn check_cloned_map<'k>(
        &self,
        map_cap: usize,
        double_cap: bool,
        keys: impl ExactSizeIterator<Item = &'k str>,
        stack_cap_bytes: usize,
    ) -> Result<(), BudgetFallback> {
        let Some(max) = self.max else {
            return Ok(());
        };
        let map_len = keys.len();
        let remaining_out = max.saturating_sub(self.out.len());
        if map_len.saturating_mul(5) > remaining_out {
            return Err(BudgetFallback::BudgetExceeded);
        }
        let table_bytes =
            Self::hash_table_bytes::<String, LoroValue>(map_cap.max(map_len), double_cap);
        let mut est_alloc_bytes = self
            .out
            .capacity()
            .saturating_add(stack_cap_bytes)
            .saturating_add(table_bytes);
        if est_alloc_bytes > max {
            return Err(BudgetFallback::BudgetExceeded);
        }
        let mut min_json_bytes = 0usize;
        for k in keys {
            min_json_bytes = min_json_bytes.saturating_add(k.len().saturating_add(5));
            est_alloc_bytes = est_alloc_bytes.saturating_add(k.len().saturating_add(16));
            if min_json_bytes > remaining_out || est_alloc_bytes > max {
                return Err(BudgetFallback::BudgetExceeded);
            }
        }
        Ok(())
    }

    /// Stream an array of scalar `LoroValue`s directly into `out`, rewinding cleanly
    /// and returning `Ok(false)` if any nested container/map/list requires the worklist.
    fn try_stream_scalar_array(
        &mut self,
        for_each: impl FnOnce(&mut dyn FnMut(&LoroValue)),
    ) -> Result<bool, BudgetFallback> {
        let mark = self.out.len();
        let prev_top = self.frames.last().copied();
        self.before_value()?;
        self.push_byte(b'[')?;
        let mut first = true;
        let mut need_worklist = false;
        let mut fallback: Option<BudgetFallback> = None;
        let mut visit = |v: &LoroValue| {
            if need_worklist || fallback.is_some() {
                return;
            }
            if matches!(v, LoroValue::Container(_)) {
                need_worklist = true;
                return;
            }
            let Some(scalar) = ScalarRef::from_loro_value(v) else {
                need_worklist = true;
                return;
            };
            if !first {
                if let Err(err) = self.push_byte(b',') {
                    fallback = Some(err);
                    return;
                }
            }
            if let Err(err) = self.write_scalar_ref(scalar) {
                fallback = Some(err);
                return;
            }
            first = false;
        };
        for_each(&mut visit);
        if let Some(err) = fallback {
            return Err(err);
        }
        if !need_worklist {
            self.push_byte(b']')?;
            return Ok(true);
        }
        self.out.truncate(mark);
        if let (Some(top), Some(prev)) = (self.frames.last_mut(), prev_top) {
            *top = prev;
        }
        Ok(false)
    }
}

pub(super) struct LiveContainer {
    idx: ContainerIdx,
    id: ContainerID,
    shallow_preloaded: Option<ContainerShallowValue>,
}

/// Live `DocState` source — private to `budget.rs`, guaranteeing at compile time
/// that `JsValueSink` can never hold a `DocState` lock.
pub(super) struct LiveDocSource<'d> {
    state: &'d mut DocState,
    deep_value_key_order: bool,
    visited: usize,
    limits: Option<super::SmallReadLimits>,
}

impl LiveDocSource<'_> {
    #[inline]
    pub(super) fn make_child_ref(&self, id: ContainerID) -> LiveContainer {
        LiveContainer {
            idx: self.state.register_container_id(&id),
            id,
            shallow_preloaded: None,
        }
    }

    pub(super) fn fetch(
        &mut self,
        cref: LiveContainer,
        sink: &mut BudgetedJsonSink,
    ) -> Result<ContainerData<'static>, JsonStreamErr> {
        self.visited += 1;
        if self.limits.is_some_and(|l| self.visited > l.max_containers) {
            return Err(BudgetFallback::BudgetExceeded.into());
        }
        let kind = cref.id.container_type();
        if cref.shallow_preloaded.is_none()
            && matches!(kind, ContainerType::List | ContainerType::MovableList)
            && self.state.has_decoded_container_state(cref.idx)
            && sink.try_stream_scalar_array(|visit| {
                self.state.for_each_list_value(cref.idx, visit);
            })?
        {
            return Ok(ContainerData::Emitted);
        }
        let shallow = match cref.shallow_preloaded {
            Some(v) => v,
            None => match self.limits {
                Some(limits) => self
                    .state
                    .try_get_container_shallow_value_bounded(
                        cref.idx,
                        limits.max_containers.saturating_sub(self.visited),
                        sink.remaining_bytes().unwrap_or(limits.max_bytes),
                    )?
                    .ok_or(BudgetFallback::BudgetExceeded)?,
                None => self
                    .state
                    .try_get_container_shallow_value_shared_ephemeral(cref.idx)?,
            },
        };
        Ok(ContainerData::Owned {
            id: cref.id,
            shallow,
            deep_value_key_order: self.deep_value_key_order,
        })
    }
}

fn run_json_fast_path_with_cap(
    max_out_bytes: usize,
    f: impl FnOnce(&mut BudgetedJsonSink) -> Result<(), JsonStreamErr>,
) -> Result<Result<String, BudgetFallback>, LoroError> {
    if max_out_bytes < super::MIN_FAST_PATH_BYTES {
        return Ok(Err(BudgetFallback::BudgetExceeded));
    }
    let cap = (max_out_bytes != usize::MAX).then_some(max_out_bytes);
    let mut sink = BudgetedJsonSink::new(super::MIN_FAST_PATH_BYTES, cap);
    match f(&mut sink) {
        Ok(()) => Ok(Ok(sink.into_string()?)),
        Err(JsonStreamErr::Fallback(reason)) => Ok(Err(reason)),
        Err(JsonStreamErr::Loro(e)) => Err(e),
    }
}

pub(super) fn try_to_json_string(
    doc: &InnerLoroDoc,
    container: Option<&ContainerID>,
    small_limits: Option<super::SmallReadLimits>,
) -> Result<JsonFastPath, LoroError> {
    let global_cap = fast_path_byte_cap();
    if global_cap < super::MIN_FAST_PATH_BYTES {
        return Ok(JsonFastPath::TooLarge);
    }
    let mut state = doc.app_state().lock();
    let active_limits = small_limits.and_then(|l| match l.resolve(&state, global_cap) {
        super::ResolvedSmallLimits::Bounded(bounded) => Some(bounded),
        super::ResolvedSmallLimits::NotLargeStore | super::ResolvedSmallLimits::BudgetExhausted => {
            None
        }
    });
    let max_out_bytes = active_limits.map_or(global_cap, |l| l.max_bytes);
    let mut visited = 0;
    let res = run_json_fast_path_with_cap(max_out_bytes, |sink| {
        let mut source = LiveDocSource {
            state: &mut state,
            visited: 0,
            deep_value_key_order: container.is_some(),
            limits: active_limits,
        };
        if let Some(id) = container {
            let root = source.make_child_ref(id.clone());
            walk_budgeted_container(&mut source, sink, root)?;
        } else {
            let visible_roots = super::sorted_visible_roots(source.state)?;
            sink.check_min_bytes(visible_roots.len().saturating_mul(5))?;
            sink.check_worklist(
                visible_roots
                    .len()
                    .saturating_mul(std::mem::size_of::<(InternalString, LiveContainer)>()),
            )?;
            let roots = visible_roots
                .into_iter()
                .map(|(name, idx, id, shallow_preloaded)| {
                    (
                        name,
                        LiveContainer {
                            idx,
                            id,
                            shallow_preloaded,
                        },
                    )
                })
                .collect();
            walk_budgeted_doc_roots(&mut source, sink, roots)?;
        }
        visited = source.visited;
        Ok(())
    })?;
    Ok(match res {
        Ok(json) => JsonFastPath::Done { json, visited },
        Err(BudgetFallback::NonJsonValue) => JsonFastPath::NonJsonValue,
        Err(BudgetFallback::BudgetExceeded) => JsonFastPath::TooLarge,
    })
}

pub(super) fn try_plain_value_to_json_string(value: &LoroValue) -> Option<String> {
    run_json_fast_path_with_cap(fast_path_byte_cap(), |sink| {
        walk_budgeted_plain(value, sink)
    })
    .ok()
    .and_then(Result::ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgeted_sink_serializes_nested_values_and_escapes_strings() {
        let mut sink = BudgetedJsonSink::new(16, Some(1024));
        sink.start(true, 2).unwrap();
        sink.key("msg").unwrap();
        sink.scalar(ScalarRef::Str("a\"b\\c\n")).unwrap();
        sink.key("arr").unwrap();
        sink.start(false, 3).unwrap();
        sink.scalar(ScalarRef::Null).unwrap();
        sink.scalar(ScalarRef::Bool(true)).unwrap();
        sink.scalar(ScalarRef::I64(-42)).unwrap();
        sink.end(false).unwrap();
        sink.end(true).unwrap();
        assert_eq!(
            sink.into_string().unwrap(),
            r#"{"msg":"a\"b\\c\n","arr":[null,true,-42]}"#
        );
    }

    #[test]
    fn budgeted_sink_falls_back_on_cap_binary_and_non_finite_float() {
        let mut small = BudgetedJsonSink::new(4, Some(8));
        small.start(false, 1).unwrap();
        assert_eq!(
            small.scalar(ScalarRef::Str("123456789")),
            Err(BudgetFallback::BudgetExceeded)
        );

        let mut bin = BudgetedJsonSink::new(16, Some(1024));
        assert_eq!(
            bin.scalar(ScalarRef::Binary(&[1, 2, 3])),
            Err(BudgetFallback::NonJsonValue)
        );

        let mut nan = BudgetedJsonSink::new(16, Some(1024));
        assert_eq!(
            nan.scalar(ScalarRef::F64(f64::NAN)),
            Err(BudgetFallback::NonJsonValue)
        );
    }
}
