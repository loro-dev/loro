use loro_internal::loro_common::{LoroError, LoroValue};

/// Cap the transient UTF-8 JSON staging buffer when a global memory budget is active
/// so a read-only `toJSON()` cannot grow WASM linear memory past the configured limit
/// before falling back to the streaming object builder.
#[inline]
pub(super) fn json_fast_path_byte_cap() -> usize {
    let budget = loro_internal::global_memory_budget();
    if budget.max_wasm_linear_bytes.is_none() && budget.max_heap_bytes.is_none() {
        return usize::MAX;
    }
    let stats = loro_internal::global_memory_stats();
    let mut cap = usize::MAX;
    if let Some(max_lin) = budget.max_wasm_linear_bytes {
        // Divide by 8 so Vec doubling (old + 2x new) and allocator page rounding
        // never push WASM linear memory past `max_wasm_linear_bytes`.
        let headroom = max_lin.saturating_sub(stats.wasm_linear_memory_bytes) / 8;
        cap = cap.min(usize::try_from(headroom).unwrap_or(usize::MAX));
    }
    if let Some(max_heap) = budget.max_heap_bytes {
        let headroom = max_heap.saturating_sub(stats.allocated_heap_bytes) / 8;
        cap = cap.min(usize::try_from(headroom).unwrap_or(usize::MAX));
    }
    cap
}

/// UTF-8 JSON output buffer bounded by a hard byte budget.
///
/// Every write checks capacity against `max` before growing the underlying `Vec`
/// so exceeding the budget returns `Err(())` cleanly instead of triggering an
/// allocator growth that could violate the global WASM memory cap.
pub(super) struct BudgetedJsonBuf {
    out: Vec<u8>,
    max: usize,
}

impl BudgetedJsonBuf {
    #[inline]
    pub(super) fn new(initial_cap: usize, max: usize) -> Self {
        Self {
            out: Vec::with_capacity(initial_cap),
            max,
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.out.len()
    }

    #[inline]
    pub(super) fn truncate(&mut self, len: usize) {
        self.out.truncate(len);
    }

    #[inline]
    pub(super) fn into_string(self) -> Result<String, LoroError> {
        String::from_utf8(self.out)
            .map_err(|_| LoroError::DecodeError("invalid UTF-8 in toJSON".into()))
    }

    #[inline]
    pub(super) fn refresh_cap(&mut self) -> Result<(), ()> {
        if self.max != usize::MAX {
            self.max = self.max.min(json_fast_path_byte_cap());
            if self.out.capacity() > self.max {
                return Err(());
            }
        }
        Ok(())
    }

    #[inline]
    pub(super) fn check_worklist(
        &self,
        stack_cap_bytes: usize,
        stack_key_bytes: usize,
    ) -> Result<(), ()> {
        if self.max != usize::MAX
            && self
                .out
                .capacity()
                .saturating_add(stack_cap_bytes)
                .saturating_add(stack_key_bytes)
                > self.max.saturating_mul(2)
        {
            return Err(());
        }
        Ok(())
    }

    #[inline]
    pub(super) fn check_frames(&self, frames_bytes: usize) -> Result<(), ()> {
        if self.max != usize::MAX && frames_bytes > self.max {
            return Err(());
        }
        Ok(())
    }

    #[inline]
    pub(super) fn check_list(&self, list_len: usize) -> Result<(), ()> {
        if self.max == usize::MAX {
            return Ok(());
        }
        // Every non-empty list of length N emits at least 2*N bytes (`0,0,...`).
        if list_len.saturating_mul(2) > self.max.saturating_sub(self.out.len()) {
            return Err(());
        }
        Ok(())
    }

    #[inline]
    pub(super) fn check_map_min(&self, map_len: usize) -> Result<(), ()> {
        if self.max == usize::MAX {
            return Ok(());
        }
        // Every map entry emits at least 5 bytes (`"":0,`).
        if map_len.saturating_mul(5) > self.max.saturating_sub(self.out.len()) {
            return Err(());
        }
        Ok(())
    }

    #[inline]
    pub(super) fn check_keys<'a>(
        &self,
        keys: impl ExactSizeIterator<Item = &'a str>,
        keys_cloned: bool,
        stack_len: usize,
        stack_cap: usize,
        task_size: usize,
        stack_key_bytes: usize,
    ) -> Result<(), ()> {
        if self.max == usize::MAX {
            return Ok(());
        }
        let map_len = keys.len();
        let remaining_out = self.max.saturating_sub(self.out.len());
        if map_len.saturating_mul(5) > remaining_out {
            return Err(());
        }
        let new_tasks = map_len.saturating_mul(3).saturating_add(1);
        let target_stack_len = stack_len.saturating_add(new_tasks);
        // Account for live `out` buffer, temporary `entries` Vec, `stack` (including
        // realloc overlap when growing), and already-queued `JsonTask::Key(String)`s.
        let entries_bytes = map_len.saturating_mul(std::mem::size_of::<(&String, &LoroValue)>());
        let stack_bytes = if target_stack_len > stack_cap {
            stack_cap
                .saturating_add(target_stack_len.max(stack_cap.saturating_mul(2)))
                .saturating_mul(task_size)
        } else {
            stack_cap.saturating_mul(task_size)
        };
        let mut est_alloc_bytes = self
            .out
            .capacity()
            .saturating_add(entries_bytes)
            .saturating_add(stack_bytes)
            .saturating_add(stack_key_bytes);
        if est_alloc_bytes > self.max {
            return Err(());
        }
        let mut min_json_bytes = 0usize;
        for k in keys {
            min_json_bytes = min_json_bytes.saturating_add(k.len().saturating_add(5));
            if min_json_bytes > remaining_out {
                return Err(());
            }
            if keys_cloned {
                // Account for cloning the key into `JsonTask::Key(String)` plus allocator metadata.
                est_alloc_bytes = est_alloc_bytes.saturating_add(k.len().saturating_add(16));
                if est_alloc_bytes > self.max {
                    return Err(());
                }
            }
        }
        Ok(())
    }

    #[inline]
    pub(super) fn check_tree(
        &self,
        list_len: usize,
        stack_len: usize,
        stack_cap: usize,
        task_size: usize,
        stack_key_bytes: usize,
    ) -> Result<(), ()> {
        self.check_list(list_len)?;
        if self.max != usize::MAX {
            let new_tasks = list_len.saturating_mul(16).saturating_add(1);
            let target_stack_len = stack_len.saturating_add(new_tasks);
            let stack_bytes = if target_stack_len > stack_cap {
                stack_cap
                    .saturating_add(target_stack_len.max(stack_cap.saturating_mul(2)))
                    .saturating_mul(task_size)
            } else {
                stack_cap.saturating_mul(task_size)
            };
            let est_alloc_bytes = self
                .out
                .capacity()
                .saturating_add(stack_bytes)
                .saturating_add(stack_key_bytes)
                .saturating_add(list_len.saturating_mul(256));
            if est_alloc_bytes > self.max {
                return Err(());
            }
        }
        Ok(())
    }

    #[inline]
    fn reserve(&mut self, extra: usize) -> Result<(), ()> {
        let needed = self.out.len().checked_add(extra).ok_or(())?;
        if needed > self.max {
            return Err(());
        }
        if self.out.capacity() < needed {
            let target = self
                .out
                .capacity()
                .saturating_mul(2)
                .max(needed)
                .min(self.max);
            self.out.reserve_exact(target - self.out.len());
        }
        Ok(())
    }

    #[inline]
    pub(super) fn push_byte(&mut self, b: u8) -> Result<(), ()> {
        self.reserve(1)?;
        self.out.push(b);
        Ok(())
    }

    #[inline]
    pub(super) fn extend_bytes(&mut self, bytes: &[u8]) -> Result<(), ()> {
        self.reserve(bytes.len())?;
        self.out.extend_from_slice(bytes);
        Ok(())
    }

    #[inline]
    pub(super) fn write_str(&mut self, s: &str) -> Result<(), ()> {
        let bytes = s.as_bytes();
        let min_len = bytes.len().checked_add(2).ok_or(())?;
        if min_len > self.max.saturating_sub(self.out.len()) {
            return Err(());
        }
        if bytes.iter().all(|&b| b >= 0x20 && b != b'"' && b != b'\\') {
            self.reserve(min_len)?;
            self.out.push(b'"');
            self.out.extend_from_slice(bytes);
            self.out.push(b'"');
            Ok(())
        } else {
            let mut writer = CappedWriter(self);
            serde_json::to_writer(&mut writer, s).map_err(|_| ())
        }
    }

    #[inline]
    pub(super) fn write_i64(&mut self, v: i64) -> Result<(), ()> {
        // Fast base-10 formatting into stack buffer without serde_json overhead.
        let mut buf = [0u8; 24];
        let mut i = buf.len();
        let neg = v < 0;
        let mut n = v.unsigned_abs();
        if n == 0 {
            return self.push_byte(b'0');
        }
        while n > 0 {
            i -= 1;
            buf[i] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        if neg {
            i -= 1;
            buf[i] = b'-';
        }
        self.extend_bytes(&buf[i..])
    }

    #[inline]
    pub(super) fn write_f64(&mut self, f: f64) -> Result<(), ()> {
        if !f.is_finite() {
            return Err(());
        }
        let mut writer = CappedWriter(self);
        serde_json::to_writer(&mut writer, &f).map_err(|_| ())
    }

    #[inline]
    pub(super) fn write_scalar(&mut self, value: &LoroValue) -> Result<bool, ()> {
        match value {
            LoroValue::Null => self.extend_bytes(b"null")?,
            LoroValue::Bool(true) => self.extend_bytes(b"true")?,
            LoroValue::Bool(false) => self.extend_bytes(b"false")?,
            LoroValue::I64(i) => self.write_i64(*i)?,
            LoroValue::Double(f) => self.write_f64(*f)?,
            LoroValue::String(s) => self.write_str(s)?,
            LoroValue::Container(id) => self.write_str(&id.to_string())?,
            LoroValue::Binary(_) => return Err(()),
            LoroValue::List(_) | LoroValue::Map(_) => return Ok(false),
        }
        Ok(true)
    }
}

struct CappedWriter<'a>(&'a mut BudgetedJsonBuf);

impl std::io::Write for CappedWriter<'_> {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .extend_bytes(buf)
            .map_err(|()| std::io::Error::other("json buffer cap exceeded"))?;
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
