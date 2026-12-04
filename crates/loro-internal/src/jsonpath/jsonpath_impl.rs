use crate::arena::SharedArena;
use crate::container::idx::ContainerIdx;
use crate::handler::{
    Handler, ListHandler, MapHandler, MovableListHandler, TextHandler, TreeHandler, ValueOrHandler,
};
use crate::jsonpath::ast::{
    ComparisonOperator, FilterExpression, LogicalOperator, Segment, Selector,
};
use crate::jsonpath::{JSONPathParser, Query};
use crate::state::DocState;
use crate::{HandlerTrait, LoroDoc};
use loro_common::{ContainerID, ContainerType, InternalString, LoroValue};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::cell::RefCell;
use std::ops::ControlFlow;
use std::sync::Arc;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum JsonPathError {
    #[error("Invalid JSONPath: {0}")]
    InvalidJsonPath(String),
    #[error("JSONPath evaluation error: {0}")]
    EvaluationError(String),
}
/// An immutable JSONPath parsed with the standard parser.
///
/// Stores syntax only and can be reused across documents. Evaluation uses the
/// same evaluator and supported-function behavior as the string API.
/// Its AST is private so constructed or custom-parser ASTs cannot bypass the
/// standard parser's validation through this API.
#[derive(Debug, Clone)]
pub struct ParsedJsonPath {
    query: Query,
}

impl ParsedJsonPath {
    pub fn parse(path: &str) -> Result<Self, JsonPathError> {
        JSONPathParser::standard()
            .parse(path)
            .map(|query| Self { query })
            .map_err(|e| JsonPathError::InvalidJsonPath(e.to_string()))
    }
}

const PARSED_CACHE_CAPACITY: usize = 64;

thread_local! {
    static PARSED_QUERY_CACHE: RefCell<Vec<(String, Arc<ParsedJsonPath>)>> =
        const { RefCell::new(Vec::new()) };
}

fn parse_cached(path: &str) -> Result<Arc<ParsedJsonPath>, JsonPathError> {
    if let Some(hit) = PARSED_QUERY_CACHE.with(|cache| {
        let mut entries = cache.borrow_mut();
        if let Some(pos) = entries.iter().position(|(k, _)| k == path) {
            let entry = entries.remove(pos);
            let arc = entry.1.clone();
            entries.push(entry);
            Some(arc)
        } else {
            None
        }
    }) {
        return Ok(hit);
    }

    let parsed = Arc::new(ParsedJsonPath::parse(path)?);
    if path.len() <= 1024 {
        PARSED_QUERY_CACHE.with(|cache| {
            let mut entries = cache.borrow_mut();
            if entries.len() >= PARSED_CACHE_CAPACITY {
                entries.remove(0);
            }
            entries.push((path.to_owned(), parsed.clone()));
        });
    }
    Ok(parsed)
}

impl LoroDoc {
    #[inline]
    pub fn jsonpath(&self, jsonpath: &str) -> Result<Vec<ValueOrHandler>, JsonPathError> {
        let query = parse_cached(jsonpath)?;
        Ok(evaluate_doc_parsed(self, &query))
    }

    /// Evaluate an already parsed query against the current document state.
    #[inline]
    pub fn jsonpath_parsed(&self, query: &ParsedJsonPath) -> Vec<ValueOrHandler> {
        evaluate_doc_parsed(self, query)
    }
}

#[derive(Clone)]
enum DocNode {
    DocRoot,
    Container(ContainerIdx),
    Value(LoroValue),
}

type DocNodeSet = SmallVec<[DocNode; 1]>;

enum DocExprValue<'a> {
    Bool(bool),
    Value(LoroValue),
    Str(&'a str),
    Nodes(DocNodeSet),
    SharedNodes(Arc<DocNodeSet>),
}

struct DocEvalCtx<'a> {
    state: &'a mut DocState,
    arena: &'a SharedArena,
    root_query_cache: FxHashMap<usize, Arc<DocNodeSet>>,
    /// Deferred `unimplemented!` panic message so we release `DocState`'s lock cleanly
    /// before unwinding and never poison `LoroMutex`.
    unimplemented_panic: Option<String>,
}

impl<'a> DocEvalCtx<'a> {
    #[inline]
    fn value_to_node(&self, v: LoroValue) -> DocNode {
        match v {
            LoroValue::Container(cid) => DocNode::Container(self.arena.register_container(&cid)),
            other => DocNode::Value(other),
        }
    }

    fn get_by_key(&mut self, node: &DocNode, key: &str) -> Option<DocNode> {
        match node {
            DocNode::DocRoot => {
                let key_str: InternalString = key.into();
                let idx = self.state.preferred_root_container_idx_by_key(&key_str)?;
                Some(DocNode::Container(idx))
            }
            DocNode::Container(idx) => match idx.get_type() {
                ContainerType::Map => {
                    let val = self.state.get_map_value_by_key(*idx, key)?;
                    if matches!(val, LoroValue::Binary(_)) {
                        let cid = self.arena.idx_to_id(*idx).unwrap();
                        let translated =
                            loro_common::translate_mergeable_marker_value(&cid, key, val);
                        Some(self.value_to_node(translated))
                    } else {
                        Some(self.value_to_node(val))
                    }
                }
                _ => None,
            },
            DocNode::Value(v) => match v {
                LoroValue::Map(map) => map.get(key).cloned().map(DocNode::Value),
                _ => None,
            },
        }
    }

    fn get_by_index(&mut self, node: &DocNode, index: isize) -> Option<DocNode> {
        if index < 0 {
            return None;
        }
        let idx_u = index as usize;
        match node {
            DocNode::DocRoot => None,
            DocNode::Container(idx) => match idx.get_type() {
                ContainerType::List | ContainerType::MovableList => self
                    .state
                    .get_list_value_at(*idx, idx_u)
                    .map(|v| self.value_to_node(v)),
                _ => None,
            },
            DocNode::Value(v) => match v {
                LoroValue::List(list) => list.get(idx_u).cloned().map(DocNode::Value),
                _ => None,
            },
        }
    }

    fn length_for_path(&mut self, node: &DocNode) -> usize {
        match node {
            DocNode::DocRoot => self.state.preferred_root_containers().len(),
            DocNode::Container(idx) => match idx.get_type() {
                ContainerType::Map => self.state.get_map_len(*idx),
                ContainerType::List | ContainerType::MovableList => self.state.get_list_len(*idx),
                ContainerType::Text => self.state.get_text_unicode_len(*idx),
                ContainerType::Tree => {
                    self.unimplemented_panic
                        .get_or_insert_with(|| "JSONPath tree length is not implemented".into());
                    0
                }
                _ => 0,
            },
            DocNode::Value(v) => v.length_for_path(),
        }
    }

    fn collect_children(&mut self, node: &DocNode, out: &mut DocNodeSet) {
        match node {
            DocNode::DocRoot => {
                let roots = self.state.preferred_root_containers();
                out.reserve(roots.len());
                for c in roots {
                    out.push(DocNode::Container(c));
                }
            }
            DocNode::Container(idx) => match idx.get_type() {
                ContainerType::Map => {
                    // Collect container entries before taking the arena read lock so a
                    // cold-cache miss inside `for_each_map_entry` can never re-enter
                    // `arena.containers.read()` while a writer thread waits.
                    let arena = self.arena;
                    let mut cids: Vec<(usize, ContainerID)> = Vec::new();
                    let mut binary_entries: Vec<(usize, String, LoroValue)> = Vec::new();
                    self.state.for_each_map_entry(*idx, |k, v| {
                        if matches!(v, LoroValue::Binary(_)) {
                            let pos = out.len();
                            out.push(DocNode::Value(LoroValue::Null));
                            binary_entries.push((pos, k.to_string(), v.clone()));
                        } else {
                            match v {
                                LoroValue::Container(c) => {
                                    let pos = out.len();
                                    out.push(DocNode::Value(LoroValue::Null));
                                    cids.push((pos, c.clone()));
                                }
                                other => out.push(DocNode::Value(other.clone())),
                            }
                        }
                    });
                    if !cids.is_empty() {
                        let mut missing: Vec<(usize, ContainerID)> = Vec::new();
                        arena.with_read_container_ids(|id_to_idx| {
                            for (pos, c) in cids {
                                if let Some(&c_idx) = id_to_idx.get(&c) {
                                    out[pos] = DocNode::Container(c_idx);
                                } else {
                                    missing.push((pos, c));
                                }
                            }
                        });
                        for (pos, c) in missing {
                            out[pos] = DocNode::Container(arena.register_container(&c));
                        }
                    }
                    if !binary_entries.is_empty() {
                        let cid = arena.idx_to_id(*idx).unwrap();
                        for (pos, k, v) in binary_entries {
                            let translated =
                                loro_common::translate_mergeable_marker_value(&cid, &k, v);
                            out[pos] = self.value_to_node(translated);
                        }
                    }
                }
                ContainerType::List | ContainerType::MovableList => {
                    // Collect list items first so `InnerStore` and `arena.containers`
                    // locks are strictly sequential and never nested.
                    let arena = self.arena;
                    let mut cids: Vec<(usize, ContainerID)> = Vec::new();
                    self.state.for_each_list_value(*idx, |v| match v {
                        LoroValue::Container(c) => {
                            let pos = out.len();
                            out.push(DocNode::Value(LoroValue::Null));
                            cids.push((pos, c.clone()));
                        }
                        other => out.push(DocNode::Value(other.clone())),
                    });
                    if !cids.is_empty() {
                        let mut missing: Vec<(usize, ContainerID)> = Vec::new();
                        arena.with_read_container_ids(|id_to_idx| {
                            for (pos, c) in cids {
                                if let Some(&c_idx) = id_to_idx.get(&c) {
                                    out[pos] = DocNode::Container(c_idx);
                                } else {
                                    missing.push((pos, c));
                                }
                            }
                        });
                        for (pos, c) in missing {
                            out[pos] = DocNode::Container(arena.register_container(&c));
                        }
                    }
                }
                ContainerType::Tree => {
                    self.unimplemented_panic
                        .get_or_insert_with(|| "JSONPath tree traversal is not implemented".into());
                }
                _ => {}
            },
            DocNode::Value(v) => match v {
                LoroValue::List(list) => {
                    out.reserve(list.len());
                    for item in list.iter() {
                        out.push(DocNode::Value(item.clone()));
                    }
                }
                LoroValue::Map(map) => {
                    out.reserve(map.len());
                    for (_, value) in map.iter() {
                        out.push(DocNode::Value(value.clone()));
                    }
                }
                _ => {}
            },
        }
    }

    fn node_value(&mut self, node: &DocNode) -> LoroValue {
        match node {
            DocNode::DocRoot => self.state.get_deep_value(),
            DocNode::Container(idx) => self.state.get_value_by_idx(*idx),
            DocNode::Value(v) => v.clone(),
        }
    }

    fn evaluate_segment(&mut self, base: &DocNode, segment: &Segment, results: &mut DocNodeSet) {
        match segment {
            Segment::Root {} => {
                results.push(base.clone());
            }
            Segment::Child { left, selectors } => {
                if left.is_singular() && matches!(**left, Segment::Root {}) {
                    self.apply_selectors(base, selectors, results);
                } else {
                    let mut intermediate = DocNodeSet::new();
                    self.evaluate_segment(base, left, &mut intermediate);
                    for node in &intermediate {
                        self.apply_selectors(node, selectors, results);
                    }
                }
            }
            Segment::Recursive { left, selectors } => {
                if left.is_singular() && matches!(**left, Segment::Root {}) {
                    self.recursive_descent(base, selectors, results);
                } else {
                    let mut intermediate = DocNodeSet::new();
                    self.evaluate_segment(base, left, &mut intermediate);
                    for node in &intermediate {
                        self.recursive_descent(node, selectors, results);
                    }
                }
            }
        }
    }

    fn apply_selectors(
        &mut self,
        node: &DocNode,
        selectors: &[Selector],
        results: &mut DocNodeSet,
    ) {
        for sel in selectors {
            match sel {
                Selector::Name { name } => {
                    if let Some(child) = self.get_by_key(node, name) {
                        results.push(child);
                    }
                }
                Selector::Index { index } => {
                    let mut idx = *index;
                    if idx < 0 {
                        idx += self.length_for_path(node) as i64;
                    }
                    if idx >= 0 {
                        if let Some(child) = self.get_by_index(node, idx as isize) {
                            results.push(child);
                        }
                    }
                }
                Selector::Slice { start, stop, step } => {
                    let len = self.length_for_path(node) as i64;
                    let eff_start =
                        start.unwrap_or(if step.unwrap_or(1) > 0 { 0 } else { len - 1 });
                    let eff_stop =
                        stop.unwrap_or(if step.unwrap_or(1) > 0 { len } else { -len - 1 });
                    let eff_step = step.unwrap_or(1);

                    if eff_step == 0 {
                        continue;
                    }

                    let mut start_idx = if eff_start < 0 {
                        eff_start + len
                    } else {
                        eff_start
                    };
                    let mut stop_idx = if eff_stop < 0 {
                        eff_stop + len
                    } else {
                        eff_stop
                    };
                    start_idx = start_idx.max(0).min(len);
                    stop_idx = stop_idx.max(-1).min(len);

                    if eff_step > 0 {
                        let approx_count = ((stop_idx - start_idx) / eff_step).max(0) as usize;
                        results.reserve(approx_count);
                        let mut i = start_idx;
                        while i < stop_idx {
                            if let Some(child) = self.get_by_index(node, i as isize) {
                                results.push(child);
                            }
                            i += eff_step;
                        }
                    } else {
                        let approx_count = ((start_idx - stop_idx) / -eff_step).max(0) as usize;
                        results.reserve(approx_count);
                        let mut i = start_idx;
                        while i > stop_idx {
                            if let Some(child) = self.get_by_index(node, i as isize) {
                                results.push(child);
                            }
                            i += eff_step;
                        }
                    }
                }
                Selector::Wild {} => {
                    self.collect_children(node, results);
                }
                Selector::Filter { expression } => {
                    let mut children = DocNodeSet::new();
                    self.collect_children(node, &mut children);
                    for child in children {
                        if self.eval_filter_expr(&child, expression) {
                            results.push(child);
                        }
                    }
                }
            }
        }
    }

    fn recursive_descent(
        &mut self,
        node: &DocNode,
        selectors: &[Selector],
        results: &mut DocNodeSet,
    ) {
        self.apply_selectors(node, selectors, results);
        let mut children = DocNodeSet::new();
        self.collect_children(node, &mut children);
        for child in &children {
            self.recursive_descent(child, selectors, results);
        }
    }

    #[inline]
    fn single_relative_field(expr: &FilterExpression) -> Option<&str> {
        let FilterExpression::RelativeQuery { query } = expr else {
            return None;
        };
        let Segment::Child { left, selectors } = &query.segments else {
            return None;
        };
        if !matches!(**left, Segment::Root {}) || selectors.len() != 1 {
            return None;
        }
        match &selectors[0] {
            Selector::Name { name } => Some(name.as_str()),
            _ => None,
        }
    }

    fn try_compare_single_field_literal(
        &mut self,
        current: &DocNode,
        field: &str,
        op: &ComparisonOperator,
        rhs: &FilterExpression,
    ) -> Option<bool> {
        let DocNode::Container(idx) = current else {
            return None;
        };
        if idx.get_type() != ContainerType::Map {
            return None;
        }
        enum LiteralRef<'b> {
            Int(i64),
            Float(f64),
            Str(&'b str),
            Bool(bool),
            Null,
        }
        let lit = match rhs {
            FilterExpression::Int { value } => LiteralRef::Int(*value),
            FilterExpression::Float { value } => LiteralRef::Float(*value),
            FilterExpression::StringLiteral { value } => LiteralRef::Str(value.as_str()),
            FilterExpression::True_ {} => LiteralRef::Bool(true),
            FilterExpression::False_ {} => LiteralRef::Bool(false),
            FilterExpression::Null {} => LiteralRef::Null,
            FilterExpression::RootQuery { query } => {
                let key = query.as_ref() as *const Query as usize;
                let shared = if let Some(cached) = self.root_query_cache.get(&key) {
                    cached.clone()
                } else {
                    let mut query_results = DocNodeSet::new();
                    self.evaluate_segment(&DocNode::DocRoot, &query.segments, &mut query_results);
                    let shared = Arc::new(query_results);
                    self.root_query_cache.insert(key, shared.clone());
                    shared
                };
                if shared.is_empty() {
                    return Some(false);
                }
                if shared.len() == 1 {
                    if let DocNode::Value(rhs_val) = &shared[0] {
                        let mut handled = true;
                        let cmp = self.state.with_map_value_by_key(*idx, field, |val| {
                            if matches!(val, LoroValue::Binary(_) | LoroValue::Container(_)) {
                                handled = false;
                                return false;
                            }
                            compare_values(val, op, rhs_val)
                        });
                        if !handled {
                            return None;
                        }
                        return Some(cmp.unwrap_or(false));
                    }
                }
                return None;
            }
            _ => return None,
        };

        let mut handled = true;
        let cmp = self.state.with_map_value_by_key(*idx, field, |val| {
            if matches!(val, LoroValue::Binary(_) | LoroValue::Container(_)) {
                handled = false;
                return false;
            }
            match (val, &lit) {
                (LoroValue::I64(a), LiteralRef::Int(b)) => compare_i64(*a, op, *b),
                (LoroValue::Double(a), LiteralRef::Float(b)) => compare_nums(*a, op, *b),
                (LoroValue::Double(a), LiteralRef::Int(b)) => compare_nums(*a, op, *b as f64),
                (LoroValue::I64(a), LiteralRef::Float(b)) => compare_nums(*a as f64, op, *b),
                (LoroValue::String(a), LiteralRef::Str(b)) => compare_strs(a.as_ref(), op, b),
                (LoroValue::Bool(a), LiteralRef::Bool(b)) => compare_bools(*a, op, *b),
                (LoroValue::Null, LiteralRef::Null) => matches!(op, ComparisonOperator::Eq),
                _ => false,
            }
        });
        if !handled {
            return None;
        }
        Some(cmp.unwrap_or(false))
    }

    fn eval_filter_expr(&mut self, current: &DocNode, expr: &FilterExpression) -> bool {
        // Fast path for bare existence test `[?@.field]` on a map container.
        if let Some(field) = Self::single_relative_field(expr) {
            if let DocNode::Container(idx) = current {
                if idx.get_type() == ContainerType::Map {
                    return self
                        .state
                        .with_map_value_by_key(*idx, field, |_| true)
                        .is_some();
                }
            }
        }
        let v = self.eval_expr(current, expr);
        doc_to_logical(v)
    }

    fn eval_expr<'b>(&mut self, current: &DocNode, expr: &'b FilterExpression) -> DocExprValue<'b> {
        match expr {
            FilterExpression::True_ {} => DocExprValue::Bool(true),
            FilterExpression::False_ {} => DocExprValue::Bool(false),
            FilterExpression::Null {} => DocExprValue::Value(LoroValue::Null),
            FilterExpression::StringLiteral { value } => DocExprValue::Str(value.as_str()),
            FilterExpression::Int { value } => DocExprValue::Value(LoroValue::I64(*value)),
            FilterExpression::Float { value } => DocExprValue::Value(LoroValue::Double(*value)),
            FilterExpression::Array { values } => {
                let mut list = Vec::with_capacity(values.len());
                for val in values {
                    match self.eval_expr(current, val) {
                        DocExprValue::Value(v) => list.push(v),
                        DocExprValue::Str(s) => list.push(LoroValue::String(s.into())),
                        DocExprValue::Bool(b) => list.push(LoroValue::Bool(b)),
                        DocExprValue::Nodes(_) | DocExprValue::SharedNodes(_) => {
                            return DocExprValue::Value(LoroValue::Null);
                        }
                    }
                }
                DocExprValue::Value(LoroValue::List(list.into()))
            }
            FilterExpression::Not { expression } => {
                DocExprValue::Bool(!self.eval_filter_expr(current, expression))
            }
            FilterExpression::Logical {
                left,
                operator,
                right,
            } => {
                let l = self.eval_filter_expr(current, left);
                match operator {
                    LogicalOperator::And => {
                        if !l {
                            return DocExprValue::Bool(false);
                        }
                        DocExprValue::Bool(self.eval_filter_expr(current, right))
                    }
                    LogicalOperator::Or => {
                        if l {
                            return DocExprValue::Bool(true);
                        }
                        DocExprValue::Bool(self.eval_filter_expr(current, right))
                    }
                }
            }
            FilterExpression::Comparison {
                left,
                operator,
                right,
            } => {
                if let Some(field) = Self::single_relative_field(left) {
                    if let Some(res) =
                        self.try_compare_single_field_literal(current, field, operator, right)
                    {
                        return DocExprValue::Bool(res);
                    }
                }
                let l = self.eval_expr(current, left);
                let r = self.eval_expr(current, right);
                DocExprValue::Bool(self.compare_doc_expr(l, operator, r))
            }
            FilterExpression::RelativeQuery { query } => {
                let mut query_results = DocNodeSet::new();
                self.evaluate_segment(current, &query.segments, &mut query_results);
                DocExprValue::Nodes(query_results)
            }
            FilterExpression::RootQuery { query } => {
                let key = query.as_ref() as *const Query as usize;
                if let Some(cached) = self.root_query_cache.get(&key) {
                    return DocExprValue::SharedNodes(cached.clone());
                }
                let mut query_results = DocNodeSet::new();
                self.evaluate_segment(&DocNode::DocRoot, &query.segments, &mut query_results);
                let shared = Arc::new(query_results);
                self.root_query_cache.insert(key, shared.clone());
                DocExprValue::SharedNodes(shared)
            }
            FilterExpression::Function { name, args } => self.eval_function(current, name, args),
        }
    }

    fn eval_function<'b>(
        &mut self,
        current: &DocNode,
        name: &str,
        args: &'b [FilterExpression],
    ) -> DocExprValue<'b> {
        match name {
            "count" if args.len() == 1 => {
                let arg = self.eval_expr(current, &args[0]);
                match arg {
                    DocExprValue::Nodes(ns) => DocExprValue::Value(LoroValue::I64(ns.len() as i64)),
                    DocExprValue::SharedNodes(ns) => {
                        DocExprValue::Value(LoroValue::I64(ns.len() as i64))
                    }
                    _ => DocExprValue::Value(LoroValue::I64(0)),
                }
            }
            "length" if args.len() == 1 => {
                let arg = self.eval_expr(current, &args[0]);
                let len = match arg {
                    DocExprValue::Value(v) => match v {
                        LoroValue::List(l) => l.len(),
                        LoroValue::Map(m) => m.len(),
                        LoroValue::String(s) => s.len(),
                        _ => 0,
                    },
                    DocExprValue::Str(s) => s.len(),
                    _ => 0,
                };
                DocExprValue::Value(LoroValue::I64(len as i64))
            }
            "value" if args.len() == 1 => {
                let arg = self.eval_expr(current, &args[0]);
                match arg {
                    DocExprValue::Nodes(ns) if ns.len() == 1 => {
                        DocExprValue::Value(self.node_value(&ns[0]))
                    }
                    DocExprValue::SharedNodes(ns) if ns.len() == 1 => {
                        DocExprValue::Value(self.node_value(&ns[0]))
                    }
                    _ => DocExprValue::Value(LoroValue::Null),
                }
            }
            "match" => {
                self.unimplemented_panic.get_or_insert_with(|| {
                    "JSONPath function `match()` is declared but not implemented".into()
                });
                DocExprValue::Bool(false)
            }
            "search" => {
                self.unimplemented_panic.get_or_insert_with(|| {
                    "JSONPath function `search()` is declared but not implemented".into()
                });
                DocExprValue::Bool(false)
            }
            other => {
                self.unimplemented_panic.get_or_insert_with(|| {
                    format!(
                        "JSONPath function `{}` is declared but does not have an evaluator",
                        other
                    )
                });
                DocExprValue::Bool(false)
            }
        }
    }

    fn compare_node_slices(
        &mut self,
        ls: &[DocNode],
        op: &ComparisonOperator,
        rs: &[DocNode],
    ) -> bool {
        if ls.is_empty() || rs.is_empty() {
            return false;
        }
        let r_vals: SmallVec<[LoroValue; 1]> = rs.iter().map(|b| self.node_value(b)).collect();
        for a in ls {
            let a_val = self.node_value(a);
            if r_vals.iter().any(|b| compare_values(&a_val, op, b)) {
                return true;
            }
        }
        false
    }

    fn compare_nodes_with_str(&mut self, ls: &[DocNode], op: &ComparisonOperator, b: &str) -> bool {
        if ls.is_empty() || matches!(op, ComparisonOperator::In) {
            return false;
        }
        for a in ls {
            let a_val = self.node_value(a);
            if let LoroValue::String(s) = &a_val {
                if compare_strs(s.as_ref(), op, b) {
                    return true;
                }
            }
        }
        false
    }

    fn compare_str_with_nodes(&mut self, a: &str, op: &ComparisonOperator, rs: &[DocNode]) -> bool {
        if rs.is_empty() {
            return false;
        }
        for b in rs {
            let b_val = self.node_value(b);
            let matched = match op {
                ComparisonOperator::In => {
                    if let LoroValue::List(list) = &b_val {
                        list.iter()
                            .any(|item| matches!(item, LoroValue::String(s) if s.as_ref() == a))
                    } else {
                        false
                    }
                }
                _ => matches!(&b_val, LoroValue::String(s) if compare_strs(a, op, s.as_ref())),
            };
            if matched {
                return true;
            }
        }
        false
    }

    fn compare_doc_expr(
        &mut self,
        l: DocExprValue<'_>,
        op: &ComparisonOperator,
        r: DocExprValue<'_>,
    ) -> bool {
        match (l, r) {
            (DocExprValue::Str(a), DocExprValue::Str(b)) => compare_strs(a, op, b),
            (DocExprValue::Value(l), DocExprValue::Str(b)) => match op {
                ComparisonOperator::In => false,
                _ => match &l {
                    LoroValue::String(a) => compare_strs(a.as_ref(), op, b),
                    _ => false,
                },
            },
            (DocExprValue::Str(a), DocExprValue::Value(r)) => match op {
                ComparisonOperator::In => {
                    if let LoroValue::List(list) = &r {
                        list.iter()
                            .any(|item| matches!(item, LoroValue::String(s) if s.as_ref() == a))
                    } else {
                        false
                    }
                }
                _ => match &r {
                    LoroValue::String(b) => compare_strs(a, op, b.as_ref()),
                    _ => false,
                },
            },
            (DocExprValue::Value(l), DocExprValue::Value(r)) => compare_values(&l, op, &r),
            (DocExprValue::Value(l), DocExprValue::Bool(r)) => {
                compare_values(&l, op, &LoroValue::Bool(r))
            }
            (DocExprValue::Bool(l), DocExprValue::Value(r)) => {
                compare_values(&LoroValue::Bool(l), op, &r)
            }
            (DocExprValue::Bool(l), DocExprValue::Bool(r)) => compare_bools(l, op, r),
            (DocExprValue::Bool(_), DocExprValue::Str(_))
            | (DocExprValue::Str(_), DocExprValue::Bool(_)) => false,
            (DocExprValue::Nodes(ls), DocExprValue::Nodes(rs)) => {
                self.compare_node_slices(&ls, op, &rs)
            }
            (DocExprValue::Nodes(ls), DocExprValue::SharedNodes(rs)) => {
                self.compare_node_slices(&ls, op, &rs)
            }
            (DocExprValue::SharedNodes(ls), DocExprValue::Nodes(rs)) => {
                self.compare_node_slices(&ls, op, &rs)
            }
            (DocExprValue::SharedNodes(ls), DocExprValue::SharedNodes(rs)) => {
                self.compare_node_slices(&ls, op, &rs)
            }
            (DocExprValue::Nodes(ls), DocExprValue::Str(b)) => {
                self.compare_nodes_with_str(&ls, op, b)
            }
            (DocExprValue::SharedNodes(ls), DocExprValue::Str(b)) => {
                self.compare_nodes_with_str(&ls, op, b)
            }
            (DocExprValue::Str(a), DocExprValue::Nodes(rs)) => {
                self.compare_str_with_nodes(a, op, &rs)
            }
            (DocExprValue::Str(a), DocExprValue::SharedNodes(rs)) => {
                self.compare_str_with_nodes(a, op, &rs)
            }
            (DocExprValue::Nodes(ls), v) => {
                if ls.is_empty() {
                    return false;
                }
                let r_val = doc_other_value(&v);
                for a in &ls {
                    let a_val = self.node_value(a);
                    if compare_values(&a_val, op, &r_val) {
                        return true;
                    }
                }
                false
            }
            (DocExprValue::SharedNodes(ls), v) => {
                if ls.is_empty() {
                    return false;
                }
                let r_val = doc_other_value(&v);
                for a in ls.iter() {
                    let a_val = self.node_value(a);
                    if compare_values(&a_val, op, &r_val) {
                        return true;
                    }
                }
                false
            }
            (v, DocExprValue::Nodes(rs)) => {
                if rs.is_empty() {
                    return false;
                }
                let l_val = doc_other_value(&v);
                for b in &rs {
                    let b_val = self.node_value(b);
                    if compare_values(&l_val, op, &b_val) {
                        return true;
                    }
                }
                false
            }
            (v, DocExprValue::SharedNodes(rs)) => {
                if rs.is_empty() {
                    return false;
                }
                let l_val = doc_other_value(&v);
                for b in rs.iter() {
                    let b_val = self.node_value(b);
                    if compare_values(&l_val, op, &b_val) {
                        return true;
                    }
                }
                false
            }
        }
    }
}

#[inline(always)]
fn doc_to_logical(v: DocExprValue<'_>) -> bool {
    match v {
        DocExprValue::Bool(b) => b,
        DocExprValue::Str(s) => !s.is_empty(),
        DocExprValue::Value(v) => match v {
            LoroValue::Bool(b) => b,
            LoroValue::Null => false,
            LoroValue::String(s) => !s.is_empty(),
            LoroValue::I64(0) => false,
            LoroValue::I64(_) => true,
            LoroValue::Double(f) => f != 0.0 && !f.is_nan(),
            LoroValue::List(l) => !l.is_empty(),
            LoroValue::Map(m) => !m.is_empty(),
            _ => false,
        },
        DocExprValue::Nodes(ns) => !ns.is_empty(),
        DocExprValue::SharedNodes(ns) => !ns.is_empty(),
    }
}

#[inline(always)]
fn doc_other_value(v: &DocExprValue<'_>) -> LoroValue {
    match v {
        DocExprValue::Value(v) => v.clone(),
        DocExprValue::Str(s) => LoroValue::String((*s).into()),
        DocExprValue::Bool(b) => LoroValue::Bool(*b),
        _ => LoroValue::Null,
    }
}

fn evaluate_doc_parsed(doc: &LoroDoc, query: &ParsedJsonPath) -> Vec<ValueOrHandler> {
    let (nodes, unimplemented_panic) = {
        let mut state = doc.state.lock();
        let arena = doc.arena();
        let mut ctx = DocEvalCtx {
            state: &mut state,
            arena,
            root_query_cache: FxHashMap::default(),
            unimplemented_panic: None,
        };
        let mut results = DocNodeSet::new();
        ctx.evaluate_segment(&DocNode::DocRoot, &query.query.segments, &mut results);
        (results, ctx.unimplemented_panic)
    };
    if let Some(msg) = unimplemented_panic {
        unimplemented!("{msg}");
    }

    let arena = doc.arena();
    let mut out = Vec::with_capacity(nodes.len());
    for node in nodes {
        match node {
            DocNode::DocRoot => out.push(ValueOrHandler::Value(doc.get_deep_value())),
            DocNode::Container(idx) => {
                if let Some(cid) = arena.idx_to_id(idx) {
                    if let Some(h) = doc.get_handler(cid) {
                        out.push(ValueOrHandler::Handler(h));
                    }
                }
            }
            DocNode::Value(v) => out.push(ValueOrHandler::Value(v)),
        }
    }
    out
}

// Relative field queries usually yield zero or one node. Keep that common case
// inline while preserving arbitrary multi-node selectors and their order.
type NodeSet = SmallVec<[ValueOrHandler; 1]>;

enum ExprValue {
    Bool(bool),
    Value(LoroValue),
    Nodes(NodeSet),
}

pub fn evaluate_jsonpath(
    root: &dyn PathValue,
    jsonpath: &str,
) -> Result<Vec<ValueOrHandler>, JsonPathError> {
    let query = parse_cached(jsonpath)?;

    Ok(evaluate_parsed_jsonpath(root, &query))
}

/// Evaluate a reusable query without parsing it or retaining document values.
/// Every invocation traverses the supplied root and returns fresh owned results.
fn evaluate_parsed_jsonpath(root: &dyn PathValue, query: &ParsedJsonPath) -> Vec<ValueOrHandler> {
    let mut results = NodeSet::new();
    let mut root_cache = FxHashMap::default();
    evaluate_segment(root, &query.query.segments, &mut root_cache, &mut results);
    results.into_vec()
}

fn evaluate_segment(
    root: &dyn PathValue,
    segment: &Segment,
    root_cache: &mut FxHashMap<usize, NodeSet>,
    results: &mut NodeSet,
) {
    match segment {
        Segment::Root {} => {
            if let Ok(cloned) = root.clone_this() {
                results.push(cloned);
            }
        }
        Segment::Child { left, selectors } => {
            if left.is_singular() && matches!(**left, Segment::Root {}) {
                apply_selectors(root, root, selectors, root_cache, results);
            } else {
                let mut intermediate = NodeSet::new();
                evaluate_segment(root, left, root_cache, &mut intermediate);
                for node in intermediate {
                    apply_selectors(root, &node, selectors, root_cache, results);
                }
            }
        }
        Segment::Recursive { left, selectors } => {
            if left.is_singular() && matches!(**left, Segment::Root {}) {
                recursive_descent(root, root, selectors, root_cache, results);
            } else {
                let mut intermediate = NodeSet::new();
                evaluate_segment(root, left, root_cache, &mut intermediate);
                for node in intermediate {
                    recursive_descent(root, &node, selectors, root_cache, results);
                }
            }
        }
    }
}

fn apply_selectors(
    root: &dyn PathValue,
    node: &dyn PathValue,
    selectors: &[Selector],
    root_cache: &mut FxHashMap<usize, NodeSet>,
    results: &mut NodeSet,
) {
    for sel in selectors {
        match sel {
            Selector::Name { name } => {
                if let Some(child) = node.get_by_key(name) {
                    results.push(child);
                }
            }
            Selector::Index { index } => {
                let mut idx = *index;
                if idx < 0 {
                    idx += node.length_for_path() as i64;
                }
                if idx >= 0 {
                    if let Some(child) = node.get_by_index(idx as isize) {
                        results.push(child);
                    }
                }
            }
            Selector::Slice { start, stop, step } => {
                let len = node.length_for_path() as i64;
                let eff_start = start.unwrap_or(if step.unwrap_or(1) > 0 { 0 } else { len - 1 });
                let eff_stop = stop.unwrap_or(if step.unwrap_or(1) > 0 { len } else { -len - 1 });
                let eff_step = step.unwrap_or(1);

                if eff_step == 0 {
                    continue;
                }

                let mut start_idx = if eff_start < 0 {
                    eff_start + len
                } else {
                    eff_start
                };
                let mut stop_idx = if eff_stop < 0 {
                    eff_stop + len
                } else {
                    eff_stop
                };
                start_idx = start_idx.max(0).min(len);
                stop_idx = stop_idx.max(-1).min(len);

                // Pre-allocate if positive step for better perf
                if eff_step > 0 {
                    let approx_count = ((stop_idx - start_idx) / eff_step).max(0) as usize;
                    results.reserve(approx_count);
                    let mut i = start_idx;
                    while i < stop_idx {
                        if let Some(child) = node.get_by_index(i as isize) {
                            results.push(child);
                        }
                        i += eff_step;
                    }
                } else {
                    let approx_count = ((start_idx - stop_idx) / -eff_step).max(0) as usize;
                    results.reserve(approx_count);
                    let mut i = start_idx;
                    while i > stop_idx {
                        if let Some(child) = node.get_by_index(i as isize) {
                            results.push(child);
                        }
                        i += eff_step;
                    }
                }
            }
            Selector::Wild {} => {
                node.for_each_for_path(&mut |child| {
                    results.push(child);
                    ControlFlow::Continue(())
                });
            }
            Selector::Filter { expression } => {
                node.for_each_for_path(&mut |child| {
                    if eval_filter_expr(root, &child, expression, root_cache) {
                        results.push(child);
                    }
                    ControlFlow::Continue(())
                });
            }
        }
    }
}

fn recursive_descent(
    root: &dyn PathValue,
    node: &dyn PathValue,
    selectors: &[Selector],
    root_cache: &mut FxHashMap<usize, NodeSet>,
    results: &mut NodeSet,
) {
    // 1. apply selectors to the *current* node
    apply_selectors(root, node, selectors, root_cache, results);

    // 2. recurse into children
    node.for_each_for_path(&mut |child| {
        recursive_descent(root, &child, selectors, root_cache, results);
        ControlFlow::Continue(())
    });
}

fn eval_filter_expr(
    root: &dyn PathValue,
    current: &dyn PathValue,
    expr: &FilterExpression,
    root_cache: &mut FxHashMap<usize, NodeSet>,
) -> bool {
    to_logical(eval_expr(root, current, expr, root_cache))
}

fn eval_expr(
    root: &dyn PathValue,
    current: &dyn PathValue,
    expr: &FilterExpression,
    root_cache: &mut FxHashMap<usize, NodeSet>,
) -> ExprValue {
    match expr {
        FilterExpression::True_ {} => ExprValue::Bool(true),
        FilterExpression::False_ {} => ExprValue::Bool(false),
        FilterExpression::Null {} => ExprValue::Value(LoroValue::Null),
        FilterExpression::StringLiteral { value } => {
            ExprValue::Value(LoroValue::String(value.clone().into()))
        }
        FilterExpression::Int { value } => ExprValue::Value(LoroValue::I64(*value)),
        FilterExpression::Float { value } => ExprValue::Value(LoroValue::Double(*value)),
        FilterExpression::Array { values } => {
            let mut list = Vec::with_capacity(values.len());
            for val in values {
                match eval_expr(root, current, val, root_cache) {
                    ExprValue::Value(v) => list.push(v),
                    ExprValue::Bool(b) => list.push(LoroValue::Bool(b)),
                    ExprValue::Nodes(_) => return ExprValue::Value(LoroValue::Null),
                }
            }
            ExprValue::Value(LoroValue::List(list.into()))
        }
        FilterExpression::Not { expression } => ExprValue::Bool(!to_logical(eval_expr(
            root, current, expression, root_cache,
        ))),
        FilterExpression::Logical {
            left,
            operator,
            right,
        } => {
            // Short-circuit evaluation
            let l = to_logical(eval_expr(root, current, left, root_cache));
            match operator {
                LogicalOperator::And => {
                    if !l {
                        return ExprValue::Bool(false);
                    }
                    ExprValue::Bool(to_logical(eval_expr(root, current, right, root_cache)))
                }
                LogicalOperator::Or => {
                    if l {
                        return ExprValue::Bool(true);
                    }
                    ExprValue::Bool(to_logical(eval_expr(root, current, right, root_cache)))
                }
            }
        }
        FilterExpression::Comparison {
            left,
            operator,
            right,
        } => {
            let l = eval_expr(root, current, left, root_cache);
            let r = eval_expr(root, current, right, root_cache);
            ExprValue::Bool(compare_expr(l, operator, r))
        }
        FilterExpression::RelativeQuery { query } => {
            let mut query_results = NodeSet::new();
            evaluate_segment(current, &query.segments, root_cache, &mut query_results);
            ExprValue::Nodes(query_results)
        }
        FilterExpression::RootQuery { query } => {
            let key = query.as_ref() as *const Query as usize;
            if let Some(cached) = root_cache.get(&key) {
                return ExprValue::Nodes(cached.clone());
            }
            let mut query_results = NodeSet::new();
            evaluate_segment(root, &query.segments, root_cache, &mut query_results);
            root_cache.insert(key, query_results.clone());
            ExprValue::Nodes(query_results)
        }
        FilterExpression::Function { name, args } => {
            eval_function(root, current, name, args, root_cache)
        }
    }
}

#[inline]
fn eval_function(
    root: &dyn PathValue,
    current: &dyn PathValue,
    name: &str,
    args: &[FilterExpression],
    root_cache: &mut FxHashMap<usize, NodeSet>,
) -> ExprValue {
    match name {
        "count" if args.len() == 1 => {
            let arg = eval_expr(root, current, &args[0], root_cache);
            if let ExprValue::Nodes(ns) = arg {
                ExprValue::Value(LoroValue::I64(ns.len() as i64))
            } else {
                ExprValue::Value(LoroValue::I64(0))
            }
        }
        "length" if args.len() == 1 => {
            let arg = eval_expr(root, current, &args[0], root_cache);
            if let ExprValue::Value(v) = arg {
                let len = match v {
                    LoroValue::List(l) => l.len(),
                    LoroValue::Map(m) => m.len(),
                    LoroValue::String(s) => s.len(),
                    _ => 0,
                };
                ExprValue::Value(LoroValue::I64(len as i64))
            } else {
                ExprValue::Value(LoroValue::I64(0))
            }
        }
        "value" if args.len() == 1 => {
            let arg = eval_expr(root, current, &args[0], root_cache);
            if let ExprValue::Nodes(ns) = arg {
                if ns.len() == 1 {
                    match &ns[0] {
                        ValueOrHandler::Value(v) => ExprValue::Value(v.clone()),
                        ValueOrHandler::Handler(h) => ExprValue::Value(h.get_value()),
                    }
                } else {
                    ExprValue::Value(LoroValue::Null)
                }
            } else {
                ExprValue::Value(LoroValue::Null)
            }
        }
        "match" => {
            unimplemented!("JSONPath function `match()` is declared but not implemented");
        }
        "search" => {
            unimplemented!("JSONPath function `search()` is declared but not implemented");
        }
        other => {
            unimplemented!(
                "JSONPath function `{}` is declared but does not have an evaluator",
                other
            );
        }
    }
}

#[inline(always)]
fn to_logical(v: ExprValue) -> bool {
    match v {
        ExprValue::Bool(b) => b,
        ExprValue::Value(v) => match v {
            LoroValue::Bool(b) => b,
            LoroValue::Null => false,
            LoroValue::String(s) => !s.is_empty(),
            LoroValue::I64(0) => false,
            LoroValue::I64(_) => true,
            LoroValue::Double(f) => f != 0.0 && !f.is_nan(),
            LoroValue::List(l) => !l.is_empty(),
            LoroValue::Map(m) => !m.is_empty(),
            _ => false,
        },
        ExprValue::Nodes(ns) => !ns.is_empty(),
    }
}

#[inline]
fn compare_expr(l: ExprValue, op: &ComparisonOperator, r: ExprValue) -> bool {
    match (l, r) {
        (ExprValue::Value(l), ExprValue::Value(r)) => compare_values(&l, op, &r),
        (ExprValue::Value(l), ExprValue::Bool(r)) => compare_values(&l, op, &LoroValue::Bool(r)),
        (ExprValue::Bool(l), ExprValue::Value(r)) => compare_values(&LoroValue::Bool(l), op, &r),
        (ExprValue::Bool(l), ExprValue::Bool(r)) => compare_bools(l, op, r),
        (ExprValue::Nodes(ls), ExprValue::Nodes(rs)) => {
            // Optimized: check if either is empty first
            if ls.is_empty() || rs.is_empty() {
                return false;
            }
            ls.iter().any(|a| {
                let a_val = get_value(a);
                rs.iter().any(|b| compare_values(&a_val, op, &get_value(b)))
            })
        }
        (ExprValue::Nodes(ls), v) => {
            if ls.is_empty() {
                return false;
            }
            let r_val = get_other_value(&v);
            ls.iter().any(|a| compare_values(&get_value(a), op, &r_val))
        }
        (v, ExprValue::Nodes(rs)) => {
            if rs.is_empty() {
                return false;
            }
            let l_val = get_other_value(&v);
            rs.iter().any(|b| compare_values(&l_val, op, &get_value(b)))
        }
    }
}

#[inline(always)]
fn compare_values(l: &LoroValue, op: &ComparisonOperator, r: &LoroValue) -> bool {
    match op {
        ComparisonOperator::In => {
            if let LoroValue::List(list) = r {
                list.iter()
                    .any(|item| compare_values(l, &ComparisonOperator::Eq, item))
            } else {
                false
            }
        }
        _ => match (l, r) {
            (LoroValue::Double(a), LoroValue::Double(b)) => compare_nums(*a, op, *b),
            (LoroValue::I64(a), LoroValue::I64(b)) => compare_i64(*a, op, *b),
            (LoroValue::Double(a), LoroValue::I64(b)) => compare_nums(*a, op, *b as f64),
            (LoroValue::I64(a), LoroValue::Double(b)) => compare_nums(*a as f64, op, *b),
            (LoroValue::String(a), LoroValue::String(b)) => {
                compare_strs(a.as_ref(), op, b.as_ref())
            }
            (LoroValue::Bool(a), LoroValue::Bool(b)) => compare_bools(*a, op, *b),
            (LoroValue::Null, LoroValue::Null) => matches!(op, ComparisonOperator::Eq),
            _ => false,
        },
    }
}

#[inline(always)]
fn compare_i64(a: i64, op: &ComparisonOperator, b: i64) -> bool {
    match op {
        ComparisonOperator::Eq => a == b,
        ComparisonOperator::Ne => a != b,
        ComparisonOperator::Lt => a < b,
        ComparisonOperator::Le => a <= b,
        ComparisonOperator::Gt => a > b,
        ComparisonOperator::Ge => a >= b,
        _ => false,
    }
}

#[inline(always)]
fn compare_nums(a: f64, op: &ComparisonOperator, b: f64) -> bool {
    match op {
        ComparisonOperator::Eq => (a - b).abs() < f64::EPSILON,
        ComparisonOperator::Ne => (a - b).abs() >= f64::EPSILON,
        ComparisonOperator::Lt => a < b,
        ComparisonOperator::Le => a <= b,
        ComparisonOperator::Gt => a > b,
        ComparisonOperator::Ge => a >= b,
        _ => false,
    }
}

#[inline(always)]
fn compare_strs(a: &str, op: &ComparisonOperator, b: &str) -> bool {
    match op {
        ComparisonOperator::Eq => a == b,
        ComparisonOperator::Ne => a != b,
        ComparisonOperator::Lt => a < b,
        ComparisonOperator::Le => a <= b,
        ComparisonOperator::Gt => a > b,
        ComparisonOperator::Ge => a >= b,
        ComparisonOperator::Contains => a.contains(b),
        _ => false,
    }
}

#[inline(always)]
fn compare_bools(a: bool, op: &ComparisonOperator, b: bool) -> bool {
    match op {
        ComparisonOperator::Eq => a == b,
        ComparisonOperator::Ne => a != b,
        _ => false,
    }
}

#[inline(always)]
fn get_value(node: &ValueOrHandler) -> LoroValue {
    match node {
        ValueOrHandler::Value(v) => v.clone(),
        ValueOrHandler::Handler(h) => h.get_value(),
    }
}

#[inline(always)]
fn get_other_value(v: &ExprValue) -> LoroValue {
    match v {
        ExprValue::Value(v) => v.clone(),
        ExprValue::Bool(b) => LoroValue::Bool(*b),
        _ => LoroValue::Null,
    }
}

// Implement necessary trait bounds for PathValue
pub trait PathValue {
    fn get_by_key(&self, key: &str) -> Option<ValueOrHandler>;
    fn get_by_index(&self, index: isize) -> Option<ValueOrHandler>;
    fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>);
    fn length_for_path(&self) -> usize;
    fn get_child_by_id(&self, id: ContainerID) -> Option<Handler>;
    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError>;
}

// Implement PathValue for ValueOrHandler
impl PathValue for ValueOrHandler {
    fn get_by_key(&self, key: &str) -> Option<ValueOrHandler> {
        match self {
            ValueOrHandler::Value(v) => v.get_by_key(key).cloned().map(ValueOrHandler::Value),
            ValueOrHandler::Handler(h) => h.get_by_key(key),
        }
    }

    fn get_by_index(&self, index: isize) -> Option<ValueOrHandler> {
        match self {
            ValueOrHandler::Value(v) => v.get_by_index(index).cloned().map(ValueOrHandler::Value),
            ValueOrHandler::Handler(h) => h.get_by_index(index),
        }
    }

    fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
        match self {
            ValueOrHandler::Value(v) => v.for_each_for_path(f),
            ValueOrHandler::Handler(h) => h.for_each_for_path(f),
        }
    }

    fn length_for_path(&self) -> usize {
        match self {
            ValueOrHandler::Value(v) => v.length_for_path(),
            ValueOrHandler::Handler(h) => h.length_for_path(),
        }
    }

    fn get_child_by_id(&self, id: ContainerID) -> Option<Handler> {
        match self {
            ValueOrHandler::Handler(h) => h.get_child_by_id(id),
            _ => None,
        }
    }

    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError> {
        match self {
            ValueOrHandler::Value(v) => Ok(ValueOrHandler::Value(v.clone())),
            ValueOrHandler::Handler(h) => Ok(ValueOrHandler::Handler(h.clone())),
        }
    }
}

// Implement PathValue for LoroDoc
impl PathValue for LoroDoc {
    fn get_by_key(&self, key: &str) -> Option<ValueOrHandler> {
        // JSONPath names are literal keys, not slash-separated document paths.
        self.get_by_path(&[crate::event::Index::Key(key.into())])
    }

    fn get_by_index(&self, _index: isize) -> Option<ValueOrHandler> {
        None // LoroDoc doesn't support index-based access
    }

    fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
        let roots = self.state.lock().preferred_root_containers();
        let arena = self.arena();
        for c in roots {
            let cid = arena.idx_to_id(c).unwrap();
            let h = self.get_handler(cid).unwrap();
            if f(ValueOrHandler::Handler(h)) == ControlFlow::Break(()) {
                break;
            }
        }
    }

    fn length_for_path(&self) -> usize {
        self.state.lock().preferred_root_containers().len()
    }

    fn get_child_by_id(&self, id: ContainerID) -> Option<Handler> {
        self.get_handler(id)
    }

    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError> {
        Ok(ValueOrHandler::Value(self.get_deep_value()))
    }
}

// Implement PathValue for Handler
impl PathValue for Handler {
    fn get_by_key(&self, key: &str) -> Option<ValueOrHandler> {
        match self {
            Handler::Map(h) => h.get_by_key(key),
            Handler::Tree(h) => h.get_by_key(key),
            _ => None,
        }
    }

    fn get_by_index(&self, index: isize) -> Option<ValueOrHandler> {
        match self {
            Handler::List(h) => h.get_by_index(index),
            Handler::MovableList(h) => h.get_by_index(index),
            _ => None,
        }
    }

    fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
        match self {
            Handler::Map(h) => h.for_each_for_path(f),
            Handler::List(h) => h.for_each_for_path(f),
            Handler::MovableList(h) => h.for_each_for_path(f),
            Handler::Tree(h) => h.for_each_for_path(f),
            _ => {}
        }
    }

    fn length_for_path(&self) -> usize {
        match self {
            Handler::Map(h) => h.length_for_path(),
            Handler::List(h) => h.length_for_path(),
            Handler::MovableList(h) => h.length_for_path(),
            Handler::Tree(h) => h.length_for_path(),
            Handler::Text(h) => h.length_for_path(),
            _ => 0,
        }
    }

    fn get_child_by_id(&self, id: ContainerID) -> Option<Handler> {
        match self {
            Handler::Map(h) => h.get_child_by_id(id),
            Handler::List(h) => h.get_child_by_id(id),
            Handler::MovableList(h) => h.get_child_by_id(id),
            Handler::Tree(h) => h.get_child_by_id(id),
            _ => None,
        }
    }

    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError> {
        Ok(ValueOrHandler::Handler(self.clone()))
    }
}

// Implementations for specific handlers
impl PathValue for MapHandler {
    fn get_by_key(&self, key: &str) -> Option<ValueOrHandler> {
        self.get_(key)
    }

    fn get_by_index(&self, _index: isize) -> Option<ValueOrHandler> {
        None
    }

    fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
        let mut done = false;
        self.for_each_value_for_path(|v| {
            if done {
                return;
            }

            if let ControlFlow::Break(_) = f(v) {
                done = true;
            }
        });
    }

    fn length_for_path(&self) -> usize {
        self.len()
    }

    fn get_child_by_id(&self, id: ContainerID) -> Option<Handler> {
        self.get_child_handler(id.to_string().as_str()).ok()
    }

    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError> {
        Ok(ValueOrHandler::Handler(Handler::Map(self.clone())))
    }
}

impl PathValue for ListHandler {
    fn get_by_key(&self, _key: &str) -> Option<ValueOrHandler> {
        None
    }

    fn get_by_index(&self, index: isize) -> Option<ValueOrHandler> {
        if index < 0 {
            self.get_(self.len() - (-index) as usize)
        } else {
            self.get_(index as usize)
        }
    }

    fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
        let mut done = false;
        self.for_each(|v| {
            if done {
                return;
            }

            if let ControlFlow::Break(_) = f(v) {
                done = true;
            }
        });
    }

    fn length_for_path(&self) -> usize {
        self.len()
    }

    fn get_child_by_id(&self, _id: ContainerID) -> Option<Handler> {
        unimplemented!()
    }

    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError> {
        Ok(ValueOrHandler::Handler(Handler::List(self.clone())))
    }
}

impl PathValue for MovableListHandler {
    fn get_by_key(&self, _key: &str) -> Option<ValueOrHandler> {
        None
    }

    fn get_by_index(&self, index: isize) -> Option<ValueOrHandler> {
        if index < 0 {
            if self.len() > (-index) as usize {
                self.get_(self.len() - (-index) as usize)
            } else {
                None
            }
        } else {
            self.get_(index as usize)
        }
    }

    fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
        let mut done = false;
        self.for_each(|v| {
            if done {
                return;
            }

            if let ControlFlow::Break(_) = f(v) {
                done = true;
            }
        })
    }

    fn length_for_path(&self) -> usize {
        self.len()
    }

    fn get_child_by_id(&self, _id: ContainerID) -> Option<Handler> {
        unimplemented!()
    }

    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError> {
        Ok(ValueOrHandler::Handler(Handler::MovableList(self.clone())))
    }
}

impl PathValue for TextHandler {
    fn get_by_key(&self, _key: &str) -> Option<ValueOrHandler> {
        None
    }

    fn get_by_index(&self, _index: isize) -> Option<ValueOrHandler> {
        None
    }

    fn for_each_for_path(&self, _f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
        // TextHandler doesn't have children to iterate over
    }

    fn length_for_path(&self) -> usize {
        self.len_unicode()
    }

    fn get_child_by_id(&self, _id: ContainerID) -> Option<Handler> {
        None
    }

    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError> {
        Ok(ValueOrHandler::Handler(Handler::Text(self.clone())))
    }
}

impl PathValue for TreeHandler {
    fn get_by_key(&self, _key: &str) -> Option<ValueOrHandler> {
        None
    }

    fn get_by_index(&self, _index: isize) -> Option<ValueOrHandler> {
        None
    }

    fn for_each_for_path(&self, _f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
        unimplemented!()
    }

    fn length_for_path(&self) -> usize {
        unimplemented!()
    }

    fn get_child_by_id(&self, _id: ContainerID) -> Option<Handler> {
        unimplemented!()
    }

    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError> {
        Ok(ValueOrHandler::Handler(Handler::Tree(self.clone())))
    }
}

impl PathValue for LoroValue {
    fn get_by_key(&self, key: &str) -> Option<ValueOrHandler> {
        match self {
            LoroValue::Map(map) => map.get(key).map(|v| ValueOrHandler::Value(v.clone())),
            _ => None,
        }
    }

    fn get_by_index(&self, index: isize) -> Option<ValueOrHandler> {
        match self {
            LoroValue::List(list) => {
                let index = if index < 0 {
                    if list.len() > (-index) as usize {
                        list.len() - (-index) as usize
                    } else {
                        return None;
                    }
                } else {
                    index as usize
                };
                list.get(index).map(|v| ValueOrHandler::Value(v.clone()))
            }
            _ => None,
        }
    }

    fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
        match self {
            LoroValue::List(list) => {
                for item in list.iter() {
                    if let ControlFlow::Break(_) = f(ValueOrHandler::Value(item.clone())) {
                        break;
                    }
                }
            }
            LoroValue::Map(map) => {
                for (_, value) in map.iter() {
                    if let ControlFlow::Break(_) = f(ValueOrHandler::Value(value.clone())) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    fn length_for_path(&self) -> usize {
        match self {
            LoroValue::List(list) => list.len(),
            LoroValue::Map(map) => map.len(),
            LoroValue::String(s) => s.len(),
            _ => 0,
        }
    }

    fn get_child_by_id(&self, _id: ContainerID) -> Option<Handler> {
        None
    }

    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError> {
        Ok(ValueOrHandler::Value(self.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ListHandler, LoroDoc, LoroValue, MapHandler};

    mod value_iteration_contract {
        use super::*;

        fn ordered_public_values(map: &MapHandler) -> Vec<LoroValue> {
            let mut values = Vec::new();
            map.for_each(|_, value| values.push(get_value(&value)));
            values
        }

        fn ordered_path_values(map: &MapHandler) -> Vec<LoroValue> {
            let mut values = Vec::new();
            map.for_each_for_path(&mut |value| {
                values.push(get_value(&value));
                ControlFlow::Continue(())
            });
            values
        }

        fn fixture(n: usize) -> (LoroDoc, MapHandler) {
            let doc = LoroDoc::new_auto_commit();
            doc.set_peer_id(1).unwrap();
            let map = doc.get_map("scope");
            for index in 0..n {
                map.insert(&format!("κ/{index:02}"), index as i64).unwrap();
            }
            (doc, map)
        }

        #[test]
        fn ordered_mixed_map_values_match_public_iteration() {
            for n in [0, 1, 16] {
                let (_doc, map) = fixture(n);
                if n > 1 {
                    map.insert("raw", loro_common::loro_value!({"x": [1, true, "v"]}))
                        .unwrap();
                    map.insert_container("normal", MapHandler::new_detached())
                        .unwrap()
                        .insert("x", 2)
                        .unwrap();
                    map.ensure_mergeable_map("merge")
                        .unwrap()
                        .insert("x", 3)
                        .unwrap();
                    let wrong_key = loro_common::mergeable_marker(
                        &map.id(),
                        "original-key",
                        loro_common::ContainerType::Map,
                    );
                    let wrong_parent = loro_common::mergeable_marker(
                        &ContainerID::new_root("other", loro_common::ContainerType::Map),
                        "wrong-parent",
                        loro_common::ContainerType::Map,
                    );
                    map.insert("wrong-key", wrong_key.clone()).unwrap();
                    map.insert("wrong-parent", wrong_parent.clone()).unwrap();
                    assert_eq!(get_value(&map.get_("wrong-key").unwrap()), wrong_key);
                    assert_eq!(get_value(&map.get_("wrong-parent").unwrap()), wrong_parent);
                }
                assert_eq!(ordered_path_values(&map), ordered_public_values(&map));
            }
        }

        #[test]
        fn attached_iteration_snapshots_scalars_before_reentrant_edits() {
            let (doc, map) = fixture(0);
            map.insert("alpha", 1).unwrap();
            map.insert("beta", 2).unwrap();
            map.insert("gamma", 3).unwrap();
            let expected = ordered_public_values(&map);
            let mut seen = Vec::new();
            map.for_each_for_path(&mut |value| {
                if seen.is_empty() {
                    map.insert("alpha", 100).unwrap();
                    map.delete("beta").unwrap();
                    map.insert("later", 9).unwrap();
                }
                seen.push(get_value(&value));
                ControlFlow::Continue(())
            });
            assert_eq!(seen, expected);
            assert_eq!(get_value(&map.get_("later").unwrap()), LoroValue::I64(9));
            assert!(map.get_("beta").is_none());
            drop(doc);
        }

        #[test]
        fn child_handlers_remain_live_during_iteration() {
            let (_doc, map) = fixture(0);
            let normal = map
                .insert_container("normal", MapHandler::new_detached())
                .unwrap();
            let merged = map.ensure_mergeable_map("merge").unwrap();
            normal.insert("fresh", false).unwrap();
            merged.insert("fresh", false).unwrap();
            let mut seen = Vec::new();
            map.for_each_for_path(&mut |value| {
                normal.insert("fresh", true).unwrap();
                merged.insert("fresh", true).unwrap();
                match &value {
                    ValueOrHandler::Handler(handler) => seen.push(handler.id()),
                    _ => panic!("child must remain a translated handler"),
                }
                assert_eq!(
                    get_value(&value).get_by_key("fresh"),
                    Some(&LoroValue::Bool(true))
                );
                ControlFlow::Continue(())
            });
            assert_eq!(seen.len(), 2);
            assert!(seen.contains(&normal.id()) && seen.contains(&merged.id()));
        }

        #[test]
        fn break_and_panic_keep_attached_document_usable() {
            let (doc, map) = fixture(16);
            let before = (doc.oplog_vv(), doc.state_vv());
            let mut count = 0;
            map.for_each_for_path(&mut |_| {
                count += 1;
                ControlFlow::Break(())
            });
            assert_eq!(count, 1);
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                map.for_each_for_path(&mut |_| -> ControlFlow<()> {
                    panic!("iteration callback probe")
                });
            }));
            assert!(caught.is_err());
            assert_eq!((doc.oplog_vv(), doc.state_vv()), before);
            map.insert("after", 7).unwrap();
            assert_eq!(get_value(&map.get_("after").unwrap()), LoroValue::I64(7));
        }

        #[test]
        fn detached_iteration_keeps_value_order_and_break() {
            for n in [0, 1, 16] {
                let map = MapHandler::new_detached();
                for index in 0..n {
                    map.insert(&format!("key{index}"), index as i64).unwrap();
                }
                assert_eq!(ordered_path_values(&map), ordered_public_values(&map));
                let mut count = 0;
                map.for_each_for_path(&mut |_| {
                    count += 1;
                    ControlFlow::Break(())
                });
                assert_eq!(count, usize::from(n > 0));
            }
        }

        #[test]
        fn independent_restores_keep_cold_warm_and_edited_parity() {
            let (source, _) = fixture(16);
            let bytes = source
                .export(crate::encoding::ExportMode::Snapshot)
                .unwrap();
            for limit in [0, 8] {
                for preparation in 0..3 {
                    let restore = || {
                        let doc = LoroDoc::new_auto_commit();
                        doc.set_peer_id(2).unwrap();
                        doc.import(&bytes).unwrap();
                        doc.set_decoded_value_cache_limit(limit);
                        let map = doc.get_map("scope");
                        if preparation > 0 {
                            assert!(map.get_("κ/00").is_some());
                        }
                        if preparation > 1 {
                            map.insert("local", 7).unwrap();
                        }
                        (doc, map)
                    };
                    let (expected_doc, expected_map) = restore();
                    let (actual_doc, actual_map) = restore();
                    let expected_versions = (expected_doc.oplog_vv(), expected_doc.state_vv());
                    let actual_versions = (actual_doc.oplog_vv(), actual_doc.state_vv());
                    let expected = ordered_public_values(&expected_map);
                    assert_eq!(ordered_path_values(&actual_map), expected);
                    assert_eq!(
                        (expected_doc.oplog_vv(), expected_doc.state_vv()),
                        expected_versions
                    );
                    assert_eq!(
                        (actual_doc.oplog_vv(), actual_doc.state_vv()),
                        actual_versions
                    );
                }
            }
        }
    }

    fn setup_test_doc() -> LoroDoc {
        let doc = LoroDoc::new();
        doc.start_auto_commit();
        let store = doc.get_map("store");
        let books = store
            .insert_container("books", ListHandler::new_detached())
            .unwrap();

        // Book 1: 1984
        let book = books
            .insert_container(0, MapHandler::new_detached())
            .unwrap();
        book.insert("title", "1984").unwrap();
        book.insert("author", "George Orwell").unwrap();
        book.insert("price", 10).unwrap();
        book.insert("available", true).unwrap();
        book.insert("isbn", "978-0451524935").unwrap();

        // Book 2: Animal Farm
        let book = books
            .insert_container(1, MapHandler::new_detached())
            .unwrap();
        book.insert("title", "Animal Farm").unwrap();
        book.insert("author", "George Orwell").unwrap();
        book.insert("price", 8).unwrap();
        book.insert("available", true).unwrap();

        // Book 3: Brave New World
        let book = books
            .insert_container(2, MapHandler::new_detached())
            .unwrap();
        book.insert("title", "Brave New World").unwrap();
        book.insert("author", "Aldous Huxley").unwrap();
        book.insert("price", 12).unwrap();
        book.insert("available", false).unwrap();
        book.insert("isbn", "978-0060850524").unwrap();

        // Book 4: Fahrenheit 451
        let book = books
            .insert_container(3, MapHandler::new_detached())
            .unwrap();
        book.insert("title", "Fahrenheit 451").unwrap();
        book.insert("author", "Ray Bradbury").unwrap();
        book.insert("price", 9).unwrap();
        book.insert("available", true).unwrap();
        book.insert("isbn", "978-1451673319").unwrap();

        // Book 5: The Great Gatsby
        let book = books
            .insert_container(4, MapHandler::new_detached())
            .unwrap();
        book.insert("title", "The Great Gatsby").unwrap();
        book.insert("author", "F. Scott Fitzgerald").unwrap();
        book.insert("price", LoroValue::Null).unwrap();
        book.insert("available", true).unwrap();

        // Book 6: To Kill a Mockingbird
        let book = books
            .insert_container(5, MapHandler::new_detached())
            .unwrap();
        book.insert("title", "To Kill a Mockingbird").unwrap();
        book.insert("author", "Harper Lee").unwrap();
        book.insert("price", 11).unwrap();
        book.insert("available", true).unwrap();

        // Book 7: The Catcher in the Rye
        let book = books
            .insert_container(6, MapHandler::new_detached())
            .unwrap();
        book.insert("title", "The Catcher in the Rye").unwrap();
        book.insert("author", "J.D. Salinger").unwrap();
        book.insert("price", 10).unwrap();
        book.insert("available", false).unwrap();

        // Book 8: Lord of the Flies
        let book = books
            .insert_container(7, MapHandler::new_detached())
            .unwrap();
        book.insert("title", "Lord of the Flies").unwrap();
        book.insert("author", "William Golding").unwrap();
        book.insert("price", 9).unwrap();
        book.insert("available", true).unwrap();

        // Book 9: Pride and Prejudice
        let book = books
            .insert_container(8, MapHandler::new_detached())
            .unwrap();
        book.insert("title", "Pride and Prejudice").unwrap();
        book.insert("author", "Jane Austen").unwrap();
        book.insert("price", 7).unwrap();
        book.insert("available", true).unwrap();

        // Book 10: The Hobbit
        let book = books
            .insert_container(9, MapHandler::new_detached())
            .unwrap();
        book.insert("title", "The Hobbit").unwrap();
        book.insert("author", "J.R.R. Tolkien").unwrap();
        book.insert("price", 14).unwrap();
        book.insert("available", true).unwrap();

        // Additional metadata
        store.insert("featured_author", "George Orwell").unwrap();
        let featured_authors = store
            .insert_container("featured_authors", ListHandler::new_detached())
            .unwrap();
        featured_authors.push("George Orwell").unwrap();
        featured_authors.push("Aldous Huxley").unwrap();
        featured_authors.push("Ray Bradbury").unwrap();
        store.insert("min_price", 10).unwrap();
        doc
    }

    mod jsonpath_selectors {
        use super::*;

        #[test]
        fn handles_child_selectors() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[0].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 1);
            assert_eq!(
                &**result[0].as_value().unwrap().as_string().unwrap(),
                "1984"
            );
            Ok(())
        }

        #[test]
        fn handles_wildcard_selector() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[*].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 10);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec![
                "1984",
                "Animal Farm",
                "Brave New World",
                "Fahrenheit 451",
                "The Great Gatsby",
                "To Kill a Mockingbird",
                "The Catcher in the Rye",
                "Lord of the Flies",
                "Pride and Prejudice",
                "The Hobbit",
            ];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn handles_recursive_descent() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$..title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 10);
            Ok(())
        }

        #[test]
        fn handles_quoted_keys() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store['books'][0]['title']";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 1);
            assert_eq!(
                &**result[0].as_value().unwrap().as_string().unwrap(),
                "1984"
            );
            Ok(())
        }
    }

    mod string_filters {
        use super::*;

        #[test]
        fn filters_by_exact_string_match() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.title == '1984')].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 1);
            assert_eq!(
                &**result[0].as_value().unwrap().as_string().unwrap(),
                "1984"
            );
            Ok(())
        }

        #[test]
        fn filters_by_string_contains() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.title contains 'Farm')].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 1);
            assert_eq!(
                &**result[0].as_value().unwrap().as_string().unwrap(),
                "Animal Farm"
            );
            Ok(())
        }

        #[test]
        fn filters_by_recursive_string_match() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$..[?(@.author contains 'Orwell')].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 2);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec!["1984", "Animal Farm"];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }
    }

    mod logical_operators {
        use super::*;

        #[test]
        fn filters_with_and_operator() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.author == 'George Orwell' && @.price < 10)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 1);
            assert_eq!(
                &**result[0].as_value().unwrap().as_string().unwrap(),
                "Animal Farm"
            );
            Ok(())
        }

        #[test]
        fn filters_with_or_operator() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.author == 'George Orwell' || @.price >= 10)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 6);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec![
                "1984",
                "Animal Farm",
                "Brave New World",
                "To Kill a Mockingbird",
                "The Catcher in the Rye",
                "The Hobbit",
            ];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn filters_with_complex_and_or_combination() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.author == 'George Orwell' && (@.price < 10 || @.available == true))].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 2);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec!["1984", "Animal Farm"];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn filters_with_not_operator() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(!(@.available == false))].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 8);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec![
                "1984",
                "Animal Farm",
                "Fahrenheit 451",
                "The Great Gatsby",
                "To Kill a Mockingbird",
                "Lord of the Flies",
                "Pride and Prejudice",
                "The Hobbit",
            ];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }
    }

    mod in_operator {
        use super::*;

        #[test]
        fn filters_by_author_in_list() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.author in ['George Orwell', 'Jane Austen'])].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 3);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec!["1984", "Animal Farm", "Pride and Prejudice"];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn filters_by_price_in_list() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.price in [7, 10, 14])].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 4);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec![
                "1984",
                "Pride and Prejudice",
                "The Catcher in the Rye",
                "The Hobbit",
            ];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn filters_with_in_operator_and_null_values() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.price in [null, 9])].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 3);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec!["Fahrenheit 451", "Lord of the Flies", "The Great Gatsby"];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn filters_with_in_operator_in_recursive_descent() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$..[?(@.author in ['George Orwell', 'Ray Bradbury'])].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 3);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec!["1984", "Animal Farm", "Fahrenheit 451"];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn filters_with_root_list_in() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.author in $.store.featured_authors)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 4);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec!["1984", "Animal Farm", "Brave New World", "Fahrenheit 451"];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }
    }

    mod union_and_slice_operations {
        use super::*;

        #[test]
        fn handles_union_indexes() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[0,2].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 2);
            assert_eq!(
                &**result[0].as_value().unwrap().as_string().unwrap(),
                "1984"
            );
            assert_eq!(
                &**result[1].as_value().unwrap().as_string().unwrap(),
                "Brave New World"
            );
            Ok(())
        }

        #[test]
        fn handles_union_keys() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[0]['title','author']";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 2);
            assert_eq!(
                &**result[0].as_value().unwrap().as_string().unwrap(),
                "1984"
            );
            assert_eq!(
                &**result[1].as_value().unwrap().as_string().unwrap(),
                "George Orwell"
            );
            Ok(())
        }

        #[test]
        fn handles_union_with_negative_indexes() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[-2,-1].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 2);
            assert_eq!(
                &**result[0].as_value().unwrap().as_string().unwrap(),
                "Pride and Prejudice"
            );
            assert_eq!(
                &**result[1].as_value().unwrap().as_string().unwrap(),
                "The Hobbit"
            );
            Ok(())
        }

        #[test]
        fn handles_basic_slice() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[0:3].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 3);
            let titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            assert_eq!(titles, vec!["1984", "Animal Farm", "Brave New World"]);
            Ok(())
        }

        #[test]
        fn handles_slice_with_step() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[0:5:2].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 3);
            let titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            assert_eq!(titles, vec!["1984", "Brave New World", "The Great Gatsby"]);
            Ok(())
        }

        #[test]
        fn handles_negative_slice() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[-2:].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 2);
            let titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            assert_eq!(titles, vec!["Pride and Prejudice", "The Hobbit"]);
            Ok(())
        }
    }

    mod complex_and_recursive_filters {
        use super::*;

        #[test]
        fn filters_with_multiple_conditions() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.price >= 10 && @.available == true && @.title contains '1984')].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 1);
            assert_eq!(
                &**result[0].as_value().unwrap().as_string().unwrap(),
                "1984"
            );
            Ok(())
        }

        #[test]
        fn filters_with_path_expressions() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.author == 'George Orwell' && @.title != '1984')].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 1);
            assert_eq!(
                &**result[0].as_value().unwrap().as_string().unwrap(),
                "Animal Farm"
            );
            Ok(())
        }

        #[test]
        fn filters_with_null_checks() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.price == null || @.price < 10)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 5);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec![
                "Animal Farm",
                "Fahrenheit 451",
                "The Great Gatsby",
                "Pride and Prejudice",
                "Lord of the Flies",
            ];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn handles_recursive_filter_with_price_condition() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$..[?(@.price > 10)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 3);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec!["Brave New World", "To Kill a Mockingbird", "The Hobbit"];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn handles_recursive_filter_with_logical_operators() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$..[?(@.author == 'George Orwell' || @.price > 10)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 5);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec![
                "1984",
                "Animal Farm",
                "Brave New World",
                "To Kill a Mockingbird",
                "The Hobbit",
            ];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }
    }

    mod edge_cases_and_error_handling {
        use super::*;

        #[test]
        fn handles_quoted_keys_with_special_characters() -> Result<(), JsonPathError> {
            let doc = LoroDoc::new();
            doc.start_auto_commit();
            let map = doc.get_map("store");
            let book = map
                .insert_container("book-with-dash", MapHandler::new_detached())
                .unwrap();
            book.insert("price-$10", "cheap").unwrap();
            let path = "$['store']['book-with-dash']['price-$10']";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 1);
            assert_eq!(
                &**result[0].as_value().unwrap().as_string().unwrap(),
                "cheap"
            );
            Ok(())
        }

        #[test]
        fn handles_quoted_keys_with_escaped_quotes() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.author == 'George Orwell')].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 2);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec!["1984", "Animal Farm"];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }
    }

    mod root_filters {
        use super::*;

        #[test]
        fn filters_with_root_reference() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.author == $.store.featured_author)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 2);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec!["1984", "Animal Farm"];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn filters_with_root_numerical_comparison() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.price > $.store.min_price)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 3);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec!["Brave New World", "The Hobbit", "To Kill a Mockingbird"];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn filters_with_root_not_equal() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.author != $.store.featured_author)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 8);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec![
                "Brave New World",
                "Fahrenheit 451",
                "The Great Gatsby",
                "To Kill a Mockingbird",
                "The Catcher in the Rye",
                "Lord of the Flies",
                "Pride and Prejudice",
                "The Hobbit",
            ];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn filters_with_root_complex() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.author == $.store.featured_author && @.price <= $.store.min_price)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 2);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec!["1984", "Animal Farm"];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }
    }

    mod existence_filters {
        use super::*;
        #[test]
        fn filters_by_existence_of_isbn() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.isbn)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 3);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec!["1984", "Brave New World", "Fahrenheit 451"];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn filters_by_non_existence_of_isbn() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(!@.isbn)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 7);
            let mut titles: Vec<&str> = result
                .iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().as_str())
                .collect();
            titles.sort();
            let mut expected = vec![
                "Animal Farm",
                "The Great Gatsby",
                "To Kill a Mockingbird",
                "The Catcher in the Rye",
                "Lord of the Flies",
                "Pride and Prejudice",
                "The Hobbit",
            ];
            expected.sort();
            assert_eq!(titles, expected);
            Ok(())
        }

        #[test]
        fn filters_by_existence_of_price() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(@.price)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 10);
            Ok(())
        }

        #[test]
        fn filters_by_non_existence_of_price() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?(!@.price)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 0);
            Ok(())
        }

        #[test]
        fn filters_by_non_existence_of_root_path() -> Result<(), JsonPathError> {
            let doc = setup_test_doc();
            let path = "$.store.books[?($.store.nonexistent)].title";
            let result = evaluate_jsonpath(&doc, path)?;
            assert_eq!(result.len(), 0);
            Ok(())
        }
    }
}
