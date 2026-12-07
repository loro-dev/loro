//! Structured state traversal. Container identity comes from CRDT edges, never value shape.
//! A sink constructs the target representation without a whole-document intermediate tree.
use super::{ContainerShallowValue, DocState};
use crate::{container::idx::ContainerIdx, ContainerType, LoroValue};
use loro_common::{ContainerID, LoroError, LoroResult};
#[derive(Debug)]
pub enum Event<'a> {
    Object(usize),
    Array(usize),
    End,
    Key(&'a str),
    String(&'a str),
    Number(f64),
    Bool(bool),
    Null,
    Binary(&'a [u8]),
}
pub trait Sink {
    fn emit(&mut self, e: Event<'_>) -> LoroResult<()>;
    fn container(&mut self, id: &ContainerID) -> LoroResult<()>;
    fn container_end(&mut self) -> LoroResult<()> {
        self.emit(Event::End)
    }
    fn value_start(&mut self) -> LoroResult<()>;
    fn value_end(&mut self) -> LoroResult<()>;
}
impl DocState {
    pub fn read_container_tree<S: Sink>(
        &mut self,
        s: &mut S,
        cid: Option<&ContainerID>,
        rich: bool,
        selected_roots: Option<&[String]>,
    ) -> LoroResult<()> {
        self.read_container_tree_dyn(s, cid, rich, selected_roots)
    }

    #[inline(never)]
    fn read_container_tree_dyn(
        &mut self,
        s: &mut dyn Sink,
        cid: Option<&ContainerID>,
        rich: bool,
        selected_roots: Option<&[String]>,
    ) -> LoroResult<()> {
        if let Some(id) = cid {
            let idx = self.arena.register_container(id);
            return self.read_container_node(s, idx, rich, None, None, 0);
        }
        let selected: Option<loro_common::FxHashSet<&str>> =
            selected_roots.map(|names| names.iter().map(String::as_str).collect());
        let visible = self.for_each_visible_root(
            Vec::with_capacity,
            |name, idx| {
                if let Some(names) = &selected {
                    if !names.contains(name) {
                        return Ok(false);
                    }
                }
                if matches!(idx.get_type(), ContainerType::Unknown(_)) {
                    return Err(err("Unsupported container type"));
                }
                Ok(true)
            },
            |_, visible, name, idx, _id, shallow| {
                let value = shallow.and_then(|v| match v {
                    ContainerShallowValue::Value(v) => Some(v),
                    _ => None,
                });
                visible.push((name, idx, value));
            },
        )?;
        s.emit(Event::Object(visible.len()))?;
        for (key, idx, value) in visible {
            s.emit(Event::Key(&key))?;
            self.read_container_node(s, idx, rich, None, value, 0)?;
        }
        s.emit(Event::End)
    }

    /// Read a list window and its coordinates under the same state lock.
    pub fn read_container_tree_slice<S: Sink>(
        &mut self,
        sink: &mut S,
        cid: &ContainerID,
        rich: bool,
        start: usize,
        end: usize,
    ) -> LoroResult<(usize, usize)> {
        self.read_container_tree_slice_dyn(sink, cid, rich, start, end)
    }

    #[inline(never)]
    fn read_container_tree_slice_dyn(
        &mut self,
        sink: &mut dyn Sink,
        cid: &ContainerID,
        rich: bool,
        start: usize,
        end: usize,
    ) -> LoroResult<(usize, usize)> {
        let idx = self.arena.register_container(cid);
        let kind = idx.get_type();
        if !matches!(kind, ContainerType::List | ContainerType::MovableList) {
            return Err(err("Expected list container"));
        }
        let value = self
            .store
            .try_get_value_ephemeral(idx)?
            .unwrap_or_else(|| kind.default_value());
        let total = value
            .as_list()
            .ok_or_else(|| err("Expected list value"))?
            .len();
        let start = start.min(total);
        self.read_container_node(sink, idx, rich, Some((start, end)), Some(value), 0)?;
        Ok((start, total))
    }

    #[inline(never)]
    fn read_container_node(
        &mut self,
        s: &mut dyn Sink,
        idx: ContainerIdx,
        rich: bool,
        range: Option<(usize, usize)>,
        value: Option<LoroValue>,
        depth: usize,
    ) -> LoroResult<()> {
        check_depth(depth)?;
        let id = self
            .arena
            .idx_to_id(idx)
            .ok_or_else(|| err("Missing container ID"))?;
        let kind = idx.get_type();
        if matches!(kind, ContainerType::Unknown(_)) {
            return Err(err("Unsupported container type"));
        }
        let v = if rich && kind == ContainerType::Text {
            self.store
                .get_or_create_mut(idx)
                .as_richtext_state_mut()
                .ok_or_else(|| err("Missing text state"))?
                .inner_mut()
                .get_richtext_value()
        } else {
            match value {
                Some(value) => value,
                None => self
                    .store
                    .try_get_value_ephemeral(idx)?
                    .unwrap_or_else(|| kind.default_value()),
            }
        };
        s.container(&id)?;

        match (&v, kind) {
            (LoroValue::Map(m), ContainerType::Map) => {
                s.emit(Event::Object(m.len()))?;
                for (k, v) in m.iter() {
                    s.emit(Event::Key(k))?;
                    let merge = loro_common::parse_mergeable_marker(&id, k, v)
                        .map(|t| ContainerID::new_mergeable(&id, k, t));
                    if let Some(c) = merge {
                        let i = self.arena.register_container(&c);
                        self.read_container_node(s, i, rich, None, None, depth + 1)?;
                    } else {
                        self.read_container_edge(s, v, rich, depth + 1)?;
                    }
                }
                s.emit(Event::End)?;
            }
            (LoroValue::List(l), ContainerType::List | ContainerType::MovableList) => {
                let (start, end) = range.unwrap_or((0, l.len()));
                let start = start.min(l.len());
                let end = end.min(l.len()).max(start);
                s.emit(Event::Array(end - start))?;
                for v in &l[start..end] {
                    self.read_container_edge(s, v, rich, depth + 1)?;
                }
                s.emit(Event::End)?;
            }
            (_, ContainerType::Tree) => self.read_tree_nodes(s, &v, rich, depth + 1)?,
            _ => raw(s, &v, depth + 1)?,
        };
        s.container_end()
    }

    #[inline(never)]
    fn read_container_edge(
        &mut self,
        s: &mut dyn Sink,
        v: &LoroValue,
        rich: bool,
        depth: usize,
    ) -> LoroResult<()> {
        if let LoroValue::Container(cid) = v {
            let idx = self.arena.register_container(cid);
            return self.read_container_node(s, idx, rich, None, None, depth);
        }
        s.value_start()?;
        raw(s, v, depth + 1)?;
        s.value_end()
    }

    #[inline(never)]
    fn read_tree_nodes(
        &mut self,
        s: &mut dyn Sink,
        v: &LoroValue,
        rich: bool,
        depth: usize,
    ) -> LoroResult<()> {
        check_depth(depth)?;
        match v {
            LoroValue::List(l) => {
                s.emit(Event::Array(l.len()))?;
                for node in l.iter() {
                    let m = node.as_map().ok_or_else(|| err("Invalid tree node"))?;
                    s.emit(Event::Object(m.len()))?;
                    for (k, v) in m.iter() {
                        s.emit(Event::Key(k))?;
                        if k == "meta" {
                            self.read_container_edge(s, v, rich, depth + 1)?;
                        } else if k == "children" {
                            self.read_tree_nodes(s, v, rich, depth + 1)?;
                        } else {
                            raw(s, v, depth + 1)?;
                        }
                    }
                    s.emit(Event::End)?;
                }
                s.emit(Event::End)
            }
            _ => Err(err("Invalid tree value")),
        }
    }
}
pub fn err(s: &str) -> LoroError {
    LoroError::JsError(s.to_string().into_boxed_str())
}
#[inline(never)]
fn raw(s: &mut dyn Sink, v: &LoroValue, depth: usize) -> LoroResult<()> {
    check_depth(depth)?;
    match v {
        LoroValue::Null => s.emit(Event::Null),
        LoroValue::Bool(b) => s.emit(Event::Bool(*b)),
        // Match the existing JavaScript value conversion, including i64 -> number.
        LoroValue::I64(n) => s.emit(Event::Number(*n as f64)),
        LoroValue::Double(n) => s.emit(Event::Number(*n)),
        LoroValue::Binary(v) => s.emit(Event::Binary(v)),
        LoroValue::Container(id) => s.emit(Event::String(&id.to_string())),
        LoroValue::String(v) => s.emit(Event::String(v)),
        LoroValue::List(l) => {
            s.emit(Event::Array(l.len()))?;
            for v in l.iter() {
                raw(s, v, depth + 1)?;
            }
            s.emit(Event::End)
        }
        LoroValue::Map(m) => {
            s.emit(Event::Object(m.len()))?;
            for (k, v) in m.iter() {
                s.emit(Event::Key(k))?;
                raw(s, v, depth + 1)?;
            }
            s.emit(Event::End)
        }
    }
}

fn check_depth(depth: usize) -> LoroResult<()> {
    if depth > 256 {
        Err(err("toContainerTree nesting exceeds 256 levels"))
    } else {
        Ok(())
    }
}
