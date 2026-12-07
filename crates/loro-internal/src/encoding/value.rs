use enum_as_inner::EnumAsInner;
use loro_common::{
    ContainerID, ContainerType, Counter, InternalString, LoroError, LoroResult, LoroValue, PeerID,
    ID,
};
use loro_common::FxHashMap;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::{
    change::Lamport, container::tree::tree_op::TreeOp,
    encoding::outdated_encode_reordered::MAX_COLLECTION_SIZE,
};

use super::value_register::ValueRegister;

pub trait ValueDecodedArenasTrait {
    fn keys(&self) -> &[InternalString];
    fn peers(&self) -> &[PeerID];
}

pub trait ValueEncodeRegister {
    fn key_mut(&mut self) -> &mut ValueRegister<InternalString>;
    fn peer_mut(&mut self) -> &mut ValueRegister<PeerID>;
    fn encode_tree_op(&mut self, op: &TreeOp) -> Value<'static>;
}

#[derive(Debug)]
pub enum ValueKind {
    Null,          // 0
    True,          // 1
    False,         // 2
    I64,           // 3
    F64,           // 4
    Str,           // 5
    Binary,        // 6
    ContainerType, // 7
    DeleteOnce,    // 8
    DeleteSeq,     // 9
    DeltaInt,      // 10
    LoroValue,     // 11
    MarkStart,     // 12
    TreeMove,      // 13
    ListMove,      // 14
    ListSet,       // 15
    Future(FutureValueKind),
    // 16 Counter
    RawTreeMove, // 17
}

#[repr(u8)]
#[derive(Debug, Clone, Copy)]
pub enum LoroValueKind {
    Null = 0,
    True = 1,
    False = 2,
    I64 = 3,
    F64 = 4,
    Str = 5,
    Binary = 6,
    List = 7,
    Map = 8,
    ContainerType = 9,
}
impl LoroValueKind {
    fn from_u8(kind: u8) -> Option<Self> {
        match kind {
            0 => Some(LoroValueKind::Null),
            1 => Some(LoroValueKind::True),
            2 => Some(LoroValueKind::False),
            3 => Some(LoroValueKind::I64),
            4 => Some(LoroValueKind::F64),
            5 => Some(LoroValueKind::Str),
            6 => Some(LoroValueKind::Binary),
            7 => Some(LoroValueKind::List),
            8 => Some(LoroValueKind::Map),
            9 => Some(LoroValueKind::ContainerType),
            _ => None,
        }
    }

    #[inline]
    fn to_u8(self) -> u8 {
        self as u8
    }
}

#[derive(Debug)]
pub enum FutureValueKind {
    Unknown(u8),
}

impl ValueKind {
    pub(crate) fn to_u8(&self) -> u8 {
        match self {
            ValueKind::Null => 0,
            ValueKind::True => 1,
            ValueKind::False => 2,
            ValueKind::I64 => 3,
            ValueKind::F64 => 4,
            ValueKind::Str => 5,
            ValueKind::Binary => 6,
            ValueKind::ContainerType => 7,
            ValueKind::DeleteOnce => 8,
            ValueKind::DeleteSeq => 9,
            ValueKind::DeltaInt => 10,
            ValueKind::LoroValue => 11,
            ValueKind::MarkStart => 12,
            ValueKind::TreeMove => 13,
            ValueKind::ListMove => 14,
            ValueKind::ListSet => 15,
            ValueKind::Future(future_value_kind) => match future_value_kind {
                FutureValueKind::Unknown(u8) => *u8 | 0x80,
            },
            ValueKind::RawTreeMove => 16,
        }
    }

    pub(crate) fn from_u8(mut kind: u8) -> Self {
        kind &= 0x7F;
        match kind {
            0 => ValueKind::Null,
            1 => ValueKind::True,
            2 => ValueKind::False,
            3 => ValueKind::I64,
            4 => ValueKind::F64,
            5 => ValueKind::Str,
            6 => ValueKind::Binary,
            7 => ValueKind::ContainerType,
            8 => ValueKind::DeleteOnce,
            9 => ValueKind::DeleteSeq,
            10 => ValueKind::DeltaInt,
            11 => ValueKind::LoroValue,
            12 => ValueKind::MarkStart,
            13 => ValueKind::TreeMove,
            14 => ValueKind::ListMove,
            15 => ValueKind::ListSet,
            16 => ValueKind::RawTreeMove,
            _ => ValueKind::Future(FutureValueKind::Unknown(kind)),
        }
    }
}

#[derive(Debug, EnumAsInner)]
pub enum Value<'a> {
    Null,
    True,
    False,
    I64(i64),
    F64(f64),
    Str(&'a str),
    Binary(&'a [u8]),
    ContainerIdx(usize),
    DeleteOnce,
    DeleteSeq,
    DeltaInt(i32),
    #[allow(clippy::enum_variant_names)]
    LoroValue(LoroValue),
    MarkStart(MarkStart),
    TreeMove(EncodedTreeMove),
    RawTreeMove(RawTreeMove),
    ListMove {
        from: usize,
        from_idx: usize,
        lamport: usize,
    },
    ListSet {
        peer_idx: usize,
        lamport: Lamport,
        value: LoroValue,
    },
    Future(FutureValue<'a>),
}

#[derive(Debug)]
pub enum FutureValue<'a> {
    // The future value cannot depend on the arena for encoding.
    Unknown { kind: u8, data: &'a [u8] },
}

#[derive(Debug, Clone, PartialEq)]
pub enum OwnedValue {
    Null,
    True,
    False,
    I64(i64),
    F64(f64),
    Str(Arc<String>),
    Binary(Arc<Vec<u8>>),
    ContainerIdx(usize),
    DeleteOnce,
    DeleteSeq,
    DeltaInt(i32),
    LoroValue(LoroValue),
    MarkStart(MarkStart),
    TreeMove(EncodedTreeMove),
    RawTreeMove(RawTreeMove),
    ListMove {
        from: usize,
        from_idx: usize,
        lamport: usize,
    },
    ListSet {
        peer_idx: usize,
        lamport: Lamport,
        value: LoroValue,
    },
    Future(OwnedFutureValue),
}

#[derive(Debug, Clone, PartialEq)]
pub enum OwnedFutureValue {
    // The future value cannot depend on the arena for encoding.
    Unknown { kind: u8, data: Arc<Vec<u8>> },
}

#[cfg(feature = "json-schema")]
mod json_schema_serde {
    use super::*;

    struct JsonSchemaLoroValueRef<'a>(&'a LoroValue);

    impl Serialize for JsonSchemaLoroValueRef<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            loro_common::serialize_json_schema_value(self.0, serializer)
        }
    }

    #[derive(Serialize)]
    struct OwnedListMoveRef {
        from: usize,
        from_idx: usize,
        lamport: usize,
    }

    #[derive(Serialize)]
    struct OwnedListSetRef<'a> {
        peer_idx: usize,
        lamport: Lamport,
        value: JsonSchemaLoroValueRef<'a>,
    }

    #[derive(Serialize)]
    struct OwnedUnknownRef<'a> {
        kind: u8,
        data: &'a Arc<Vec<u8>>,
    }

    #[derive(Deserialize)]
    struct OwnedListMoveDe {
        from: usize,
        from_idx: usize,
        lamport: usize,
    }

    #[derive(Deserialize)]
    struct OwnedListSetDe {
        peer_idx: usize,
        lamport: Lamport,
        value: LoroValue,
    }

    fn deserialize_bytes_or_base64<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Arc<Vec<u8>>, D::Error> {
        use serde::de::{Error, SeqAccess, Visitor};
        struct BytesOrBase64Visitor;
        impl<'de> Visitor<'de> for BytesOrBase64Visitor {
            type Value = Arc<Vec<u8>>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a byte array or binary string")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut vec = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1024));
                while let Some(b) = seq.next_element::<u8>()? {
                    vec.push(b);
                }
                Ok(Arc::new(vec))
            }

            fn visit_bytes<E: Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                Ok(Arc::new(v.to_vec()))
            }

            fn visit_byte_buf<E: Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
                Ok(Arc::new(v))
            }

            fn visit_str<E: Error>(self, v: &str) -> Result<Self::Value, E> {
                let b64 = v.strip_prefix(loro_common::LORO_BINARY_PREFIX).ok_or_else(|| {
                    E::custom("expected byte sequence or 🦜:binary:... string")
                })?;
                let bytes = loro_common::decode_loro_binary_base64(b64).map_err(E::custom)?;
                Ok(Arc::new(bytes))
            }
        }
        d.deserialize_any(BytesOrBase64Visitor)
    }

    #[derive(Deserialize)]
    struct OwnedUnknownDe {
        kind: u8,
        #[serde(deserialize_with = "deserialize_bytes_or_base64")]
        data: Arc<Vec<u8>>,
    }

    #[derive(Clone, Copy)]
    enum OwnedValueTag {
        Null,
        True,
        False,
        I64,
        F64,
        Str,
        Binary,
        ContainerIdx,
        DeleteOnce,
        DeleteSeq,
        DeltaInt,
        LoroValue,
        MarkStart,
        TreeMove,
        RawTreeMove,
        ListMove,
        ListSet,
        FutureUnknown,
    }

    impl OwnedValueTag {
        fn from_tag(s: &str) -> Option<Self> {
            Some(match s {
                "null" => Self::Null,
                "true" => Self::True,
                "false" => Self::False,
                "i64" => Self::I64,
                "f64" => Self::F64,
                "str" => Self::Str,
                "binary" => Self::Binary,
                "container_idx" => Self::ContainerIdx,
                "delete_once" => Self::DeleteOnce,
                "delete_seq" => Self::DeleteSeq,
                "delta_int" => Self::DeltaInt,
                "loro_value" => Self::LoroValue,
                "mark_start" => Self::MarkStart,
                "tree_move" => Self::TreeMove,
                "raw_tree_move" => Self::RawTreeMove,
                "list_move" => Self::ListMove,
                "list_set" => Self::ListSet,
                "Unknown" => Self::FutureUnknown,
                _ => return None,
            })
        }

        fn unit_value(self) -> Option<OwnedValue> {
            Some(match self {
                Self::Null => OwnedValue::Null,
                Self::True => OwnedValue::True,
                Self::False => OwnedValue::False,
                Self::DeleteOnce => OwnedValue::DeleteOnce,
                Self::DeleteSeq => OwnedValue::DeleteSeq,
                _ => return None,
            })
        }
    }

    impl<'de> Deserialize<'de> for OwnedValueTag {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct TagVisitor;
            impl<'de> serde::de::Visitor<'de> for TagVisitor {
                type Value = OwnedValueTag;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("an OwnedValue value_type tag")
                }
                fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<OwnedValueTag, E> {
                    OwnedValueTag::from_tag(v).ok_or_else(|| {
                        E::unknown_variant(
                            v,
                            &[
                                "null",
                                "true",
                                "false",
                                "i64",
                                "f64",
                                "str",
                                "binary",
                                "container_idx",
                                "delete_once",
                                "delete_seq",
                                "delta_int",
                                "loro_value",
                                "mark_start",
                                "tree_move",
                                "raw_tree_move",
                                "list_move",
                                "list_set",
                                "Unknown",
                            ],
                        )
                    })
                }
            }
            d.deserialize_str(TagVisitor)
        }
    }

    struct OwnedValuePayloadSeed(OwnedValueTag);

    impl<'de> serde::de::DeserializeSeed<'de> for OwnedValuePayloadSeed {
        type Value = OwnedValue;

        fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<OwnedValue, D::Error> {
            Ok(match self.0 {
                OwnedValueTag::Null
                | OwnedValueTag::True
                | OwnedValueTag::False
                | OwnedValueTag::DeleteOnce
                | OwnedValueTag::DeleteSeq => {
                    let _ = serde::de::IgnoredAny::deserialize(d)?;
                    self.0.unit_value().unwrap()
                }
                OwnedValueTag::I64 => OwnedValue::I64(i64::deserialize(d)?),
                OwnedValueTag::F64 => OwnedValue::F64(f64::deserialize(d)?),
                OwnedValueTag::Str => OwnedValue::Str(Arc::<String>::deserialize(d)?),
                OwnedValueTag::Binary => OwnedValue::Binary(deserialize_bytes_or_base64(d)?),
                OwnedValueTag::ContainerIdx => OwnedValue::ContainerIdx(usize::deserialize(d)?),
                OwnedValueTag::DeltaInt => OwnedValue::DeltaInt(i32::deserialize(d)?),
                OwnedValueTag::LoroValue => OwnedValue::LoroValue(LoroValue::deserialize(d)?),
                OwnedValueTag::MarkStart => OwnedValue::MarkStart(MarkStart::deserialize(d)?),
                OwnedValueTag::TreeMove => OwnedValue::TreeMove(EncodedTreeMove::deserialize(d)?),
                OwnedValueTag::RawTreeMove => OwnedValue::RawTreeMove(RawTreeMove::deserialize(d)?),
                OwnedValueTag::ListMove => {
                    let v = OwnedListMoveDe::deserialize(d)?;
                    OwnedValue::ListMove {
                        from: v.from,
                        from_idx: v.from_idx,
                        lamport: v.lamport,
                    }
                }
                OwnedValueTag::ListSet => {
                    let v = OwnedListSetDe::deserialize(d)?;
                    OwnedValue::ListSet {
                        peer_idx: v.peer_idx,
                        lamport: v.lamport,
                        value: v.value,
                    }
                }
                OwnedValueTag::FutureUnknown => {
                    let v = OwnedUnknownDe::deserialize(d)?;
                    OwnedValue::Future(OwnedFutureValue::Unknown {
                        kind: v.kind,
                        data: v.data,
                    })
                }
            })
        }
    }

    impl OwnedValue {
        pub(crate) fn serialize_fields<M: serde::ser::SerializeMap>(
            &self,
            map: &mut M,
        ) -> Result<(), M::Error> {
            match self {
                OwnedValue::Null => map.serialize_entry("value_type", "null"),
                OwnedValue::True => map.serialize_entry("value_type", "true"),
                OwnedValue::False => map.serialize_entry("value_type", "false"),
                OwnedValue::DeleteOnce => map.serialize_entry("value_type", "delete_once"),
                OwnedValue::DeleteSeq => map.serialize_entry("value_type", "delete_seq"),
                OwnedValue::I64(v) => {
                    map.serialize_entry("value_type", "i64")?;
                    map.serialize_entry("value", v)
                }
                OwnedValue::F64(v) => {
                    map.serialize_entry("value_type", "f64")?;
                    map.serialize_entry("value", v)
                }
                OwnedValue::Str(v) => {
                    map.serialize_entry("value_type", "str")?;
                    map.serialize_entry("value", v)
                }
                OwnedValue::Binary(v) => {
                    map.serialize_entry("value_type", "binary")?;
                    map.serialize_entry("value", v)
                }
                OwnedValue::ContainerIdx(v) => {
                    map.serialize_entry("value_type", "container_idx")?;
                    map.serialize_entry("value", v)
                }
                OwnedValue::DeltaInt(v) => {
                    map.serialize_entry("value_type", "delta_int")?;
                    map.serialize_entry("value", v)
                }
                OwnedValue::LoroValue(v) => {
                    map.serialize_entry("value_type", "loro_value")?;
                    map.serialize_entry("value", &JsonSchemaLoroValueRef(v))
                }
                OwnedValue::MarkStart(v) => {
                    map.serialize_entry("value_type", "mark_start")?;
                    map.serialize_entry("value", v)
                }
                OwnedValue::TreeMove(v) => {
                    map.serialize_entry("value_type", "tree_move")?;
                    map.serialize_entry("value", v)
                }
                OwnedValue::RawTreeMove(v) => {
                    map.serialize_entry("value_type", "raw_tree_move")?;
                    map.serialize_entry("value", v)
                }
                OwnedValue::ListMove {
                    from,
                    from_idx,
                    lamport,
                } => {
                    map.serialize_entry("value_type", "list_move")?;
                    map.serialize_entry(
                        "value",
                        &OwnedListMoveRef {
                            from: *from,
                            from_idx: *from_idx,
                            lamport: *lamport,
                        },
                    )
                }
                OwnedValue::ListSet {
                    peer_idx,
                    lamport,
                    value,
                } => {
                    map.serialize_entry("value_type", "list_set")?;
                    map.serialize_entry(
                        "value",
                        &OwnedListSetRef {
                            peer_idx: *peer_idx,
                            lamport: *lamport,
                            value: JsonSchemaLoroValueRef(value),
                        },
                    )
                }
                OwnedValue::Future(f) => f.serialize_fields(map),
            }
        }
    }

    impl Serialize for OwnedValue {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeMap;
            let len = match self {
                OwnedValue::Null
                | OwnedValue::True
                | OwnedValue::False
                | OwnedValue::DeleteOnce
                | OwnedValue::DeleteSeq => 1,
                _ => 2,
            };
            let mut map = serializer.serialize_map(Some(len))?;
            self.serialize_fields(&mut map)?;
            map.end()
        }
    }

    impl OwnedFutureValue {
        pub(crate) fn serialize_fields<M: serde::ser::SerializeMap>(
            &self,
            map: &mut M,
        ) -> Result<(), M::Error> {
            match self {
                OwnedFutureValue::Unknown { kind, data } => {
                    map.serialize_entry("value_type", "Unknown")?;
                    map.serialize_entry("value", &OwnedUnknownRef { kind: *kind, data })
                }
            }
        }
    }

    impl Serialize for OwnedFutureValue {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeMap;
            let mut map = serializer.serialize_map(Some(2))?;
            self.serialize_fields(&mut map)?;
            map.end()
        }
    }

    enum OwnedValueField {
        ValueType,
        Value,
        Ignore,
    }

    impl<'de> Deserialize<'de> for OwnedValueField {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct FieldVisitor;
            impl<'de> serde::de::Visitor<'de> for FieldVisitor {
                type Value = OwnedValueField;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("OwnedValue field")
                }
                fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<OwnedValueField, E> {
                    Ok(match v {
                        "value_type" => OwnedValueField::ValueType,
                        "value" => OwnedValueField::Value,
                        _ => OwnedValueField::Ignore,
                    })
                }
            }
            d.deserialize_identifier(FieldVisitor)
        }
    }

    impl<'de> Deserialize<'de> for OwnedValue {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            use serde::de::{DeserializeSeed, Error, IgnoredAny, MapAccess, Visitor};

            struct OwnedValueVisitor;
            impl<'de> Visitor<'de> for OwnedValueVisitor {
                type Value = OwnedValue;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("an OwnedValue object")
                }

                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<OwnedValue, A::Error> {
                    let mut tag: Option<OwnedValueTag> = None;
                    let mut parsed: Option<OwnedValue> = None;
                    let mut buffered_value: Option<serde_json::Value> = None;

                    while let Some(key) = map.next_key::<OwnedValueField>()? {
                        match key {
                            OwnedValueField::ValueType => {
                                if tag.is_some() {
                                    return Err(A::Error::duplicate_field("value_type"));
                                }
                                tag = Some(map.next_value()?);
                            }
                            OwnedValueField::Value => {
                                if parsed.is_some() || buffered_value.is_some() {
                                    return Err(A::Error::duplicate_field("value"));
                                }
                                if let Some(tag) = tag {
                                    parsed = Some(map.next_value_seed(OwnedValuePayloadSeed(tag))?);
                                } else {
                                    buffered_value = Some(map.next_value()?);
                                }
                            }
                            OwnedValueField::Ignore => {
                                let _ = map.next_value::<IgnoredAny>()?;
                            }
                        }
                    }

                    if let Some(parsed) = parsed {
                        return Ok(parsed);
                    }
                    let tag = tag.ok_or_else(|| A::Error::missing_field("value_type"))?;
                    if let Some(value) = buffered_value {
                        return OwnedValuePayloadSeed(tag)
                            .deserialize(value)
                            .map_err(A::Error::custom);
                    }
                    tag.unit_value()
                        .ok_or_else(|| A::Error::missing_field("value"))
                }
            }

            deserializer.deserialize_map(OwnedValueVisitor)
        }
    }

    impl<'de> Deserialize<'de> for OwnedFutureValue {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            use serde::de::Error;
            match OwnedValue::deserialize(deserializer)? {
                OwnedValue::Future(f) => Ok(f),
                _ => Err(D::Error::custom("expected Unknown OwnedFutureValue")),
            }
        }
    }
}

impl OwnedValue {
    /// Iteratively estimates the in-memory footprint (stack header + heap allocations)
    /// of this value, stopping early once the accumulated estimate reaches or exceeds `cap`.
    pub(crate) fn estimated_heap_bytes_capped(&self, cap: usize) -> usize {
        const ARC_HEADER_BYTES: usize = 16;
        let base = std::mem::size_of::<Self>();
        if base >= cap {
            return base;
        }
        let rem = cap - base;
        let loro_value_payload = |v: &LoroValue, budget: usize| {
            v.estimated_heap_bytes_capped(budget.saturating_add(std::mem::size_of::<LoroValue>()))
                .saturating_sub(std::mem::size_of::<LoroValue>())
        };
        let payload = match self {
            OwnedValue::Str(s) => ARC_HEADER_BYTES
                .saturating_add(std::mem::size_of::<String>())
                .saturating_add(s.capacity()),
            OwnedValue::Binary(b) => ARC_HEADER_BYTES
                .saturating_add(std::mem::size_of::<Vec<u8>>())
                .saturating_add(b.capacity()),
            OwnedValue::LoroValue(v) | OwnedValue::ListSet { value: v, .. } => {
                loro_value_payload(v, rem)
            }
            OwnedValue::MarkStart(mark) => {
                let key_bytes = mark.key.len();
                if key_bytes >= rem {
                    key_bytes
                } else {
                    key_bytes.saturating_add(loro_value_payload(&mark.value, rem - key_bytes))
                }
            }
            OwnedValue::Future(OwnedFutureValue::Unknown { data, .. }) => ARC_HEADER_BYTES
                .saturating_add(std::mem::size_of::<Vec<u8>>())
                .saturating_add(data.capacity()),
            _ => 0,
        };
        base.saturating_add(payload)
    }
}

macro_rules! map_common_value_variants {
    ($val:expr, $src:ident => $dst:ident, $map:path, $($rest:tt)*) => {
        match $val {
            $src::Null => $dst::Null,
            $src::True => $dst::True,
            $src::False => $dst::False,
            $src::DeleteOnce => $dst::DeleteOnce,
            $src::DeleteSeq => $dst::DeleteSeq,
            $src::I64(x) => $dst::I64($map(x)),
            $src::ContainerIdx(x) => $dst::ContainerIdx($map(x)),
            $src::F64(x) => $dst::F64($map(x)),
            $src::DeltaInt(x) => $dst::DeltaInt($map(x)),
            $src::LoroValue(x) => $dst::LoroValue($map(x)),
            $src::MarkStart(x) => $dst::MarkStart($map(x)),
            $src::TreeMove(x) => $dst::TreeMove($map(x)),
            $src::RawTreeMove(x) => $dst::RawTreeMove($map(x)),
            $src::ListMove {
                from,
                from_idx,
                lamport,
            } => $dst::ListMove {
                from: $map(from),
                from_idx: $map(from_idx),
                lamport: $map(lamport),
            },
            $src::ListSet {
                peer_idx,
                lamport,
                value,
            } => $dst::ListSet {
                peer_idx: $map(peer_idx),
                lamport: $map(lamport),
                value: $map(value),
            },
            $($rest)*
        }
    };
}

impl<'a> Value<'a> {
    #[allow(clippy::clone_on_copy)]
    pub fn from_owned(owned_value: &'a OwnedValue) -> Self {
        map_common_value_variants!(
            owned_value,
            OwnedValue => Value,
            Clone::clone,
            OwnedValue::Str(x) => Value::Str(x.as_str()),
            OwnedValue::Binary(x) => Value::Binary(x.as_slice()),
            OwnedValue::Future(OwnedFutureValue::Unknown { kind, data }) => {
                Value::Future(FutureValue::Unknown {
                    kind: *kind,
                    data: data.as_slice(),
                })
            }
        )
    }

    pub fn into_owned(self) -> OwnedValue {
        map_common_value_variants!(
            self,
            Value => OwnedValue,
            std::convert::identity,
            Value::Str(x) => OwnedValue::Str(Arc::new(x.to_owned())),
            Value::Binary(x) => OwnedValue::Binary(Arc::new(x.to_owned())),
            Value::Future(FutureValue::Unknown { kind, data }) => {
                OwnedValue::Future(OwnedFutureValue::Unknown {
                    kind,
                    data: Arc::new(data.to_owned()),
                })
            }
        )
    }

    fn decode_without_arena<'r: 'a>(
        future_kind: FutureValueKind,
        value_reader: &'r mut ValueReader,
    ) -> LoroResult<Self> {
        let bytes = value_reader.read_binary()?;
        let value = match future_kind {
            FutureValueKind::Unknown(kind) => {
                Value::Future(FutureValue::Unknown { kind, data: bytes })
            }
        };
        Ok(value)
    }

    pub(crate) fn decode<'r: 'a>(
        kind: ValueKind,
        value_reader: &'r mut ValueReader,
        arenas: &'a dyn ValueDecodedArenasTrait,
        id: ID,
    ) -> LoroResult<Self> {
        Ok(match kind {
            ValueKind::Null => Value::Null,
            ValueKind::True => Value::True,
            ValueKind::False => Value::False,
            ValueKind::I64 => Value::I64(value_reader.read_i64()?),
            ValueKind::F64 => Value::F64(value_reader.read_f64()?),
            ValueKind::Str => Value::Str(value_reader.read_str()?),
            ValueKind::Binary => Value::Binary(value_reader.read_binary()?),
            ValueKind::ContainerType => Value::ContainerIdx(value_reader.read_usize()?),
            ValueKind::DeleteOnce => Value::DeleteOnce,
            ValueKind::DeleteSeq => Value::DeleteSeq,
            ValueKind::DeltaInt => Value::DeltaInt(value_reader.read_i32()?),
            ValueKind::LoroValue => {
                Value::LoroValue(value_reader.read_value_type_and_content(arenas.keys(), id)?)
            }
            ValueKind::MarkStart => Value::MarkStart(value_reader.read_mark(arenas.keys(), id)?),
            ValueKind::TreeMove => Value::TreeMove(value_reader.read_tree_move()?),
            ValueKind::RawTreeMove => Value::RawTreeMove(value_reader.read_raw_tree_move()?),
            ValueKind::ListMove => {
                let from = value_reader.read_usize()?;
                let from_idx = value_reader.read_usize()?;
                let lamport = value_reader.read_usize()?;
                Value::ListMove {
                    from,
                    from_idx,
                    lamport,
                }
            }
            ValueKind::ListSet => {
                let peer_idx = value_reader.read_usize()?;
                let lamport = value_reader.read_usize()? as u32;
                let value = value_reader.read_value_type_and_content(arenas.keys(), id)?;
                Value::ListSet {
                    peer_idx,
                    lamport,
                    value,
                }
            }
            ValueKind::Future(future_kind) => {
                Self::decode_without_arena(future_kind, value_reader)?
            }
        })
    }

    fn encode_without_registers(
        value: FutureValue,
        value_writer: &mut ValueWriter,
    ) -> (FutureValueKind, usize) {
        // Note: we should encode FutureValue as binary data.
        // [binary data length, binary data]
        // when decoding, we will use reader.read_binary() to read the binary data.
        // So such as FutureValue::Counter, we should write 0 as the length of binary data first.
        match value {
            FutureValue::Unknown { kind, data } => (
                FutureValueKind::Unknown(kind),
                value_writer.write_binary(data),
            ),
        }
    }

    pub(super) fn encode(
        self,
        value_writer: &mut ValueWriter,
        registers: &mut dyn ValueEncodeRegister,
    ) -> (ValueKind, usize) {
        match self {
            Value::Null => (ValueKind::Null, 0),
            Value::True => (ValueKind::True, 0),
            Value::False => (ValueKind::False, 0),
            Value::I64(x) => (ValueKind::I64, value_writer.write_i64(x)),
            Value::F64(x) => (ValueKind::F64, value_writer.write_f64(x)),
            Value::Str(x) => (ValueKind::Str, value_writer.write_str(x)),
            Value::Binary(x) => (ValueKind::Binary, value_writer.write_binary(x)),
            Value::ContainerIdx(x) => (ValueKind::ContainerType, value_writer.write_usize(x)),
            Value::DeleteOnce => (ValueKind::DeleteOnce, 0),
            Value::DeleteSeq => (ValueKind::DeleteSeq, 0),
            Value::DeltaInt(x) => (ValueKind::DeltaInt, value_writer.write_i32(x)),
            Value::LoroValue(x) => (
                ValueKind::LoroValue,
                value_writer.write_value_type_and_content(&x, registers),
            ),
            Value::MarkStart(x) => (ValueKind::MarkStart, value_writer.write_mark(x, registers)),
            Value::TreeMove(tree) => (ValueKind::TreeMove, value_writer.write_tree_move(&tree)),
            Value::ListMove {
                from,
                from_idx,
                lamport,
            } => (
                ValueKind::ListMove,
                value_writer.write_usize(from)
                    + value_writer.write_usize(from_idx)
                    + value_writer.write_usize(lamport),
            ),
            Value::ListSet {
                peer_idx,
                lamport,
                value,
            } => (
                ValueKind::ListSet,
                value_writer.write_usize(peer_idx)
                    + value_writer.write_usize(lamport as usize)
                    + value_writer.write_value_type_and_content(&value, registers),
            ),
            Value::Future(value) => {
                let (k, i) = Self::encode_without_registers(value, value_writer);
                (ValueKind::Future(k), i)
            }
            Value::RawTreeMove(x) => (ValueKind::RawTreeMove, value_writer.write_raw_tree_move(x)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarkStart {
    pub len: u32,
    pub key: InternalString,
    #[serde(serialize_with = "loro_common::serialize_json_schema_value")]
    pub value: LoroValue,
    pub info: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawTreeMove {
    pub subject_peer_idx: usize,
    pub subject_cnt: Counter,
    pub is_parent_null: bool,
    pub parent_peer_idx: usize,
    pub parent_cnt: Counter,
    pub position_idx: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EncodedTreeMove {
    pub target_idx: usize,
    pub is_parent_null: bool,
    pub parent_idx: usize,
    pub position: usize,
}

pub struct ValueWriter {
    buffer: smallvec::SmallVec<[u8; 128]>,
}

pub struct ValueReader<'a> {
    raw: &'a [u8],
    remaining_collection_slots: usize,
}

impl<'a> ValueReader<'a> {
    pub fn new(raw: &'a [u8]) -> Self {
        ValueReader {
            raw,
            remaining_collection_slots: raw.len(),
        }
    }

    #[inline]
    fn read_collection_len(&mut self, minimum_entry_bytes: usize) -> LoroResult<usize> {
        let len = self.read_usize()?;
        if len > MAX_COLLECTION_SIZE
            || len > self.raw.len() / minimum_entry_bytes
            || len > self.remaining_collection_slots
        {
            return Err(LoroError::DecodeDataCorruptionError);
        }

        // Each child has a distinct kind byte; map entries also need a key byte.
        // Charge once across nested and successive collections: their remaining
        // input slices overlap, so checking each slice alone reuses the budget.
        self.remaining_collection_slots -= len;
        Ok(len)
    }

    pub fn read_value_type_and_content(
        &mut self,
        keys: &[InternalString],
        id: ID,
    ) -> LoroResult<LoroValue> {
        let kind = self.read_u8()?;
        let kind = LoroValueKind::from_u8(kind).ok_or(LoroError::DecodeDataCorruptionError)?;
        self.read_value_content(kind, keys, id)
    }

    fn read_scalar_value(&mut self, kind: LoroValueKind, id: ID) -> LoroResult<Option<LoroValue>> {
        Ok(Some(match kind {
            LoroValueKind::Null => LoroValue::Null,
            LoroValueKind::True => LoroValue::Bool(true),
            LoroValueKind::False => LoroValue::Bool(false),
            LoroValueKind::I64 => LoroValue::I64(self.read_i64()?),
            LoroValueKind::F64 => LoroValue::Double(self.read_f64()?),
            LoroValueKind::Str => LoroValue::String(self.read_str()?.to_owned().into()),
            LoroValueKind::Binary => LoroValue::Binary(self.read_binary()?.to_owned().into()),
            LoroValueKind::ContainerType => {
                let u8 = self.read_u8()?;
                LoroValue::Container(ContainerID::new_normal(
                    id,
                    ContainerType::try_from_u8(u8).unwrap_or(ContainerType::Unknown(u8)),
                ))
            }
            LoroValueKind::List | LoroValueKind::Map => return Ok(None),
        }))
    }

    pub fn read_value_content(
        &mut self,
        kind: LoroValueKind,
        keys: &[InternalString],
        id: ID,
    ) -> LoroResult<LoroValue> {
        if let Some(value) = self.read_scalar_value(kind, id)? {
            return Ok(value);
        }
        Ok(match kind {
            LoroValueKind::List => {
                let len = self.read_collection_len(1)?;
                let mut ans = Vec::with_capacity(len);
                for i in 0..len {
                    ans.push(self.recursive_read_value_type_and_content(keys, id.inc(i as i32))?);
                }
                ans.into()
            }
            LoroValueKind::Map => {
                let len = self.read_collection_len(2)?;
                let mut ans = FxHashMap::with_capacity_and_hasher(len, Default::default());
                for _ in 0..len {
                    let key_idx = self.read_usize()?;
                    let key = keys
                        .get(key_idx)
                        .ok_or(LoroError::DecodeDataCorruptionError)?
                        .to_string();
                    let value = self.recursive_read_value_type_and_content(keys, id)?;
                    ans.insert(key, value);
                }
                ans.into()
            }
            _ => unreachable!(),
        })
    }

    /// Read a value that may be very deep efficiently.
    ///
    /// This method avoids using recursive calls to read deeply nested values.
    /// Otherwise, it may cause stack overflow.
    fn recursive_read_value_type_and_content(
        &mut self,
        keys: &[InternalString],
        id: ID,
    ) -> LoroResult<LoroValue> {
        enum Container {
            List(Vec<LoroValue>),
            Map(FxHashMap<String, LoroValue>),
        }
        impl Container {
            fn into_value(self) -> LoroValue {
                match self {
                    Self::List(vec) => vec.into(),
                    Self::Map(map) => map.into(),
                }
            }
        }
        struct Frame {
            left: usize,
            container: Container,
            key_idx: usize,
        }

        let mut stack: Vec<Frame> = Vec::new();
        loop {
            let key_idx = match stack.last() {
                Some(Frame {
                    container: Container::Map(_),
                    ..
                }) => self.read_usize()?,
                _ => 0,
            };
            let kind = LoroValueKind::from_u8(self.read_u8()?)
                .ok_or(LoroError::DecodeDataCorruptionError)?;
            let mut value = match self.read_scalar_value(kind, id)? {
                Some(value) => value,
                None => {
                    let (len, container) = match kind {
                        LoroValueKind::List => {
                            let len = self.read_collection_len(1)?;
                            (len, Container::List(Vec::with_capacity(len)))
                        }
                        LoroValueKind::Map => {
                            let len = self.read_collection_len(2)?;
                            (
                                len,
                                Container::Map(FxHashMap::with_capacity_and_hasher(
                                    len,
                                    Default::default(),
                                )),
                            )
                        }
                        _ => unreachable!(),
                    };
                    if len > 0 {
                        stack.push(Frame {
                            left: len,
                            container,
                            key_idx,
                        });
                        continue;
                    }
                    container.into_value()
                }
            };

            let mut cur_key_idx = key_idx;
            loop {
                let Some(parent) = stack.last_mut() else {
                    return Ok(value);
                };
                parent.left -= 1;
                match &mut parent.container {
                    Container::List(vec) => vec.push(value),
                    Container::Map(map) => {
                        let key = keys
                            .get(cur_key_idx)
                            .ok_or(LoroError::DecodeDataCorruptionError)?
                            .to_string();
                        map.insert(key, value);
                    }
                }
                if parent.left > 0 {
                    break;
                }
                let done = stack.pop().unwrap();
                cur_key_idx = done.key_idx;
                value = done.container.into_value();
            }
        }
    }

    pub fn read_i64(&mut self) -> LoroResult<i64> {
        leb128::read::signed(&mut self.raw).map_err(|_| LoroError::DecodeDataCorruptionError)
    }

    #[allow(unused)]
    pub fn read_i32(&mut self) -> LoroResult<i32> {
        i32::try_from(self.read_i64()?).map_err(|_| LoroError::DecodeDataCorruptionError)
    }

    pub fn read_f64(&mut self) -> LoroResult<f64> {
        if self.raw.len() < 8 {
            return Err(LoroError::DecodeDataCorruptionError);
        }

        let mut bytes = [0; 8];
        bytes.copy_from_slice(&self.raw[..8]);
        self.raw = &self.raw[8..];
        Ok(f64::from_be_bytes(bytes))
    }

    pub fn read_usize(&mut self) -> LoroResult<usize> {
        Ok(leb128::read::unsigned(&mut self.raw)
            .map_err(|_| LoroError::DecodeDataCorruptionError)? as usize)
    }

    pub fn read_str(&mut self) -> LoroResult<&'a str> {
        let len = self.read_usize()?;
        if self.raw.len() < len {
            return Err(LoroError::DecodeDataCorruptionError);
        }

        let ans = std::str::from_utf8(&self.raw[..len])
            .map_err(|_| LoroError::DecodeDataCorruptionError)?;
        self.raw = &self.raw[len..];
        Ok(ans)
    }

    fn read_u8(&mut self) -> LoroResult<u8> {
        if self.raw.is_empty() {
            return Err(LoroError::DecodeDataCorruptionError);
        }

        let ans = self.raw[0];
        self.raw = &self.raw[1..];
        Ok(ans)
    }

    pub fn read_binary(&mut self) -> LoroResult<&'a [u8]> {
        let len = self.read_usize()?;
        if self.raw.len() < len {
            return Err(LoroError::DecodeDataCorruptionError);
        }

        let ans = &self.raw[..len];
        self.raw = &self.raw[len..];
        Ok(ans)
    }

    pub fn read_mark<'s: 'm, 'm>(
        &mut self,
        keys: &'s [InternalString],
        id: ID,
    ) -> LoroResult<MarkStart> {
        let info = self.read_u8()?;
        let len = self.read_usize()?;
        let key_idx = self.read_usize()?;
        let value = self.read_value_type_and_content(keys, id)?;
        Ok(MarkStart {
            len: len as u32,
            key: keys
                .get(key_idx)
                .ok_or(LoroError::DecodeDataCorruptionError)?
                .clone(),
            value,
            info,
        })
    }

    pub fn read_tree_move(&mut self) -> LoroResult<EncodedTreeMove> {
        let subject_idx = self.read_usize()?;
        let is_parent_null = self.read_u8()? != 0;
        let position = self.read_usize()?;
        let mut parent_idx = 0;
        if !is_parent_null {
            parent_idx = self.read_usize()?;
        }
        Ok(EncodedTreeMove {
            target_idx: subject_idx,
            is_parent_null,
            parent_idx,
            position,
        })
    }

    fn read_raw_tree_move(&mut self) -> LoroResult<RawTreeMove> {
        let subject_peer_idx = self.read_usize()?;
        let subject_cnt = self.read_usize()?;
        let position_idx = self.read_usize()?;
        let is_parent_null = self.read_u8()? != 0;
        let mut parent_peer_idx = 0;
        let mut parent_cnt = 0;
        if !is_parent_null {
            parent_peer_idx = self.read_usize()?;
            parent_cnt = self.read_usize()?;
        }

        Ok(RawTreeMove {
            subject_peer_idx,
            subject_cnt: subject_cnt as i32,
            position_idx,
            is_parent_null,
            parent_peer_idx,
            parent_cnt: parent_cnt as i32,
        })
    }
}

impl ValueWriter {
    pub fn new() -> Self {
        ValueWriter {
            buffer: smallvec::SmallVec::new(),
        }
    }

    pub fn write_value_type_and_content(
        &mut self,
        value: &LoroValue,
        registers: &mut dyn ValueEncodeRegister,
    ) -> usize {
        let len = self.write_u8(get_loro_value_kind(value).to_u8());
        let (_, l) = self.write_value_content(value, registers);
        len + l
    }

    pub fn write_value_content(
        &mut self,
        value: &LoroValue,
        registers: &mut dyn ValueEncodeRegister,
    ) -> (LoroValueKind, usize) {
        enum Task<'a> {
            Value(&'a LoroValue, bool),
            Key(&'a str),
        }
        let start = self.buffer.len();
        let mut pending: smallvec::SmallVec<[Task<'_>; 8]> =
            smallvec::smallvec![Task::Value(value, false)];
        while let Some(task) = pending.pop() {
            let (value, with_kind) = match task {
                Task::Value(value, with_kind) => (value, with_kind),
                Task::Key(key) => {
                    let key_idx = registers.key_mut().register(&key.into());
                    self.write_usize(key_idx);
                    continue;
                }
            };
            if with_kind {
                self.write_u8(get_loro_value_kind(value).to_u8());
            }
            match value {
                LoroValue::Null | LoroValue::Bool(_) => {}
                LoroValue::I64(v) => {
                    self.write_i64(*v);
                }
                LoroValue::Double(v) => {
                    self.write_f64(*v);
                }
                LoroValue::String(v) => {
                    self.write_str(v);
                }
                LoroValue::Binary(v) => {
                    self.write_binary(v);
                }
                LoroValue::Container(c) => {
                    self.write_u8(c.container_type().to_u8());
                }
                LoroValue::List(list) => {
                    self.write_usize(list.len());
                    pending.extend(list.iter().rev().map(|value| Task::Value(value, true)));
                }
                LoroValue::Map(map) => {
                    self.write_usize(map.len());
                    let start = pending.len();
                    for (key, value) in map.iter() {
                        pending.push(Task::Key(key));
                        pending.push(Task::Value(value, true));
                    }
                    pending[start..].reverse();
                }
            }
        }
        (get_loro_value_kind(value), self.buffer.len() - start)
    }

    pub fn write_i64(&mut self, value: i64) -> usize {
        let len = self.buffer.len();
        loro_common::write_sleb128_io(&mut self.buffer, value);
        self.buffer.len() - len
    }

    fn write_i32(&mut self, value: i32) -> usize {
        let len = self.buffer.len();
        loro_common::write_sleb128_io(&mut self.buffer, value as i64);
        self.buffer.len() - len
    }

    fn write_usize(&mut self, value: usize) -> usize {
        let len = self.buffer.len();
        loro_common::write_uleb128_io(&mut self.buffer, value as u64);
        self.buffer.len() - len
    }

    fn write_f64(&mut self, value: f64) -> usize {
        let len = self.buffer.len();
        self.buffer.extend_from_slice(&value.to_be_bytes());
        self.buffer.len() - len
    }

    fn write_str(&mut self, value: &str) -> usize {
        let len = self.buffer.len();
        self.write_usize(value.len());
        self.buffer.extend_from_slice(value.as_bytes());
        self.buffer.len() - len
    }

    fn write_u8(&mut self, value: u8) -> usize {
        let len = self.buffer.len();
        self.buffer.push(value);
        self.buffer.len() - len
    }

    fn write_binary(&mut self, value: &[u8]) -> usize {
        let len = self.buffer.len();
        self.write_usize(value.len());
        self.buffer.extend_from_slice(value);
        self.buffer.len() - len
    }

    fn write_mark(&mut self, mark: MarkStart, registers: &mut dyn ValueEncodeRegister) -> usize {
        let key_idx = registers.key_mut().register(&mark.key);
        let len = self.buffer.len();
        self.write_u8(mark.info);
        self.write_usize(mark.len as usize);
        self.write_usize(key_idx);
        self.write_value_type_and_content(&mark.value, registers);
        self.buffer.len() - len
    }

    fn write_tree_move(&mut self, op: &EncodedTreeMove) -> usize {
        let len = self.buffer.len();
        self.write_usize(op.target_idx);
        self.write_u8(op.is_parent_null as u8);
        self.write_usize(op.position);
        if op.is_parent_null {
            return self.buffer.len() - len;
        }
        self.write_usize(op.parent_idx);
        self.buffer.len() - len
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.buffer
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.buffer.into_vec()
    }

    fn write_raw_tree_move(&mut self, op: RawTreeMove) -> usize {
        let len = self.buffer.len();
        self.write_usize(op.subject_peer_idx);
        self.write_usize(op.subject_cnt as usize);
        self.write_usize(op.position_idx);
        self.write_u8(op.is_parent_null as u8);
        if op.is_parent_null {
            return self.buffer.len() - len;
        }
        self.write_usize(op.parent_peer_idx);
        self.write_usize(op.parent_cnt as usize);
        self.buffer.len() - len
    }
}

fn get_loro_value_kind(value: &LoroValue) -> LoroValueKind {
    match value {
        LoroValue::Null => LoroValueKind::Null,
        LoroValue::Bool(true) => LoroValueKind::True,
        LoroValue::Bool(false) => LoroValueKind::False,
        LoroValue::I64(_) => LoroValueKind::I64,
        LoroValue::Double(_) => LoroValueKind::F64,
        LoroValue::String(_) => LoroValueKind::Str,
        LoroValue::List(_) => LoroValueKind::List,
        LoroValue::Map(_) => LoroValueKind::Map,
        LoroValue::Binary(_) => LoroValueKind::Binary,
        LoroValue::Container(_) => LoroValueKind::ContainerType,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{container::tree::tree_op::TreeOp, fx_map};

    #[derive(Default)]
    struct TestRegisters {
        key: ValueRegister<InternalString>,
        peer: ValueRegister<PeerID>,
    }

    impl ValueEncodeRegister for TestRegisters {
        fn key_mut(&mut self) -> &mut ValueRegister<InternalString> {
            &mut self.key
        }

        fn peer_mut(&mut self) -> &mut ValueRegister<PeerID> {
            &mut self.peer
        }

        fn encode_tree_op(&mut self, op: &TreeOp) -> Value<'static> {
            let target = match op {
                TreeOp::Create { target, .. }
                | TreeOp::Move { target, .. }
                | TreeOp::Delete { target } => *target,
            };

            Value::TreeMove(EncodedTreeMove {
                target_idx: self.peer.register(&target.peer),
                is_parent_null: true,
                parent_idx: 0,
                position: 0,
            })
        }
    }

    struct TestArenas {
        keys: Vec<InternalString>,
        peers: Vec<PeerID>,
    }

    impl ValueDecodedArenasTrait for TestArenas {
        fn keys(&self) -> &[InternalString] {
            &self.keys
        }

        fn peers(&self) -> &[PeerID] {
            &self.peers
        }
    }

    fn encode_then_decode_owned(value: Value<'_>) -> OwnedValue {
        let mut writer = ValueWriter::new();
        let mut registers = TestRegisters::default();
        let (kind, _) = value.encode(&mut writer, &mut registers);
        let bytes = writer.finish();
        let arenas = TestArenas {
            keys: registers.key.unwrap_vec(),
            peers: registers.peer.unwrap_vec(),
        };
        let mut reader = ValueReader::new(&bytes);
        Value::decode(kind, &mut reader, &arenas, ID::new(9, 1))
            .unwrap()
            .into_owned()
    }

    #[test]
    fn value_kind_tags_roundtrip_including_future_kinds() {
        let kinds = [
            ValueKind::Null,
            ValueKind::True,
            ValueKind::False,
            ValueKind::I64,
            ValueKind::F64,
            ValueKind::Str,
            ValueKind::Binary,
            ValueKind::ContainerType,
            ValueKind::DeleteOnce,
            ValueKind::DeleteSeq,
            ValueKind::DeltaInt,
            ValueKind::LoroValue,
            ValueKind::MarkStart,
            ValueKind::TreeMove,
            ValueKind::ListMove,
            ValueKind::ListSet,
            ValueKind::RawTreeMove,
        ];

        for kind in kinds {
            let tag = kind.to_u8();
            assert_eq!(ValueKind::from_u8(tag).to_u8(), tag);
        }

        let future = ValueKind::Future(FutureValueKind::Unknown(42));
        assert_eq!(future.to_u8(), 42 | 0x80);
        match ValueKind::from_u8(future.to_u8()) {
            ValueKind::Future(FutureValueKind::Unknown(kind)) => assert_eq!(kind, 42),
            other => panic!("expected future kind, got {other:?}"),
        }

        let loro_kinds = [
            LoroValueKind::Null,
            LoroValueKind::True,
            LoroValueKind::False,
            LoroValueKind::I64,
            LoroValueKind::F64,
            LoroValueKind::Str,
            LoroValueKind::Binary,
            LoroValueKind::List,
            LoroValueKind::Map,
            LoroValueKind::ContainerType,
        ];
        for kind in loro_kinds {
            assert_eq!(
                LoroValueKind::from_u8(kind.to_u8())
                    .expect("known value kind tag should decode")
                    .to_u8(),
                kind.to_u8()
            );
        }
    }

    #[test]
    fn owned_value_conversion_is_lossless_for_all_current_variants() {
        let mark = MarkStart {
            len: 3,
            key: "bold".into(),
            value: true.into(),
            info: 7,
        };
        let tree_move = EncodedTreeMove {
            target_idx: 2,
            is_parent_null: false,
            parent_idx: 1,
            position: 4,
        };
        let raw_tree_move = RawTreeMove {
            subject_peer_idx: 3,
            subject_cnt: 9,
            is_parent_null: false,
            parent_peer_idx: 4,
            parent_cnt: 8,
            position_idx: 6,
        };
        let values = vec![
            OwnedValue::Null,
            OwnedValue::True,
            OwnedValue::False,
            OwnedValue::I64(-123),
            OwnedValue::F64(1.25),
            OwnedValue::Str(Arc::new("hello".to_string())),
            OwnedValue::Binary(Arc::new(vec![1, 2, 3])),
            OwnedValue::ContainerIdx(42),
            OwnedValue::DeleteOnce,
            OwnedValue::DeleteSeq,
            OwnedValue::DeltaInt(-9),
            OwnedValue::LoroValue(
                fx_map!(
                    "k".to_string() =>
                        LoroValue::from(vec![LoroValue::from(1_i64), LoroValue::from("v")])
                )
                .into(),
            ),
            OwnedValue::MarkStart(mark),
            OwnedValue::TreeMove(tree_move),
            OwnedValue::RawTreeMove(raw_tree_move),
            OwnedValue::ListMove {
                from: 1,
                from_idx: 2,
                lamport: 3,
            },
            OwnedValue::ListSet {
                peer_idx: 4,
                lamport: 5,
                value: "set".into(),
            },
            OwnedValue::Future(OwnedFutureValue::Unknown {
                kind: 99,
                data: Arc::new(vec![4, 5, 6]),
            }),
        ];

        for owned in values {
            assert_eq!(Value::from_owned(&owned).into_owned(), owned);
        }
    }

    #[test]
    fn value_encode_decode_roundtrips_non_loro_value_variants() {
        let cases = vec![
            (Value::Null, OwnedValue::Null),
            (Value::True, OwnedValue::True),
            (Value::False, OwnedValue::False),
            (Value::I64(-42), OwnedValue::I64(-42)),
            (Value::F64(3.5), OwnedValue::F64(3.5)),
            (
                Value::Str("encoded"),
                OwnedValue::Str(Arc::new("encoded".to_string())),
            ),
            (
                Value::Binary(&[9, 8, 7]),
                OwnedValue::Binary(Arc::new(vec![9, 8, 7])),
            ),
            (Value::ContainerIdx(17), OwnedValue::ContainerIdx(17)),
            (Value::DeleteOnce, OwnedValue::DeleteOnce),
            (Value::DeleteSeq, OwnedValue::DeleteSeq),
            (Value::DeltaInt(-17), OwnedValue::DeltaInt(-17)),
            (
                Value::LoroValue(fx_map!("nested".to_string() => LoroValue::from(1_i64)).into()),
                OwnedValue::LoroValue(
                    fx_map!("nested".to_string() => LoroValue::from(1_i64)).into(),
                ),
            ),
            (
                Value::MarkStart(MarkStart {
                    len: 2,
                    key: "italic".into(),
                    value: "yes".into(),
                    info: 3,
                }),
                OwnedValue::MarkStart(MarkStart {
                    len: 2,
                    key: "italic".into(),
                    value: "yes".into(),
                    info: 3,
                }),
            ),
            (
                Value::TreeMove(EncodedTreeMove {
                    target_idx: 5,
                    is_parent_null: true,
                    parent_idx: 0,
                    position: 7,
                }),
                OwnedValue::TreeMove(EncodedTreeMove {
                    target_idx: 5,
                    is_parent_null: true,
                    parent_idx: 0,
                    position: 7,
                }),
            ),
            (
                Value::RawTreeMove(RawTreeMove {
                    subject_peer_idx: 1,
                    subject_cnt: 2,
                    is_parent_null: true,
                    parent_peer_idx: 0,
                    parent_cnt: 0,
                    position_idx: 3,
                }),
                OwnedValue::RawTreeMove(RawTreeMove {
                    subject_peer_idx: 1,
                    subject_cnt: 2,
                    is_parent_null: true,
                    parent_peer_idx: 0,
                    parent_cnt: 0,
                    position_idx: 3,
                }),
            ),
            (
                Value::ListMove {
                    from: 3,
                    from_idx: 4,
                    lamport: 5,
                },
                OwnedValue::ListMove {
                    from: 3,
                    from_idx: 4,
                    lamport: 5,
                },
            ),
            (
                Value::ListSet {
                    peer_idx: 1,
                    lamport: 2,
                    value: vec![LoroValue::from(1_i64), LoroValue::from(2_i64)].into(),
                },
                OwnedValue::ListSet {
                    peer_idx: 1,
                    lamport: 2,
                    value: vec![LoroValue::from(1_i64), LoroValue::from(2_i64)].into(),
                },
            ),
            (
                Value::Future(FutureValue::Unknown {
                    kind: 100,
                    data: &[1, 3, 5],
                }),
                OwnedValue::Future(OwnedFutureValue::Unknown {
                    kind: 100,
                    data: Arc::new(vec![1, 3, 5]),
                }),
            ),
        ];

        for (value, expected) in cases {
            assert_eq!(encode_then_decode_owned(value), expected);
        }
    }

    #[test]
    fn delta_int_decoding_rejects_out_of_range_signed_values() {
        let arenas = TestArenas {
            keys: Vec::new(),
            peers: Vec::new(),
        };
        let cases: &[&[u8]] = &[
            &[0x80, 0x80, 0x80, 0x80, 0x08], // i32::MAX + 1
            &[0xff, 0xff, 0xff, 0xff, 0x77], // i32::MIN - 1
            &[0x80, 0x80, 0x80, 0x80, 0x10], // 1 << 32, previously narrowed to zero
            &[0x80],                         // truncated signed varint
        ];

        for bytes in cases {
            let mut reader = ValueReader::new(bytes);
            assert!(matches!(
                Value::decode(ValueKind::DeltaInt, &mut reader, &arenas, ID::new(9, 1)),
                Err(LoroError::DecodeDataCorruptionError)
            ));
        }
    }

    #[test]
    fn delta_int_decoding_preserves_i32_bounds_and_nonminimal_values() {
        let arenas = TestArenas {
            keys: Vec::new(),
            peers: Vec::new(),
        };
        let cases: &[(&[u8], i32)] = &[
            (&[0x80, 0x80, 0x80, 0x80, 0x78], i32::MIN),
            (&[0xff, 0xff, 0xff, 0xff, 0x07], i32::MAX),
            (&[0x80, 0x00], 0),
            (&[0xff, 0x7f], -1),
        ];

        for &(bytes, expected) in cases {
            let mut reader = ValueReader::new(bytes);
            let value = Value::decode(ValueKind::DeltaInt, &mut reader, &arenas, ID::new(9, 1))
                .unwrap()
                .into_owned();
            assert_eq!(value, OwnedValue::DeltaInt(expected));
        }
    }

    #[test]
    fn loro_value_writer_reader_roundtrips_nested_scalars_collections_and_containers() {
        let container = ContainerID::new_normal(ID::new(7, 2), ContainerType::Tree);
        let value: LoroValue = fx_map!(
            "null".to_string() => LoroValue::Null,
            "true".to_string() => true.into(),
            "false".to_string() => false.into(),
            "int".to_string() => (-9_i64).into(),
            "float".to_string() => 2.25.into(),
            "string".to_string() => "text".into(),
            "binary".to_string() => vec![1_u8, 2, 3].into(),
            "container".to_string() => container.into(),
            "list".to_string() => vec![
                LoroValue::Null,
                true.into(),
                fx_map!("child".to_string() => "value".into()).into(),
            ].into()
        )
        .into();

        let mut writer = ValueWriter::new();
        let mut registers = TestRegisters::default();
        writer.write_value_type_and_content(&value, &mut registers);
        let keys = registers.key.unwrap_vec();
        assert!(keys.iter().any(|key| key.as_ref() == "child"));

        let bytes = writer.finish();
        let mut reader = ValueReader::new(&bytes);
        let decoded = reader
            .read_value_type_and_content(&keys, ID::new(7, 2))
            .unwrap();
        assert_eq!(decoded, value);
    }

    #[test]
    fn reader_preserves_compact_nested_and_repeated_collection_encodings() {
        // Root kinds are supplied separately. Lengths/key indices may use
        // non-minimal varints, and duplicate map keys retain their last value.
        let bytes = [
            0x81, 0x00, 7, 2, 0, 1, // [[null, true]]
            0, // []
            0x82, 0x00, 0x80, 0x00, 2, 0, 1, // {key: false, key: true}
            2, 7, 0, 8, 0, // [[], {}]
        ];
        let keys = vec![InternalString::from("key")];
        let expected: [LoroValue; 4] = [
            vec![LoroValue::from(vec![LoroValue::Null, true.into()])].into(),
            Vec::<LoroValue>::new().into(),
            fx_map!("key".to_string() => true.into()).into(),
            vec![
                LoroValue::from(Vec::<LoroValue>::new()),
                LoroValue::from(FxHashMap::<String, LoroValue>::default()),
            ]
            .into(),
        ];
        let kinds = [
            LoroValueKind::List,
            LoroValueKind::List,
            LoroValueKind::Map,
            LoroValueKind::List,
        ];
        let mut reader = ValueReader::new(&bytes);
        for (kind, expected) in kinds.into_iter().zip(expected) {
            assert_eq!(
                reader
                    .read_value_content(kind, &keys, ID::new(7, 0))
                    .unwrap(),
                expected
            );
        }
        assert!(reader.raw.is_empty());
    }

    #[test]
    fn reader_reports_corruption_for_impossible_collection_counts() {
        // A declared 4,096 entries with no children exercises each reservation
        // path without requiring a large allocation in the original decoder.
        for kind in [LoroValueKind::List, LoroValueKind::Map] {
            assert!(matches!(
                ValueReader::new(&[0x80, 0x20]).read_value_content(kind, &[], ID::new(1, 0)),
                Err(LoroError::DecodeDataCorruptionError)
            ));
        }
        for nested_kind in [7, 8] {
            let bytes = [1, nested_kind, 0x80, 0x20];
            assert!(matches!(
                ValueReader::new(&bytes).read_value_content(
                    LoroValueKind::List,
                    &[],
                    ID::new(1, 0)
                ),
                Err(LoroError::DecodeDataCorruptionError)
            ));
        }
    }

    #[test]
    fn reader_reports_corruption_for_truncated_or_invalid_value_payloads() {
        assert!(ValueReader::new(&[]).read_i64().is_err());
        assert!(ValueReader::new(&[1, 2, 3]).read_f64().is_err());
        assert!(ValueReader::new(&[5, b'a']).read_str().is_err());
        assert!(ValueReader::new(&[5, 1, 2]).read_binary().is_err());

        let mut writer = ValueWriter::new();
        writer.write_usize(1);
        writer.write_usize(9);
        writer.write_value_type_and_content(&"value".into(), &mut TestRegisters::default());
        let bytes = writer.finish();
        let mut reader = ValueReader::new(&bytes);
        assert!(reader
            .read_value_content(LoroValueKind::Map, &[], ID::new(1, 0))
            .is_err());
    }

    #[cfg(feature = "json-schema")]
    #[test]
    fn owned_unknown_deserializes_byte_array_and_binary_string() {
        let from_seq: OwnedValue = serde_json::from_str(
            r#"{"value_type":"Unknown","value":{"kind":99,"data":[1,2,3]}}"#,
        )
        .unwrap();
        let from_b64: OwnedValue = serde_json::from_str(
            r#"{"value_type":"Unknown","value":{"kind":99,"data":"🦜:binary:AQID"}}"#,
        )
        .unwrap();
        let expected = OwnedValue::Future(OwnedFutureValue::Unknown {
            kind: 99,
            data: Arc::new(vec![1, 2, 3]),
        });
        assert_eq!(from_seq, expected);
        assert_eq!(from_b64, expected);

        assert!(serde_json::from_str::<OwnedValue>(
            r#"{"value_type":"Unknown","value":{"kind":99,"data":"hello"}}"#
        )
        .is_err());
    }
}
