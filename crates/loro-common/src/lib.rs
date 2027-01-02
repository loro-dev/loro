#![allow(unused_assignments)]

use std::{fmt::Display, io::Write};

use arbitrary::Arbitrary;
use enum_as_inner::EnumAsInner;

use nonmax::{NonMaxI32, NonMaxU32};
use serde::{Deserialize, Serialize};

#[macro_use]
mod compact_macros;
#[doc(hidden)]
pub mod compact_btree;
#[doc(hidden)]
pub mod compact_map;
#[doc(hidden)]
pub mod compact_sort;
#[cfg(test)]
pub(crate) mod compact_test_support;
mod error;
mod id;
mod internal_string;
mod logging;
mod macros;
mod span;
mod value;

#[cfg(all(target_arch = "wasm32", feature = "compact-map"))]
#[doc(hidden)]
pub use compact_btree::{
    CompactBTreeMap as OrderedMap, CompactBTreeSet as OrderedSet, Entry as OrderedMapEntry,
    Iter as OrderedMapIter,
};
#[cfg(all(target_arch = "wasm32", feature = "compact-map"))]
#[doc(hidden)]
pub use compact_map::{
    CompactHashMap as FxHashMap, CompactHashSet as FxHashSet, Entry as HashMapEntry,
    IntoIter as HashMapIntoIter, Iter as HashMapIter,
};
pub use error::{
    LoroEncodeError, LoroError, LoroResult, LoroTreeError, MemoryLimitExceeded, MemoryLimitKind,
};
pub use internal_string::InternalString;
#[cfg(feature = "logging")]
pub use logging::log::*;
#[cfg(not(all(target_arch = "wasm32", feature = "compact-map")))]
#[doc(hidden)]
pub use rustc_hash::{FxHashMap, FxHashSet};
pub use span::*;
#[cfg(not(all(target_arch = "wasm32", feature = "compact-map")))]
#[doc(hidden)]
pub use std::collections::{
    btree_map::{Entry as OrderedMapEntry, Iter as OrderedMapIter},
    hash_map::{Entry as HashMapEntry, IntoIter as HashMapIntoIter, Iter as HashMapIter},
    BTreeMap as OrderedMap, BTreeSet as OrderedSet,
};

/// Shrink `map` when its capacity exceeds `min_cap` and fewer than a quarter of slots are occupied.
#[inline]
pub fn shrink_map_if_sparse<K: Eq + std::hash::Hash, V>(map: &mut FxHashMap<K, V>, min_cap: usize) {
    if map.capacity() > min_cap && map.len().saturating_mul(4) < map.capacity() {
        map.shrink_to_fit();
    }
}
#[cfg(feature = "wasm")]
#[doc(hidden)]
pub use value::wasm::try_convert as try_loro_value_to_js_value;
pub use value::{
    decode_loro_binary_base64, encode_loro_binary_string, serialize_json_schema_value,
    serialize_json_schema_values, to_value, try_decode_loro_binary_string, LoroBinaryValue,
    LoroListValue, LoroMapValue, LoroStringValue, LoroValue, LORO_BINARY_PREFIX,
};

/// Unique id for each peer. It's a random u64 by default.
pub type PeerID = u64;
/// If it's the nth Op of a peer, the counter will be n.
pub type Counter = i32;
/// It's the [Lamport clock](https://en.wikipedia.org/wiki/Lamport_timestamp)
pub type Lamport = u32;

/// It's the unique ID of an Op represented by [PeerID] and [Counter].
#[derive(PartialEq, Eq, Hash, Clone, Copy, Serialize, Deserialize)]
pub struct ID {
    pub peer: PeerID,
    pub counter: Counter,
}

impl ID {
    pub fn to_bytes(&self) -> [u8; 12] {
        let mut bytes = [0; 12];
        bytes[..8].copy_from_slice(&self.peer.to_be_bytes());
        bytes[8..].copy_from_slice(&self.counter.to_be_bytes());
        bytes
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        if bytes.len() != 12 {
            panic!(
                "Invalid ID bytes. Expected 12 bytes but got {} bytes",
                bytes.len()
            );
        }

        Self {
            peer: u64::from_be_bytes(bytes[..8].try_into().unwrap()),
            counter: i32::from_be_bytes(bytes[8..].try_into().unwrap()),
        }
    }
}

/// It's the unique ID of an Op represented by [PeerID] and [Counter].
#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy)]
pub struct CompactId {
    pub peer: PeerID,
    pub counter: NonMaxI32,
}

/// Namespace prefix used to encode mergeable container IDs into Root container names.
///
/// The 🤝 ("handshake") sentinel mirrors Loro's `🦜:` brand convention
/// (`crates/loro-common/src/value.rs::LORO_CONTAINER_ID_PREFIX`) and signals
/// "two peers agreeing on the same cid." The trailing `:` separates the brand
/// from the flattened path payload; the container kind is carried on the
/// `Root` itself and is not duplicated in the name. `check_root_container_name`
/// rejects user-created root names that start with this prefix.
///
/// **Cost of nesting mergeable maps inside mergeable maps**: the payload embeds
/// the nearest non-mergeable map ancestor once, followed by escaped map keys.
/// Names grow linearly with nesting depth × average key length and ride through
/// every op header, snapshot, and event path.
pub const MERGEABLE_NAMESPACE_PREFIX: &str = "🤝:";

#[inline]
pub fn write_uleb128(out: &mut Vec<u8>, mut val: u64) {
    loop {
        let mut byte = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

#[inline(never)]
pub fn write_sleb128(out: &mut Vec<u8>, val: i64) {
    let mut buf = [0u8; 10];
    let len = encode_sleb128_buf(val, &mut buf);
    out.extend_from_slice(&buf[..len]);
}

#[inline(never)]
fn encode_sleb128_buf(mut val: i64, buf: &mut [u8; 10]) -> usize {
    let mut i = 0;
    loop {
        let mut byte = (val as u8) & 0x7f;
        val >>= 7;
        let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
        if !done {
            byte |= 0x80;
        }
        buf[i] = byte;
        i += 1;
        if done {
            return i;
        }
    }
}

#[inline(never)]
fn encode_uleb128_buf(mut val: u64, buf: &mut [u8; 10]) -> usize {
    let mut i = 0;
    loop {
        let mut byte = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        buf[i] = byte;
        i += 1;
        if val == 0 {
            return i;
        }
    }
}

#[cold]
#[inline(never)]
pub fn io_write_failed() -> ! {
    panic!("io write failed")
}

#[inline]
pub fn write_all_infallible<W: Write + ?Sized>(w: &mut W, buf: &[u8]) {
    if w.write_all(buf).is_err() {
        io_write_failed();
    }
}

#[inline]
pub fn write_uleb128_io<W: Write + ?Sized>(w: &mut W, val: u64) {
    let mut buf = [0u8; 10];
    let len = encode_uleb128_buf(val, &mut buf);
    write_all_infallible(w, &buf[..len]);
}

#[inline]
pub fn write_sleb128_io<W: Write + ?Sized>(w: &mut W, val: i64) {
    let mut buf = [0u8; 10];
    let len = encode_sleb128_buf(val, &mut buf);
    write_all_infallible(w, &buf[..len]);
}

fn write_len_prefixed_segment(out: &mut Vec<u8>, bytes: &[u8]) {
    write_uleb128(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn push_mergeable_escaped(out: &mut String, segment: &str) {
    for ch in segment.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '>' => out.push_str("\\>"),
            '/' => out.push_str("\\s"),
            '\0' => out.push_str("\\0"),
            _ => out.push(ch),
        }
    }
}

// The scans below walk bytes rather than chars. Every byte they look for (`\`, `>`, `/`,
// NUL and the escape letters) is ASCII, and UTF-8 never uses an ASCII byte inside a
// multi-byte character, so they find the same positions without decoding each character.
// An escape followed by a multi-byte character is rejected, as before.

/// Decode the escapes of `s`, passing the decoded text to `on_piece` in order.
fn scan_mergeable_escaped(
    s: &str,
    allow_slash_nul_escapes: bool,
    mut on_piece: impl FnMut(&str),
) -> Option<()> {
    let bytes = s.as_bytes();
    let mut run_start = 0;
    let mut idx = 0;
    while idx < bytes.len() {
        let decoded = match bytes[idx] {
            b'\\' => match *bytes.get(idx + 1)? {
                b'\\' => "\\",
                b'>' => ">",
                b's' if allow_slash_nul_escapes => "/",
                b'0' if allow_slash_nul_escapes => "\0",
                _ => return None,
            },
            b'/' | b'\0' => return None,
            _ => {
                idx += 1;
                continue;
            }
        };
        on_piece(&s[run_start..idx]);
        on_piece(decoded);
        idx += 2;
        run_start = idx;
    }
    on_piece(&s[run_start..]);
    Some(())
}

fn decode_mergeable_segment(segment: &str) -> Option<String> {
    let mut out = String::with_capacity(segment.len());
    scan_mergeable_escaped(segment, true, |piece| out.push_str(piece))?;
    Some(out)
}

fn scan_mergeable_separators(payload: &str, mut on_sep: impl FnMut(usize) -> bool) -> bool {
    let mut escaped = false;
    for (idx, &byte) in payload.as_bytes().iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' => escaped = true,
            b'>' if !on_sep(idx) => return true,
            _ => {}
        }
    }
    !escaped
}

fn find_first_mergeable_separator(payload: &str) -> Option<usize> {
    let mut first = None;
    scan_mergeable_separators(payload, |idx| {
        first = Some(idx);
        false
    });
    first
}

fn find_last_mergeable_separator(payload: &str) -> Option<usize> {
    let mut last = None;
    scan_mergeable_separators(payload, |idx| {
        last = Some(idx);
        true
    })
    .then_some(last)?
}

fn push_u64_base36(out: &mut String, mut value: u64) {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        out.push('0');
        return;
    }

    let mut buf = [0u8; 13];
    let mut idx = buf.len();
    while value > 0 {
        idx -= 1;
        buf[idx] = DIGITS[(value % 36) as usize];
        value /= 36;
    }

    out.push_str(std::str::from_utf8(&buf[idx..]).unwrap());
}

fn push_i32_base36(out: &mut String, value: i32) {
    if value < 0 {
        out.push('-');
    }
    let magnitude = if value < 0 {
        (-(i64::from(value))) as u64
    } else {
        value as u64
    };
    push_u64_base36(out, magnitude);
}

fn parse_base36_digit(byte: u8) -> Option<u64> {
    match byte {
        b'0'..=b'9' => Some(u64::from(byte - b'0')),
        b'a'..=b'z' => Some(u64::from(byte - b'a' + 10)),
        _ => None,
    }
}

fn parse_u64_base36(s: &str) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }

    let mut value = 0u64;
    for byte in s.bytes() {
        value = value.checked_mul(36)?;
        value = value.checked_add(parse_base36_digit(byte)?)?;
    }
    Some(value)
}

fn parse_i32_base36(s: &str) -> Option<i32> {
    if let Some(rest) = s.strip_prefix('-') {
        let value = parse_u64_base36(rest)?;
        if value == 0 {
            return None;
        }
        let signed = -(i64::try_from(value).ok()?);
        i32::try_from(signed).ok()
    } else {
        let value = parse_u64_base36(s)?;
        i32::try_from(value).ok()
    }
}

fn parse_mergeable_base_parent(segment: &str) -> Option<ContainerID> {
    let mut chars = segment.chars();
    match chars.next()? {
        '$' => {
            let name = &segment['$'.len_utf8()..];
            if !check_root_container_name(name) {
                return None;
            }
            Some(ContainerID::Root {
                name: name.into(),
                container_type: ContainerType::Map,
            })
        }
        '@' => {
            let rest = &segment['@'.len_utf8()..];
            let (peer, counter) = rest.split_once(':')?;
            Some(ContainerID::Normal {
                peer: parse_u64_base36(peer)?,
                counter: parse_i32_base36(counter)?,
                container_type: ContainerType::Map,
            })
        }
        _ => None,
    }
}

/// Upper bound on the summed name lengths of a mergeable container's mergeable ancestors.
///
/// Every mergeable ancestor's name is a prefix of the child's, and registering a container
/// registers all of them, so without a bound one name of `n` bytes costs O(n²) time and
/// memory: a 40 KB update took 5 s and 400 MB. A name over the budget is not mergeable;
/// since each level adds at least two bytes, this also caps nesting at about 1000 levels.
/// See `context/mergeable-containers.md`.
pub const MAX_MERGEABLE_ANCESTOR_NAME_BYTES: usize = 1 << 20;

fn validate_mergeable_payload(payload: &str) -> Option<()> {
    let separator = find_first_mergeable_separator(payload)?;
    validate_mergeable_base_parent(&payload[..separator])?;
    validate_mergeable_key_path(&payload[separator + '>'.len_utf8()..])?;
    (mergeable_ancestor_name_bytes(payload) <= MAX_MERGEABLE_ANCESTOR_NAME_BYTES).then_some(())
}

/// The summed name lengths of the mergeable ancestors of the container with this (valid)
/// payload: each unescaped separator after the first ends one ancestor's payload.
fn mergeable_ancestor_name_bytes(payload: &str) -> usize {
    let mut total = 0usize;
    let mut seen_first = false;
    scan_mergeable_separators(payload, |idx| {
        if seen_first {
            total = total.saturating_add(MERGEABLE_NAMESPACE_PREFIX.len() + idx);
        } else {
            seen_first = true;
        }
        true
    });
    total
}

/// Whether `new_mergeable(parent, ..)` yields a valid mergeable container ID.
fn can_be_mergeable_parent(parent: &ContainerID) -> bool {
    match parent {
        ContainerID::Root {
            name,
            container_type: ContainerType::Map,
        } => match name.as_str().strip_prefix(MERGEABLE_NAMESPACE_PREFIX) {
            Some(payload) => {
                validate_mergeable_payload(payload).is_some()
                    && mergeable_ancestor_name_bytes(payload).saturating_add(name.len())
                        <= MAX_MERGEABLE_ANCESTOR_NAME_BYTES
            }
            None => check_root_container_name(name),
        },
        ContainerID::Normal {
            container_type: ContainerType::Map,
            ..
        } => true,
        _ => false,
    }
}

fn validate_mergeable_base_parent(segment: &str) -> Option<()> {
    match segment.as_bytes().first().copied()? {
        b'$' => validate_mergeable_root_base_parent(&segment['$'.len_utf8()..]),
        b'@' => validate_mergeable_normal_base_parent(&segment['@'.len_utf8()..]),
        _ => None,
    }
}

fn validate_mergeable_root_base_parent(name: &str) -> Option<()> {
    if name.is_empty() || name.starts_with(MERGEABLE_NAMESPACE_PREFIX) {
        return None;
    }
    // Root container names cannot contain slash or NUL after decoding.
    scan_mergeable_escaped(name, false, |_| {})
}

fn validate_mergeable_normal_base_parent(segment: &str) -> Option<()> {
    let (peer, counter) = segment.split_once(':')?;
    parse_u64_base36(peer)?;
    parse_i32_base36(counter)?;
    Some(())
}

fn validate_mergeable_key_path(path: &str) -> Option<()> {
    scan_mergeable_escaped(path, true, |_| {})
}

fn parse_mergeable_payload(payload: &str) -> Option<(ContainerID, String)> {
    validate_mergeable_payload(payload)?;
    let separator = find_last_mergeable_separator(payload)?;
    let parent_payload = &payload[..separator];
    let key = decode_mergeable_segment(&payload[separator + '>'.len_utf8()..])?;

    let parent = if find_last_mergeable_separator(parent_payload).is_some() {
        ContainerID::Root {
            name: format!("{MERGEABLE_NAMESPACE_PREFIX}{parent_payload}").into(),
            container_type: ContainerType::Map,
        }
    } else {
        let parent_segment = decode_mergeable_segment(parent_payload)?;
        parse_mergeable_base_parent(&parent_segment)?
    };

    Some((parent, key))
}

fn mergeable_payload_for_parent(parent: &ContainerID) -> Option<&str> {
    let ContainerID::Root {
        name,
        container_type: ContainerType::Map,
    } = parent
    else {
        return None;
    };
    let payload = name.as_str().strip_prefix(MERGEABLE_NAMESPACE_PREFIX)?;
    validate_mergeable_payload(payload)?;
    Some(payload)
}

fn push_mergeable_parent(out: &mut String, parent: &ContainerID) {
    if let Some(payload) = mergeable_payload_for_parent(parent) {
        out.push_str(payload);
        return;
    }

    match parent {
        ContainerID::Root { name, .. } => {
            out.push('$');
            push_mergeable_escaped(out, name.as_str());
        }
        ContainerID::Normal { peer, counter, .. } => {
            out.push('@');
            push_u64_base36(out, *peer);
            out.push(':');
            push_i32_base36(out, *counter);
        }
    }
}

/// Return whether the given name is a valid wire-level root container name.
///
/// Unlike [`check_root_container_name`], this allows the reserved mergeable container
/// namespace prefix (`MERGEABLE_NAMESPACE_PREFIX`), because mergeable containers are
/// encoded as `ContainerID::Root` on the wire.
#[inline]
pub fn is_valid_wire_root_container_name(name: &str) -> bool {
    !name.is_empty() && !name.bytes().any(|b| b == b'/' || b == 0)
}

/// Return whether the given name is a valid root container name.
pub fn check_root_container_name(name: &str) -> bool {
    is_valid_wire_root_container_name(name) && !name.starts_with(MERGEABLE_NAMESPACE_PREFIX)
}

/// Binary marker stored in a parent map slot to activate a mergeable child.
///
/// This is a compact mergeable-child container ref, not the child cid itself. The child cid is
/// derived deterministically from `(parent, key, kind)`; this value only records that the parent map
/// slot currently activates that child kind.
///
/// Only this specially constructed binary value activates a mergeable child.
/// Old clients that do not understand mergeable containers should see an inert binary scalar rather
/// than a fake child container edge or a reserved-looking user string.
pub const MERGEABLE_MARKER_MAGIC: [u8; 4] = [0x00, b'L', b'M', 0x01];

const MERGEABLE_MARKER_DIGEST_LEN: usize = 3;
const MERGEABLE_MARKER_LEN: usize = 4 + 1 + MERGEABLE_MARKER_DIGEST_LEN;
const MERGEABLE_MARKER_CRC_DOMAIN: &[u8] = b"loro.mergeable.marker.v1";

/// Build the [`LoroValue`] a parent map stores at a mergeable key for `container_type`.
///
/// Layout: `MAGIC[4] + KIND[1] + CRC24(parent_id, key, kind)[3]`.
pub fn mergeable_marker(
    parent: &ContainerID,
    key: &str,
    container_type: ContainerType,
) -> LoroValue {
    let mut marker = Vec::with_capacity(MERGEABLE_MARKER_LEN);
    marker.extend_from_slice(&MERGEABLE_MARKER_MAGIC);
    marker.push(container_type.to_u8());
    let digest = mergeable_marker_crc24(parent, key, container_type);
    marker.extend_from_slice(&digest);
    LoroValue::Binary(marker.into())
}

/// Parse a parent map slot value back into the mergeable [`ContainerType`] it activates.
///
/// The marker is bound to `(parent, key, kind)`, so copying it to another map/key does not activate
/// a mergeable child there. Malformed markers and arbitrary non-marker values are treated as
/// ordinary user values.
pub fn parse_mergeable_marker(
    parent: &ContainerID,
    key: &str,
    value: &LoroValue,
) -> Option<ContainerType> {
    let LoroValue::Binary(bytes) = value else {
        return None;
    };
    parse_mergeable_marker_bytes(parent, key, bytes.as_slice())
}

/// Like [`parse_mergeable_marker`], operating directly on a raw binary payload slice.
pub fn parse_mergeable_marker_bytes(
    parent: &ContainerID,
    key: &str,
    bytes: &[u8],
) -> Option<ContainerType> {
    if bytes.len() != MERGEABLE_MARKER_LEN || !bytes.starts_with(&MERGEABLE_MARKER_MAGIC) {
        return None;
    }

    let kind = ContainerType::try_from_u8(bytes[MERGEABLE_MARKER_MAGIC.len()]).ok()?;
    if matches!(kind, ContainerType::Unknown(_)) {
        return None;
    }

    let digest_start = MERGEABLE_MARKER_MAGIC.len() + 1;
    let expected = mergeable_marker_crc24(parent, key, kind);
    if &bytes[digest_start..] != expected.as_slice() {
        return None;
    }

    // A marker whose child ID would not be mergeable (e.g. over the ancestor-name budget)
    // stays an inert value, instead of activating a child that reads as a plain root.
    if !can_be_mergeable_parent(parent) {
        return None;
    }

    Some(kind)
}

/// Translate a raw map slot value into the user-visible Container view for a Map at `parent`.
///
/// Mergeable child activation lives as a binary marker in the parent map's value table. This
/// is the canonical conversion from that marker to the deterministic child cid; every read
/// boundary (`MapHandler` getters, Map diff emission, local-event hints) goes through it so
/// callers see the same shape as a regular child container.
pub fn translate_mergeable_marker_value(
    parent: &ContainerID,
    key: &str,
    value: LoroValue,
) -> LoroValue {
    match parse_mergeable_marker(parent, key, &value) {
        Some(kind) => LoroValue::Container(ContainerID::new_mergeable(parent, key, kind)),
        None => value,
    }
}

fn mergeable_marker_crc24(parent: &ContainerID, key: &str, kind: ContainerType) -> [u8; 3] {
    let mut input = Vec::new();
    input.extend_from_slice(MERGEABLE_MARKER_CRC_DOMAIN);
    write_len_prefixed_segment(&mut input, &parent.to_bytes());
    write_len_prefixed_segment(&mut input, key.as_bytes());
    input.push(kind.to_u8());

    let crc = crc32(&input) & 0x00ff_ffff;
    [
        ((crc >> 16) & 0xff) as u8,
        ((crc >> 8) & 0xff) as u8,
        (crc & 0xff) as u8,
    ]
}

/// CRC-32 (IEEE, reflected polynomial `0xedb88320`) of every byte value, so [`crc32`]
/// handles a byte per step instead of a bit.
const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize];
    }
    !crc
}

impl CompactId {
    pub fn new(peer: PeerID, counter: Counter) -> Self {
        Self {
            peer,
            counter: NonMaxI32::new(counter).unwrap(),
        }
    }

    pub fn to_id(&self) -> ID {
        ID {
            peer: self.peer,
            counter: self.counter.get(),
        }
    }

    pub fn inc(&self, start: i32) -> CompactId {
        Self {
            peer: self.peer,
            counter: NonMaxI32::new(start + self.counter.get()).unwrap(),
        }
    }
}

impl TryFrom<ID> for CompactId {
    type Error = ID;

    fn try_from(id: ID) -> Result<Self, ID> {
        if id.counter == i32::MAX {
            return Err(id);
        }

        Ok(Self::new(id.peer, id.counter))
    }
}

/// It's the unique ID of an Op represented by [PeerID] and [Lamport] clock.
/// It's used to define the total order of Ops.
#[derive(PartialEq, Eq, Hash, Clone, Copy, Serialize, Deserialize, PartialOrd, Ord)]
pub struct IdLp {
    pub lamport: Lamport,
    pub peer: PeerID,
}

impl IdLp {
    pub fn compact(self) -> CompactIdLp {
        CompactIdLp::new(self.peer, self.lamport)
    }
}

/// It's the unique ID of an Op represented by [PeerID] and [Counter].
#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy)]
pub struct CompactIdLp {
    pub peer: PeerID,
    pub lamport: NonMaxU32,
}

impl CompactIdLp {
    pub fn new(peer: PeerID, lamport: Lamport) -> Self {
        Self {
            peer,
            lamport: NonMaxU32::new(lamport).unwrap(),
        }
    }

    pub fn to_id(&self) -> IdLp {
        IdLp {
            peer: self.peer,
            lamport: self.lamport.get(),
        }
    }
}

impl TryFrom<IdLp> for CompactIdLp {
    type Error = IdLp;

    fn try_from(id: IdLp) -> Result<Self, IdLp> {
        if id.lamport == u32::MAX {
            return Err(id);
        }

        Ok(Self::new(id.peer, id.lamport))
    }
}

/// It's the unique ID of an Op represented by [PeerID], [Lamport] clock and [Counter].
#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy, Serialize, Deserialize)]
pub struct IdFull {
    pub peer: PeerID,
    pub lamport: Lamport,
    pub counter: Counter,
}

/// [ContainerID] includes the Op's [ID] and the type. So it's impossible to have
/// the same [ContainerID] with conflict [ContainerType].
///
/// This structure is really cheap to clone.
///
/// String representation:
///
/// - Root Container: `/<name>:<type>`
/// - Normal Container: `<counter>@<client>:<type>`
///
/// Note: It will be encoded into binary format, so the order of its fields should not be changed.
#[derive(Hash, PartialEq, Eq, Clone, Serialize, EnumAsInner)]
pub enum ContainerID {
    /// Root container does not need an op to create. It can be created implicitly.
    Root {
        name: InternalString,
        container_type: ContainerType,
    },
    Normal {
        peer: PeerID,
        counter: Counter,
        container_type: ContainerType,
    },
}

impl<'de> Deserialize<'de> for ContainerID {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename = "ContainerID")]
        enum RawContainerID {
            Root {
                name: InternalString,
                container_type: ContainerType,
            },
            Normal {
                peer: PeerID,
                counter: Counter,
                container_type: ContainerType,
            },
        }
        match RawContainerID::deserialize(deserializer)? {
            RawContainerID::Root {
                name,
                container_type,
            } => {
                if !is_valid_wire_root_container_name(&name) {
                    return Err(serde::de::Error::custom(
                        "Invalid root container name, it should not be empty or contain '/' or '\\0'",
                    ));
                }
                Ok(ContainerID::Root {
                    name,
                    container_type,
                })
            }
            RawContainerID::Normal {
                peer,
                counter,
                container_type,
            } => Ok(ContainerID::Normal {
                peer,
                counter,
                container_type,
            }),
        }
    }
}

impl ContainerID {
    pub fn encode<W: Write>(&self, writer: &mut W) -> Result<(), std::io::Error> {
        match self {
            Self::Root {
                name,
                container_type,
            } => {
                let first_byte = container_type.to_u8() | 0b10000000;
                writer.write_all(&[first_byte])?;
                leb128::write::unsigned(writer, name.len() as u64)?;
                writer.write_all(name.as_bytes())?;
            }
            Self::Normal {
                peer,
                counter,
                container_type,
            } => {
                let first_byte = container_type.to_u8();
                writer.write_all(&[first_byte])?;
                writer.write_all(&peer.to_le_bytes())?;
                writer.write_all(&counter.to_le_bytes())?;
            }
        }

        Ok(())
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        // normal need 13 bytes
        let mut bytes = Vec::with_capacity(13);
        if self.encode(&mut bytes).is_err() {
            io_write_failed();
        }
        bytes
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self::try_from_bytes(bytes).unwrap()
    }

    pub fn try_from_bytes(bytes: &[u8]) -> LoroResult<Self> {
        let decode_err = || LoroError::DecodeError("Decode container id failed".into());
        if bytes.is_empty() {
            return Err(decode_err());
        }

        let first_byte = bytes[0];
        let container_type = ContainerType::try_from_u8(first_byte & 0b01111111)?;
        let is_root = (first_byte & 0b10000000) != 0;

        let mut reader = &bytes[1..];
        if is_root {
            let name_len = leb128::read::unsigned(&mut reader)
                .ok()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(decode_err)?;
            if reader.len() != name_len {
                return Err(decode_err());
            }

            let name = std::str::from_utf8(&reader[..name_len]).map_err(|_| decode_err())?;
            if !is_valid_wire_root_container_name(name) {
                return Err(LoroError::DecodeError(
                    "Invalid root container name, it should not be empty or contain '/' or '\\0'"
                        .into(),
                ));
            }
            Ok(Self::Root {
                name: InternalString::from(name),
                container_type,
            })
        } else {
            if reader.len() != 12 {
                return Err(decode_err());
            }

            let peer = PeerID::from_le_bytes(reader[..8].try_into().unwrap());
            let counter = i32::from_le_bytes(reader[8..12].try_into().unwrap());
            Ok(Self::Normal {
                peer,
                counter,
                container_type,
            })
        }
    }

    const LORO_CONTAINER_ID_PREFIX: &str = "🦜:";
    pub fn to_loro_value_string(&self) -> String {
        format!("{}{}", Self::LORO_CONTAINER_ID_PREFIX, self)
    }

    pub fn try_from_loro_value_string(s: &str) -> Option<Self> {
        if let Some(s) = s.strip_prefix(Self::LORO_CONTAINER_ID_PREFIX) {
            Self::try_from(s).ok()
        } else {
            None
        }
    }
}

impl std::fmt::Debug for ContainerID {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Root {
                name,
                container_type,
            } => {
                write!(f, "Root(\"{name}\" {container_type:?})")
            }
            Self::Normal {
                peer,
                counter,
                container_type,
            } => {
                write!(f, "Normal({container_type:?} {counter}@{peer})")
            }
        }
    }
}

// TODO: add non_exhausted
// Note: It will be encoded into binary format, so the order of its fields should not be changed.
#[derive(Arbitrary, Debug, PartialEq, Eq, Hash, Clone, Copy, PartialOrd, Ord)]
pub enum ContainerType {
    Text,
    Map,
    List,
    MovableList,
    Tree,
    #[cfg(feature = "counter")]
    Counter,
    Unknown(u8),
}

impl ContainerType {
    #[cfg(feature = "counter")]
    pub const ALL_TYPES: [ContainerType; 6] = [
        ContainerType::Map,
        ContainerType::List,
        ContainerType::Text,
        ContainerType::Tree,
        ContainerType::MovableList,
        ContainerType::Counter,
    ];
    #[cfg(not(feature = "counter"))]
    pub const ALL_TYPES: [ContainerType; 5] = [
        ContainerType::Map,
        ContainerType::List,
        ContainerType::Text,
        ContainerType::Tree,
        ContainerType::MovableList,
    ];

    pub fn default_value(&self) -> LoroValue {
        match self {
            ContainerType::Map => LoroValue::Map(Default::default()),
            ContainerType::List => LoroValue::List(Default::default()),
            ContainerType::Text => LoroValue::String(Default::default()),
            ContainerType::Tree => LoroValue::List(Default::default()),
            ContainerType::MovableList => LoroValue::List(Default::default()),
            #[cfg(feature = "counter")]
            ContainerType::Counter => LoroValue::Double(0.),
            ContainerType::Unknown(_) => LoroValue::Null,
        }
    }
}

macro_rules! impl_container_type_codecs {
    ($($(#[$meta:meta])* $variant:ident => ($wire:literal, $hist:literal, $name:literal, $alias:literal),)*) => {
        #[derive(Serialize, Deserialize)]
        #[serde(rename = "ContainerType")]
        enum ContainerTypeSerdeRepr {
            $($(#[$meta])* $variant,)*
            Unknown(u8),
        }

        impl ContainerType {
            pub fn to_u8(self) -> u8 {
                match self {
                    $($(#[$meta])* Self::$variant => $wire,)*
                    Self::Unknown(k) => k,
                }
            }

            pub fn try_from_u8(v: u8) -> LoroResult<Self> {
                match v {
                    $($(#[$meta])* $wire => Ok(Self::$variant),)*
                    x => Ok(Self::Unknown(x)),
                }
            }
        }

        impl Serialize for ContainerType {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                if serializer.is_human_readable() {
                    match *self {
                        $($(#[$meta])* Self::$variant => ContainerTypeSerdeRepr::$variant,)*
                        Self::Unknown(v) => ContainerTypeSerdeRepr::Unknown(v),
                    }
                    .serialize(serializer)
                } else {
                    // For historical reasons, binary serde uses a different byte order than `to_u8`.
                    let byte = match *self {
                        $($(#[$meta])* Self::$variant => $hist,)*
                        Self::Unknown(k) => k,
                    };
                    serializer.serialize_u8(byte)
                }
            }
        }

        impl<'de> Deserialize<'de> for ContainerType {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                if deserializer.is_human_readable() {
                    Ok(match ContainerTypeSerdeRepr::deserialize(deserializer)? {
                        $($(#[$meta])* ContainerTypeSerdeRepr::$variant => Self::$variant,)*
                        ContainerTypeSerdeRepr::Unknown(v) => Self::Unknown(v),
                    })
                } else {
                    Ok(match u8::deserialize(deserializer)? {
                        $($(#[$meta])* $hist => Self::$variant,)*
                        byte => Self::Unknown(byte),
                    })
                }
            }
        }

        impl Display for ContainerType {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(match self {
                    $($(#[$meta])* Self::$variant => $name,)*
                    Self::Unknown(k) => return f.write_fmt(format_args!("Unknown({k})")),
                })
            }
        }

        impl TryFrom<&str> for ContainerType {
            type Error = LoroError;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                match value {
                    $($(#[$meta])* $name | $alias => Ok(Self::$variant),)*
                    a if a.ends_with(')') => {
                        let start = a.find('(').ok_or_else(|| {
                            LoroError::DecodeError(
                                format!("Invalid container type string \"{value}\"").into(),
                            )
                        })?;
                        let k = a[start + 1..a.len() - 1].parse().map_err(|_| {
                            LoroError::DecodeError(
                                format!("Unknown container type \"{value}\". The valid options are Map|List|Text|Tree|MovableList.").into(),
                            )
                        })?;
                        Ok(Self::try_from_u8(k).unwrap_or(Self::Unknown(k)))
                    }
                    _ => Err(LoroError::DecodeError(
                        format!("Unknown container type \"{value}\". The valid options are Map|List|Text|Tree|MovableList.").into(),
                    )),
                }
            }
        }
    };
}

impl_container_type_codecs! {
    Text        => (2, 0, "Text", "text"),
    Map         => (0, 1, "Map", "map"),
    List        => (1, 2, "List", "list"),
    MovableList => (4, 3, "MovableList", "movableList"),
    Tree        => (3, 4, "Tree", "tree"),
    #[cfg(feature = "counter")]
    Counter     => (5, 5, "Counter", "counter"),
}

pub type IdSpanVector = FxHashMap<PeerID, CounterSpan>;

mod container {
    use super::*;

    impl Display for ContainerID {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                ContainerID::Root {
                    name,
                    container_type,
                } => f.write_fmt(format_args!("cid:root-{name}:{container_type}"))?,
                ContainerID::Normal {
                    peer,
                    counter,
                    container_type,
                } => f.write_fmt(format_args!(
                    "cid:{id}:{container_type}",
                    id = ID::new(*peer, *counter),
                    container_type = container_type
                ))?,
            };
            Ok(())
        }
    }

    impl TryFrom<&str> for ContainerID {
        type Error = ();

        fn try_from(mut s: &str) -> Result<Self, Self::Error> {
            if !s.starts_with("cid:") {
                return Err(());
            }

            s = &s[4..];
            if s.starts_with("root-") {
                // root container
                s = &s[5..];
                let split = s.rfind(':').ok_or(())?;
                if split == 0 {
                    return Err(());
                }
                let kind = ContainerType::try_from(&s[split + 1..]).map_err(|_| ())?;
                let name = &s[..split];
                if !is_valid_wire_root_container_name(name) {
                    return Err(());
                }
                Ok(ContainerID::Root {
                    name: name.into(),
                    container_type: kind,
                })
            } else {
                let mut iter = s.split(':');
                let id = iter.next().ok_or(())?;
                let kind = iter.next().ok_or(())?;
                if iter.next().is_some() {
                    return Err(());
                }

                let id = ID::try_from(id).map_err(|_| ())?;
                let kind = ContainerType::try_from(kind).map_err(|_| ())?;
                Ok(ContainerID::Normal {
                    peer: id.peer,
                    counter: id.counter,
                    container_type: kind,
                })
            }
        }
    }

    impl ContainerID {
        #[inline]
        pub fn new_normal(id: ID, container_type: ContainerType) -> Self {
            ContainerID::Normal {
                peer: id.peer,
                counter: id.counter,
                container_type,
            }
        }

        #[inline]
        pub fn new_root(name: &str, container_type: ContainerType) -> Self {
            if !check_root_container_name(name) {
                panic!(
                    "Invalid root container name, it should not be empty or contain '/' or '\\0'"
                );
            } else {
                ContainerID::Root {
                    name: name.into(),
                    container_type,
                }
            }
        }

        #[inline]
        pub fn name(&self) -> &InternalString {
            match self {
                ContainerID::Root { name, .. } => name,
                ContainerID::Normal { .. } => unreachable!(),
            }
        }

        #[inline]
        pub fn container_type(&self) -> ContainerType {
            match self {
                ContainerID::Root { container_type, .. } => *container_type,
                ContainerID::Normal { container_type, .. } => *container_type,
            }
        }

        pub fn is_unknown(&self) -> bool {
            matches!(self.container_type(), ContainerType::Unknown(_))
        }

        /// Create a mergeable container ID for the given parent, key, and container type.
        ///
        /// The cid is a Root container with a reserved namespace prefix and a flattened
        /// map-path payload, so two peers calling this with the same arguments produce the
        /// identical `ContainerID`.
        ///
        /// The container kind is intentionally *not* encoded into the name: it already
        /// lives in `ContainerID::Root::container_type`, so encoding it twice would waste two
        /// bytes per cid, and `ContainerID` equality already keeps two `(parent, key)`
        /// mergeable cids of different kinds distinct.
        ///
        /// Only maps can be mergeable parents. The encoded payload records the nearest
        /// non-mergeable map ancestor (`$root-name` or `@peer:counter`) once, then appends
        /// escaped map keys separated by `>`. This keeps nested mergeable map names linear
        /// in path length instead of recursively embedding the full parent cid.
        pub fn new_mergeable(
            parent: &ContainerID,
            key: &str,
            container_type: ContainerType,
        ) -> Self {
            assert_eq!(
                parent.container_type(),
                ContainerType::Map,
                "mergeable child parent must be a map"
            );
            let parent_len_hint = match parent {
                ContainerID::Root { name, .. } => name.len(),
                ContainerID::Normal { .. } => 24,
            };
            let cap = MERGEABLE_NAMESPACE_PREFIX.len() + parent_len_hint + key.len() + 16;
            let mut name = String::with_capacity(cap);
            name.push_str(MERGEABLE_NAMESPACE_PREFIX);
            push_mergeable_parent(&mut name, parent);
            name.push('>');
            push_mergeable_escaped(&mut name, key);

            Self::Root {
                name: name.into(),
                container_type,
            }
        }

        /// Returns `true` if this is a valid mergeable container ID (i.e. created via
        /// `new_mergeable`).
        ///
        /// A Root whose name merely starts with the reserved mergeable prefix but does not
        /// decode to a valid path payload is an ordinary root, not a mergeable
        /// container. The check is structural; a fabricated `"🤝:not-valid"` Root is not
        /// treated as mergeable.
        ///
        /// Constant-time short-circuit when the name doesn't start with the mergeable prefix
        /// (most container ids). For names that do match the prefix, validates segment
        /// escaping and the compact base-parent encoding.
        pub fn is_mergeable(&self) -> bool {
            let Self::Root { name, .. } = self else {
                return false;
            };
            name.as_str()
                .strip_prefix(MERGEABLE_NAMESPACE_PREFIX)
                .and_then(validate_mergeable_payload)
                .is_some()
        }

        /// Decode a mergeable container ID back into its `(parent, key, container_type)` components.
        ///
        /// Returns `None` if this is not a valid mergeable container ID. The returned
        /// `container_type` is the type carried on the `Root` itself; the encoded payload only
        /// carries `(parent, key)`.
        pub fn parse_mergeable(&self) -> Option<(ContainerID, String, ContainerType)> {
            let Self::Root {
                name,
                container_type,
            } = self
            else {
                return None;
            };
            let payload = name.strip_prefix(MERGEABLE_NAMESPACE_PREFIX)?;
            let (parent, key) = parse_mergeable_payload(payload)?;
            Some((parent, key, *container_type))
        }
    }
}

/// In movable tree, we use a specific [`TreeID`] to represent the root of **ALL** deleted tree node.
///
/// Deletion operation is equivalent to move target tree node to [`DELETED_TREE_ROOT`].
pub const DELETED_TREE_ROOT: TreeID = TreeID {
    peer: PeerID::MAX,
    counter: Counter::MAX,
};

/// Each node of movable tree has a unique [`TreeID`] generated by Loro.
///
/// To further represent the metadata (a MapContainer) associated with each node,
/// we also use [`TreeID`] as [`ID`] portion of [`ContainerID`].
/// This not only allows for convenient association of metadata with each node,
/// but also ensures the uniqueness of the MapContainer.
///
/// Special ID:
/// - [`DELETED_TREE_ROOT`]: the root of all deleted nodes. To get it by [`TreeID::delete_root()`]
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]

pub struct TreeID {
    pub peer: PeerID,
    // TODO: can use a NonMax here
    pub counter: Counter,
}

impl TreeID {
    #[inline(always)]
    pub fn new(peer: PeerID, counter: Counter) -> Self {
        Self { peer, counter }
    }

    /// return [`DELETED_TREE_ROOT`]
    pub const fn delete_root() -> Self {
        DELETED_TREE_ROOT
    }

    /// return `true` if the `TreeID` is deleted root
    pub fn is_deleted_root(&self) -> bool {
        self == &DELETED_TREE_ROOT
    }

    pub fn from_id(id: ID) -> Self {
        Self {
            peer: id.peer,
            counter: id.counter,
        }
    }

    pub fn id(&self) -> ID {
        ID {
            peer: self.peer,
            counter: self.counter,
        }
    }

    pub fn associated_meta_container(&self) -> ContainerID {
        ContainerID::new_normal(self.id(), ContainerType::Map)
    }

    /// The node whose [`Self::associated_meta_container`] is `id`. `None` for a
    /// root container, which is no node's metadata.
    pub fn from_meta_container(id: &ContainerID) -> Option<Self> {
        match id {
            ContainerID::Normal { peer, counter, .. } => Some(Self::new(*peer, *counter)),
            ContainerID::Root { .. } => None,
        }
    }
}

impl Display for TreeID {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.id().fmt(f)
    }
}

impl TryFrom<&str> for TreeID {
    type Error = LoroError;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        let id = ID::try_from(value)?;
        Ok(TreeID {
            peer: id.peer,
            counter: id.counter,
        })
    }
}

#[cfg(feature = "wasm")]
pub mod wasm {
    use crate::{LoroError, TreeID};
    use wasm_bindgen::JsValue;
    impl From<TreeID> for JsValue {
        fn from(value: TreeID) -> Self {
            JsValue::from_str(&format!("{value}"))
        }
    }

    impl TryFrom<JsValue> for TreeID {
        type Error = LoroError;
        fn try_from(value: JsValue) -> Result<Self, Self::Error> {
            let id = value.as_string().unwrap();
            TreeID::try_from(id.as_str())
        }
    }
}

#[cfg(test)]
mod test {
    use crate::{
        mergeable_marker, parse_mergeable_marker, ContainerID, ContainerType, LoroValue, ID,
        MERGEABLE_MARKER_MAGIC,
    };

    #[test]
    fn mergeable_marker_round_trips_every_kind() {
        let parent = ContainerID::new_root("state", ContainerType::Map);
        let key = "field";
        let kinds = [
            ContainerType::Map,
            ContainerType::List,
            ContainerType::Text,
            ContainerType::Tree,
            ContainerType::MovableList,
            #[cfg(feature = "counter")]
            ContainerType::Counter,
        ];
        for kind in kinds {
            assert_eq!(
                parse_mergeable_marker(&parent, key, &mergeable_marker(&parent, key, kind)),
                Some(kind),
                "marker value must parse back to {kind:?}"
            );
        }
    }

    #[test]
    fn mergeable_marker_exact_layout() {
        let parent = ContainerID::new_root("state", ContainerType::Map);
        let value = mergeable_marker(&parent, "field", ContainerType::List);
        let LoroValue::Binary(bytes) = value else {
            panic!("mergeable marker must be a binary value");
        };

        assert_eq!(bytes.len(), 8);
        assert_eq!(
            &bytes[..MERGEABLE_MARKER_MAGIC.len()],
            MERGEABLE_MARKER_MAGIC
        );
        assert_eq!(
            bytes[MERGEABLE_MARKER_MAGIC.len()],
            ContainerType::List.to_u8()
        );
    }

    #[test]
    fn parse_mergeable_marker_rejects_non_markers() {
        let parent = ContainerID::new_root("state", ContainerType::Map);

        // Plain user strings are never markers.
        assert_eq!(
            parse_mergeable_marker(&parent, "field", &LoroValue::String("Map".into())),
            None
        );
        assert_eq!(
            parse_mergeable_marker(&parent, "field", &LoroValue::String("not-a-marker".into())),
            None
        );

        // Non-binary values are never markers.
        assert_eq!(
            parse_mergeable_marker(&parent, "field", &LoroValue::Double(1.0)),
            None
        );
        assert_eq!(
            parse_mergeable_marker(&parent, "field", &LoroValue::Null),
            None
        );

        // Malformed binary values stay ordinary binary values.
        assert_eq!(
            parse_mergeable_marker(
                &parent,
                "field",
                &LoroValue::Binary(vec![0x00, b'L', b'M'].into()),
            ),
            None
        );

        let mut wrong_magic = marker_bytes(mergeable_marker(&parent, "field", ContainerType::Map));
        wrong_magic[0] = 0xff;
        assert_eq!(
            parse_mergeable_marker(&parent, "field", &LoroValue::Binary(wrong_magic.into()),),
            None
        );

        let marker = mergeable_marker(&parent, "field", ContainerType::Map);
        assert_eq!(
            parse_mergeable_marker(&parent, "other", &marker),
            None,
            "marker digest binds the marker to its map key"
        );

        let other_parent = ContainerID::new_root("other", ContainerType::Map);
        assert_eq!(
            parse_mergeable_marker(&other_parent, "field", &marker),
            None,
            "marker digest binds the marker to its parent container"
        );

        let mut wrong_digest = marker_bytes(marker);
        *wrong_digest.last_mut().unwrap() ^= 1;
        assert_eq!(
            parse_mergeable_marker(&parent, "field", &LoroValue::Binary(wrong_digest.into()),),
            None
        );
    }

    #[test]
    fn is_mergeable_rejects_prefix_only_roots() {
        let missing_key = ContainerID::Root {
            name: "🤝:$state".into(),
            container_type: ContainerType::Map,
        };
        assert!(
            !missing_key.is_mergeable(),
            "payload without a key segment must not be mergeable"
        );
        assert!(missing_key.parse_mergeable().is_none());

        let bad_escape = ContainerID::Root {
            name: "🤝:$state>not\\xvalid".into(),
            container_type: ContainerType::Map,
        };
        assert!(
            !bad_escape.is_mergeable(),
            "unknown escapes in the payload must not be mergeable"
        );

        let parent = ContainerID::new_root("state", ContainerType::Map);
        let real = ContainerID::new_mergeable(&parent, "field", ContainerType::Map);
        assert!(
            real.is_mergeable(),
            "valid mergeable cid must remain mergeable"
        );
    }

    /// A `🤝:` payload can be malformed in several ways. `parse_mergeable` returns
    /// `Option`, so such input must yield `None`, never panic.
    #[test]
    fn parse_mergeable_rejects_malformed_path_payloads() {
        for name in [
            "🤝:",
            "🤝:$>key",
            "🤝:%state>key",
            "🤝:@1>key",
            "🤝:@:1>key",
            "🤝:@1:zzzzzzzzzzzzzz>key",
            "🤝:@Z:0>key",
            "🤝:@001:0>key",
            "🤝:@1:00>key",
            "🤝:@1:-0>key",
            "🤝:$root\\sname>key",
            "🤝:$root\\0name>key",
            "🤝:$state>dangling\\",
            "🤝:$state>unknown\\xescape",
            "🤝:$state>raw/slash",
            "🤝:$state>raw\0nul",
        ] {
            let cid = ContainerID::Root {
                name: name.into(),
                container_type: ContainerType::Map,
            };
            assert_eq!(cid.parse_mergeable(), None, "payload {name:?}");
            assert!(!cid.is_mergeable(), "payload {name:?}");
        }
    }

    #[test]
    fn mergeable_ancestor_name_budget_is_consistent() {
        // Walk a chain of long keys past the budget. At every level the parent's marker
        // activates a child exactly when the child's ID is mergeable.
        let key = "k".repeat(4000);
        let mut parent = ContainerID::new_root("t", ContainerType::Map);
        let mut levels = 0;
        loop {
            let child = ContainerID::new_mergeable(&parent, &key, ContainerType::Map);
            let marker = mergeable_marker(&parent, &key, ContainerType::Map);
            let active = parse_mergeable_marker(&parent, &key, &marker).is_some();
            assert_eq!(active, child.is_mergeable(), "level {levels}");
            if !active {
                break;
            }
            let (decoded_parent, decoded_key, _) = child.parse_mergeable().unwrap();
            assert_eq!(decoded_parent, parent);
            assert_eq!(decoded_key, key);
            parent = child;
            levels += 1;
        }
        // Each level adds an ancestor of about `levels * key.len()` bytes.
        assert!((15..40).contains(&levels), "levels = {levels}");
        // A plain root that merely carries the prefix cannot be a mergeable parent.
        let fake = ContainerID::Root {
            name: "🤝:garbage".into(),
            container_type: ContainerType::Map,
        };
        let marker = mergeable_marker(&fake, "a", ContainerType::Map);
        assert!(parse_mergeable_marker(&fake, "a", &marker).is_none());
    }

    #[test]
    fn parse_mergeable_marker_rejects_unknown_kind() {
        let parent = ContainerID::new_root("state", ContainerType::Map);
        let mut marker = marker_bytes(mergeable_marker(&parent, "field", ContainerType::Map));
        marker[MERGEABLE_MARKER_MAGIC.len()] = u8::MAX;

        assert_eq!(
            parse_mergeable_marker(&parent, "field", &LoroValue::Binary(marker.into())),
            None
        );
    }

    fn marker_bytes(value: LoroValue) -> Vec<u8> {
        let LoroValue::Binary(bytes) = value else {
            panic!("expected binary mergeable marker");
        };
        bytes.to_vec()
    }

    /// Marker digests are stored in documents. These were computed by the bit-at-a-time
    /// CRC-32 that `crc32` used before it read a table.
    #[test]
    fn mergeable_marker_digests_are_stable() {
        let root = ContainerID::new_root("state", ContainerType::Map);
        let normal = ContainerID::new_normal(ID::new(7, 42), ContainerType::Map);
        let nested = ContainerID::new_mergeable(&root, "a>b/c\\d", ContainerType::Map);
        let deeper = ContainerID::new_mergeable(&nested, "图层 1", ContainerType::Map);
        for (parent, key, kind, digest) in [
            (&root, "field", ContainerType::Map, [0xfe, 0x92, 0x92]),
            (&root, "", ContainerType::List, [0xe6, 0x41, 0xef]),
            (&normal, "k", ContainerType::Text, [0xf3, 0xa8, 0x72]),
            (&nested, "x", ContainerType::MovableList, [0xf3, 0x83, 0xa7]),
            (&deeper, "位置", ContainerType::Map, [0xae, 0xe0, 0xb2]),
            (&deeper, "tree", ContainerType::Tree, [0x40, 0x40, 0xe2]),
        ] {
            let marker = marker_bytes(mergeable_marker(parent, key, kind));
            assert_eq!(
                marker[MERGEABLE_MARKER_MAGIC.len() + 1..],
                digest,
                "{parent} {key:?}"
            );
        }
    }

    #[test]
    fn crc32_table_matches_bitwise() {
        fn bitwise(bytes: &[u8]) -> u32 {
            let mut crc = 0xffff_ffff_u32;
            for &byte in bytes {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xedb8_8320 & mask);
                }
            }
            !crc
        }
        assert_eq!(crate::crc32(b"123456789"), 0xcbf4_3926);
        let mut rng = 0x1234_5678_u32;
        let mut bytes = Vec::new();
        for _ in 0..600 {
            assert_eq!(crate::crc32(&bytes), bitwise(&bytes), "{bytes:?}");
            bytes.push(xorshift(&mut rng) as u8);
        }
    }

    fn xorshift(state: &mut u32) -> u32 {
        *state ^= *state << 13;
        *state ^= *state >> 17;
        *state ^= *state << 5;
        *state
    }

    /// The mergeable name scans walk bytes; they must agree with walking chars.
    #[test]
    fn mergeable_byte_scans_match_char_scans() {
        fn char_escaped(s: &str, allow_slash_nul_escapes: bool) -> Option<String> {
            let mut out = String::new();
            let mut chars = s.chars();
            while let Some(ch) = chars.next() {
                out.push(match ch {
                    '\\' => match chars.next()? {
                        '\\' => '\\',
                        '>' => '>',
                        's' if allow_slash_nul_escapes => '/',
                        '0' if allow_slash_nul_escapes => '\0',
                        _ => return None,
                    },
                    '/' | '\0' => return None,
                    _ => ch,
                });
            }
            Some(out)
        }
        fn char_separators(s: &str) -> (Vec<usize>, bool) {
            let mut found = Vec::new();
            let mut escaped = false;
            for (idx, ch) in s.char_indices() {
                if escaped {
                    escaped = false;
                    continue;
                }
                match ch {
                    '\\' => escaped = true,
                    '>' => found.push(idx),
                    _ => {}
                }
            }
            (found, !escaped)
        }

        const ALPHABET: [char; 13] = [
            '\\', '>', '/', '\0', 's', '0', 'a', '$', '@', ':', 'é', '中', '🤝',
        ];
        let mut rng = 0x9e37_79b9_u32;
        for _ in 0..50_000 {
            let len = xorshift(&mut rng) % 12;
            let s: String = (0..len)
                .map(|_| ALPHABET[(xorshift(&mut rng) % ALPHABET.len() as u32) as usize])
                .collect();

            assert_eq!(
                crate::decode_mergeable_segment(&s),
                char_escaped(&s, true),
                "{s:?}"
            );
            let mut decoded = String::new();
            let ok = crate::scan_mergeable_escaped(&s, false, |piece| decoded.push_str(piece));
            assert_eq!(ok.map(|()| decoded), char_escaped(&s, false), "{s:?}");

            let (expected, expected_ok) = char_separators(&s);
            let mut found = Vec::new();
            let ok = crate::scan_mergeable_separators(&s, |idx| {
                found.push(idx);
                true
            });
            assert_eq!((found, ok), (expected.clone(), expected_ok), "{s:?}");
            assert_eq!(
                crate::find_first_mergeable_separator(&s),
                expected.first().copied(),
                "{s:?}"
            );
        }
    }

    #[test]
    fn test_container_id_convert_to_and_from_str() {
        let id = ContainerID::Root {
            name: "name".into(),
            container_type: crate::ContainerType::Map,
        };
        let id_str = id.to_string();
        assert_eq!(id_str.as_str(), "cid:root-name:Map");
        assert_eq!(ContainerID::try_from(id_str.as_str()).unwrap(), id);

        let id = ContainerID::Normal {
            counter: 10,
            peer: 255,
            container_type: crate::ContainerType::Map,
        };
        let id_str = id.to_string();
        assert_eq!(id_str.as_str(), "cid:10@255:Map");
        assert_eq!(ContainerID::try_from(id_str.as_str()).unwrap(), id);

        let id = ContainerID::try_from("cid:root-a:b:c:Tree").unwrap();
        assert_eq!(
            id,
            ContainerID::new_root("a:b:c", crate::ContainerType::Tree)
        );
    }

    #[test]
    fn test_convert_invalid_container_id_str() {
        assert!(ContainerID::try_from("cid:root-:Map").is_err());
        assert!(ContainerID::try_from("cid:0@:Map").is_err());
        assert!(ContainerID::try_from("cid:@:Map").is_err());
        assert!(ContainerID::try_from("cid:x@0:Map").is_err());
        assert!(ContainerID::try_from("id:0@0:Map").is_err());
        assert!(ContainerID::try_from("cid:0@0:Unknown(6)").is_ok());
    }

    #[test]
    fn test_container_id_encode_and_decode() {
        let id = ContainerID::new_normal(ID::new(1, 2), ContainerType::Map);
        let bytes = id.to_bytes();
        assert_eq!(ContainerID::from_bytes(&bytes), id);

        let id = ContainerID::new_normal(ID::new(u64::MAX, i32::MAX), ContainerType::Text);
        let bytes = id.to_bytes();
        assert_eq!(ContainerID::from_bytes(&bytes), id);

        let id = ContainerID::new_root("test_root", ContainerType::List);
        let bytes = id.to_bytes();
        assert_eq!(ContainerID::from_bytes(&bytes), id);

        let id = ContainerID::new_normal(ID::new(0, 0), ContainerType::MovableList);
        let bytes = id.to_bytes();
        assert_eq!(ContainerID::from_bytes(&bytes), id);

        let id = ContainerID::new_root(&"x".repeat(1024), ContainerType::Tree);
        let bytes = id.to_bytes();
        assert_eq!(ContainerID::from_bytes(&bytes), id);

        #[cfg(feature = "counter")]
        {
            let id = ContainerID::new_normal(ID::new(42, 100), ContainerType::Counter);
            let bytes = id.to_bytes();
            assert_eq!(ContainerID::from_bytes(&bytes), id);
        }

        let id = ContainerID::new_normal(ID::new(1, 1), ContainerType::Unknown(100));
        let bytes = id.to_bytes();
        assert_eq!(ContainerID::from_bytes(&bytes), id);
    }

    #[test]
    fn container_id_try_from_bytes_rejects_trailing_bytes() {
        let normal = ContainerID::new_normal(ID::new(1, 2), ContainerType::Map);
        let mut normal_bytes = normal.to_bytes();
        normal_bytes.push(0);
        assert!(ContainerID::try_from_bytes(&normal_bytes).is_err());

        let root = ContainerID::new_root("root", ContainerType::List);
        let mut root_bytes = root.to_bytes();
        root_bytes.push(0);
        assert!(ContainerID::try_from_bytes(&root_bytes).is_err());
    }

    #[test]
    fn container_id_decoders_reject_invalid_root_names() {
        for bad_name in ["", "a/b", "a\0b", "/", "\0"] {
            let bad = ContainerID::Root {
                name: bad_name.into(),
                container_type: ContainerType::Map,
            };
            let bytes = bad.to_bytes();
            assert!(
                matches!(
                    ContainerID::try_from_bytes(&bytes),
                    Err(crate::LoroError::DecodeError(_))
                ),
                "try_from_bytes should reject {bad_name:?}"
            );

            let s = format!("cid:root-{bad_name}:Map");
            assert!(
                ContainerID::try_from(s.as_str()).is_err(),
                "TryFrom<&str> should reject {bad_name:?}"
            );
        }

        // Valid mergeable root IDs must still decode cleanly.
        let parent = ContainerID::new_root("state", ContainerType::Map);
        let mergeable = ContainerID::new_mergeable(&parent, "a/b\0c", ContainerType::Map);
        let bytes = mergeable.to_bytes();
        assert_eq!(ContainerID::try_from_bytes(&bytes).unwrap(), mergeable);
        let s = mergeable.to_string();
        assert_eq!(ContainerID::try_from(s.as_str()).unwrap(), mergeable);
    }

    #[test]
    fn leb128_helpers_match_leb128_crate() {
        for val in [0u64, 1, 63, 64, 127, 128, 16383, 16384, u64::MAX] {
            let mut expected = Vec::new();
            leb128::write::unsigned(&mut expected, val).unwrap();
            let mut got = Vec::new();
            crate::write_uleb128(&mut got, val);
            assert_eq!(got, expected, "uleb128 mismatch for {val}");
            let mut got_io = Vec::new();
            crate::write_uleb128_io(&mut got_io, val);
            assert_eq!(got_io, expected, "uleb128_io mismatch for {val}");
        }
        for val in [
            i64::MIN,
            -16385,
            -128,
            -65,
            -64,
            -1,
            0,
            63,
            64,
            127,
            i64::MAX,
        ] {
            let mut expected = Vec::new();
            leb128::write::signed(&mut expected, val).unwrap();
            let mut got = Vec::new();
            crate::write_sleb128(&mut got, val);
            assert_eq!(got, expected, "sleb128 mismatch for {val}");
            let mut got_io = Vec::new();
            crate::write_sleb128_io(&mut got_io, val);
            assert_eq!(got_io, expected, "sleb128_io mismatch for {val}");
        }
    }
}
