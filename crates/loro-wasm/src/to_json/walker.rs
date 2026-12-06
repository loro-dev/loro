use std::borrow::Cow;
use std::collections::hash_map;
use std::sync::Arc;

use loro_internal::{
    container::idx::ContainerIdx,
    loro_common::{
        self, ContainerID, ContainerType, InternalString, LoroError, LoroListValue, LoroMapValue,
        LoroValue,
    },
    ColdMapEntryOffsets, ColdPostcard, ContainerShallowValue, DocState, FxHashMap,
    PostcardValueHeader,
};

use super::{map_entry_child_cid, map_has_child, ScalarRef};

pub(super) trait JsonSink {
    type Err: From<LoroError>;

    fn start(&mut self, is_map: bool, len: usize) -> Result<(), Self::Err>;
    fn end(&mut self, is_map: bool) -> Result<(), Self::Err>;
    fn key(&mut self, key: &str) -> Result<(), Self::Err>;
    fn scalar(&mut self, value: ScalarRef<'_>) -> Result<(), Self::Err>;

    #[inline]
    fn refresh_cap(&mut self) -> Result<(), Self::Err> {
        Ok(())
    }
    #[inline]
    fn check_frames(&self, _frames_bytes: usize) -> Result<(), Self::Err> {
        Ok(())
    }
    #[inline]
    fn check_worklist(&self, _stack_cap_bytes: usize) -> Result<(), Self::Err> {
        Ok(())
    }
    #[inline]
    fn check_cloned_map<'k>(
        &self,
        _map_cap: usize,
        _double_cap: bool,
        _keys: impl ExactSizeIterator<Item = &'k str>,
        _stack_cap_bytes: usize,
    ) -> Result<(), Self::Err> {
        Ok(())
    }
    #[inline]
    fn try_stream_decoded_list(
        &mut self,
        _state: &mut DocState,
        _idx: ContainerIdx,
    ) -> Result<bool, Self::Err> {
        Ok(false)
    }
}

pub(super) enum ContainerData<'a> {
    Missing,
    Emitted,
    ReorderedCold {
        id: &'a ContainerID,
        cold: &'a ColdPostcard,
        entries: &'a [ColdMapEntryOffsets],
    },
    Owned {
        id: ContainerID,
        shallow: ContainerShallowValue,
        deep_value_key_order: bool,
    },
    Borrowed {
        id: &'a ContainerID,
        shallow: &'a ContainerShallowValue,
    },
}

pub(super) trait ContainerSource<'a> {
    type ContainerRef;

    fn make_child_ref(&self, id: ContainerID) -> Self::ContainerRef;
    fn fetch<S: JsonSink>(
        &mut self,
        cref: Self::ContainerRef,
        sink: &mut S,
    ) -> Result<ContainerData<'a>, S::Err>;
}

struct PlainSource;

impl<'a> ContainerSource<'a> for PlainSource {
    type ContainerRef = std::convert::Infallible;

    fn make_child_ref(&self, _id: ContainerID) -> Self::ContainerRef {
        unreachable!("PlainSource never resolves containers")
    }
    fn fetch<S: JsonSink>(
        &mut self,
        cref: Self::ContainerRef,
        _sink: &mut S,
    ) -> Result<ContainerData<'a>, S::Err> {
        match cref {}
    }
}

enum MapKey<'a> {
    Borrowed(&'a str),
    Shared(InternalString),
    Owned(String),
}

impl MapKey<'_> {
    #[inline]
    fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(s) => s,
            Self::Shared(s) => s.as_str(),
            Self::Owned(s) => s.as_str(),
        }
    }
}

enum MapCursor<'a> {
    BorrowedShared(hash_map::Iter<'a, InternalString, LoroValue>),
    BorrowedOwned(hash_map::Iter<'a, String, LoroValue>),
    OwnedShared(hash_map::IntoIter<InternalString, LoroValue>),
    OwnedStringMap(hash_map::IntoIter<String, LoroValue>),
}

impl<'a> MapCursor<'a> {
    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::BorrowedShared(it) => it.len() == 0,
            Self::BorrowedOwned(it) => it.len() == 0,
            Self::OwnedShared(it) => it.len() == 0,
            Self::OwnedStringMap(it) => it.len() == 0,
        }
    }

    #[inline]
    fn next_entry(&mut self) -> Option<(MapKey<'a>, Cow<'a, LoroValue>)> {
        match self {
            Self::BorrowedShared(it) => it
                .next()
                .map(|(k, v)| (MapKey::Borrowed(k.as_str()), Cow::Borrowed(v))),
            Self::BorrowedOwned(it) => it
                .next()
                .map(|(k, v)| (MapKey::Borrowed(k.as_str()), Cow::Borrowed(v))),
            Self::OwnedShared(it) => it.next().map(|(k, v)| (MapKey::Shared(k), Cow::Owned(v))),
            Self::OwnedStringMap(it) => it.next().map(|(k, v)| (MapKey::Owned(k), Cow::Owned(v))),
        }
    }
}

enum ListCursor<'a> {
    Borrowed(&'a [LoroValue], usize),
    OwnedVec(std::vec::IntoIter<LoroValue>),
    SharedArc(Arc<Vec<LoroValue>>, usize),
}

impl<'a> ListCursor<'a> {
    #[inline]
    fn from_owned(list: LoroListValue) -> Self {
        match Arc::try_unwrap(list.into_arc()) {
            Ok(vec) => Self::OwnedVec(vec.into_iter()),
            Err(arc) => Self::SharedArc(arc, 0),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Borrowed(s, i) => s.len() - *i,
            Self::OwnedVec(it) => it.len(),
            Self::SharedArc(a, i) => a.len() - *i,
        }
    }

    #[inline]
    fn next_item(&mut self) -> Option<Cow<'a, LoroValue>> {
        match self {
            Self::Borrowed(s, i) => {
                let item = s.get(*i)?;
                *i += 1;
                Some(Cow::Borrowed(item))
            }
            Self::OwnedVec(it) => it.next().map(Cow::Owned),
            Self::SharedArc(a, i) => {
                let item = a.get(*i)?.clone();
                *i += 1;
                Some(Cow::Owned(item))
            }
        }
    }
}

enum MapMode<'a> {
    Plain,
    Container(Cow<'a, ContainerID>),
    TreeNode,
}

#[derive(Clone, Copy)]
enum ListMode {
    Plain,
    Container,
    TreeNodes,
}

struct ColdFrame {
    left: usize,
    is_map: bool,
}

enum ColdRoot<'a> {
    Sequential {
        offset: usize,
        left: usize,
        is_map: bool,
    },
    Reordered {
        entries: Cow<'a, [ColdMapEntryOffsets]>,
        index: usize,
    },
}

enum WalkTask<'a, C> {
    End(bool),
    DocRoots(Vec<(InternalString, C)>),
    Container(C),
    ColdPostcard {
        id: Cow<'a, ContainerID>,
        cold: Cow<'a, ColdPostcard>,
        root: ColdRoot<'a>,
        nested_offset: usize,
        nested_frames: Vec<ColdFrame>,
    },
    Map {
        mode: MapMode<'a>,
        cursor: MapCursor<'a>,
    },
    List {
        mode: ListMode,
        cursor: ListCursor<'a>,
    },
}

#[inline]
fn stack_cap_bytes<T>(stack: &Vec<T>) -> usize {
    stack.capacity().saturating_mul(std::mem::size_of::<T>())
}

#[inline]
fn open_map<'a, C, S: JsonSink>(
    mode: MapMode<'a>,
    len: usize,
    cursor: MapCursor<'a>,
    sink: &mut S,
    stack: &mut Vec<WalkTask<'a, C>>,
) -> Result<(), S::Err> {
    sink.start(true, len)?;
    if len == 0 {
        return sink.end(true);
    }
    stack.push(WalkTask::Map { mode, cursor });
    Ok(())
}

#[inline]
fn open_owned_map<'a, C, S: JsonSink>(
    map: LoroMapValue,
    rehash: bool,
    mode: MapMode<'a>,
    sink: &mut S,
    stack: &mut Vec<WalkTask<'a, C>>,
) -> Result<(), S::Err> {
    let len = map.len();
    if len == 0 {
        return open_map(
            mode,
            0,
            MapCursor::OwnedStringMap(FxHashMap::default().into_iter()),
            sink,
            stack,
        );
    }
    sink.check_cloned_map(
        map.capacity(),
        rehash,
        map.keys().map(|k| k.as_str()),
        stack_cap_bytes(stack),
    )?;
    let mut owned = map.unwrap();
    if rehash {
        owned.reserve(1);
    }
    open_map(
        mode,
        len,
        MapCursor::OwnedStringMap(owned.into_iter()),
        sink,
        stack,
    )
}

#[inline]
fn open_list<'a, C, S: JsonSink>(
    cursor: ListCursor<'a>,
    mode: ListMode,
    sink: &mut S,
    stack: &mut Vec<WalkTask<'a, C>>,
) -> Result<(), S::Err> {
    let len = cursor.len();
    sink.start(false, len)?;
    if len == 0 {
        return sink.end(false);
    }
    stack.push(WalkTask::List { mode, cursor });
    Ok(())
}

#[inline]
fn open_cold<'a, C, S: JsonSink>(
    id: Cow<'a, ContainerID>,
    cold: Cow<'a, ColdPostcard>,
    reordered: Option<&'a [ColdMapEntryOffsets]>,
    rehash_if_map: bool,
    sink: &mut S,
    stack: &mut Vec<WalkTask<'a, C>>,
) -> Result<(), S::Err> {
    let is_map = reordered.is_some() || cold.is_map();
    let len = reordered.map_or_else(|| cold.len(), |e| e.len());
    sink.start(is_map, len)?;
    if len == 0 {
        return sink.end(is_map);
    }
    let root = if let Some(entries) = reordered {
        ColdRoot::Reordered {
            entries: Cow::Borrowed(entries),
            index: 0,
        }
    } else if rehash_if_map && is_map {
        let est_rehash_bytes = len.saturating_mul(
            std::mem::size_of::<(&str, usize, usize, usize)>()
                + 3 * (std::mem::size_of::<(&str, ColdMapEntryOffsets)>() + 2)
                + std::mem::size_of::<ColdMapEntryOffsets>(),
        );
        sink.check_worklist(stack_cap_bytes(stack).saturating_add(est_rehash_bytes))?;
        match cold.rehash_map_for_deep_value(&id)? {
            Some(entries) => ColdRoot::Reordered {
                entries: Cow::Owned(entries),
                index: 0,
            },
            None => ColdRoot::Sequential {
                offset: cold.entries_offset(),
                left: len,
                is_map,
            },
        }
    } else {
        ColdRoot::Sequential {
            offset: cold.entries_offset(),
            left: len,
            is_map,
        }
    };
    stack.push(WalkTask::ColdPostcard {
        id,
        cold,
        root,
        nested_offset: 0,
        nested_frames: Vec::new(),
    });
    Ok(())
}

#[inline]
fn list_mode_for_container(kind: ContainerType) -> ListMode {
    match kind {
        ContainerType::List | ContainerType::MovableList => ListMode::Container,
        ContainerType::Tree => ListMode::TreeNodes,
        _ => ListMode::Plain,
    }
}

#[inline]
fn open_value<'a, C, S: JsonSink>(
    value: Cow<'a, LoroValue>,
    list_mode: ListMode,
    map_mode: MapMode<'a>,
    sink: &mut S,
    stack: &mut Vec<WalkTask<'a, C>>,
) -> Result<(), S::Err> {
    if let Some(scalar) = ScalarRef::from_loro_value(value.as_ref()) {
        return sink.scalar(scalar);
    }
    match value {
        Cow::Owned(LoroValue::List(list)) => {
            open_list(ListCursor::from_owned(list), list_mode, sink, stack)
        }
        Cow::Borrowed(LoroValue::List(list)) => open_list(
            ListCursor::Borrowed(list.as_slice(), 0),
            list_mode,
            sink,
            stack,
        ),
        Cow::Owned(LoroValue::Map(map)) => open_owned_map(map, false, map_mode, sink, stack),
        Cow::Borrowed(LoroValue::Map(map)) => open_map(
            map_mode,
            map.len(),
            MapCursor::BorrowedOwned(map.iter()),
            sink,
            stack,
        ),
        _ => unreachable!("scalars already handled above"),
    }
}

fn open_container_data<'a, C, S: JsonSink>(
    data: ContainerData<'a>,
    sink: &mut S,
    stack: &mut Vec<WalkTask<'a, C>>,
) -> Result<(), S::Err> {
    match data {
        ContainerData::Missing => sink.scalar(ScalarRef::Null),
        ContainerData::Emitted => Ok(()),
        ContainerData::ReorderedCold { id, cold, entries } => open_cold(
            Cow::Borrowed(id),
            Cow::Borrowed(cold),
            Some(entries),
            false,
            sink,
            stack,
        ),
        ContainerData::Owned {
            id,
            shallow,
            deep_value_key_order,
        } => match (shallow, id.container_type()) {
            (
                ContainerShallowValue::ColdPostcard(cold),
                ContainerType::Map | ContainerType::List | ContainerType::MovableList,
            ) => {
                sink.refresh_cap()?;
                open_cold(
                    Cow::Owned(id),
                    Cow::Owned(cold),
                    None,
                    deep_value_key_order,
                    sink,
                    stack,
                )
            }
            (ContainerShallowValue::SharedMap(mut map), ContainerType::Map) => {
                let len = map.len();
                if len > 0
                    && deep_value_key_order
                    && len == map.capacity()
                    && map_has_child(&id, map.iter())
                {
                    let realloc = map
                        .capacity()
                        .saturating_mul(3)
                        .saturating_mul(std::mem::size_of::<(InternalString, LoroValue)>() + 2);
                    sink.check_worklist(stack_cap_bytes(stack).saturating_add(realloc))?;
                    map.reserve(1);
                }
                open_map(
                    MapMode::Container(Cow::Owned(id)),
                    len,
                    MapCursor::OwnedShared((*map).into_iter()),
                    sink,
                    stack,
                )
            }
            (ContainerShallowValue::Value(LoroValue::Map(map)), ContainerType::Map) => {
                let rehash = deep_value_key_order
                    && map.len() == map.capacity()
                    && map_has_child(&id, map.iter());
                open_owned_map(map, rehash, MapMode::Container(Cow::Owned(id)), sink, stack)
            }
            (ContainerShallowValue::Value(v), kind) => open_value(
                Cow::Owned(v),
                list_mode_for_container(kind),
                MapMode::Plain,
                sink,
                stack,
            ),
            _ => unreachable!("SharedMap/ColdPostcard only produced for matching container types"),
        },
        ContainerData::Borrowed { id, shallow } => match (shallow, id.container_type()) {
            (
                ContainerShallowValue::ColdPostcard(cold),
                ContainerType::Map | ContainerType::List | ContainerType::MovableList,
            ) => open_cold(
                Cow::Borrowed(id),
                Cow::Borrowed(cold),
                None,
                false,
                sink,
                stack,
            ),
            (ContainerShallowValue::SharedMap(map), ContainerType::Map) => open_map(
                MapMode::Container(Cow::Borrowed(id)),
                map.len(),
                MapCursor::BorrowedShared(map.iter()),
                sink,
                stack,
            ),
            (ContainerShallowValue::Value(LoroValue::Map(map)), ContainerType::Map) => open_map(
                MapMode::Container(Cow::Borrowed(id)),
                map.len(),
                MapCursor::BorrowedOwned(map.iter()),
                sink,
                stack,
            ),
            (ContainerShallowValue::Value(v), kind) => open_value(
                Cow::Borrowed(v),
                list_mode_for_container(kind),
                MapMode::Plain,
                sink,
                stack,
            ),
            _ => unreachable!("SharedMap/ColdPostcard only produced for matching container types"),
        },
    }
}

#[inline]
fn emit_cold_plain_header<S: JsonSink>(
    header: PostcardValueHeader<'_>,
    sink: &mut S,
    nested_frames: &mut Vec<ColdFrame>,
) -> Result<bool, S::Err> {
    let (n, is_map) = match header {
        PostcardValueHeader::Null => return sink.scalar(ScalarRef::Null).map(|()| false),
        PostcardValueHeader::Bool(b) => return sink.scalar(ScalarRef::Bool(b)).map(|()| false),
        PostcardValueHeader::I64(i) => return sink.scalar(ScalarRef::I64(i)).map(|()| false),
        PostcardValueHeader::Double(f) => return sink.scalar(ScalarRef::F64(f)).map(|()| false),
        PostcardValueHeader::String(s) => return sink.scalar(ScalarRef::Str(s)).map(|()| false),
        PostcardValueHeader::Binary(b) => return sink.scalar(ScalarRef::Binary(b)).map(|()| false),
        PostcardValueHeader::Container(ref cid) => {
            return sink.scalar(ScalarRef::Container(cid)).map(|()| false);
        }
        PostcardValueHeader::List(n) => (n, false),
        PostcardValueHeader::Map(n) => (n, true),
    };
    sink.start(is_map, n)?;
    if n == 0 {
        sink.end(is_map)?;
        return Ok(false);
    }
    sink.check_frames(
        nested_frames
            .len()
            .saturating_mul(std::mem::size_of::<ColdFrame>()),
    )?;
    nested_frames.push(ColdFrame { left: n, is_map });
    Ok(true)
}

#[inline]
fn pause_with_parent<T>(stack: &mut Vec<T>, before: usize, parent: T) -> bool {
    if stack.len() > before {
        debug_assert_eq!(stack.len(), before + 1);
        if let Some(child) = stack.pop() {
            stack.push(parent);
            stack.push(child);
        }
        true
    } else {
        false
    }
}

fn walk<'a, Src: ContainerSource<'a>, S: JsonSink>(
    source: &mut Src,
    sink: &mut S,
    stack: &mut Vec<WalkTask<'a, Src::ContainerRef>>,
) -> Result<(), S::Err> {
    while let Some(task) = stack.pop() {
        sink.check_worklist(stack_cap_bytes(stack))?;
        match task {
            WalkTask::End(is_map) => sink.end(is_map)?,
            WalkTask::DocRoots(mut roots) => {
                if let Some((name, cref)) = roots.pop() {
                    sink.key(name.as_str())?;
                    stack.push(if roots.is_empty() {
                        WalkTask::End(true)
                    } else {
                        WalkTask::DocRoots(roots)
                    });
                    stack.push(WalkTask::Container(cref));
                } else {
                    sink.end(true)?;
                }
            }
            WalkTask::Container(cref) => {
                let data = source.fetch(cref, sink)?;
                open_container_data(data, sink, stack)?;
            }
            WalkTask::ColdPostcard {
                id,
                cold,
                mut root,
                mut nested_offset,
                mut nested_frames,
            } => {
                let mut paused_child: Option<Src::ContainerRef> = None;
                let is_root_map = matches!(
                    root,
                    ColdRoot::Reordered { .. } | ColdRoot::Sequential { is_map: true, .. }
                );
                loop {
                    if !nested_frames.is_empty() {
                        let mut cursor = cold.cursor_at(nested_offset);
                        while let Some(top) = nested_frames.last_mut() {
                            if top.left == 0 {
                                let was_map = top.is_map;
                                nested_frames.pop();
                                sink.end(was_map)?;
                                continue;
                            }
                            top.left -= 1;
                            if top.is_map {
                                sink.key(cursor.read_str()?)?;
                            }
                            let header = cursor.read_value_header()?;
                            emit_cold_plain_header(header, sink, &mut nested_frames)?;
                        }
                        nested_offset = cold.offset_of(&cursor);
                        if let ColdRoot::Sequential { offset, .. } = &mut root {
                            *offset = nested_offset;
                        }
                    }

                    let (map_key, mut cursor) = match &mut root {
                        ColdRoot::Sequential {
                            offset,
                            left,
                            is_map,
                        } => {
                            if *left == 0 {
                                sink.end(*is_map)?;
                                break;
                            }
                            *left -= 1;
                            let mut cursor = cold.cursor_at(*offset);
                            let key = if *is_map {
                                let k = cursor.read_str()?;
                                sink.key(k)?;
                                Some(k)
                            } else {
                                None
                            };
                            (key, cursor)
                        }
                        ColdRoot::Reordered { entries, index } => {
                            if *index >= entries.len() {
                                sink.end(true)?;
                                break;
                            }
                            let (ks, ke, vo) = entries[*index];
                            *index += 1;
                            let k = cold.str_at(ks, ke)?;
                            sink.key(k)?;
                            (Some(k), cold.cursor_at(vo))
                        }
                    };

                    let header = cursor.read_value_header()?;
                    let after_header = cold.offset_of(&cursor);
                    if let ColdRoot::Sequential { offset, .. } = &mut root {
                        *offset = after_header;
                    }
                    match header {
                        PostcardValueHeader::Binary(bin) => {
                            if let Some((k, child_kind)) = map_key.and_then(|k| {
                                loro_common::parse_mergeable_marker_bytes(&id, k, bin)
                                    .map(|kind| (k, kind))
                            }) {
                                let cid = ContainerID::new_mergeable(&id, k, child_kind);
                                paused_child = Some(source.make_child_ref(cid));
                                break;
                            }
                            sink.scalar(ScalarRef::Binary(bin))?;
                        }
                        PostcardValueHeader::Container(cid) => {
                            paused_child = Some(source.make_child_ref(cid));
                            break;
                        }
                        other => {
                            if emit_cold_plain_header(other, sink, &mut nested_frames)? {
                                nested_offset = after_header;
                            }
                        }
                    }
                }
                if let Some(child_ref) = paused_child {
                    let has_remaining = match &root {
                        ColdRoot::Sequential { left, .. } => *left > 0,
                        ColdRoot::Reordered { entries, index } => *index < entries.len(),
                    };
                    stack.push(if has_remaining {
                        WalkTask::ColdPostcard {
                            id,
                            cold,
                            root,
                            nested_offset,
                            nested_frames,
                        }
                    } else {
                        WalkTask::End(is_root_map)
                    });
                    stack.push(WalkTask::Container(child_ref));
                }
            }
            WalkTask::Map { mode, mut cursor } => {
                let mut paused = false;
                while let Some((k, v)) = cursor.next_entry() {
                    let key = k.as_str();
                    sink.key(key)?;
                    let before = stack.len();
                    match &mode {
                        MapMode::Container(parent_id) => {
                            if let Some(cid) = map_entry_child_cid(parent_id, key, v.as_ref()) {
                                stack.push(WalkTask::Container(source.make_child_ref(cid)));
                            } else {
                                open_value(v, ListMode::Plain, MapMode::Plain, sink, stack)?;
                            }
                        }
                        MapMode::TreeNode if key == "meta" => {
                            if let LoroValue::Container(cid) = v.as_ref() {
                                stack.push(WalkTask::Container(source.make_child_ref(cid.clone())));
                            } else {
                                open_value(v, ListMode::Plain, MapMode::Plain, sink, stack)?;
                            }
                        }
                        MapMode::TreeNode if key == "children" => {
                            open_value(v, ListMode::TreeNodes, MapMode::Plain, sink, stack)?;
                        }
                        MapMode::Plain | MapMode::TreeNode => {
                            open_value(v, ListMode::Plain, MapMode::Plain, sink, stack)?;
                        }
                    }
                    if stack.len() > before {
                        paused = pause_with_parent(
                            stack,
                            before,
                            if cursor.is_empty() {
                                WalkTask::End(true)
                            } else {
                                WalkTask::Map { mode, cursor }
                            },
                        );
                        break;
                    }
                }
                if !paused {
                    sink.end(true)?;
                }
            }
            WalkTask::List { mode, mut cursor } => {
                let mut paused = false;
                while let Some(v) = cursor.next_item() {
                    let before = stack.len();
                    match mode {
                        ListMode::Container => {
                            if let LoroValue::Container(cid) = v.as_ref() {
                                stack.push(WalkTask::Container(source.make_child_ref(cid.clone())));
                            } else {
                                open_value(v, ListMode::Plain, MapMode::Plain, sink, stack)?;
                            }
                        }
                        ListMode::TreeNodes => {
                            open_value(v, ListMode::Plain, MapMode::TreeNode, sink, stack)?;
                        }
                        ListMode::Plain => {
                            open_value(v, ListMode::Plain, MapMode::Plain, sink, stack)?;
                        }
                    }
                    if stack.len() > before {
                        paused = pause_with_parent(
                            stack,
                            before,
                            if cursor.len() == 0 {
                                WalkTask::End(false)
                            } else {
                                WalkTask::List { mode, cursor }
                            },
                        );
                        break;
                    }
                }
                if !paused {
                    sink.end(false)?;
                }
            }
        }
    }
    Ok(())
}

pub(super) fn walk_doc_roots<'a, Src: ContainerSource<'a>, S: JsonSink>(
    source: &mut Src,
    sink: &mut S,
    mut roots: Vec<(InternalString, Src::ContainerRef)>,
) -> Result<(), S::Err> {
    sink.start(true, roots.len())?;
    if roots.is_empty() {
        return sink.end(true);
    }
    roots.reverse();
    let mut stack = Vec::with_capacity(16);
    stack.push(WalkTask::DocRoots(roots));
    walk(source, sink, &mut stack)
}

pub(super) fn walk_container<'a, Src: ContainerSource<'a>, S: JsonSink>(
    source: &mut Src,
    sink: &mut S,
    root: Src::ContainerRef,
) -> Result<(), S::Err> {
    let mut stack = Vec::with_capacity(16);
    stack.push(WalkTask::Container(root));
    walk(source, sink, &mut stack)
}

pub(super) fn walk_plain<'a, S: JsonSink>(
    value: &'a LoroValue,
    sink: &mut S,
) -> Result<(), S::Err> {
    let mut stack: Vec<WalkTask<'a, std::convert::Infallible>> = Vec::with_capacity(16);
    open_value(
        Cow::Borrowed(value),
        ListMode::Plain,
        MapMode::Plain,
        sink,
        &mut stack,
    )?;
    walk(&mut PlainSource, sink, &mut stack)
}
