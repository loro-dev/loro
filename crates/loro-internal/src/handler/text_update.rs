use std::{char, sync::Arc};

use itertools::Itertools;
use loro_common::FxHashMap;

use crate::diff::{diff_impl::UpdateTimeoutError, DiffHandler};
use loro_common::LoroError;

use super::TextHandler;

struct DiffCursor<'a> {
    text: &'a TextHandler,
    last_old_index: usize,
    current_index: usize,
    error: Option<LoroError>,
}

impl<'a> DiffCursor<'a> {
    fn new(text: &'a TextHandler) -> Self {
        Self {
            text,
            last_old_index: 0,
            current_index: 0,
            error: None,
        }
    }

    fn advance_to(&mut self, old_index: usize, skipped: impl FnOnce(usize, usize) -> usize) {
        if old_index > self.last_old_index {
            self.current_index += skipped(self.last_old_index, old_index);
            self.last_old_index = old_index;
        }
    }

    /// Runs one insert of a diff. [`DiffHandler`] cannot return an error, so the first
    /// one is kept for [`Self::finish`] and the remaining edits are skipped: they
    /// were computed for a text this edit did not reach.
    fn insert(
        &mut self,
        old_index: usize,
        skipped: impl FnOnce(usize, usize) -> usize,
        s: &str,
        unicode_len: usize,
    ) {
        self.advance_to(old_index, skipped);
        if self.error.is_none() {
            self.error = self.text.insert_unicode(self.current_index, s).err();
        }
        self.current_index += unicode_len;
    }

    fn delete(
        &mut self,
        old_index: usize,
        old_len: usize,
        skipped: impl FnOnce(usize, usize) -> usize,
        unicode_len: usize,
    ) {
        self.advance_to(old_index, skipped);
        if self.error.is_none() {
            self.error = self
                .text
                .delete_unicode(self.current_index, unicode_len)
                .err();
        }
        self.last_old_index = old_index + old_len;
    }

    /// The result of `update`: an edit that failed outranks the diff's own result.
    fn finish(self, result: Result<(), UpdateTimeoutError>) -> Result<(), UpdateTimeoutError> {
        self.error.map_or(result, |err| Err(err.into()))
    }
}

pub(super) struct DiffHook<'a> {
    cursor: DiffCursor<'a>,
    new: &'a [u32],
}

impl<'a> DiffHook<'a> {
    pub(crate) fn new(text: &'a TextHandler, new: &'a [u32]) -> Self {
        Self {
            cursor: DiffCursor::new(text),
            new,
        }
    }

    pub(super) fn finish(
        self,
        result: Result<(), UpdateTimeoutError>,
    ) -> Result<(), UpdateTimeoutError> {
        self.cursor.finish(result)
    }
}

impl DiffHandler for DiffHook<'_> {
    fn insert(&mut self, old_index: usize, new_index: usize, new_len: usize) {
        let s: String = self.new[new_index..new_index + new_len]
            .iter()
            .map(|x| char::from_u32(*x).unwrap())
            .collect();
        self.cursor.insert(old_index, |a, b| b - a, &s, new_len);
    }

    fn delete(&mut self, old_index: usize, old_len: usize) {
        self.cursor
            .delete(old_index, old_len, |a, b| b - a, old_len);
    }
}

pub(super) struct DiffHookForLine<'a> {
    cursor: DiffCursor<'a>,
    old: Vec<u32>,
    new: Vec<u32>,
    lines: Vec<Arc<str>>,
}

fn lines_char_len(lines: &[Arc<str>], indices: &[u32]) -> usize {
    indices
        .iter()
        .map(|&x| lines[x as usize].chars().count())
        .sum()
}

impl<'a> DiffHookForLine<'a> {
    pub(crate) fn new(text: &'a TextHandler, new_str: &str) -> Self {
        let mut lines: Vec<Arc<str>> = Vec::new();
        let mut lines_lookup: FxHashMap<Arc<str>, usize> = FxHashMap::default();
        let mut intern = |s: &str| -> Vec<u32> {
            s.split_inclusive('\n')
                .map(|line| {
                    if let Some(&index) = lines_lookup.get(line) {
                        return index as u32;
                    }
                    let index = lines.len();
                    let arc: Arc<str> = Arc::from(line);
                    lines.push(arc.clone());
                    lines_lookup.insert(arc, index);
                    index as u32
                })
                .collect()
        };

        let text_str = text.to_string();
        let old = intern(&text_str);
        let new = intern(new_str);
        Self {
            cursor: DiffCursor::new(text),
            old,
            new,
            lines,
        }
    }

    pub fn get_old_arr(&self) -> &[u32] {
        &self.old
    }

    pub fn get_new_arr(&self) -> &[u32] {
        &self.new
    }

    pub(super) fn finish(
        self,
        result: Result<(), UpdateTimeoutError>,
    ) -> Result<(), UpdateTimeoutError> {
        self.cursor.finish(result)
    }
}

impl DiffHandler for DiffHookForLine<'_> {
    fn insert(&mut self, old_index: usize, new_index: usize, new_len: usize) {
        let s = self.new[new_index..new_index + new_len]
            .iter()
            .map(|x| self.lines[*x as usize].as_ref())
            .join("");
        let unicode_len = s.chars().count();
        self.cursor.insert(
            old_index,
            |a, b| lines_char_len(&self.lines, &self.old[a..b]),
            &s,
            unicode_len,
        );
    }

    fn delete(&mut self, old_index: usize, old_len: usize) {
        assert!(self.cursor.last_old_index <= old_index);
        let delete_len = lines_char_len(&self.lines, &self.old[old_index..old_index + old_len]);
        self.cursor.delete(
            old_index,
            old_len,
            |a, b| lines_char_len(&self.lines, &self.old[a..b]),
            delete_len,
        );
    }
}
