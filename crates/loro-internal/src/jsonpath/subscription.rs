//! Conservative NFA-based JSONPath change subscription (no false negatives).

use std::sync::Arc;

use smallvec::SmallVec;

use crate::{
    event::{Diff, Index},
    jsonpath::{
        ast::{Query, Segment, Selector},
        JSONPathParser,
    },
    utils::subscription::Subscription,
    LoroDoc, LoroError, LoroResult,
};

/// Callback used by `subscribe_jsonpath`.
///
/// Note: the callback does **not** carry the query result. It is intended as a
/// lightweight notification so applications can debounce/throttle and evaluate
/// JSONPath themselves if needed.
pub type SubscribeJsonPathCallback = Arc<dyn Fn() + Send + Sync + 'static>;

#[derive(Clone, Copy)]
enum PathElem<'a> {
    Key(&'a str),
    Seq(Option<usize>),
    Node,
}

impl<'a> From<&'a Index> for PathElem<'a> {
    fn from(value: &'a Index) -> Self {
        match value {
            Index::Key(k) => PathElem::Key(k.as_ref()),
            Index::Seq(i) => PathElem::Seq(Some(*i)),
            Index::Node(_) => PathElem::Node,
        }
    }
}

enum MatchSelector {
    Name(Arc<str>),
    Index(usize),
    Wildcard,
}

struct Step {
    recursive: bool,
    selectors: SmallVec<[MatchSelector; 2]>,
}

struct JsonPathMatcher {
    steps: Vec<Step>,
}

impl JsonPathMatcher {
    fn new(query: &Query) -> Self {
        let mut steps = Vec::new();
        build_steps(&query.segments, &mut steps);
        Self { steps }
    }

    #[inline]
    fn passed_through_wildcard(&self, positions: &[usize]) -> bool {
        positions.iter().any(|&pos| {
            pos > 0
                && self.steps[pos - 1]
                    .selectors
                    .iter()
                    .any(|s| matches!(s, MatchSelector::Wildcard))
        })
    }

    fn step_positions(&self, positions: &[usize], elem: PathElem<'_>) -> SmallVec<[usize; 8]> {
        let mut next = SmallVec::<[usize; 8]>::new();
        for &pos in positions {
            if pos >= self.steps.len() {
                next.push(pos);
                continue;
            }
            let step = &self.steps[pos];
            if step.recursive {
                next.push(pos);
            }
            if selector_matches(&step.selectors, elem) {
                next.push(pos + 1);
            }
        }
        loro_common::compact_sort::sort_unstable(&mut next);
        next.dedup();
        next
    }

    fn positions_after<'a>(
        &self,
        path: impl IntoIterator<Item = PathElem<'a>>,
    ) -> SmallVec<[usize; 8]> {
        let mut positions = SmallVec::<[usize; 8]>::new();
        positions.push(0);
        for elem in path {
            positions = self.step_positions(&positions, elem);
            if positions.is_empty() {
                break;
            }
        }
        positions
    }
}

fn selector_matches(selectors: &[MatchSelector], elem: PathElem<'_>) -> bool {
    selectors.iter().any(|sel| match sel {
        MatchSelector::Name(name) => matches!(elem, PathElem::Key(k) if k == name.as_ref()),
        MatchSelector::Index(idx) => match elem {
            PathElem::Seq(Some(i)) => i == *idx,
            PathElem::Seq(None) => true,
            _ => false,
        },
        MatchSelector::Wildcard => true,
    })
}

fn to_match_selector(sel: &Selector) -> MatchSelector {
    match sel {
        Selector::Name { name } => MatchSelector::Name(name.as_str().into()),
        Selector::Index { index } if *index >= 0 => MatchSelector::Index(*index as usize),
        _ => MatchSelector::Wildcard,
    }
}

fn build_steps(segment: &Segment, steps: &mut Vec<Step>) {
    match segment {
        Segment::Root {} => {}
        Segment::Child { left, selectors } | Segment::Recursive { left, selectors } => {
            build_steps(left, steps);
            steps.push(Step {
                recursive: matches!(segment, Segment::Recursive { .. }),
                selectors: selectors.iter().map(to_match_selector).collect(),
            });
        }
    }
}

impl LoroDoc {
    /// Subscribe to updates that may affect the given JSONPath query.
    ///
    /// Conservative matching: may produce false positives, never false negatives.
    /// Drop the returned `Subscription` handle to unsubscribe.
    #[cfg(feature = "jsonpath")]
    pub fn subscribe_jsonpath(
        &self,
        jsonpath: &str,
        callback: SubscribeJsonPathCallback,
    ) -> LoroResult<Subscription> {
        let query = JSONPathParser::standard()
            .parse(jsonpath)
            .map_err(|e| LoroError::ArgErr(e.to_string().into_boxed_str()))?;
        let matcher = Arc::new(JsonPathMatcher::new(&query));

        let sub = self.subscribe_root(Arc::new(move |event| {
            let fired = event.events.iter().any(|container_diff| {
                let base_positions = matcher.positions_after(
                    container_diff
                        .path
                        .iter()
                        .map(|(_, idx)| PathElem::from(idx)),
                );
                if base_positions.is_empty() {
                    return false;
                }
                if base_positions.iter().any(|&p| p >= matcher.steps.len()) {
                    return true;
                }
                match &container_diff.diff {
                    Diff::Map(map) => {
                        (matcher.passed_through_wildcard(&base_positions)
                            && !map.updated.is_empty())
                            || map.updated.keys().any(|key| {
                                !matcher
                                    .step_positions(&base_positions, PathElem::Key(key.as_ref()))
                                    .is_empty()
                            })
                    }
                    Diff::Text(_) => false,
                    _ => !matcher
                        .step_positions(&base_positions, PathElem::Seq(None))
                        .is_empty(),
                }
            });
            if fired {
                (callback)();
            }
        }));

        Ok(sub)
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoroDoc, MapHandler};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_book(
        doc: &LoroDoc,
        idx: usize,
        title: &str,
        available: bool,
        price: i64,
    ) -> MapHandler {
        let books = doc.get_list("books");
        let book = books
            .insert_container(idx, MapHandler::new_detached())
            .unwrap();
        book.insert("title", title).unwrap();
        book.insert("available", available).unwrap();
        book.insert("price", price).unwrap();
        book
    }

    #[test]
    fn jsonpath_subscribe_triggers_on_specific_key() {
        let doc = LoroDoc::new_auto_commit();
        let first_book = make_book(&doc, 0, "Old", true, 10);
        doc.commit_then_renew();

        let hit = Arc::new(AtomicUsize::new(0));
        let hit_ref = hit.clone();
        let _sub = doc
            .subscribe_jsonpath(
                "$.books[0].title",
                Arc::new(move || {
                    hit_ref.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();

        first_book.insert("title", "New").unwrap();
        doc.commit_then_renew();

        assert!(hit.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn jsonpath_subscribe_wildcard_on_list() {
        let doc = LoroDoc::new_auto_commit();
        make_book(&doc, 0, "A", true, 10);
        let second_book = make_book(&doc, 1, "B", true, 20);
        doc.commit_then_renew();

        let hit = Arc::new(AtomicUsize::new(0));
        let hit_ref = hit.clone();
        let _sub = doc
            .subscribe_jsonpath(
                "$.books[*].price",
                Arc::new(move || {
                    hit_ref.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();

        second_book.insert("price", 25).unwrap();
        doc.commit_then_renew();

        assert!(hit.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn jsonpath_subscribe_negative_index() {
        let doc = LoroDoc::new_auto_commit();
        make_book(&doc, 0, "A", true, 10);
        make_book(&doc, 1, "B", true, 20);
        doc.commit_then_renew();

        let hit = Arc::new(AtomicUsize::new(0));
        let hit_ref = hit.clone();
        let _sub = doc
            .subscribe_jsonpath(
                "$.books[-1].title",
                Arc::new(move || {
                    hit_ref.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();

        let books = doc.get_list("books");
        let last = books.get_child_handler(1).unwrap();
        last.as_map().unwrap().insert("title", "B updated").unwrap();
        doc.commit_then_renew();

        assert!(hit.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn jsonpath_subscribe_slice_range() {
        let doc = LoroDoc::new_auto_commit();
        make_book(&doc, 0, "A", true, 10);
        let second_book = make_book(&doc, 1, "B", true, 20);
        make_book(&doc, 2, "C", true, 30);
        doc.commit_then_renew();

        let hit = Arc::new(AtomicUsize::new(0));
        let hit_ref = hit.clone();
        let _sub = doc
            .subscribe_jsonpath(
                "$.books[0:2].title",
                Arc::new(move || {
                    hit_ref.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();

        second_book.insert("title", "B updated").unwrap();
        doc.commit_then_renew();

        assert!(hit.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn jsonpath_subscribe_recursive() {
        let doc = LoroDoc::new_auto_commit();
        let store = doc.get_map("store");
        let nested = store
            .insert_container("inventory", MapHandler::new_detached())
            .unwrap();
        nested.insert("total", 3).unwrap();
        doc.commit_then_renew();

        let hit = Arc::new(AtomicUsize::new(0));
        let hit_ref = hit.clone();
        let _sub = doc
            .subscribe_jsonpath(
                "$..total",
                Arc::new(move || {
                    hit_ref.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();

        nested.insert("total", 4).unwrap();
        doc.commit_then_renew();

        assert!(hit.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn jsonpath_subscribe_filter_treated_as_wildcard() {
        let doc = LoroDoc::new_auto_commit();
        make_book(&doc, 0, "A", true, 10);
        let second_book = make_book(&doc, 1, "B", false, 20);
        doc.commit_then_renew();

        let hit = Arc::new(AtomicUsize::new(0));
        let hit_ref = hit.clone();
        let _sub = doc
            .subscribe_jsonpath(
                "$.books[?@.available].title",
                Arc::new(move || {
                    hit_ref.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();

        second_book.insert("available", true).unwrap();
        doc.commit_then_renew();

        assert!(hit.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn jsonpath_subscribe_triggers_once_per_commit() {
        let doc = LoroDoc::new_auto_commit();
        let book = make_book(&doc, 0, "A", true, 10);
        doc.commit_then_renew();

        let hit = Arc::new(AtomicUsize::new(0));
        let hit_ref = hit.clone();
        let _sub = doc
            .subscribe_jsonpath(
                "$.books[0].title",
                Arc::new(move || {
                    hit_ref.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();

        book.insert("title", "X").unwrap();
        book.insert("title", "Y").unwrap();
        doc.commit_then_renew();

        assert_eq!(hit.load(Ordering::SeqCst), 1);
    }
}
