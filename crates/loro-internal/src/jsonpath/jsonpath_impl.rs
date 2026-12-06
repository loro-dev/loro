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

#[derive(Copy, Clone)]
enum ValRef<'a> {
    Int(i64),
    Float(f64),
    Str(&'a str),
    Bool(bool),
    Null,
    List(&'a [LoroValue]),
    Other,
}

impl<'a> ValRef<'a> {
    #[inline(always)]
    fn from_loro(v: &'a LoroValue) -> Self {
        match v {
            LoroValue::I64(i) => Self::Int(*i),
            LoroValue::Double(f) => Self::Float(*f),
            LoroValue::String(s) => Self::Str(s.as_str()),
            LoroValue::Bool(b) => Self::Bool(*b),
            LoroValue::Null => Self::Null,
            LoroValue::List(l) => Self::List(l.as_slice()),
            _ => Self::Other,
        }
    }

    #[inline(always)]
    fn from_expr<N>(v: &'a ExprValue<'_, N>) -> Self {
        match v {
            ExprValue::Value(v) => Self::from_loro(v),
            ExprValue::Str(s) => Self::Str(s),
            ExprValue::Bool(b) => Self::Bool(*b),
            ExprValue::Nodes(_) => Self::Null,
        }
    }
}

trait EvalBackend {
    type Node: Clone;

    fn root(&mut self) -> Self::Node;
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
    fn try_compare_field(
        &mut self,
        _node: &Self::Node,
        _field: &str,
        _op: ComparisonOperator,
        _rhs: ValRef<'_>,
    ) -> Option<bool> {
        None
    }

    #[inline]
    fn try_node_plain_value(_node: &Self::Node) -> Option<&LoroValue> {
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
        let (left, selectors, recursive) = match segment {
            Segment::Root {} => {
                results.push(base.clone());
                return;
            }
            Segment::Child { left, selectors } => (left, selectors, false),
            Segment::Recursive { left, selectors } => (left, selectors, true),
        };
        let step = |this: &mut Self, node: &B::Node, out: &mut NodeSet<B::Node>| {
            if recursive {
                this.recursive_descent(node, selectors, out);
            } else {
                this.apply_selectors(node, selectors, out);
            }
        };
        if matches!(**left, Segment::Root {}) {
            step(self, base, results);
        } else {
            let mut intermediate = NodeSet::new();
            self.evaluate_segment(base, left, &mut intermediate);
            for node in &intermediate {
                if self.backend.is_aborted() {
                    return;
                }
                step(self, node, results);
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
                    let norm = |v: i64| if v < 0 { v + len } else { v };
                    let start_idx =
                        norm(start.unwrap_or(if eff_step > 0 { 0 } else { len - 1 })).clamp(0, len);
                    let stop_idx = norm(stop.unwrap_or(if eff_step > 0 { len } else { -len - 1 }))
                        .clamp(-1, len);
                    let approx = if eff_step > 0 {
                        (stop_idx - start_idx) / eff_step
                    } else {
                        (start_idx - stop_idx) / -eff_step
                    };
                    results.reserve(approx.max(0) as usize);
                    let mut i = start_idx;
                    while (eff_step > 0 && i < stop_idx) || (eff_step < 0 && i > stop_idx) {
                        if let Some(child) = self.backend.get_by_index(node, i as isize) {
                            results.push(child);
                        }
                        i += eff_step;
                    }
                }
                Selector::Wild {} => self.backend.collect_children(node, results),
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
        if !matches!(**left, Segment::Root {}) {
            return None;
        }
        match selectors.as_slice() {
            [Selector::Name { name }] => Some(name.as_str()),
            _ => None,
        }
    }

    fn eval_root_query_cached(&mut self, query: &Query) -> Arc<NodeSet<B::Node>> {
        let key = query as *const Query as usize;
        if let Some(cached) = self.root_query_cache.get(&key) {
            return cached.clone();
        }
        let mut query_results = NodeSet::new();
        let root = self.backend.root();
        self.evaluate_segment(&root, &query.segments, &mut query_results);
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
        op: ComparisonOperator,
        rhs: &FilterExpression,
    ) -> Option<bool> {
        let rhs_ref = match rhs {
            FilterExpression::Int { value } => ValRef::Int(*value),
            FilterExpression::Float { value } => ValRef::Float(*value),
            FilterExpression::StringLiteral { value } => ValRef::Str(value.as_str()),
            FilterExpression::True_ {} => ValRef::Bool(true),
            FilterExpression::False_ {} => ValRef::Bool(false),
            FilterExpression::Null {} => ValRef::Null,
            FilterExpression::RootQuery { query } => {
                let shared = self.eval_root_query_cached(query);
                if self.backend.is_aborted() || shared.is_empty() {
                    return Some(false);
                }
                if shared.len() == 1 {
                    if let Some(rhs_val) = B::try_node_plain_value(&shared[0]) {
                        return self.backend.try_compare_field(
                            current,
                            field,
                            op,
                            ValRef::from_loro(rhs_val),
                        );
                    }
                }
                return None;
            }
            _ => return None,
        };
        self.backend.try_compare_field(current, field, op, rhs_ref)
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
        expr_to_logical(self.eval_expr(current, expr))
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
                ExprValue::Bool(match operator {
                    LogicalOperator::And => l && self.eval_filter_expr(current, right),
                    LogicalOperator::Or => l || self.eval_filter_expr(current, right),
                })
            }
            FilterExpression::Comparison {
                left,
                operator,
                right,
            } => {
                if let Some(field) = Self::single_relative_field(left) {
                    if let Some(res) =
                        self.try_compare_single_field(current, field, *operator, right)
                    {
                        return ExprValue::Bool(res);
                    }
                }
                let l = self.eval_expr(current, left);
                let r = self.eval_expr(current, right);
                if self.backend.is_aborted() {
                    return ExprValue::Bool(false);
                }
                ExprValue::Bool(self.compare_expr(l, *operator, r))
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
                let count = match self.eval_expr(current, &args[0]) {
                    ExprValue::Nodes(ns) => ns.as_slice().len() as i64,
                    _ => 0,
                };
                ExprValue::Value(LoroValue::I64(count))
            }
            "length" if args.len() == 1 => {
                let len = match self.eval_expr(current, &args[0]) {
                    ExprValue::Value(v) => v.length_for_path(),
                    ExprValue::Str(s) => s.len(),
                    _ => 0,
                };
                ExprValue::Value(LoroValue::I64(len as i64))
            }
            "value" if args.len() == 1 => match self.eval_expr(current, &args[0]) {
                ExprValue::Nodes(ns) if ns.as_slice().len() == 1 => {
                    ExprValue::Value(self.backend.node_value(&ns.as_slice()[0]))
                }
                _ => ExprValue::Value(LoroValue::Null),
            },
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
        op: ComparisonOperator,
        r: ExprValue<'_, B::Node>,
    ) -> bool {
        match (l, r) {
            (ExprValue::Nodes(ls), ExprValue::Nodes(rs)) => {
                let (ls, rs) = (ls.as_slice(), rs.as_slice());
                if ls.is_empty() || rs.is_empty() {
                    return false;
                }
                let r_vals: SmallVec<[LoroValue; 1]> =
                    rs.iter().map(|b| self.backend.node_value(b)).collect();
                ls.iter().any(|a| {
                    let a_val = self.backend.node_value(a);
                    let lv = ValRef::from_loro(&a_val);
                    r_vals
                        .iter()
                        .any(|b| compare_val_ref(lv, op, ValRef::from_loro(b)))
                })
            }
            (ExprValue::Nodes(ls), r) => {
                let rv = ValRef::from_expr(&r);
                if matches!(op, ComparisonOperator::In) && !matches!(rv, ValRef::List(_)) {
                    return false;
                }
                ls.as_slice().iter().any(|a| {
                    compare_val_ref(ValRef::from_loro(&self.backend.node_value(a)), op, rv)
                })
            }
            (l, ExprValue::Nodes(rs)) => {
                let lv = ValRef::from_expr(&l);
                rs.as_slice().iter().any(|b| {
                    compare_val_ref(lv, op, ValRef::from_loro(&self.backend.node_value(b)))
                })
            }
            (l, r) => compare_val_ref(ValRef::from_expr(&l), op, ValRef::from_expr(&r)),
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
            LoroValue::String(s) => !s.is_empty(),
            LoroValue::I64(n) => n != 0,
            LoroValue::Double(f) => f != 0.0 && !f.is_nan(),
            LoroValue::List(l) => !l.is_empty(),
            LoroValue::Map(m) => !m.is_empty(),
            _ => false,
        },
        ExprValue::Nodes(ns) => !ns.as_slice().is_empty(),
    }
}

#[inline(always)]
fn compare_val_ref(l: ValRef<'_>, op: ComparisonOperator, r: ValRef<'_>) -> bool {
    if matches!(op, ComparisonOperator::In) {
        return matches!(
            r,
            ValRef::List(list)
                if list
                    .iter()
                    .any(|item| compare_val_ref(l, ComparisonOperator::Eq, ValRef::from_loro(item)))
        );
    }
    match (l, r) {
        (ValRef::Int(a), ValRef::Int(b)) => compare_ord(a, op, b),
        (ValRef::Float(a), ValRef::Float(b)) => compare_nums(a, op, b),
        (ValRef::Float(a), ValRef::Int(b)) => compare_nums(a, op, b as f64),
        (ValRef::Int(a), ValRef::Float(b)) => compare_nums(a as f64, op, b),
        (ValRef::Str(a), ValRef::Str(b)) => match op {
            ComparisonOperator::Contains => a.contains(b),
            _ => compare_ord(a, op, b),
        },
        (ValRef::Bool(a), ValRef::Bool(b)) => match op {
            ComparisonOperator::Eq => a == b,
            ComparisonOperator::Ne => a != b,
            _ => false,
        },
        (ValRef::Null, ValRef::Null) => matches!(op, ComparisonOperator::Eq),
        _ => false,
    }
}

#[inline(always)]
fn compare_ord<T: PartialOrd>(a: T, op: ComparisonOperator, b: T) -> bool {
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
fn compare_nums(a: f64, op: ComparisonOperator, b: f64) -> bool {
    match op {
        ComparisonOperator::Eq => (a - b).abs() < f64::EPSILON,
        ComparisonOperator::Ne => (a - b).abs() >= f64::EPSILON,
        _ => compare_ord(a, op, b),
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

    fn push_value_or_defer_cid(
        v: &LoroValue,
        positions: &mut SmallVec<[usize; 8]>,
        cids: &mut SmallVec<[ContainerID; 8]>,
        out: &mut NodeSet<DocNode>,
    ) {
        match v {
            LoroValue::Container(c) => {
                positions.push(out.len());
                out.push(DocNode::Value(LoroValue::Null));
                cids.push(c.clone());
            }
            other => out.push(DocNode::Value(other.clone())),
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
    fn root(&mut self) -> DocNode {
        DocNode::DocRoot
    }

    fn get_by_key(&mut self, node: &DocNode, key: &str) -> Option<DocNode> {
        match node {
            DocNode::DocRoot => {
                let key_str: InternalString = key.into();
                self.state
                    .preferred_root_container_idx_by_key(&key_str)
                    .map(DocNode::Container)
            }
            DocNode::Container(idx) if idx.get_type() == ContainerType::Map => {
                let mut val = self.state.get_map_value_by_key(*idx, key)?;
                if matches!(val, LoroValue::Binary(_)) {
                    let cid = self.arena.idx_to_id(*idx).unwrap();
                    val = loro_common::translate_mergeable_marker_value(&cid, key, val);
                }
                Some(self.value_to_node(val))
            }
            DocNode::Container(_) => None,
            DocNode::Value(v) => LoroValue::get_by_key(v, key).cloned().map(DocNode::Value),
        }
    }

    fn get_by_index(&mut self, node: &DocNode, index: isize) -> Option<DocNode> {
        if index < 0 {
            return None;
        }
        let idx_u = index as usize;
        match node {
            DocNode::DocRoot => None,
            DocNode::Container(idx)
                if matches!(
                    idx.get_type(),
                    ContainerType::List | ContainerType::MovableList
                ) =>
            {
                self.state
                    .get_list_value_at(*idx, idx_u)
                    .map(|v| self.value_to_node(v))
            }
            DocNode::Container(_) => None,
            DocNode::Value(LoroValue::List(list)) => list.get(idx_u).cloned().map(DocNode::Value),
            DocNode::Value(_) => None,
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
                out.extend(
                    self.state
                        .preferred_root_containers()
                        .into_iter()
                        .map(DocNode::Container),
                );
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
                            Self::push_value_or_defer_cid(v, &mut positions, &mut cids, out);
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
                    self.state.for_each_list_value(*idx, |v| {
                        Self::push_value_or_defer_cid(v, &mut positions, &mut cids, out);
                    });
                    Self::resolve_cids(self.arena, &positions, &cids, out);
                }
                ContainerType::Tree => {
                    self.report_unimplemented("JSONPath tree traversal is not implemented".into());
                }
                _ => {}
            },
            DocNode::Value(LoroValue::List(list)) => {
                out.extend(list.iter().cloned().map(DocNode::Value));
            }
            DocNode::Value(LoroValue::Map(map)) => {
                out.extend(map.values().cloned().map(DocNode::Value));
            }
            DocNode::Value(_) => {}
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
        (idx.get_type() == ContainerType::Map).then(|| {
            self.state
                .with_map_value_by_key(*idx, field, |_| ())
                .is_some()
        })
    }

    fn try_compare_field(
        &mut self,
        node: &DocNode,
        field: &str,
        op: ComparisonOperator,
        rhs: ValRef<'_>,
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
            compare_val_ref(ValRef::from_loro(val), op, rhs)
        });
        handled.then(|| cmp.unwrap_or(false))
    }

    #[inline]
    fn try_node_plain_value(node: &DocNode) -> Option<&LoroValue> {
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
    nodes
        .into_iter()
        .filter_map(|node| match node {
            DocNode::DocRoot => Some(ValueOrHandler::Value(doc.get_deep_value())),
            DocNode::Container(idx) => arena
                .idx_to_id(idx)
                .and_then(|cid| doc.get_handler(cid))
                .map(ValueOrHandler::Handler),
            DocNode::Value(v) => Some(ValueOrHandler::Value(v)),
        })
        .collect()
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
    fn root(&mut self) -> PathNode {
        PathNode::Root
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

fn evaluate_parsed_jsonpath(root: &dyn PathValue, query: &ParsedJsonPath) -> Vec<ValueOrHandler> {
    let mut eval = Evaluator::new(PathValueBackend { root });
    let mut nodes = NodeSet::new();
    eval.evaluate_segment(&PathNode::Root, &query.query.segments, &mut nodes);
    nodes
        .into_iter()
        .filter_map(|node| match node {
            PathNode::Root => root.clone_this().ok(),
            PathNode::Item(v) => Some(v),
        })
        .collect()
}

#[inline(always)]
fn get_value(node: &ValueOrHandler) -> LoroValue {
    match node {
        ValueOrHandler::Value(v) => v.clone(),
        ValueOrHandler::Handler(h) => h.get_value(),
    }
}

pub trait PathValue {
    fn get_by_key(&self, _key: &str) -> Option<ValueOrHandler> {
        None
    }
    fn get_by_index(&self, _index: isize) -> Option<ValueOrHandler> {
        None
    }
    fn for_each_for_path(&self, _f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {}
    fn length_for_path(&self) -> usize {
        0
    }
    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError>;
}

impl PathValue for ValueOrHandler {
    fn get_by_key(&self, key: &str) -> Option<ValueOrHandler> {
        match self {
            ValueOrHandler::Value(v) => PathValue::get_by_key(v, key),
            ValueOrHandler::Handler(h) => h.get_by_key(key),
        }
    }

    fn get_by_index(&self, index: isize) -> Option<ValueOrHandler> {
        match self {
            ValueOrHandler::Value(v) => PathValue::get_by_index(v, index),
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
        Ok(self.clone())
    }
}

impl PathValue for LoroDoc {
    fn get_by_key(&self, key: &str) -> Option<ValueOrHandler> {
        // JSONPath names are literal keys, not slash-separated document paths.
        self.get_by_path(&[crate::event::Index::Key(key.into())])
    }

    fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
        let roots = self.state.lock().preferred_root_containers();
        let arena = self.arena();
        for c in roots {
            let cid = arena.idx_to_id(c).unwrap();
            let h = self.get_handler(cid).unwrap();
            if f(ValueOrHandler::Handler(h)).is_break() {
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

impl PathValue for Handler {
    fn get_by_key(&self, key: &str) -> Option<ValueOrHandler> {
        match self {
            Handler::Map(h) => h.get_by_key(key),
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

#[inline]
fn resolve_list_index(len: usize, index: isize) -> Option<usize> {
    if index < 0 {
        len.checked_sub(index.unsigned_abs())
    } else {
        Some(index as usize)
    }
}

fn stoppable_cb<'a>(
    f: &'a mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>,
) -> impl FnMut(ValueOrHandler) + 'a {
    let mut done = false;
    move |v| {
        if !done && f(v).is_break() {
            done = true;
        }
    }
}

impl PathValue for MapHandler {
    fn get_by_key(&self, key: &str) -> Option<ValueOrHandler> {
        self.get_(key)
    }

    fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
        self.for_each_value_for_path(stoppable_cb(f));
    }

    fn length_for_path(&self) -> usize {
        self.len()
    }

    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError> {
        Ok(ValueOrHandler::Handler(Handler::Map(self.clone())))
    }
}

macro_rules! impl_list_path_value {
    ($handler:ty, $variant:ident) => {
        impl PathValue for $handler {
            fn get_by_index(&self, index: isize) -> Option<ValueOrHandler> {
                resolve_list_index(self.len(), index).and_then(|i| self.get_(i))
            }

            fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
                self.for_each(stoppable_cb(f));
            }

            fn length_for_path(&self) -> usize {
                self.len()
            }

            fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError> {
                Ok(ValueOrHandler::Handler(Handler::$variant(self.clone())))
            }
        }
    };
}

impl_list_path_value!(ListHandler, List);
impl_list_path_value!(MovableListHandler, MovableList);

impl PathValue for TextHandler {
    fn length_for_path(&self) -> usize {
        self.len_unicode()
    }

    fn clone_this(&self) -> Result<ValueOrHandler, JsonPathError> {
        Ok(ValueOrHandler::Handler(Handler::Text(self.clone())))
    }
}

impl PathValue for TreeHandler {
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
        LoroValue::get_by_key(self, key)
            .cloned()
            .map(ValueOrHandler::Value)
    }

    fn get_by_index(&self, index: isize) -> Option<ValueOrHandler> {
        LoroValue::get_by_index(self, index)
            .cloned()
            .map(ValueOrHandler::Value)
    }

    fn for_each_for_path(&self, f: &mut dyn FnMut(ValueOrHandler) -> ControlFlow<()>) {
        match self {
            LoroValue::List(list) => {
                let _ = list
                    .iter()
                    .try_for_each(|item| f(ValueOrHandler::Value(item.clone())));
            }
            LoroValue::Map(map) => {
                let _ = map
                    .values()
                    .try_for_each(|v| f(ValueOrHandler::Value(v.clone())));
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
