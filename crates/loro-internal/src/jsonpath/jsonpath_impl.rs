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

// Relative field queries usually yield zero or one node. Keep that common case
// inline while preserving arbitrary multi-node selectors and their order.
type NodeSet<N> = SmallVec<[N; 1]>;

enum NodesVal<N> {
    Owned(NodeSet<N>),
    Shared(Arc<NodeSet<N>>),
}

impl<N> NodesVal<N> {
    #[inline]
    fn as_slice(&self) -> &[N] {
        match self {
            NodesVal::Owned(ns) => ns.as_slice(),
            NodesVal::Shared(ns) => ns.as_slice(),
        }
    }
}

enum ExprValue<'a, N> {
    Bool(bool),
    Value(LoroValue),
    Str(&'a str),
    Nodes(NodesVal<N>),
}

enum LiteralRef<'a> {
    Int(i64),
    Float(f64),
    Str(&'a str),
    Bool(bool),
    Null,
}

trait EvalBackend {
    type Node: Clone;

    fn root(&mut self) -> Option<Self::Node>;
    fn get_by_key(&mut self, node: &Self::Node, key: &str) -> Option<Self::Node>;
    fn get_by_index(&mut self, node: &Self::Node, index: isize) -> Option<Self::Node>;
    fn length_for_path(&mut self, node: &Self::Node) -> usize;
    fn collect_children(&mut self, node: &Self::Node, out: &mut NodeSet<Self::Node>);
    fn node_value(&mut self, node: &Self::Node) -> LoroValue;

    #[inline]
    fn try_exists_field(&mut self, _node: &Self::Node, _field: &str) -> Option<bool> {
        None
    }

    #[inline]
    fn try_compare_field_literal(
        &mut self,
        _node: &Self::Node,
        _field: &str,
        _op: &ComparisonOperator,
        _lit: &LiteralRef<'_>,
    ) -> Option<bool> {
        None
    }

    #[inline]
    fn try_compare_field_value(
        &mut self,
        _node: &Self::Node,
        _field: &str,
        _op: &ComparisonOperator,
        _rhs: &LoroValue,
    ) -> Option<bool> {
        None
    }

    #[inline]
    fn try_node_plain_value<'n>(&self, _node: &'n Self::Node) -> Option<&'n LoroValue> {
        None
    }

    /// Short-circuit signal when a backend defers `unimplemented!` until after
    /// releasing internal locks (`DocBackend` keeps `DocState`'s lock unpoisoned).
    #[inline]
    fn is_aborted(&self) -> bool {
        false
    }

    fn report_unimplemented(&mut self, msg: String) {
        unimplemented!("{msg}");
    }
}

struct Evaluator<B: EvalBackend> {
    backend: B,
    root_query_cache: FxHashMap<usize, Arc<NodeSet<B::Node>>>,
}

impl<B: EvalBackend> Evaluator<B> {
    fn new(backend: B) -> Self {
        Self {
            backend,
            root_query_cache: FxHashMap::default(),
        }
    }

    fn evaluate_segment(
        &mut self,
        base: &B::Node,
        segment: &Segment,
        results: &mut NodeSet<B::Node>,
    ) {
        if self.backend.is_aborted() {
            return;
        }
        match segment {
            Segment::Root {} => {
                results.push(base.clone());
            }
            Segment::Child { left, selectors } => {
                if left.is_singular() && matches!(**left, Segment::Root {}) {
                    self.apply_selectors(base, selectors, results);
                } else {
                    let mut intermediate = NodeSet::new();
                    self.evaluate_segment(base, left, &mut intermediate);
                    for node in &intermediate {
                        if self.backend.is_aborted() {
                            return;
                        }
                        self.apply_selectors(node, selectors, results);
                    }
                }
            }
            Segment::Recursive { left, selectors } => {
                if left.is_singular() && matches!(**left, Segment::Root {}) {
                    self.recursive_descent(base, selectors, results);
                } else {
                    let mut intermediate = NodeSet::new();
                    self.evaluate_segment(base, left, &mut intermediate);
                    for node in &intermediate {
                        if self.backend.is_aborted() {
                            return;
                        }
                        self.recursive_descent(node, selectors, results);
                    }
                }
            }
        }
    }

    fn apply_selectors(
        &mut self,
        node: &B::Node,
        selectors: &[Selector],
        results: &mut NodeSet<B::Node>,
    ) {
        for sel in selectors {
            if self.backend.is_aborted() {
                return;
            }
            match sel {
                Selector::Name { name } => {
                    if let Some(child) = self.backend.get_by_key(node, name) {
                        results.push(child);
                    }
                }
                Selector::Index { index } => {
                    let mut idx = *index;
                    if idx < 0 {
                        idx += self.backend.length_for_path(node) as i64;
                        if self.backend.is_aborted() {
                            return;
                        }
                    }
                    if idx >= 0 {
                        if let Some(child) = self.backend.get_by_index(node, idx as isize) {
                            results.push(child);
                        }
                    }
                }
                Selector::Slice { start, stop, step } => {
                    let len = self.backend.length_for_path(node) as i64;
                    if self.backend.is_aborted() {
                        return;
                    }
                    let eff_step = step.unwrap_or(1);
                    if eff_step == 0 {
                        continue;
                    }
                    let eff_start = start.unwrap_or(if eff_step > 0 { 0 } else { len - 1 });
                    let eff_stop = stop.unwrap_or(if eff_step > 0 { len } else { -len - 1 });

                    let start_idx = (if eff_start < 0 {
                        eff_start + len
                    } else {
                        eff_start
                    })
                    .clamp(0, len);
                    let stop_idx = (if eff_stop < 0 {
                        eff_stop + len
                    } else {
                        eff_stop
                    })
                    .clamp(-1, len);

                    if eff_step > 0 {
                        let approx_count = ((stop_idx - start_idx) / eff_step).max(0) as usize;
                        results.reserve(approx_count);
                        let mut i = start_idx;
                        while i < stop_idx {
                            if let Some(child) = self.backend.get_by_index(node, i as isize) {
                                results.push(child);
                            }
                            i += eff_step;
                        }
                    } else {
                        let approx_count = ((start_idx - stop_idx) / -eff_step).max(0) as usize;
                        results.reserve(approx_count);
                        let mut i = start_idx;
                        while i > stop_idx {
                            if let Some(child) = self.backend.get_by_index(node, i as isize) {
                                results.push(child);
                            }
                            i += eff_step;
                        }
                    }
                }
                Selector::Wild {} => {
                    self.backend.collect_children(node, results);
                }
                Selector::Filter { expression } => {
                    let mut children = NodeSet::new();
                    self.backend.collect_children(node, &mut children);
                    for child in children {
                        if self.backend.is_aborted() {
                            return;
                        }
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
        node: &B::Node,
        selectors: &[Selector],
        results: &mut NodeSet<B::Node>,
    ) {
        if self.backend.is_aborted() {
            return;
        }
        self.apply_selectors(node, selectors, results);
        if self.backend.is_aborted() {
            return;
        }
        let mut children = NodeSet::new();
        self.backend.collect_children(node, &mut children);
        for child in &children {
            if self.backend.is_aborted() {
                return;
            }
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

    fn eval_root_query_cached(&mut self, query: &Query) -> Arc<NodeSet<B::Node>> {
        let key = query as *const Query as usize;
        if let Some(cached) = self.root_query_cache.get(&key) {
            return cached.clone();
        }
        let mut query_results = NodeSet::new();
        if let Some(root) = self.backend.root() {
            self.evaluate_segment(&root, &query.segments, &mut query_results);
        }
        let shared = Arc::new(query_results);
        if !self.backend.is_aborted() {
            self.root_query_cache.insert(key, shared.clone());
        }
        shared
    }

    fn try_compare_single_field(
        &mut self,
        current: &B::Node,
        field: &str,
        op: &ComparisonOperator,
        rhs: &FilterExpression,
    ) -> Option<bool> {
        let lit = match rhs {
            FilterExpression::Int { value } => LiteralRef::Int(*value),
            FilterExpression::Float { value } => LiteralRef::Float(*value),
            FilterExpression::StringLiteral { value } => LiteralRef::Str(value.as_str()),
            FilterExpression::True_ {} => LiteralRef::Bool(true),
            FilterExpression::False_ {} => LiteralRef::Bool(false),
            FilterExpression::Null {} => LiteralRef::Null,
            FilterExpression::RootQuery { query } => {
                let shared = self.eval_root_query_cached(query);
                if self.backend.is_aborted() || shared.is_empty() {
                    return Some(false);
                }
                if shared.len() == 1 {
                    if let Some(rhs_val) = self.backend.try_node_plain_value(&shared[0]).cloned() {
                        return self
                            .backend
                            .try_compare_field_value(current, field, op, &rhs_val);
                    }
                }
                return None;
            }
            _ => return None,
        };
        self.backend
            .try_compare_field_literal(current, field, op, &lit)
    }

    fn eval_filter_expr(&mut self, current: &B::Node, expr: &FilterExpression) -> bool {
        if self.backend.is_aborted() {
            return false;
        }
        if let Some(field) = Self::single_relative_field(expr) {
            if let Some(exists) = self.backend.try_exists_field(current, field) {
                return exists;
            }
        }
        let v = self.eval_expr(current, expr);
        expr_to_logical(v)
    }

    fn eval_expr<'b>(
        &mut self,
        current: &B::Node,
        expr: &'b FilterExpression,
    ) -> ExprValue<'b, B::Node> {
        if self.backend.is_aborted() {
            return ExprValue::Bool(false);
        }
        match expr {
            FilterExpression::True_ {} => ExprValue::Bool(true),
            FilterExpression::False_ {} => ExprValue::Bool(false),
            FilterExpression::Null {} => ExprValue::Value(LoroValue::Null),
            FilterExpression::StringLiteral { value } => ExprValue::Str(value.as_str()),
            FilterExpression::Int { value } => ExprValue::Value(LoroValue::I64(*value)),
            FilterExpression::Float { value } => ExprValue::Value(LoroValue::Double(*value)),
            FilterExpression::Array { values } => {
                let mut list = Vec::with_capacity(values.len());
                for val in values {
                    match self.eval_expr(current, val) {
                        ExprValue::Value(v) => list.push(v),
                        ExprValue::Str(s) => list.push(LoroValue::String(s.into())),
                        ExprValue::Bool(b) => list.push(LoroValue::Bool(b)),
                        ExprValue::Nodes(_) => return ExprValue::Value(LoroValue::Null),
                    }
                }
                ExprValue::Value(LoroValue::List(list.into()))
            }
            FilterExpression::Not { expression } => {
                ExprValue::Bool(!self.eval_filter_expr(current, expression))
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
                            return ExprValue::Bool(false);
                        }
                        ExprValue::Bool(self.eval_filter_expr(current, right))
                    }
                    LogicalOperator::Or => {
                        if l {
                            return ExprValue::Bool(true);
                        }
                        ExprValue::Bool(self.eval_filter_expr(current, right))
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
                        self.try_compare_single_field(current, field, operator, right)
                    {
                        return ExprValue::Bool(res);
                    }
                }
                let l = self.eval_expr(current, left);
                let r = self.eval_expr(current, right);
                if self.backend.is_aborted() {
                    return ExprValue::Bool(false);
                }
                ExprValue::Bool(self.compare_expr(l, operator, r))
            }
            FilterExpression::RelativeQuery { query } => {
                let mut query_results = NodeSet::new();
                self.evaluate_segment(current, &query.segments, &mut query_results);
                ExprValue::Nodes(NodesVal::Owned(query_results))
            }
            FilterExpression::RootQuery { query } => {
                ExprValue::Nodes(NodesVal::Shared(self.eval_root_query_cached(query)))
            }
            FilterExpression::Function { name, args } => self.eval_function(current, name, args),
        }
    }

    fn eval_function<'b>(
        &mut self,
        current: &B::Node,
        name: &str,
        args: &'b [FilterExpression],
    ) -> ExprValue<'b, B::Node> {
        match name {
            "count" if args.len() == 1 => {
                let arg = self.eval_expr(current, &args[0]);
                match arg {
                    ExprValue::Nodes(ns) => {
                        ExprValue::Value(LoroValue::I64(ns.as_slice().len() as i64))
                    }
                    _ => ExprValue::Value(LoroValue::I64(0)),
                }
            }
            "length" if args.len() == 1 => {
                let arg = self.eval_expr(current, &args[0]);
                let len = match arg {
                    ExprValue::Value(v) => match v {
                        LoroValue::List(l) => l.len(),
                        LoroValue::Map(m) => m.len(),
                        LoroValue::String(s) => s.len(),
                        _ => 0,
                    },
                    ExprValue::Str(s) => s.len(),
                    _ => 0,
                };
                ExprValue::Value(LoroValue::I64(len as i64))
            }
            "value" if args.len() == 1 => {
                let arg = self.eval_expr(current, &args[0]);
                match arg {
                    ExprValue::Nodes(ns) if ns.as_slice().len() == 1 => {
                        ExprValue::Value(self.backend.node_value(&ns.as_slice()[0]))
                    }
                    _ => ExprValue::Value(LoroValue::Null),
                }
            }
            "match" => {
                self.backend.report_unimplemented(
                    "JSONPath function `match()` is declared but not implemented".into(),
                );
                ExprValue::Bool(false)
            }
            "search" => {
                self.backend.report_unimplemented(
                    "JSONPath function `search()` is declared but not implemented".into(),
                );
                ExprValue::Bool(false)
            }
            other => {
                self.backend.report_unimplemented(format!(
                    "JSONPath function `{other}` is declared but does not have an evaluator"
                ));
                ExprValue::Bool(false)
            }
        }
    }

    fn compare_expr(
        &mut self,
        l: ExprValue<'_, B::Node>,
        op: &ComparisonOperator,
        r: ExprValue<'_, B::Node>,
    ) -> bool {
        match (l, r) {
            (ExprValue::Str(a), ExprValue::Str(b)) => compare_strs(a, op, b),
            (ExprValue::Value(l), ExprValue::Str(b)) => compare_value_with_str(&l, op, b),
            (ExprValue::Str(a), ExprValue::Value(r)) => compare_str_with_value(a, op, &r),
            (ExprValue::Value(l), ExprValue::Value(r)) => compare_values(&l, op, &r),
            (ExprValue::Value(l), ExprValue::Bool(r)) => {
                compare_values(&l, op, &LoroValue::Bool(r))
            }
            (ExprValue::Bool(l), ExprValue::Value(r)) => {
                compare_values(&LoroValue::Bool(l), op, &r)
            }
            (ExprValue::Bool(l), ExprValue::Bool(r)) => compare_bools(l, op, r),
            (ExprValue::Bool(_), ExprValue::Str(_)) | (ExprValue::Str(_), ExprValue::Bool(_)) => {
                false
            }
            (ExprValue::Nodes(ls), ExprValue::Nodes(rs)) => {
                let (ls, rs) = (ls.as_slice(), rs.as_slice());
                if ls.is_empty() || rs.is_empty() {
                    return false;
                }
                let r_vals: SmallVec<[LoroValue; 1]> =
                    rs.iter().map(|b| self.backend.node_value(b)).collect();
                for a in ls {
                    let a_val = self.backend.node_value(a);
                    if r_vals.iter().any(|b| compare_values(&a_val, op, b)) {
                        return true;
                    }
                }
                false
            }
            (ExprValue::Nodes(ls), ExprValue::Str(b)) => {
                let ls = ls.as_slice();
                if ls.is_empty() || matches!(op, ComparisonOperator::In) {
                    return false;
                }
                ls.iter()
                    .any(|a| compare_value_with_str(&self.backend.node_value(a), op, b))
            }
            (ExprValue::Str(a), ExprValue::Nodes(rs)) => rs
                .as_slice()
                .iter()
                .any(|b| compare_str_with_value(a, op, &self.backend.node_value(b))),
            (ExprValue::Nodes(ls), v) => {
                let ls = ls.as_slice();
                if ls.is_empty() {
                    return false;
                }
                let r_val = expr_scalar_value(&v);
                ls.iter()
                    .any(|a| compare_values(&self.backend.node_value(a), op, &r_val))
            }
            (v, ExprValue::Nodes(rs)) => {
                let rs = rs.as_slice();
                if rs.is_empty() {
                    return false;
                }
                let l_val = expr_scalar_value(&v);
                rs.iter()
                    .any(|b| compare_values(&l_val, op, &self.backend.node_value(b)))
            }
        }
    }
}

#[inline(always)]
fn expr_to_logical<N>(v: ExprValue<'_, N>) -> bool {
    match v {
        ExprValue::Bool(b) => b,
        ExprValue::Str(s) => !s.is_empty(),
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
        ExprValue::Nodes(ns) => !ns.as_slice().is_empty(),
    }
}

#[inline(always)]
fn expr_scalar_value<N>(v: &ExprValue<'_, N>) -> LoroValue {
    match v {
        ExprValue::Value(v) => v.clone(),
        ExprValue::Str(s) => LoroValue::String((*s).into()),
        ExprValue::Bool(b) => LoroValue::Bool(*b),
        ExprValue::Nodes(_) => LoroValue::Null,
    }
}

#[inline(always)]
fn compare_value_with_str(l: &LoroValue, op: &ComparisonOperator, b: &str) -> bool {
    match op {
        ComparisonOperator::In => false,
        _ => matches!(l, LoroValue::String(a) if compare_strs(a.as_ref(), op, b)),
    }
}

#[inline(always)]
fn compare_str_with_value(a: &str, op: &ComparisonOperator, r: &LoroValue) -> bool {
    match op {
        ComparisonOperator::In => match r {
            LoroValue::List(list) => list
                .iter()
                .any(|item| matches!(item, LoroValue::String(s) if s.as_ref() == a)),
            _ => false,
        },
        _ => matches!(r, LoroValue::String(b) if compare_strs(a, op, b.as_ref())),
    }
}

#[derive(Clone)]
enum DocNode {
    DocRoot,
    Container(ContainerIdx),
    Value(LoroValue),
}

struct DocBackend<'a> {
    state: &'a mut DocState,
    arena: &'a SharedArena,
    /// Deferred `unimplemented!` panic message so we release `DocState`'s lock cleanly
    /// before unwinding and never poison `LoroMutex`.
    unimplemented_panic: Option<String>,
}

impl DocBackend<'_> {
    #[inline]
    fn value_to_node(&self, v: LoroValue) -> DocNode {
        match v {
            LoroValue::Container(cid) => DocNode::Container(self.arena.register_container(&cid)),
            other => DocNode::Value(other),
        }
    }

    fn resolve_cids(
        arena: &SharedArena,
        positions: &[usize],
        cids: &[ContainerID],
        out: &mut NodeSet<DocNode>,
    ) {
        if cids.is_empty() {
            return;
        }
        let idxs = arena.register_containers(cids);
        for (&pos, idx) in positions.iter().zip(idxs) {
            out[pos] = DocNode::Container(idx);
        }
    }
}

impl EvalBackend for DocBackend<'_> {
    type Node = DocNode;

    #[inline]
    fn root(&mut self) -> Option<DocNode> {
        Some(DocNode::DocRoot)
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
                    self.report_unimplemented("JSONPath tree length is not implemented".into());
                    0
                }
                _ => 0,
            },
            DocNode::Value(v) => v.length_for_path(),
        }
    }

    fn collect_children(&mut self, node: &DocNode, out: &mut NodeSet<DocNode>) {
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
                    // Collect entries before touching `arena` so a cold-cache miss inside
                    // `for_each_map_entry` can never nest `InnerStore` and `arena.containers`.
                    let mut positions: SmallVec<[usize; 8]> = SmallVec::new();
                    let mut cids: SmallVec<[ContainerID; 8]> = SmallVec::new();
                    let mut binary_entries: Vec<(usize, String, LoroValue)> = Vec::new();
                    self.state.for_each_map_entry(*idx, |k, v| {
                        if matches!(v, LoroValue::Binary(_)) {
                            let pos = out.len();
                            out.push(DocNode::Value(LoroValue::Null));
                            binary_entries.push((pos, k.to_string(), v.clone()));
                        } else {
                            match v {
                                LoroValue::Container(c) => {
                                    positions.push(out.len());
                                    out.push(DocNode::Value(LoroValue::Null));
                                    cids.push(c.clone());
                                }
                                other => out.push(DocNode::Value(other.clone())),
                            }
                        }
                    });
                    Self::resolve_cids(self.arena, &positions, &cids, out);
                    if !binary_entries.is_empty() {
                        let cid = self.arena.idx_to_id(*idx).unwrap();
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
                    let mut positions: SmallVec<[usize; 8]> = SmallVec::new();
                    let mut cids: SmallVec<[ContainerID; 8]> = SmallVec::new();
                    self.state.for_each_list_value(*idx, |v| match v {
                        LoroValue::Container(c) => {
                            positions.push(out.len());
                            out.push(DocNode::Value(LoroValue::Null));
                            cids.push(c.clone());
                        }
                        other => out.push(DocNode::Value(other.clone())),
                    });
                    Self::resolve_cids(self.arena, &positions, &cids, out);
                }
                ContainerType::Tree => {
                    self.report_unimplemented("JSONPath tree traversal is not implemented".into());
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

    #[inline]
    fn try_exists_field(&mut self, node: &DocNode, field: &str) -> Option<bool> {
        let DocNode::Container(idx) = node else {
            return None;
        };
        if idx.get_type() != ContainerType::Map {
            return None;
        }
        Some(
            self.state
                .with_map_value_by_key(*idx, field, |_| true)
                .is_some(),
        )
    }

    fn try_compare_field_literal(
        &mut self,
        node: &DocNode,
        field: &str,
        op: &ComparisonOperator,
        lit: &LiteralRef<'_>,
    ) -> Option<bool> {
        let DocNode::Container(idx) = node else {
            return None;
        };
        if idx.get_type() != ContainerType::Map {
            return None;
        }
        let mut handled = true;
        let cmp = self.state.with_map_value_by_key(*idx, field, |val| {
            if matches!(val, LoroValue::Binary(_) | LoroValue::Container(_)) {
                handled = false;
                return false;
            }
            match (val, lit) {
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
        handled.then(|| cmp.unwrap_or(false))
    }

    fn try_compare_field_value(
        &mut self,
        node: &DocNode,
        field: &str,
        op: &ComparisonOperator,
        rhs: &LoroValue,
    ) -> Option<bool> {
        let DocNode::Container(idx) = node else {
            return None;
        };
        if idx.get_type() != ContainerType::Map {
            return None;
        }
        let mut handled = true;
        let cmp = self.state.with_map_value_by_key(*idx, field, |val| {
            if matches!(val, LoroValue::Binary(_) | LoroValue::Container(_)) {
                handled = false;
                return false;
            }
            compare_values(val, op, rhs)
        });
        handled.then(|| cmp.unwrap_or(false))
    }

    #[inline]
    fn try_node_plain_value<'n>(&self, node: &'n DocNode) -> Option<&'n LoroValue> {
        match node {
            DocNode::Value(v) => Some(v),
            _ => None,
        }
    }

    #[inline]
    fn is_aborted(&self) -> bool {
        self.unimplemented_panic.is_some()
    }

    fn report_unimplemented(&mut self, msg: String) {
        self.unimplemented_panic.get_or_insert(msg);
    }
}

fn evaluate_doc_parsed(doc: &LoroDoc, query: &ParsedJsonPath) -> Vec<ValueOrHandler> {
    let (nodes, unimplemented_panic) = {
        let mut state = doc.state.lock();
        let arena = doc.arena();
        let mut eval = Evaluator::new(DocBackend {
            state: &mut state,
            arena,
            unimplemented_panic: None,
        });
        let mut results = NodeSet::new();
        eval.evaluate_segment(&DocNode::DocRoot, &query.query.segments, &mut results);
        (results, eval.backend.unimplemented_panic)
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

#[derive(Clone)]
enum PathNode {
    Root,
    Item(ValueOrHandler),
}

struct PathValueBackend<'a> {
    root: &'a dyn PathValue,
}

impl<'a> PathValueBackend<'a> {
    #[inline]
    fn as_path_value<'b>(&'b self, node: &'b PathNode) -> &'b dyn PathValue {
        match node {
            PathNode::Root => self.root,
            PathNode::Item(v) => v,
        }
    }
}

impl EvalBackend for PathValueBackend<'_> {
    type Node = PathNode;

    #[inline]
    fn root(&mut self) -> Option<PathNode> {
        Some(PathNode::Root)
    }

    fn get_by_key(&mut self, node: &PathNode, key: &str) -> Option<PathNode> {
        self.as_path_value(node).get_by_key(key).map(PathNode::Item)
    }

    fn get_by_index(&mut self, node: &PathNode, index: isize) -> Option<PathNode> {
        self.as_path_value(node)
            .get_by_index(index)
            .map(PathNode::Item)
    }

    fn length_for_path(&mut self, node: &PathNode) -> usize {
        self.as_path_value(node).length_for_path()
    }

    fn collect_children(&mut self, node: &PathNode, out: &mut NodeSet<PathNode>) {
        self.as_path_value(node).for_each_for_path(&mut |child| {
            out.push(PathNode::Item(child));
            ControlFlow::Continue(())
        });
    }

    fn node_value(&mut self, node: &PathNode) -> LoroValue {
        match node {
            PathNode::Root => self
                .root
                .clone_this()
                .map(|v| get_value(&v))
                .unwrap_or(LoroValue::Null),
            PathNode::Item(v) => get_value(v),
        }
    }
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
    let mut eval = Evaluator::new(PathValueBackend { root });
    let mut nodes = NodeSet::new();
    eval.evaluate_segment(&PathNode::Root, &query.query.segments, &mut nodes);
    let mut out = Vec::with_capacity(nodes.len());
    for node in nodes {
        match node {
            PathNode::Root => {
                if let Ok(cloned) = root.clone_this() {
                    out.push(cloned);
                }
            }
            PathNode::Item(v) => out.push(v),
        }
    }
    out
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

// Implement necessary trait bounds for PathValue
pub trait PathValue {
    fn get_by_key(&self, key: &str) -> Option<ValueOrHandler>;
    fn get_by_index(&self, index: isize) -> Option<ValueOrHandler>;
    fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>);
    fn length_for_path(&self) -> usize;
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

    fn eval_strings(doc: &LoroDoc, path: &str, sort: bool) -> Result<Vec<String>, JsonPathError> {
        let extract = |items: Vec<ValueOrHandler>| -> Vec<String> {
            let mut out: Vec<String> = items
                .into_iter()
                .map(|v| v.as_value().unwrap().as_string().unwrap().to_string())
                .collect();
            if sort {
                out.sort();
            }
            out
        };
        let doc_res = extract(doc.jsonpath(path)?);
        let path_val_res = extract(evaluate_jsonpath(doc, path)?);
        assert_eq!(
            doc_res, path_val_res,
            "DocBackend vs PathValueBackend parity for `{path}`"
        );
        Ok(doc_res)
    }

    #[test]
    fn doc_and_path_value_backend_parity_across_all_query_forms() -> Result<(), JsonPathError> {
        let doc = setup_test_doc();
        let snapshot = doc.export(crate::loro::ExportMode::Snapshot).unwrap();
        let cold_doc = LoroDoc::from_snapshot(&snapshot).unwrap();

        let ordered_cases: &[(&str, &[&str])] = &[
            ("$.store.books[0].title", &["1984"]),
            ("$.store['books'][0]['title']", &["1984"]),
            ("$.store.books[0,2].title", &["1984", "Brave New World"]),
            (
                "$.store.books[0]['title','author']",
                &["1984", "George Orwell"],
            ),
            (
                "$.store.books[-2,-1].title",
                &["Pride and Prejudice", "The Hobbit"],
            ),
            (
                "$.store.books[0:3].title",
                &["1984", "Animal Farm", "Brave New World"],
            ),
            (
                "$.store.books[0:5:2].title",
                &["1984", "Brave New World", "The Great Gatsby"],
            ),
            (
                "$.store.books[-2:].title",
                &["Pride and Prejudice", "The Hobbit"],
            ),
        ];
        for &(path, expected) in ordered_cases {
            let expected: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(eval_strings(&doc, path, false)?, expected, "hot `{path}`");
            assert_eq!(
                eval_strings(&cold_doc, path, false)?,
                expected,
                "cold `{path}`"
            );
        }

        let sorted_cases: &[(&str, &[&str])] = &[
            (
                "$.store.books[*].title",
                &[
                    "1984",
                    "Animal Farm",
                    "Brave New World",
                    "Fahrenheit 451",
                    "Lord of the Flies",
                    "Pride and Prejudice",
                    "The Catcher in the Rye",
                    "The Great Gatsby",
                    "The Hobbit",
                    "To Kill a Mockingbird",
                ],
            ),
            (
                "$..title",
                &[
                    "1984",
                    "Animal Farm",
                    "Brave New World",
                    "Fahrenheit 451",
                    "Lord of the Flies",
                    "Pride and Prejudice",
                    "The Catcher in the Rye",
                    "The Great Gatsby",
                    "The Hobbit",
                    "To Kill a Mockingbird",
                ],
            ),
            ("$.store.books[?(@.title == '1984')].title", &["1984"]),
            ("$.store.books[?(@.title contains 'Farm')].title", &["Animal Farm"]),
            ("$..[?(@.author contains 'Orwell')].title", &["1984", "Animal Farm"]),
            (
                "$.store.books[?(@.author == 'George Orwell' && @.price < 10)].title",
                &["Animal Farm"],
            ),
            (
                "$.store.books[?(@.author == 'George Orwell' || @.price >= 10)].title",
                &[
                    "1984",
                    "Animal Farm",
                    "Brave New World",
                    "The Catcher in the Rye",
                    "The Hobbit",
                    "To Kill a Mockingbird",
                ],
            ),
            (
                "$.store.books[?(@.author == 'George Orwell' && (@.price < 10 || @.available == true))].title",
                &["1984", "Animal Farm"],
            ),
            (
                "$.store.books[?(!(@.available == false))].title",
                &[
                    "1984",
                    "Animal Farm",
                    "Fahrenheit 451",
                    "Lord of the Flies",
                    "Pride and Prejudice",
                    "The Great Gatsby",
                    "The Hobbit",
                    "To Kill a Mockingbird",
                ],
            ),
            (
                "$.store.books[?(@.author in ['George Orwell', 'Jane Austen'])].title",
                &["1984", "Animal Farm", "Pride and Prejudice"],
            ),
            (
                "$.store.books[?(@.price in [7, 10, 14])].title",
                &["1984", "Pride and Prejudice", "The Catcher in the Rye", "The Hobbit"],
            ),
            (
                "$.store.books[?(@.price in [null, 9])].title",
                &["Fahrenheit 451", "Lord of the Flies", "The Great Gatsby"],
            ),
            (
                "$..[?(@.author in ['George Orwell', 'Ray Bradbury'])].title",
                &["1984", "Animal Farm", "Fahrenheit 451"],
            ),
            (
                "$.store.books[?(@.author in $.store.featured_authors)].title",
                &["1984", "Animal Farm", "Brave New World", "Fahrenheit 451"],
            ),
            (
                "$.store.books[?(@.price >= 10 && @.available == true && @.title contains '1984')].title",
                &["1984"],
            ),
            (
                "$.store.books[?(@.author == 'George Orwell' && @.title != '1984')].title",
                &["Animal Farm"],
            ),
            (
                "$.store.books[?(@.price == null || @.price < 10)].title",
                &[
                    "Animal Farm",
                    "Fahrenheit 451",
                    "Lord of the Flies",
                    "Pride and Prejudice",
                    "The Great Gatsby",
                ],
            ),
            (
                "$..[?(@.price > 10)].title",
                &["Brave New World", "The Hobbit", "To Kill a Mockingbird"],
            ),
            (
                "$..[?(@.author == 'George Orwell' || @.price > 10)].title",
                &["1984", "Animal Farm", "Brave New World", "The Hobbit", "To Kill a Mockingbird"],
            ),
            ("$.store.books[?(@.author == 'George Orwell')].title", &["1984", "Animal Farm"]),
            (
                "$.store.books[?(@.author == $.store.featured_author)].title",
                &["1984", "Animal Farm"],
            ),
            (
                "$.store.books[?(@.price > $.store.min_price)].title",
                &["Brave New World", "The Hobbit", "To Kill a Mockingbird"],
            ),
            (
                "$.store.books[?(@.author != $.store.featured_author)].title",
                &[
                    "Brave New World",
                    "Fahrenheit 451",
                    "Lord of the Flies",
                    "Pride and Prejudice",
                    "The Catcher in the Rye",
                    "The Great Gatsby",
                    "The Hobbit",
                    "To Kill a Mockingbird",
                ],
            ),
            (
                "$.store.books[?(@.author == $.store.featured_author && @.price <= $.store.min_price)].title",
                &["1984", "Animal Farm"],
            ),
            (
                "$.store.books[?(@.isbn)].title",
                &["1984", "Brave New World", "Fahrenheit 451"],
            ),
            (
                "$.store.books[?(!@.isbn)].title",
                &[
                    "Animal Farm",
                    "Lord of the Flies",
                    "Pride and Prejudice",
                    "The Catcher in the Rye",
                    "The Great Gatsby",
                    "The Hobbit",
                    "To Kill a Mockingbird",
                ],
            ),
            (
                "$.store.books[?(@.price)].title",
                &[
                    "1984",
                    "Animal Farm",
                    "Brave New World",
                    "Fahrenheit 451",
                    "Lord of the Flies",
                    "Pride and Prejudice",
                    "The Catcher in the Rye",
                    "The Great Gatsby",
                    "The Hobbit",
                    "To Kill a Mockingbird",
                ],
            ),
            ("$.store.books[?(!@.price)].title", &[]),
            ("$.store.books[?($.store.nonexistent)].title", &[]),
        ];
        for &(path, expected) in sorted_cases {
            let mut expected: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
            expected.sort();
            assert_eq!(eval_strings(&doc, path, true)?, expected, "hot `{path}`");
            assert_eq!(
                eval_strings(&cold_doc, path, true)?,
                expected,
                "cold `{path}`"
            );
        }

        // Quoted keys containing special characters (`-`, `$`).
        let special = LoroDoc::new();
        special.start_auto_commit();
        let book = special
            .get_map("store")
            .insert_container("book-with-dash", MapHandler::new_detached())
            .unwrap();
        book.insert("price-$10", "cheap").unwrap();
        assert_eq!(
            eval_strings(&special, "$['store']['book-with-dash']['price-$10']", false)?,
            vec!["cheap".to_string()]
        );
        Ok(())
    }
}
