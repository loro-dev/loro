//! A tree rebuilt only from events, compared with the document's.

use loro::{
    event::Diff, ContainerID, ContainerTrait, LoroDoc, LoroTree, LoroValue, TreeExternalDiff,
    TreeID, TreeParentId, ValueOrContainer,
};
use rustc_hash::FxHashMap;
use std::sync::{Arc, Mutex};

/// The alive part of a tree (children lists and scalar metadata), rebuilt
/// only from events.
#[derive(Default, Debug, Clone, PartialEq)]
pub struct Mirror {
    pub children: FxHashMap<TreeParentId, Vec<TreeID>>,
    pub meta: FxHashMap<TreeID, FxHashMap<String, LoroValue>>,
}

fn shallow_value(value: &ValueOrContainer) -> LoroValue {
    match value {
        ValueOrContainer::Value(v) => v.clone(),
        ValueOrContainer::Container(c) => LoroValue::Container(c.id()),
    }
}

impl Mirror {
    pub fn from_tree(tree: &LoroTree) -> Self {
        let mut m = Mirror::default();
        let mut stack = vec![TreeParentId::Root];
        while let Some(p) = stack.pop() {
            let children = tree.children(p).unwrap_or_default();
            for c in children.iter() {
                stack.push(TreeParentId::Node(*c));
                let mut values = FxHashMap::default();
                tree.get_meta(*c).unwrap().for_each(|k, v| {
                    values.insert(k.to_string(), shallow_value(&v));
                });
                m.meta.insert(*c, values);
            }
            if !children.is_empty() {
                m.children.insert(p, children);
            }
        }
        m
    }

    fn apply_meta(&mut self, container: &ContainerID, updated: &[(String, Option<LoroValue>)]) {
        let Some((_, meta)) = self
            .meta
            .iter_mut()
            .find(|(id, _)| &id.associated_meta_container() == container)
        else {
            // Not an alive node's metadata.
            return;
        };
        for (k, v) in updated {
            match v {
                Some(v) => meta.insert(k.clone(), v.clone()),
                None => meta.remove(k),
            };
        }
    }

    fn contains(&self, id: &TreeID) -> bool {
        self.children.values().any(|c| c.contains(id))
    }

    fn remove(&mut self, target: TreeID, parent: TreeParentId, index: usize) {
        let list = self
            .children
            .get_mut(&parent)
            .unwrap_or_else(|| panic!("{target}: parent {parent:?} has no children in the mirror"));
        assert_eq!(list.get(index), Some(&target), "{target}: wrong old_index");
        list.remove(index);
        if list.is_empty() {
            self.children.remove(&parent);
        }
    }

    fn insert(&mut self, target: TreeID, parent: TreeParentId, index: usize) {
        if let TreeParentId::Node(p) = parent {
            assert!(
                self.contains(&p),
                "{target}: parent {p} is not alive in the mirror"
            );
        }
        let list = self.children.entry(parent).or_default();
        assert!(index <= list.len(), "{target}: index {index} out of bounds");
        list.insert(index, target);
    }

    pub fn apply(&mut self, target: TreeID, action: &TreeExternalDiff) {
        match action {
            TreeExternalDiff::Create { parent, index, .. } => {
                assert!(!self.contains(&target), "{target}: created twice");
                self.insert(target, *parent, *index);
                // The metadata arrives as map events.
                self.meta.insert(target, FxHashMap::default());
            }
            TreeExternalDiff::Move {
                parent,
                index,
                old_parent,
                old_index,
                ..
            } => {
                self.remove(target, *old_parent, *old_index);
                self.insert(target, *parent, *index);
            }
            TreeExternalDiff::Delete {
                old_parent,
                old_index,
            } => {
                self.remove(target, *old_parent, *old_index);
                // The whole subtree goes with it.
                let mut stack = vec![target];
                while let Some(n) = stack.pop() {
                    self.meta.remove(&n);
                    if let Some(c) = self.children.remove(&TreeParentId::Node(n)) {
                        stack.extend(c);
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
pub enum Recorded {
    Tree(TreeID, TreeExternalDiff),
    Map(ContainerID, Vec<(String, Option<LoroValue>)>),
}

/// Replays the tree events of a document into a [`Mirror`].
///
/// The subscriber only records the events; they are applied on the test
/// thread, so a bad event fails the test instead of panicking under the
/// document's lock.
pub struct EventMirror {
    pub mirror: Mirror,
    pub events: Arc<Mutex<Vec<Recorded>>>,
    _sub: loro::Subscription,
}

/// Subscribes to `doc`; the mirror starts from the current state of `tree`.
pub fn mirror_events(doc: &LoroDoc, tree: &LoroTree) -> EventMirror {
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();
    let tid = tree.id();
    let sub = doc.subscribe_root(Arc::new(move |e| {
        let mut recorded = recorded.lock().unwrap();
        for c in e.events.iter() {
            match &c.diff {
                Diff::Tree(t) if c.target == &tid => {
                    recorded.extend(
                        t.diff
                            .iter()
                            .map(|i| Recorded::Tree(i.target, i.action.clone())),
                    );
                }
                Diff::Map(m) => {
                    let updated = m
                        .updated
                        .iter()
                        .map(|(k, v)| {
                            let v = v.as_ref().map(shallow_value);
                            (k.to_string(), v)
                        })
                        .collect();
                    recorded.push(Recorded::Map(c.target.clone(), updated));
                }
                _ => {}
            }
        }
    }));
    EventMirror {
        mirror: Mirror::from_tree(tree),
        events,
        _sub: sub,
    }
}

pub fn assert_mirror_matches(m: &mut EventMirror, tree: &LoroTree) {
    let events = std::mem::take(&mut *m.events.lock().unwrap());
    for e in events.iter() {
        match e {
            Recorded::Tree(target, action) => m.mirror.apply(*target, action),
            Recorded::Map(container, updated) => m.mirror.apply_meta(container, updated),
        }
    }
    let expected = Mirror::from_tree(tree);
    for (p, children) in expected.children.iter() {
        assert_eq!(
            m.mirror.children.get(p),
            Some(children),
            "children of {p:?} differ between the events and the state; events: {events:?}"
        );
    }
    assert_eq!(m.mirror, expected, "events: {events:?}");
}
