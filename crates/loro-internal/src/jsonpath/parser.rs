//! Hand-written RFC 9535 JSONPath recursive-descent parser (plus Loro's
//! `contains`, `in`, and array-literal filter extensions).

use std::{collections::HashMap, ops::RangeInclusive, sync::OnceLock};

use crate::jsonpath::ast::{
    ComparisonOperator, FilterExpression, LogicalOperator, Segment, Selector,
};
use crate::jsonpath::errors::{JSONPathError, JSONPathErrorType};
use crate::jsonpath::Query;

#[derive(Debug)]
pub enum ExpressionType {
    Logical,
    Nodes,
    Value,
}

#[derive(Debug)]
pub struct FunctionSignature {
    pub param_types: Vec<ExpressionType>,
    pub return_type: ExpressionType,
}

pub fn standard_functions() -> HashMap<String, FunctionSignature> {
    use ExpressionType as T;
    [
        ("count", vec![T::Nodes], T::Value),
        ("length", vec![T::Value], T::Value),
        ("match", vec![T::Value, T::Value], T::Logical),
        ("search", vec![T::Value, T::Value], T::Logical),
        ("value", vec![T::Nodes], T::Value),
    ]
    .into_iter()
    .map(|(n, param_types, return_type)| {
        (
            n.to_owned(),
            FunctionSignature {
                param_types,
                return_type,
            },
        )
    })
    .collect()
}

#[derive(Debug)]
pub struct JSONPathParser {
    pub index_range: RangeInclusive<i64>,
    pub function_signatures: HashMap<String, FunctionSignature>,
}

impl Default for JSONPathParser {
    fn default() -> Self {
        Self::new()
    }
}

impl JSONPathParser {
    pub fn standard() -> &'static Self {
        static STANDARD: OnceLock<JSONPathParser> = OnceLock::new();
        STANDARD.get_or_init(Self::new)
    }

    pub fn new() -> Self {
        Self {
            index_range: ((-2_i64).pow(53) + 1..=2_i64.pow(53) - 1),
            function_signatures: standard_functions(),
        }
    }

    pub fn add_function(
        &mut self,
        name: &str,
        params: Vec<ExpressionType>,
        returns: ExpressionType,
    ) {
        self.function_signatures.insert(
            name.to_owned(),
            FunctionSignature {
                param_types: params,
                return_type: returns,
            },
        );
    }

    pub fn parse(&self, query: &str) -> Result<Query, JSONPathError> {
        let mut cursor = Cursor {
            src: query,
            bytes: query.as_bytes(),
            pos: 0,
            depth: 0,
            parser: self,
        };
        if cursor.peek() != Some(b'$') {
            return Err(cursor.syntax_err("JSONPath query must start with `$`"));
        }
        cursor.pos += 1;
        let (segments, _) = cursor.parse_segments()?;
        if cursor.pos < cursor.bytes.len() {
            return Err(cursor.syntax_err("unexpected trailing input"));
        }
        Ok(Query { segments })
    }

    fn return_type(&self, name: &str) -> Option<&ExpressionType> {
        self.function_signatures.get(name).map(|s| &s.return_type)
    }

    fn assert_comparable(&self, expr: &FilterExpression) -> Result<(), JSONPathError> {
        match expr {
            FilterExpression::RelativeQuery { query } | FilterExpression::RootQuery { query }
                if !query.is_singular() =>
            {
                Err(JSONPathError::typ(
                    "non-singular query is not comparable".into(),
                ))
            }
            FilterExpression::Function { name, .. }
                if !matches!(self.return_type(name), Some(ExpressionType::Value)) =>
            {
                Err(JSONPathError::typ(format!(
                    "result of {name}() is not comparable"
                )))
            }
            _ => Ok(()),
        }
    }

    fn assert_compared(&self, expr: &FilterExpression) -> Result<(), JSONPathError> {
        if let FilterExpression::Function { name, .. } = expr {
            if matches!(self.return_type(name), Some(ExpressionType::Value)) {
                return Err(JSONPathError::typ(format!(
                    "result of {name}() must be compared"
                )));
            }
        }
        Ok(())
    }

    fn assert_well_typed(
        &self,
        func_name: &str,
        args: Vec<(FilterExpression, bool)>,
    ) -> Result<Vec<FilterExpression>, JSONPathError> {
        let sig = self
            .function_signatures
            .get(func_name)
            .ok_or_else(|| JSONPathError::name(format!("unknown function `{func_name}`")))?;
        let expected = sig.param_types.len();
        if args.len() != expected {
            let s = if expected > 1 { "s" } else { "" };
            return Err(JSONPathError::typ(format!(
                "{func_name}() takes {expected} argument{s} but {} were given",
                args.len()
            )));
        }
        for (idx, typ) in sig.param_types.iter().enumerate() {
            let (ref arg, logical_only) = args[idx];
            let (ok, label) = match typ {
                ExpressionType::Value => (!logical_only && self.is_value_type(arg), "Value"),
                ExpressionType::Logical => (self.is_logical_type(arg), "Logical"),
                ExpressionType::Nodes => (!logical_only && self.is_nodes_type(arg), "Nodes"),
            };
            if !ok {
                return Err(JSONPathError::typ(format!(
                    "argument {} of {func_name}() must be of a '{label}' type",
                    idx + 1
                )));
            }
        }
        Ok(args.into_iter().map(|(arg, _)| arg).collect())
    }

    fn is_value_type(&self, expr: &FilterExpression) -> bool {
        expr.is_literal()
            || match expr {
                FilterExpression::RelativeQuery { query }
                | FilterExpression::RootQuery { query } => query.is_singular(),
                FilterExpression::Function { name, .. } => {
                    matches!(self.return_type(name), Some(ExpressionType::Value))
                }
                _ => false,
            }
    }

    fn is_nodes_type(&self, expr: &FilterExpression) -> bool {
        match expr {
            FilterExpression::RelativeQuery { .. } | FilterExpression::RootQuery { .. } => true,
            FilterExpression::Function { name, .. } => {
                matches!(self.return_type(name), Some(ExpressionType::Nodes))
            }
            _ => false,
        }
    }

    fn is_logical_type(&self, expr: &FilterExpression) -> bool {
        match expr {
            FilterExpression::RelativeQuery { .. }
            | FilterExpression::RootQuery { .. }
            | FilterExpression::Logical { .. }
            | FilterExpression::Comparison { .. }
            | FilterExpression::Not { .. } => true,
            FilterExpression::Function { name, .. } => matches!(
                self.return_type(name),
                Some(ExpressionType::Logical | ExpressionType::Nodes)
            ),
            _ => false,
        }
    }
}

#[derive(Copy, Clone)]
enum AtomKind {
    Literal,
    Query(bool),
    Function,
}

#[inline]
fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

#[inline]
fn is_name_first(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || c >= '\u{80}'
}

#[inline]
fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

const MAX_PARSE_DEPTH: usize = 256;

struct Cursor<'a, 'p> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
    parser: &'p JSONPathParser,
}

impl<'a, 'p> Cursor<'a, 'p> {
    fn with_depth<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, JSONPathError>,
    ) -> Result<T, JSONPathError> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(JSONPathError::syntax(
                "JSONPath nesting depth exceeds maximum".into(),
            ));
        }
        self.depth += 1;
        let res = f(self);
        self.depth -= 1;
        res
    }
    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    fn skip_ws(&mut self) {
        while self.peek().is_some_and(is_blank) {
            self.pos += 1;
        }
    }

    #[inline]
    fn eat_digits(&mut self) -> usize {
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        self.pos - start
    }

    fn syntax_err(&self, msg: &str) -> JSONPathError {
        JSONPathError::syntax(format!("{msg} at byte {}", self.pos))
    }

    fn lexer_err(msg: impl Into<String>) -> JSONPathError {
        JSONPathError::new(JSONPathErrorType::LexerError, msg.into())
    }

    fn parse_delimited<T>(
        &mut self,
        close: u8,
        allow_empty: bool,
        item: fn(&mut Self) -> Result<T, JSONPathError>,
    ) -> Result<(Vec<T>, bool), JSONPathError> {
        self.pos += 1;
        let before = self.pos;
        self.skip_ws();
        let mut had_ws = self.pos != before;
        let mut items = Vec::new();
        if allow_empty && self.peek() == Some(close) {
            self.pos += 1;
            return Ok((items, had_ws));
        }
        loop {
            items.push(item(self)?);
            let before = self.pos;
            self.skip_ws();
            had_ws |= self.pos != before;
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                }
                Some(c) if c == close => {
                    self.pos += 1;
                    return Ok((items, had_ws));
                }
                _ => return Err(self.syntax_err("unexpected token in delimited list")),
            }
        }
    }

    fn parse_segments(&mut self) -> Result<(Segment, bool), JSONPathError> {
        let (mut acc, mut strict) = (Segment::Root {}, true);
        loop {
            let saved = self.pos;
            self.skip_ws();
            let (recursive, selectors) = match self.peek() {
                Some(b'[') => {
                    let (sels, ws) = self.parse_delimited(b']', false, Self::parse_selector)?;
                    strict &= !ws
                        && matches!(
                            sels.as_slice(),
                            [Selector::Name { .. } | Selector::Index { .. }]
                        );
                    (false, sels)
                }
                Some(b'.') if self.bytes.get(self.pos + 1) == Some(&b'.') => {
                    self.pos += 2;
                    strict = false;
                    let sels = if self.peek() == Some(b'[') {
                        self.parse_delimited(b']', false, Self::parse_selector)?.0
                    } else {
                        self.parse_dot_child()?
                    };
                    (true, sels)
                }
                Some(b'.') => {
                    self.pos += 1;
                    let sels = self.parse_dot_child()?;
                    strict &= matches!(sels.as_slice(), [Selector::Name { .. }]);
                    (false, sels)
                }
                _ => {
                    self.pos = saved;
                    return Ok((acc, strict));
                }
            };
            let left = Box::new(acc);
            acc = if recursive {
                Segment::Recursive { left, selectors }
            } else {
                Segment::Child { left, selectors }
            };
        }
    }

    fn parse_dot_child(&mut self) -> Result<Vec<Selector>, JSONPathError> {
        if self.peek() == Some(b'*') {
            self.pos += 1;
            Ok(vec![Selector::Wild {}])
        } else {
            Ok(vec![Selector::Name {
                name: self.parse_member_name()?,
            }])
        }
    }

    fn parse_selector(&mut self) -> Result<Selector, JSONPathError> {
        match self.peek() {
            Some(b'"' | b'\'') => Ok(Selector::Name {
                name: self.parse_string()?,
            }),
            Some(b'*') => {
                self.pos += 1;
                Ok(Selector::Wild {})
            }
            Some(b'?') => self.with_depth(|this| {
                this.pos += 1;
                this.skip_ws();
                Ok(Selector::Filter {
                    expression: Box::new(this.parse_logical_or_expr()?),
                })
            }),
            Some(b':') => {
                self.pos += 1;
                self.parse_slice_after_colon(None)
            }
            Some(b'-' | b'0'..=b'9') => {
                let first = self.parse_i_json_int()?;
                let saved = self.pos;
                self.skip_ws();
                if self.peek() == Some(b':') {
                    self.pos += 1;
                    self.parse_slice_after_colon(Some(first))
                } else {
                    self.pos = saved;
                    Ok(Selector::Index { index: first })
                }
            }
            _ => Err(self.syntax_err("expected selector")),
        }
    }

    fn parse_slice_after_colon(&mut self, start: Option<i64>) -> Result<Selector, JSONPathError> {
        self.skip_ws();
        let stop = if matches!(self.peek(), Some(b'-' | b'0'..=b'9')) {
            let v = self.parse_i_json_int()?;
            self.skip_ws();
            Some(v)
        } else {
            None
        };
        let step = if self.peek() == Some(b':') {
            self.pos += 1;
            self.skip_ws();
            matches!(self.peek(), Some(b'-' | b'0'..=b'9'))
                .then(|| self.parse_i_json_int())
                .transpose()?
        } else {
            None
        };
        Ok(Selector::Slice { start, stop, step })
    }

    fn parse_member_name(&mut self) -> Result<String, JSONPathError> {
        let rest = &self.src[self.pos..];
        let mut chars = rest.chars();
        let first = chars
            .next()
            .filter(|&c| is_name_first(c))
            .ok_or_else(|| self.syntax_err("expected member name"))?;
        let len = first.len_utf8()
            + chars
                .take_while(|&c| is_name_first(c) || c.is_ascii_digit())
                .map(char::len_utf8)
                .sum::<usize>();
        let name = rest[..len].to_owned();
        self.pos += len;
        Ok(name)
    }

    fn eat_int(&mut self, allow_neg_zero: bool) -> Result<(), JSONPathError> {
        let neg = self.peek() == Some(b'-');
        if neg {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') if !neg || allow_neg_zero => {
                self.pos += 1;
                if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    return Err(self.syntax_err("leading zeros are not allowed"));
                }
                Ok(())
            }
            Some(b'1'..=b'9') => {
                self.eat_digits();
                Ok(())
            }
            _ => Err(self.syntax_err("invalid integer")),
        }
    }

    fn parse_i_json_int(&mut self) -> Result<i64, JSONPathError> {
        let start = self.pos;
        self.eat_int(false)?;
        let raw = &self.src[start..self.pos];
        raw.parse::<i64>()
            .ok()
            .filter(|v| self.parser.index_range.contains(v))
            .ok_or_else(|| JSONPathError::syntax(format!("index out of range `{raw}`")))
    }

    fn parse_string(&mut self) -> Result<String, JSONPathError> {
        let Some(quote @ (b'"' | b'\'')) = self.peek() else {
            return Err(self.syntax_err("expected string literal"));
        };
        self.pos += 1;
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b == quote {
                out.push_str(&self.src[chunk_start..self.pos]);
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err(Self::lexer_err(format!(
                    "unescaped control character 0x{b:02X} in string"
                )));
            }
            if b == b'\\' {
                out.push_str(&self.src[chunk_start..self.pos]);
                self.pos += 1;
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| Self::lexer_err("unterminated escape sequence"))?;
                self.pos += 1;
                let ch = match esc {
                    c if c == quote => quote as char,
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\x08',
                    b'f' => '\x0C',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => self.parse_unicode_escape()?,
                    _ => {
                        let bad_ch = self.src[self.pos - 1..]
                            .chars()
                            .next()
                            .unwrap_or(esc as char);
                        return Err(Self::lexer_err(format!(
                            "invalid escape sequence `\\{bad_ch}`"
                        )));
                    }
                };
                out.push(ch);
                chunk_start = self.pos;
            } else {
                self.pos += 1;
            }
        }
        Err(Self::lexer_err("unterminated string literal"))
    }

    fn parse_hex4(&mut self) -> Result<u32, JSONPathError> {
        let val = self
            .src
            .get(self.pos..self.pos + 4)
            .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|s| u32::from_str_radix(s, 16).unwrap())
            .ok_or_else(|| Self::lexer_err("invalid unicode escape"))?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_unicode_escape(&mut self) -> Result<char, JSONPathError> {
        let code = self.parse_hex4()?;
        let cp = if (0xD800..=0xDBFF).contains(&code) {
            if !self.bytes[self.pos..].starts_with(b"\\u") {
                return Err(Self::lexer_err("unpaired high surrogate in unicode escape"));
            }
            self.pos += 2;
            let low = self.parse_hex4()?;
            if !(0xDC00..=0xDFFF).contains(&low) {
                return Err(Self::lexer_err("invalid low surrogate in unicode escape"));
            }
            0x10000 + (((code - 0xD800) << 10) | (low - 0xDC00))
        } else if (0xDC00..=0xDFFF).contains(&code) {
            return Err(Self::lexer_err("unpaired low surrogate in unicode escape"));
        } else {
            code
        };
        char::from_u32(cp).ok_or_else(|| Self::lexer_err("invalid unicode scalar value"))
    }

    fn parse_logical_or_expr(&mut self) -> Result<FilterExpression, JSONPathError> {
        let acc = self.parse_basic_expr()?;
        self.parser.assert_compared(&acc)?;
        self.finish_logical(acc)
    }

    fn parse_logical_and_expr(&mut self) -> Result<FilterExpression, JSONPathError> {
        let acc = self.parse_basic_expr()?;
        self.parser.assert_compared(&acc)?;
        self.parse_logical_tail(acc, b"&&", LogicalOperator::And, Self::parse_basic_expr)
    }

    fn finish_logical(
        &mut self,
        expr: FilterExpression,
    ) -> Result<FilterExpression, JSONPathError> {
        let expr =
            self.parse_logical_tail(expr, b"&&", LogicalOperator::And, Self::parse_basic_expr)?;
        self.parse_logical_tail(
            expr,
            b"||",
            LogicalOperator::Or,
            Self::parse_logical_and_expr,
        )
    }

    fn parse_logical_tail(
        &mut self,
        mut acc: FilterExpression,
        op_bytes: &[u8],
        operator: LogicalOperator,
        parse_rhs: fn(&mut Self) -> Result<FilterExpression, JSONPathError>,
    ) -> Result<FilterExpression, JSONPathError> {
        loop {
            let saved = self.pos;
            self.skip_ws();
            if self.bytes[self.pos..].starts_with(op_bytes) {
                self.parser.assert_compared(&acc)?;
                self.pos += op_bytes.len();
                self.skip_ws();
                let right = parse_rhs(self)?;
                self.parser.assert_compared(&right)?;
                acc = FilterExpression::Logical {
                    left: Box::new(acc),
                    operator,
                    right: Box::new(right),
                };
            } else {
                self.pos = saved;
                return Ok(acc);
            }
        }
    }

    fn parse_basic_expr(&mut self) -> Result<FilterExpression, JSONPathError> {
        match self.peek() {
            Some(b'!') => {
                self.pos += 1;
                self.skip_ws();
                let inner = match self.peek() {
                    Some(b'(') => self.parse_paren_inner()?,
                    Some(b'@' | b'$') => self.parse_filter_query()?.0,
                    Some(b'a'..=b'z') => {
                        let expr = self.parse_function_expr()?;
                        self.parser.assert_compared(&expr)?;
                        expr
                    }
                    _ => return Err(self.syntax_err("expected expression after `!`")),
                };
                Ok(FilterExpression::Not {
                    expression: Box::new(inner),
                })
            }
            Some(b'(') => self.parse_paren_inner(),
            _ => {
                let (atom, kind) = self.parse_atom()?;
                let (expr, is_cmp) = self.try_finish_comparison(atom, kind)?;
                if matches!(kind, AtomKind::Literal) && !is_cmp {
                    return Err(self.syntax_err("expected comparison operator"));
                }
                Ok(expr)
            }
        }
    }

    fn parse_paren_inner(&mut self) -> Result<FilterExpression, JSONPathError> {
        self.with_depth(|this| {
            this.pos += 1;
            this.skip_ws();
            let inner = this.parse_logical_or_expr()?;
            this.skip_ws();
            if this.peek() != Some(b')') {
                return Err(this.syntax_err("expected `)`"));
            }
            this.pos += 1;
            Ok(inner)
        })
    }

    fn try_parse_comparison_op(&mut self) -> Option<ComparisonOperator> {
        use ComparisonOperator as C;
        const OPS: &[(&[u8], C, bool)] = &[
            (b"==", C::Eq, false),
            (b"!=", C::Ne, false),
            (b"<=", C::Le, false),
            (b">=", C::Ge, false),
            (b"<", C::Lt, false),
            (b">", C::Gt, false),
            (b"contains", C::Contains, true),
            (b"in", C::In, true),
        ];
        let rest = &self.bytes[self.pos..];
        for &(tok, op, word) in OPS {
            if rest.starts_with(tok)
                && (!word || !rest.get(tok.len()).copied().is_some_and(is_ident_cont))
            {
                self.pos += tok.len();
                return Some(op);
            }
        }
        None
    }

    fn try_finish_comparison(
        &mut self,
        left: FilterExpression,
        kind: AtomKind,
    ) -> Result<(FilterExpression, bool), JSONPathError> {
        let saved = self.pos;
        self.skip_ws();
        let Some(operator) = self.try_parse_comparison_op() else {
            self.pos = saved;
            return Ok((left, false));
        };
        if matches!(kind, AtomKind::Query(false)) {
            return Err(JSONPathError::typ(
                "non-singular query is not comparable".into(),
            ));
        }
        self.skip_ws();
        let (right, rkind) = self.parse_atom()?;
        if matches!(rkind, AtomKind::Query(false)) {
            return Err(JSONPathError::typ(
                "non-singular query is not comparable".into(),
            ));
        }
        self.parser.assert_comparable(&left)?;
        self.parser.assert_comparable(&right)?;
        Ok((
            FilterExpression::Comparison {
                left: Box::new(left),
                operator,
                right: Box::new(right),
            },
            true,
        ))
    }

    fn parse_atom(&mut self) -> Result<(FilterExpression, AtomKind), JSONPathError> {
        match self.peek() {
            Some(b'@' | b'$') => {
                let (expr, strict) = self.parse_filter_query()?;
                Ok((expr, AtomKind::Query(strict)))
            }
            Some(b'a'..=b'z') => match self.try_parse_keyword() {
                Some(lit) => Ok((lit, AtomKind::Literal)),
                None => Ok((self.parse_function_expr()?, AtomKind::Function)),
            },
            _ => Ok((self.parse_literal()?, AtomKind::Literal)),
        }
    }

    fn parse_filter_query(&mut self) -> Result<(FilterExpression, bool), JSONPathError> {
        let is_root = self.peek() == Some(b'$');
        self.pos += 1;
        let (segments, strict_singular) = self.parse_segments()?;
        let query = Box::new(Query { segments });
        let expr = if is_root {
            FilterExpression::RootQuery { query }
        } else {
            FilterExpression::RelativeQuery { query }
        };
        Ok((expr, strict_singular))
    }

    fn try_parse_keyword(&mut self) -> Option<FilterExpression> {
        let rest = &self.bytes[self.pos..];
        let keywords: [(&[u8], FilterExpression); 3] = [
            (b"true", FilterExpression::True_ {}),
            (b"false", FilterExpression::False_ {}),
            (b"null", FilterExpression::Null {}),
        ];
        for (tok, expr) in keywords {
            if rest.starts_with(tok)
                && !rest
                    .get(tok.len())
                    .copied()
                    .is_some_and(|b| is_ident_cont(b) || b == b'(')
            {
                self.pos += tok.len();
                return Some(expr);
            }
        }
        None
    }

    fn parse_literal(&mut self) -> Result<FilterExpression, JSONPathError> {
        match self.peek() {
            Some(b'"' | b'\'') => Ok(FilterExpression::StringLiteral {
                value: self.parse_string()?,
            }),
            Some(b'[') => self.with_depth(|this| {
                Ok(FilterExpression::Array {
                    values: this.parse_delimited(b']', true, Self::parse_literal)?.0,
                })
            }),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(b't' | b'f' | b'n') => self
                .try_parse_keyword()
                .ok_or_else(|| self.syntax_err("expected literal")),
            _ => Err(self.syntax_err("expected literal")),
        }
    }

    fn parse_number(&mut self) -> Result<FilterExpression, JSONPathError> {
        let start = self.pos;
        self.eat_int(true)?;
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if self.eat_digits() == 0 {
                return Err(self.syntax_err("expected digits after decimal point"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.eat_digits() == 0 {
                return Err(self.syntax_err("expected digits in exponent"));
            }
        }
        let raw = &self.src[start..self.pos];
        if raw == "-0" {
            return Ok(FilterExpression::Int { value: 0 });
        }
        if !is_float {
            if let Ok(value) = raw.parse::<i64>() {
                return Ok(FilterExpression::Int { value });
            }
        }
        Ok(FilterExpression::Float {
            value: raw
                .parse::<f64>()
                .map_err(|_| JSONPathError::syntax("invalid float literal".into()))?,
        })
    }

    fn parse_function_expr(&mut self) -> Result<FilterExpression, JSONPathError> {
        self.with_depth(|this| {
            let start = this.pos;
            if !this.peek().is_some_and(|b| b.is_ascii_lowercase()) {
                return Err(this.syntax_err("expected function name"));
            }
            this.pos += 1;
            while this
                .peek()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            {
                this.pos += 1;
            }
            let end = this.pos;
            if this.peek() != Some(b'(') {
                return Err(this.syntax_err("expected `(` after function name"));
            }
            let args = this
                .parse_delimited(b')', true, Self::parse_function_argument)?
                .0;
            let name = &this.src[start..end];
            let args = this.parser.assert_well_typed(name, args)?;
            Ok(FilterExpression::Function {
                name: name.to_owned(),
                args,
            })
        })
    }

    fn parse_function_argument(&mut self) -> Result<(FilterExpression, bool), JSONPathError> {
        if matches!(self.peek(), Some(b'!' | b'(')) {
            return Ok((self.parse_logical_or_expr()?, true));
        }
        let (atom, kind) = self.parse_atom()?;
        let (expr, is_cmp) = self.try_finish_comparison(atom, kind)?;
        if matches!(kind, AtomKind::Literal) && !is_cmp {
            return Ok((expr, false));
        }
        Ok((self.finish_logical(expr)?, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parenthesized_query_is_logical_only_in_function_args() {
        let mut parser = JSONPathParser::new();
        parser.add_function(
            "as_bool",
            vec![ExpressionType::Logical],
            ExpressionType::Logical,
        );

        for invalid in [
            "$[?length((@.a)) == 1]",
            "$[?count((@.a)) == 1]",
            "$[?value((@.a)) == 1]",
            "$[?length(((@.a))) == 1]",
        ] {
            let err = parser
                .parse(invalid)
                .expect_err(&format!("should reject {invalid}"));
            assert!(
                matches!(err.kind, JSONPathErrorType::TypeError),
                "expected TypeError for {invalid}, got {err:?}"
            );
        }

        assert!(parser.parse("$[?as_bool((@.a))]").is_ok());
        assert!(parser.parse("$[?length(@.a) == 1]").is_ok());
        assert!(parser.parse("$[?count(@.a) == 1]").is_ok());
    }

    #[test]
    fn deep_nesting_returns_syntax_error_instead_of_stack_overflow() {
        let parser = JSONPathParser::standard();
        let depth = 10_000;

        let parens = format!("$[?{}@.a{}]", "(".repeat(depth), ")".repeat(depth));
        assert!(matches!(
            parser.parse(&parens).unwrap_err().kind,
            JSONPathErrorType::SyntaxError
        ));

        let arrays = format!("$[?@.a == {}1{}]", "[".repeat(depth), "]".repeat(depth));
        assert!(matches!(
            parser.parse(&arrays).unwrap_err().kind,
            JSONPathErrorType::SyntaxError
        ));

        let filters = format!("${}@.a{}", "[?@[".repeat(depth), "]]".repeat(depth));
        assert!(matches!(
            parser.parse(&filters).unwrap_err().kind,
            JSONPathErrorType::SyntaxError
        ));
    }

    #[test]
    fn invalid_non_ascii_escape_formats_full_char() {
        let parser = JSONPathParser::standard();
        let err = parser.parse("$['\\é']").unwrap_err();
        assert!(matches!(err.kind, JSONPathErrorType::LexerError));
        assert!(err.to_string().contains("\\é"), "unexpected err: {err}");
    }
}
