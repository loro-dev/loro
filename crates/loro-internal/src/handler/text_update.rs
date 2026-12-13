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

/// Same prefix-first trimming as diff_impl::conquer, before allocating
/// either Unicode scalar vector or the two Myers scratch vectors. Equal
/// bytes can end part-way through a UTF-8 scalar at either boundary.
pub(super) fn changed_region<'a, 'b>(old: &'a str, new: &'b str) -> (usize, &'a str, &'b str) {
    let mut prefix = old
        .as_bytes()
        .iter()
        .zip(new.as_bytes())
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(prefix) {
        prefix -= 1;
    }
    let start = old[..prefix].chars().count();
    let (old, new) = (&old[prefix..], &new[prefix..]);
    let mut suffix = old
        .as_bytes()
        .iter()
        .rev()
        .zip(new.as_bytes().iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(old.len() - suffix) {
        suffix -= 1;
    }
    (
        start,
        &old[..old.len() - suffix],
        &new[..new.len() - suffix],
    )
}

pub(super) struct DiffHook<'a> {
    cursor: DiffCursor<'a>,
    new: &'a [u32],
}

impl<'a> DiffHook<'a> {
    pub(crate) fn new(text: &'a TextHandler, new: &'a [u32], start: usize) -> Self {
        // Diff indices are relative to the changed region. The cursor
        // writes to absolute Unicode positions in the original document.
        let mut cursor = DiffCursor::new(text);
        cursor.current_index = start;
        Self { cursor, new }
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

#[cfg(test)]
mod tests {
    use super::changed_region;

    #[test]
    fn trimmed_updates_emit_the_same_operations_as_full_scalar_diff() {
        use crate::{
            diff::{diff, OperateProxy},
            handler::UpdateOptions,
            loro::ExportMode,
            tests::peer,
        };

        let mid = "步😀z".repeat(80);
        for (a, b) in [
            ("hello", "hello"),
            ("", "🧑‍🚀"),
            ("🌍", ""),
            ("ababaa", "aaabab"),
            ("e\u{301}🎈你好", "é🎂你们好"),
            (&format!("🏡{mid}old"), &format!("家{mid}now")),
        ] {
            let before = format!("😀中abab{a}✨tail");
            let after = format!("😀中abab{b}✨tail");
            for refined in [true, false] {
                let opts = || UpdateOptions {
                    use_refined_diff: refined,
                    timeout_ms: None,
                };
                let run = |trim: bool| {
                    let doc = peer(7);
                    let text = doc.get_text("t");
                    text.insert_unicode(0, &before).unwrap();
                    doc.commit_then_renew();
                    if trim {
                        text.update(&after, opts()).unwrap();
                    } else {
                        let old = before.chars().map(u32::from).collect::<Vec<_>>();
                        let new = after.chars().map(u32::from).collect::<Vec<_>>();
                        let mut proxy = OperateProxy::new(super::DiffHook::new(&text, &new, 0));
                        let result = diff(&mut proxy, opts(), &old, &new);
                        proxy.unwrap().finish(result).unwrap();
                    }
                    doc.commit_then_renew();
                    assert_eq!(text.to_string(), after);
                    doc.export(ExportMode::all_updates()).unwrap()
                };
                assert_eq!(run(true), run(false));
            }
        }
    }

    #[test]
    fn changed_region_matches_scalar_diff_trimming() {
        // Pairs sharing lead bytes, trailing bytes and partial emoji.
        let cases = [
            "",
            "aaa",
            "a",
            "aba",
            "a🧑‍🚀b",
            "a🧑‍🌾b",
            "é",
            "ê",
            "ñ",
            "đ",
            "ɑ",
            "汉",
            "字",
            "\0",
            "\r\n",
        ];
        for left in cases {
            for right in cases {
                for (prefix, suffix) in [("", ""), ("中🐈", "🐈tail"), ("aaa", "aa")] {
                    let a = format!("{prefix}{left}{suffix}");
                    let b = format!("{prefix}{right}{suffix}");
                    let (n, old, new) = changed_region(&a, &b);
                    let same = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
                    let x = a.chars().skip(same).collect::<String>();
                    let y = b.chars().skip(same).collect::<String>();
                    let end = x
                        .chars()
                        .rev()
                        .zip(y.chars().rev())
                        .take_while(|(x, y)| x == y)
                        .count();
                    assert_eq!(n, same);
                    assert_eq!(
                        old,
                        x.chars().take(x.chars().count() - end).collect::<String>()
                    );
                    assert_eq!(
                        new,
                        y.chars().take(y.chars().count() - end).collect::<String>()
                    );
                }
            }
        }
    }
}
