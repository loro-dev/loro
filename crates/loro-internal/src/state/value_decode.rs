//! The postcard value layout is recursive, but reading it must not use the call
//! stack. Keep the shallow header variants in the same order as LoroValue's
//! binary Serialize implementation in loro-common/src/value.rs.

use loro_common::{ContainerID, LoroError, LoroResult, LoroValue};
use rustc_hash::FxHashMap;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
enum Header {
    Null,
    Bool(bool),
    Double(f64),
    I32(i64),
    String(String),
    List(usize),
    Map(usize),
    Container(ContainerID),
    Binary(Vec<u8>),
}

type Decoder<'a> = postcard::Deserializer<'a, postcard::de_flavors::Slice<'a>>;

fn decode_error(err: postcard::Error) -> LoroError {
    LoroError::DecodeError(format!("Decode snapshot value failed: {err}").into_boxed_str())
}

fn read<'a, T: Deserialize<'a>>(decoder: &mut Decoder<'a>) -> LoroResult<T> {
    T::deserialize(decoder).map_err(decode_error)
}

enum Collection {
    List(Vec<LoroValue>),
    Map(FxHashMap<String, LoroValue>),
}

struct Frame {
    left: usize,
    collection: Collection,
    key: Option<String>,
}

impl Frame {
    fn new(left: usize, is_map: bool) -> Self {
        Self {
            left,
            // Do not reserve an untrusted length before reading any elements.
            collection: if is_map {
                Collection::Map(FxHashMap::default())
            } else {
                Collection::List(Vec::new())
            },
            key: None,
        }
    }

    fn push(&mut self, value: LoroValue) {
        match &mut self.collection {
            Collection::List(list) => list.push(value),
            Collection::Map(map) => {
                map.insert(self.key.take().unwrap(), value);
            }
        }
        self.left -= 1;
    }

    fn into_value(self) -> LoroValue {
        match self.collection {
            Collection::List(list) => LoroValue::List(list.into()),
            Collection::Map(map) => LoroValue::Map(map.into()),
        }
    }
}

/// Read a bare postcard map/list followed by the remaining state metadata.
pub(super) fn decode_collection(bytes: &[u8], is_map: bool) -> LoroResult<(LoroValue, &[u8])> {
    let mut decoder = Decoder::from_bytes(bytes);
    let root = Frame::new(read(&mut decoder)?, is_map);
    let value = decode(&mut decoder, Some(root))?;
    Ok((value, decoder.finalize().map_err(decode_error)?))
}

/// Read a bare postcard map directly into the ordered lazy-value cache.
/// Nested values still use heap frames; never reserve an untrusted map length.
pub(super) fn decode_btree_map(bytes: &[u8]) -> LoroResult<(BTreeMap<String, LoroValue>, &[u8])> {
    let mut decoder = Decoder::from_bytes(bytes);
    let len: usize = read(&mut decoder)?;
    let mut map = BTreeMap::new();
    for _ in 0..len {
        let key = read(&mut decoder)?;
        let value = decode_value_inner(&mut decoder)?;
        map.insert(key, value);
    }
    Ok((map, decoder.finalize().map_err(decode_error)?))
}

/// Read one enum-tagged value embedded in an internal binary field.
pub(super) fn decode_value(bytes: &[u8]) -> LoroResult<(LoroValue, &[u8])> {
    let mut decoder = Decoder::from_bytes(bytes);
    let value = decode_value_inner(&mut decoder)?;
    Ok((value, decoder.finalize().map_err(decode_error)?))
}

fn decode_value_inner(decoder: &mut Decoder<'_>) -> LoroResult<LoroValue> {
    let value = match read::<Header>(decoder)? {
        Header::Null => LoroValue::Null,
        Header::Bool(v) => LoroValue::Bool(v),
        Header::Double(v) => LoroValue::Double(v),
        Header::I32(v) => LoroValue::I64(v),
        Header::String(v) => LoroValue::String(v.into()),
        Header::Container(v) => LoroValue::Container(v),
        Header::Binary(v) => LoroValue::Binary(v.into()),
        Header::List(len) => return decode(decoder, Some(Frame::new(len, false))),
        Header::Map(len) => return decode(decoder, Some(Frame::new(len, true))),
    };
    Ok(value)
}

fn decode(decoder: &mut Decoder<'_>, root: Option<Frame>) -> LoroResult<LoroValue> {
    let mut stack: Vec<_> = root.into_iter().collect();
    loop {
        if let Some(frame) = stack.pop_if(|frame| frame.left == 0) {
            let value = frame.into_value();
            if let Some(parent) = stack.last_mut() {
                parent.push(value);
                continue;
            }
            return Ok(value);
        }

        if let Some(frame) = stack.last_mut() {
            if matches!(frame.collection, Collection::Map(_)) {
                frame.key = Some(read(decoder)?);
            }
        }
        let value = match read::<Header>(decoder)? {
            Header::Null => LoroValue::Null,
            Header::Bool(v) => LoroValue::Bool(v),
            Header::Double(v) => LoroValue::Double(v),
            Header::I32(v) => LoroValue::I64(v),
            Header::String(v) => LoroValue::String(v.into()),
            Header::Container(v) => LoroValue::Container(v),
            Header::Binary(v) => LoroValue::Binary(v.into()),
            Header::List(len) => {
                stack.push(Frame::new(len, false));
                continue;
            }
            Header::Map(len) => {
                stack.push(Frame::new(len, true));
                continue;
            }
        };
        if let Some(frame) = stack.last_mut() {
            frame.push(value);
        } else {
            return Ok(value);
        }
    }
}

/// Write `values` in the postcard layout of `Vec<LoroValue>` without recursing through
/// child values; the counterpart of `decode_collection(bytes, false)`.
pub(super) fn encode_list<W: std::io::Write>(
    values: &[LoroValue],
    mut writer: W,
) -> postcard::Result<()> {
    postcard::to_io(&values.len(), &mut writer)?;
    for value in values {
        encode_value(value, &mut writer)?;
    }
    Ok(())
}

/// Write `map` in the postcard layout of `FxHashMap<String, LoroValue>` without recursing
/// through child values; the counterpart of `decode_collection(bytes, true)`.
pub(super) fn encode_map<W: std::io::Write>(
    map: &FxHashMap<String, LoroValue>,
    mut writer: W,
) -> postcard::Result<()> {
    postcard::to_io(&map.len(), &mut writer)?;
    for (key, value) in map {
        postcard::to_io(key.as_str(), &mut writer)?;
        encode_value(value, &mut writer)?;
    }
    Ok(())
}

/// Write the same postcard enum layout without recursing through child values.
pub(super) fn encode_value<W: std::io::Write>(
    value: &LoroValue,
    mut writer: W,
) -> postcard::Result<()> {
    enum Task<'a> {
        Value(&'a LoroValue),
        Key(&'a str),
    }
    let mut pending = vec![Task::Value(value)];
    while let Some(task) = pending.pop() {
        let value = match task {
            Task::Value(value) => value,
            Task::Key(key) => {
                postcard::to_io(key, &mut writer)?;
                continue;
            }
        };
        let tag: u32 = match value {
            LoroValue::Null => 0,
            LoroValue::Bool(_) => 1,
            LoroValue::Double(_) => 2,
            LoroValue::I64(_) => 3,
            LoroValue::String(_) => 4,
            LoroValue::List(_) => 5,
            LoroValue::Map(_) => 6,
            LoroValue::Container(_) => 7,
            LoroValue::Binary(_) => 8,
        };
        postcard::to_io(&tag, &mut writer)?;
        match value {
            LoroValue::Null => {}
            LoroValue::Bool(v) => {
                postcard::to_io(v, &mut writer)?;
            }
            LoroValue::Double(v) => {
                postcard::to_io(v, &mut writer)?;
            }
            LoroValue::I64(v) => {
                postcard::to_io(v, &mut writer)?;
            }
            LoroValue::String(v) => {
                postcard::to_io(&**v, &mut writer)?;
            }
            LoroValue::Container(v) => {
                postcard::to_io(v, &mut writer)?;
            }
            LoroValue::Binary(v) => {
                postcard::to_io(&**v, &mut writer)?;
            }
            LoroValue::List(v) => {
                postcard::to_io(&v.len(), &mut writer)?;
                pending.extend(v.iter().rev().map(Task::Value));
            }
            LoroValue::Map(v) => {
                postcard::to_io(&v.len(), &mut writer)?;
                let start = pending.len();
                for (key, value) in v.iter() {
                    pending.push(Task::Key(key));
                    pending.push(Task::Value(value));
                }
                pending[start..].reverse();
            }
        }
    }
    Ok(())
}

/// Borrowed value header decoded directly from a cold postcard byte slice with
/// zero heap allocation for strings, binary payloads, and collection lengths.
#[derive(Debug)]
pub enum PostcardValueHeader<'a> {
    Null,
    Bool(bool),
    Double(f64),
    I64(i64),
    String(&'a str),
    List(usize),
    Map(usize),
    Container(ContainerID),
    Binary(&'a [u8]),
}

struct BorrowedBytes<'a>(&'a [u8]);

impl<'de: 'a, 'a> Deserialize<'de> for BorrowedBytes<'a> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = BorrowedBytes<'de>;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("borrowed byte slice")
            }
            fn visit_borrowed_bytes<E>(self, v: &'de [u8]) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(BorrowedBytes(v))
            }
        }
        deserializer.deserialize_bytes(Visitor)
    }
}

#[derive(Deserialize)]
enum BorrowedHeader<'a> {
    Null,
    Bool(bool),
    Double(f64),
    I32(i64),
    String(&'a str),
    List(usize),
    Map(usize),
    Container(ContainerID),
    #[serde(borrow)]
    Binary(BorrowedBytes<'a>),
}

/// Zero-allocation streaming cursor over a cold postcard-encoded container value payload.
///
/// [`Self::read_value_header`] validates nested list and map lengths against
/// remaining bytes automatically, so callers can never allocate or loop on
/// untrusted collection lengths.
#[derive(Debug)]
pub struct ColdPostcardCursor<'a> {
    rest: &'a [u8],
}

impl<'a> ColdPostcardCursor<'a> {
    #[inline]
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }

    #[inline]
    pub fn remaining_bytes(&self) -> usize {
        self.rest.len()
    }

    #[inline]
    pub(crate) fn read_len(&mut self) -> LoroResult<usize> {
        let (v, rest) = postcard::take_from_bytes(self.rest).map_err(decode_error)?;
        self.rest = rest;
        Ok(v)
    }

    #[inline]
    pub fn read_str(&mut self) -> LoroResult<&'a str> {
        let (v, rest) = postcard::take_from_bytes(self.rest).map_err(decode_error)?;
        self.rest = rest;
        Ok(v)
    }

    #[inline]
    pub fn read_value_header(&mut self) -> LoroResult<PostcardValueHeader<'a>> {
        let (h, rest) =
            postcard::take_from_bytes::<BorrowedHeader<'a>>(self.rest).map_err(decode_error)?;
        self.rest = rest;
        Ok(match h {
            BorrowedHeader::Null => PostcardValueHeader::Null,
            BorrowedHeader::Bool(v) => PostcardValueHeader::Bool(v),
            BorrowedHeader::Double(v) => PostcardValueHeader::Double(v),
            BorrowedHeader::I32(v) => PostcardValueHeader::I64(v),
            BorrowedHeader::String(v) => PostcardValueHeader::String(v),
            BorrowedHeader::List(len) => {
                validate_collection_len(len, self.rest.len(), false)?;
                PostcardValueHeader::List(len)
            }
            BorrowedHeader::Map(len) => {
                validate_collection_len(len, self.rest.len(), true)?;
                PostcardValueHeader::Map(len)
            }
            BorrowedHeader::Container(cid) => PostcardValueHeader::Container(cid),
            BorrowedHeader::Binary(b) => PostcardValueHeader::Binary(b.0),
        })
    }
}

fn validate_collection_len(len: usize, remaining: usize, is_map: bool) -> LoroResult<()> {
    let max_possible = if is_map { remaining / 2 } else { remaining };
    if len > max_possible {
        return Err(LoroError::DecodeError(
            "Decode snapshot value failed: invalid collection length"
                .to_string()
                .into_boxed_str(),
        ));
    }
    Ok(())
}

/// Top-level collection kind stored inside a [`ColdPostcard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColdCollectionKind {
    Map,
    List,
}

/// `(key_start, key_end, val_offset)` byte offsets of one top-level map entry
/// inside a [`ColdPostcard`]'s raw buffer.
pub type ColdMapEntryOffsets = (usize, usize, usize);

/// Validated zero-copy reference to a cold postcard-encoded container payload
/// (`Map`, `List`, or `MovableList`) stored in snapshot bytes.
///
/// The root length varint has already been parsed and sanity-checked against
/// the buffer tail, and `entries_offset` points directly to the first entry.
#[derive(Debug, Clone)]
pub struct ColdPostcard {
    bytes: bytes::Bytes,
    entries_offset: usize,
    len: usize,
    kind: ColdCollectionKind,
}

impl ColdPostcard {
    pub(crate) fn parse(
        bytes: bytes::Bytes,
        payload_offset: usize,
        kind: ColdCollectionKind,
    ) -> LoroResult<Self> {
        let Some(slice) = bytes.get(payload_offset..) else {
            return Err(LoroError::DecodeError(
                "Decode snapshot value failed: payload offset out of range"
                    .to_string()
                    .into_boxed_str(),
            ));
        };
        let mut cursor = ColdPostcardCursor::new(slice);
        let len = cursor.read_len()?;
        validate_collection_len(
            len,
            cursor.remaining_bytes(),
            kind == ColdCollectionKind::Map,
        )?;
        let entries_offset = bytes.len() - cursor.remaining_bytes();
        Ok(Self {
            bytes,
            entries_offset,
            len,
            kind,
        })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn kind(&self) -> ColdCollectionKind {
        self.kind
    }

    #[inline]
    pub fn is_map(&self) -> bool {
        self.kind == ColdCollectionKind::Map
    }

    #[inline]
    pub fn entries_offset(&self) -> usize {
        self.entries_offset
    }

    #[inline]
    pub fn entries_cursor(&self) -> ColdPostcardCursor<'_> {
        ColdPostcardCursor::new(&self.bytes[self.entries_offset..])
    }

    #[inline]
    pub fn cursor_at(&self, offset: usize) -> ColdPostcardCursor<'_> {
        ColdPostcardCursor::new(&self.bytes[offset..])
    }

    #[inline]
    pub fn offset_of(&self, cursor: &ColdPostcardCursor<'_>) -> usize {
        self.bytes.len() - cursor.remaining_bytes()
    }

    #[inline]
    pub fn str_at(&self, start: usize, end: usize) -> LoroResult<&str> {
        std::str::from_utf8(&self.bytes[start..end]).map_err(|_| {
            LoroError::DecodeError(
                "Decode snapshot value failed: invalid UTF-8"
                    .to_string()
                    .into_boxed_str(),
            )
        })
    }

    /// Validate the entire postcard structure iteratively with zero value
    /// allocations and invoke `on_child` for every direct child container ID
    /// (including mergeable map markers).
    ///
    /// When `rehash_for_deep_value` is `true`, this is a `Map` sitting at an
    /// exact `FxHashMap` load-factor boundary (`len == 3, 7, 14, 28, ...`), and
    /// at least one child container is present, also returns the rehashed
    /// top-level entry offsets matching `DocState::deep_value_of`'s bucket
    /// order in the same single pass.
    pub fn scan_container(
        &self,
        id: &ContainerID,
        rehash_for_deep_value: bool,
        mut on_child: impl FnMut(ContainerID),
    ) -> LoroResult<Option<Vec<ColdMapEntryOffsets>>> {
        if self.len == 0 {
            return Ok(None);
        }
        let is_map = self.is_map();
        let want_rehash =
            rehash_for_deep_value && is_map && crate::state::fx_map_at_exact_capacity(self.len);
        let mut root_entries: Vec<(&str, usize, usize, usize)> = if want_rehash {
            Vec::with_capacity(self.len)
        } else {
            Vec::new()
        };
        let mut has_child = false;
        let mut cursor = self.entries_cursor();
        let mut stack = vec![(self.len, is_map, true)];
        while let Some(top) = stack.last_mut() {
            if top.0 == 0 {
                stack.pop();
                continue;
            }
            top.0 -= 1;
            let frame_is_map = top.1;
            let is_root_level = top.2;
            let map_key = if frame_is_map {
                let k = cursor.read_str()?;
                if want_rehash && is_root_level {
                    let key_end = self.offset_of(&cursor);
                    let key_start = key_end - k.len();
                    debug_assert_eq!(&self.bytes[key_start..key_end], k.as_bytes());
                    root_entries.push((k, key_start, key_end, key_end));
                }
                Some(k)
            } else {
                None
            };
            match cursor.read_value_header()? {
                PostcardValueHeader::Null
                | PostcardValueHeader::Bool(_)
                | PostcardValueHeader::Double(_)
                | PostcardValueHeader::I64(_)
                | PostcardValueHeader::String(_) => {}
                PostcardValueHeader::Binary(bin) => {
                    if is_root_level && frame_is_map {
                        if let Some(k) = map_key {
                            if let Some(child_kind) =
                                loro_common::parse_mergeable_marker_bytes(id, k, bin)
                            {
                                has_child = true;
                                on_child(ContainerID::new_mergeable(id, k, child_kind));
                            }
                        }
                    }
                }
                PostcardValueHeader::Container(child_cid) => {
                    if is_root_level {
                        has_child = true;
                        on_child(child_cid);
                    }
                }
                PostcardValueHeader::List(len) => {
                    if len > 0 {
                        stack.push((len, false, false));
                    }
                }
                PostcardValueHeader::Map(len) => {
                    if len > 0 {
                        stack.push((len, true, false));
                    }
                }
            }
        }

        if !want_rehash || !has_child {
            return Ok(None);
        }

        // Match `MapState::to_map()` / `LazyDecodedValue::Map` alphabetical
        // insertion into `FxHashMap::with_capacity(len)` followed by
        // `deep_value.rs`'s `map.insert` (`reserve(1)`).
        root_entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let mut map: FxHashMap<&str, ColdMapEntryOffsets> =
            FxHashMap::with_capacity_and_hasher(root_entries.len(), Default::default());
        for (k, ks, ke, vo) in root_entries {
            map.insert(k, (ks, ke, vo));
        }
        map.reserve(1);
        Ok(Some(map.into_values().collect()))
    }

    /// Compute the rehashed top-level entry offsets for `deep_value_key_order`
    /// only when this cold map sits at an exact `FxHashMap` capacity boundary.
    pub fn rehash_map_for_deep_value(
        &self,
        id: &ContainerID,
    ) -> LoroResult<Option<Vec<ColdMapEntryOffsets>>> {
        if !self.is_map() || !crate::state::fx_map_at_exact_capacity(self.len) {
            return Ok(None);
        }
        self.scan_container(id, true, |_| {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loro_common::{ContainerType, ID};

    #[test]
    fn postcard_layout_and_remaining_metadata() {
        let values = vec![
            LoroValue::Null,
            true.into(),
            1.25.into(),
            i64::MIN.into(),
            "a string".into(),
            LoroValue::Binary(vec![0, 128, 255].into()),
            ContainerID::new_root("text", ContainerType::Text).into(),
            ContainerID::new_normal(ID::new(42, 5), ContainerType::Map).into(),
            LoroValue::List(vec![1.into(), LoroValue::List(vec![].into())].into()),
            LoroValue::Map(vec![("key".into(), "value".into())].into()),
        ];
        for value in &values {
            let mut encoded = Vec::new();
            encode_value(value, &mut encoded).unwrap();
            assert_eq!(encoded, postcard::to_stdvec(value).unwrap());
            encoded.extend([99, 100]);
            let (decoded, rest) = decode_value(&encoded).unwrap();
            assert_eq!(&decoded, value);
            assert_eq!(rest, &[99, 100]);
        }
        let mut bytes = postcard::to_stdvec(&values).unwrap();
        // Snapshot writers use the iterative collection encoders.
        let mut encoded = Vec::new();
        encode_list(&values, &mut encoded).unwrap();
        assert_eq!(encoded, bytes);
        bytes.extend([99, 100]);
        let (decoded, rest) = decode_collection(&bytes, false).unwrap();
        assert_eq!(decoded, LoroValue::List(values.clone().into()));
        assert_eq!(rest, &[99, 100]);
        let map: FxHashMap<_, _> = values
            .into_iter()
            .enumerate()
            .map(|(i, value)| (i.to_string(), value))
            .collect();
        let bytes = postcard::to_stdvec(&map).unwrap();
        let mut encoded = Vec::new();
        encode_map(&map, &mut encoded).unwrap();
        assert_eq!(encoded, bytes);
        let (decoded, rest) = decode_collection(&bytes, true).unwrap();
        assert_eq!(decoded, LoroValue::Map(map.into()));
        assert!(rest.is_empty());
    }

    #[test]
    fn ordered_map_layout_duplicate_keys_and_remaining_metadata() {
        let values = vec![
            LoroValue::Null,
            true.into(),
            1.25.into(),
            i64::MIN.into(),
            "a string".into(),
            LoroValue::Binary(vec![0, 128, 255].into()),
            ContainerID::new_root("text", ContainerType::Text).into(),
            ContainerID::new_normal(ID::new(42, 5), ContainerType::Map).into(),
            LoroValue::List(vec![1.into(), LoroValue::List(vec![].into())].into()),
            LoroValue::Map(vec![("nested".into(), "value".into())].into()),
            LoroValue::Map(vec![].into()),
            LoroValue::List(vec![].into()),
        ];
        let expected: BTreeMap<_, _> = values
            .into_iter()
            .enumerate()
            .map(|(i, value)| (format!("key{i}"), value))
            .collect();
        let mut bytes = postcard::to_stdvec(&expected).unwrap();
        bytes.extend([99, 100]);
        let (decoded, rest) = decode_btree_map(&bytes).unwrap();
        assert_eq!(decoded, expected);
        assert_eq!(rest, &[99, 100]);
        let (old, old_rest): (BTreeMap<String, LoroValue>, _) =
            postcard::take_from_bytes(&bytes).unwrap();
        assert_eq!(decoded, old);
        assert_eq!(rest, old_rest);

        let mut duplicate = postcard::to_stdvec(&2usize).unwrap();
        for value in [1, 2] {
            duplicate.extend(postcard::to_stdvec("same").unwrap());
            encode_value(&LoroValue::I64(value), &mut duplicate).unwrap();
        }
        let (decoded, rest) = decode_btree_map(&duplicate).unwrap();
        assert_eq!(decoded, BTreeMap::from([("same".into(), 2.into())]));
        assert!(rest.is_empty());
        let old: BTreeMap<String, LoroValue> = postcard::from_bytes(&duplicate).unwrap();
        assert_eq!(decoded, old);
        let (empty, rest) = decode_btree_map(&[0, 99]).unwrap();
        assert!(empty.is_empty());
        assert_eq!(rest, &[99]);
    }

    #[test]
    fn ordered_map_rejects_truncated_values_and_untrusted_lengths() {
        let map = BTreeMap::from([
            ("first".to_string(), LoroValue::from("a complete string")),
            (
                "second".to_string(),
                LoroValue::List(vec![1.into(), true.into()].into()),
            ),
        ]);
        let bytes = postcard::to_stdvec(&map).unwrap();
        for end in 0..bytes.len() {
            assert!(decode_btree_map(&bytes[..end]).is_err(), "prefix {end}");
        }
        assert_eq!(decode_btree_map(&bytes).unwrap().0, map);
        // A huge declared size with no entries must fail on input, without an
        // allocation proportional to that size or a loop over absent entries.
        let huge_len = postcard::to_stdvec(&usize::MAX).unwrap();
        assert!(decode_btree_map(&huge_len).is_err());
        assert!(decode_btree_map(&[255; 20]).is_err());
        // One valid key followed by an invalid enum tag must return an error.
        let mut invalid = postcard::to_stdvec(&1usize).unwrap();
        invalid.extend(postcard::to_stdvec("key").unwrap());
        invalid.push(255);
        assert!(decode_btree_map(&invalid).is_err());
    }

    #[test]
    fn ordered_map_deep_values_and_error_cleanup_use_bounded_stack() {
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let mut bytes = postcard::to_stdvec(&1usize).unwrap();
                bytes.extend(postcard::to_stdvec("value").unwrap());
                bytes.extend_from_slice(&deep_bytes(20_000)[1..]);
                let (map, rest) = decode_btree_map(&bytes).unwrap();
                assert!(rest.is_empty());
                assert_eq!(map["value"].get_depth(), 20_000);
                drop(map);
                // Keep a fully decoded deep sibling alive until the next entry
                // fails, exercising both returned-map and partial-map cleanup.
                bytes[0] = 2;
                let complete_entry_len = bytes.len();
                bytes.extend(postcard::to_stdvec("broken").unwrap());
                bytes.extend([6, 1, 1, b'a', 255]);
                assert!(decode_btree_map(&bytes).is_err());
                // Replacing a duplicate key must also drop its previous deep
                // value without recursing, before a later entry can fail.
                bytes.truncate(complete_entry_len);
                bytes.extend(postcard::to_stdvec("value").unwrap());
                encode_value(&LoroValue::I64(7), &mut bytes).unwrap();
                let (map, rest) = decode_btree_map(&bytes).unwrap();
                assert_eq!(map, BTreeMap::from([("value".into(), 7.into())]));
                assert!(rest.is_empty());
                bytes[0] = 3;
                bytes.extend(postcard::to_stdvec("broken").unwrap());
                bytes.push(255);
                assert!(decode_btree_map(&bytes).is_err());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    fn deep_bytes(depth: usize) -> Vec<u8> {
        let mut bytes = vec![1]; // a bare one-element list
        for i in 0..depth {
            if i % 2 == 0 {
                bytes.extend([6, 1, 1, b'a']);
            } else {
                bytes.extend([5, 1]);
            }
        }
        bytes.extend([3, 0]); // I64(0)
        bytes
    }

    #[test]
    fn deeply_nested_values_and_error_cleanup_use_bounded_stack() {
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let mut bytes = deep_bytes(20_000);
                let (value, rest) = decode_collection(&bytes, false).unwrap();
                assert!(rest.is_empty());
                assert_eq!(value.get_depth(), 20_001);
                drop(value);
                // A completed deep sibling must also be safely dropped on failure.
                bytes[0] = 2;
                bytes.push(255);
                assert!(decode_collection(&bytes, false).is_err());
                assert!(decode_collection(&[255], true).is_err());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn generic_serde_depth_is_bounded_without_resetting_at_each_child() {
        for tag in [5, 6] {
            for depth in [128, 129, 20_000] {
                let mut bytes = Vec::new();
                for _ in 0..depth {
                    bytes.extend([tag, 1]);
                    if tag == 6 {
                        bytes.extend([1, b'a']);
                    }
                }
                bytes.extend([3, 0]);
                let result = postcard::from_bytes::<LoroValue>(&bytes);
                assert_eq!(result.is_ok(), depth <= 128);
            }
        }
        let siblings = vec![LoroValue::List(vec![].into()); 300];
        let bytes = postcard::to_stdvec(&LoroValue::List(siblings.into())).unwrap();
        assert!(postcard::from_bytes::<LoroValue>(&bytes).is_ok());
    }

    #[test]
    fn cold_postcard_cursor_and_scanner_cover_all_variants_and_reject_corrupt_inputs() {
        let parent_cid = ContainerID::new_root("root", ContainerType::Map);
        let child_cid = ContainerID::new_normal(ID::new(7, 11), ContainerType::List);
        let marker_val = loro_common::mergeable_marker(&parent_cid, "m_child", ContainerType::Text);
        let expected_mergeable =
            ContainerID::new_mergeable(&parent_cid, "m_child", ContainerType::Text);

        let mut map = FxHashMap::default();
        map.insert("null".to_string(), LoroValue::Null);
        map.insert("bool".to_string(), LoroValue::Bool(true));
        map.insert("dbl".to_string(), LoroValue::Double(1.5));
        map.insert("int".to_string(), LoroValue::I64(-42));
        map.insert("str".to_string(), LoroValue::String("hello".into()));
        map.insert(
            "bin".to_string(),
            LoroValue::Binary(vec![0, 128, 255].into()),
        );
        map.insert("child".to_string(), LoroValue::Container(child_cid.clone()));
        map.insert("m_child".to_string(), marker_val);
        map.insert(
            "nested".to_string(),
            LoroValue::List(vec![LoroValue::I64(1), LoroValue::String("x".into())].into()),
        );

        let mut encoded = Vec::new();
        encode_map(&map, &mut encoded).unwrap();
        encoded.extend_from_slice(b"trailing_state_meta");

        let cold = ColdPostcard::parse(
            bytes::Bytes::from(encoded.clone()),
            0,
            ColdCollectionKind::Map,
        )
        .unwrap();
        assert_eq!(cold.len(), map.len());

        let mut found_children = Vec::new();
        assert!(cold
            .scan_container(&parent_cid, false, |cid| {
                found_children.push(cid);
            })
            .unwrap()
            .is_none());
        assert_eq!(found_children.len(), 2);
        assert!(found_children.contains(&child_cid));
        assert!(found_children.contains(&expected_mergeable));

        // Exact capacity boundary (len == 7) with a child container triggers single-pass rehash.
        let mut boundary_map = FxHashMap::default();
        for i in 0..6 {
            boundary_map.insert(format!("k{i}"), LoroValue::I64(i));
        }
        boundary_map.insert("child".to_string(), LoroValue::Container(child_cid.clone()));
        let mut boundary_bytes = Vec::new();
        encode_map(&boundary_map, &mut boundary_bytes).unwrap();
        let boundary_cold = ColdPostcard::parse(
            bytes::Bytes::from(boundary_bytes),
            0,
            ColdCollectionKind::Map,
        )
        .unwrap();
        let mut boundary_children = Vec::new();
        let rehashed = boundary_cold
            .scan_container(&parent_cid, true, |cid| boundary_children.push(cid))
            .unwrap()
            .expect("exact capacity boundary map with child should return rehashed entries");
        assert_eq!(boundary_children, vec![child_cid]);
        assert_eq!(rehashed.len(), 7);

        // Truncated payload must fail validation.
        let truncated = ColdPostcard::parse(
            bytes::Bytes::copy_from_slice(&encoded[..encoded.len() / 2]),
            0,
            ColdCollectionKind::Map,
        )
        .unwrap();
        assert!(truncated
            .scan_container(&parent_cid, false, |_| {})
            .is_err());

        // Untrusted huge root length must fail immediately on parse.
        let mut bogus = Vec::new();
        postcard::to_io(&1_000_000_000usize, &mut bogus).unwrap();
        let bogus_bytes = bytes::Bytes::from(bogus);
        assert!(ColdPostcard::parse(bogus_bytes.clone(), 0, ColdCollectionKind::List).is_err());
        assert!(ColdPostcard::parse(bogus_bytes, 0, ColdCollectionKind::Map).is_err());
    }
}
