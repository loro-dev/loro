//! Mergeable-container edge resolution on `DocState`.
//!
//! Mergeable child containers (created via `MapHandler::ensure_mergeable_*`) use deterministic
//! `ContainerID::Root` ids in a reserved namespace. The cid encodes `(parent, key, kind)`, while
//! the parent map's compact binary child ref is the single source of truth for whether that child
//! is currently active.
//!
//! The ref is intentionally stored as a specially constructed binary marker value. This keeps
//! user-editable strings from being reinterpreted as internal container topology, and lets the
//! resolver fail closed unless the ref's digest matches the exact `(parent, key, kind)` being
//! resolved.

use loro_common::{
    ContainerID, ContainerType, InternalString, LoroMapValue, LoroValue, MERGEABLE_NAMESPACE_PREFIX,
};

use crate::{container::idx::ContainerIdx, event::Index};

use super::{ContainerState, DocState};

/// The length of a [`loro_common::mergeable_marker`]: magic, kind and a 3-byte digest.
const MARKER_LEN: usize = 8;

/// What a container ID with the mergeable prefix says about the container's edge to its
/// parent, worked out once per container.
///
/// Every local op checks that its container is not deleted ([`DocState::is_deleted`]), which
/// asks every ancestor whether it still holds the child. For a mergeable child that used to
/// parse the ID (validate the name, decode the key, intern the parent's name) and compute the
/// marker digest over the parent's ID, at every level of every op.
///
/// An entry depends only on the container's ID, and an index always stands for the same ID
/// (indices are never reused, see `context/failed-import-arena-indices.md`), so entries never
/// go stale. They are dropped with the other auxiliary caches.
#[derive(Debug, Clone)]
pub(super) enum MergeableEdge {
    /// The name has the mergeable prefix but is not a mergeable ID: an ordinary root.
    NotMergeable,
    Mergeable {
        /// The map the ID encodes as its parent.
        parent: ContainerIdx,
        key: InternalString,
        /// The value that activates the child at `key` in `parent`, or `None` if no value can
        /// (the ID's kind is unknown).
        marker: Option<[u8; MARKER_LEN]>,
    },
}

impl MergeableEdge {
    /// Estimated heap bytes of a [`DocState::mergeable_edges`] table with `n` slots: a
    /// `(ContainerIdx, MergeableEdge)` and a control byte each.
    pub(super) fn estimated_bytes(n: usize) -> usize {
        n.saturating_mul(std::mem::size_of::<(ContainerIdx, Self)>() + 1)
    }
}

impl DocState {
    /// Resolve a child edge using the document-level logical edge model.
    ///
    /// Ordinary child containers use the materialized child index stored in their parent state.
    /// Mergeable children are resolved lazily from their deterministic cid plus the parent map's
    /// current binary child ref, so snapshot/update import does not need any eager mergeable-edge
    /// rebuild.
    ///
    /// `child_idx` is the index of `child_id`.
    pub(super) fn get_logical_child_index(
        &mut self,
        parent_idx: ContainerIdx,
        child_idx: ContainerIdx,
        child_id: &ContainerID,
    ) -> Option<Index> {
        if let Some(found) = self.resolve_cached_mergeable_edge(parent_idx, child_idx, child_id) {
            #[cfg(debug_assertions)]
            {
                let slow = child_id
                    .parse_mergeable()
                    .and_then(|(parent_id, key, kind)| {
                        self.resolve_mergeable_child_index(parent_idx, &parent_id, &key, kind)
                    });
                assert_eq!(found, slow, "mergeable edge cache of {child_id}");
            }
            return found;
        }
        if let Some((parent_id, key, kind)) = child_id.parse_mergeable() {
            return self.resolve_mergeable_child_index(parent_idx, &parent_id, &key, kind);
        }

        self.store
            .get_container_mut(parent_idx)
            .and_then(|parent_state| parent_state.get_child_index(child_id))
    }

    pub(crate) fn contains_logical_child(
        &mut self,
        parent_idx: ContainerIdx,
        child_idx: ContainerIdx,
        child_id: &ContainerID,
    ) -> bool {
        self.get_logical_child_index(parent_idx, child_idx, child_id)
            .is_some()
    }

    /// `child_id.is_mergeable()`, from [`Self::mergeable_edges`]. `child_idx` is the index of
    /// `child_id`.
    pub(super) fn is_mergeable_container(
        &mut self,
        child_idx: ContainerIdx,
        child_id: &ContainerID,
    ) -> bool {
        let ans = match self.mergeable_edge(child_idx, child_id) {
            Some(edge) => matches!(edge, MergeableEdge::Mergeable { .. }),
            None => child_id.is_mergeable(),
        };
        debug_assert_eq!(ans, child_id.is_mergeable(), "{child_id}");
        ans
    }

    /// The cached edge of a container whose name has the mergeable prefix, worked out on first
    /// use. `None` for other IDs (never mergeable), and when the edge cannot be cached: the
    /// parent the ID encodes is not registered (registering a mergeable container registers
    /// its parent) or the marker does not have the expected layout.
    fn mergeable_edge(
        &mut self,
        child_idx: ContainerIdx,
        child_id: &ContainerID,
    ) -> Option<&MergeableEdge> {
        let ContainerID::Root { name, .. } = child_id else {
            return None;
        };
        if !name.starts_with(MERGEABLE_NAMESPACE_PREFIX) {
            return None;
        }
        if !self.mergeable_edges.contains_key(&child_idx) {
            let edge = match child_id.parse_mergeable() {
                None => MergeableEdge::NotMergeable,
                Some((parent_id, key, kind)) => {
                    let parent = self.arena.id_to_idx(&parent_id)?;
                    let marker = if matches!(kind, ContainerType::Unknown(_)) {
                        None
                    } else {
                        let LoroValue::Binary(marker) =
                            loro_common::mergeable_marker(&parent_id, &key, kind)
                        else {
                            return None;
                        };
                        Some(marker.as_slice().try_into().ok()?)
                    };
                    MergeableEdge::Mergeable {
                        parent,
                        key: key.into(),
                        marker,
                    }
                }
            };
            self.mergeable_edges.insert(child_idx, edge);
        }
        self.mergeable_edges.get(&child_idx)
    }

    /// [`Self::get_logical_child_index`] for a mergeable child, from its cached edge: `None` if
    /// there is no cached edge to answer from.
    fn resolve_cached_mergeable_edge(
        &mut self,
        parent_idx: ContainerIdx,
        child_idx: ContainerIdx,
        child_id: &ContainerID,
    ) -> Option<Option<Index>> {
        let MergeableEdge::Mergeable {
            parent,
            key,
            marker,
        } = self.mergeable_edge(child_idx, child_id)?
        else {
            return None;
        };
        // The same answers as `resolve_mergeable_child_index`: the parent must be the map the
        // ID encodes (one index per ID), and hold a marker for exactly this parent, key and
        // kind. `parse_mergeable_marker` also requires that the parent can be a mergeable
        // parent, which holds for the parent of every mergeable ID: the child's name is the
        // parent's plus one key, and the name budget counts the parent's name in.
        if *parent != parent_idx || parent_idx.get_type() != ContainerType::Map {
            return Some(None);
        }
        let Some(marker) = *marker else {
            return Some(None);
        };
        let key = key.clone();
        let active = matches!(
            self.store.map_get(parent_idx, &key),
            Some(LoroValue::Binary(value)) if value.as_slice() == marker
        );
        Some(active.then_some(Index::Key(key)))
    }

    fn resolve_mergeable_child_index(
        &mut self,
        parent_idx: ContainerIdx,
        encoded_parent_id: &ContainerID,
        key: &str,
        kind: ContainerType,
    ) -> Option<Index> {
        if parent_idx.get_type() != ContainerType::Map {
            return None;
        }

        let actual_parent_id = self.arena.idx_to_id(parent_idx)?;
        if &actual_parent_id != encoded_parent_id {
            return None;
        }

        let value = self.store.map_get(parent_idx, key)?;
        if loro_common::parse_mergeable_marker(&actual_parent_id, key, &value) == Some(kind) {
            Some(Index::Key(key.into()))
        } else {
            None
        }
    }

    /// Derive `(key, cid)` pairs for the active mergeable children of a map directly from its
    /// current value table.
    ///
    /// This is used by deep-value and alive-container walks. It mirrors regular map semantics:
    /// the current value at a key determines which child is visible. For mergeable children, that
    /// value is a compact binary child ref rather than `LoroValue::Container`.
    pub(super) fn mergeable_children_from_value(
        &self,
        parent_id: &ContainerID,
        map_value: &LoroMapValue,
    ) -> Vec<(InternalString, ContainerID)> {
        let mut ans = Vec::new();
        for (key, value) in map_value.iter() {
            if let Some(kind) = loro_common::parse_mergeable_marker(parent_id, key, value) {
                let key_istr: InternalString = key.as_str().into();
                let cid = ContainerID::new_mergeable(parent_id, key, kind);
                ans.push((key_istr, cid));
            }
        }
        ans
    }
}
