use loro::{ContainerType, Frontiers, LoroDoc, LoroError, TreeID, UndoManager};
use tabled::TableIteratorExt;
use tracing::{info, info_span};

use crate::{
    actions::ActionWrapper,
    crdt_fuzzer::{
        apply_diff_docs, export_shallow_at_oplog, query_container, set_commit_options,
        state_only_round_trip, wrap_distinct_pair, FuzzValue,
    },
    Action,
};

#[derive(Default)]
struct Branch {
    frontiers: Frontiers,
}

struct OneDocFuzzer {
    doc: LoroDoc,
    branches: Vec<Branch>,
    undo_managers: Vec<UndoManager>,
    peer_seed: u64,
    valid_targets: Vec<ContainerType>,
}

fn default_targets() -> Vec<ContainerType> {
    vec![
        ContainerType::Text,
        ContainerType::List,
        ContainerType::Map,
        ContainerType::MovableList,
        ContainerType::Tree,
        ContainerType::Counter,
    ]
}

fn clamp_delete_range(pos: &mut u8, len: &mut u8, length: usize) {
    if length == 0 {
        *pos = 0;
        *len = 0;
    } else {
        *pos %= length as u8;
        let mut end = pos.saturating_add(*len);
        end = end % (length as u8) + 1;
        if *pos > end {
            *pos = end - 1;
        }
        *len = end - *pos;
    }
}

fn clamp_text_range(
    text_action: &mut crate::container::TextAction,
    len: usize,
    empty_fallback: crate::container::TextActionInner,
) {
    if len == 0 {
        text_action.action = empty_fallback;
    }
    text_action.pos %= len.saturating_add(1);
    let mut end = text_action.pos.wrapping_add(text_action.len);
    if end > len {
        end %= len + 1;
    }
    if end < text_action.pos {
        end = len;
    }
    text_action.len = end - text_action.pos;
}

fn pick_tree_node(nodes: &[TreeID], seed: u64) -> (usize, (u64, i32)) {
    let idx = seed as usize % nodes.len();
    let id = nodes[idx];
    (idx, (id.peer, id.counter))
}

fn pick_other_tree_node(nodes: &[TreeID], exclude_idx: usize, seed: u64) -> (u64, i32) {
    let mut idx = seed as usize % nodes.len();
    while idx == exclude_idx {
        idx = (idx + 1) % nodes.len();
    }
    let id = nodes[idx];
    (id.peer, id.counter)
}

fn to_tree_id((peer, counter): (u64, i32)) -> TreeID {
    TreeID::new(peer, counter)
}

fn to_tree_parent((peer, counter): (u64, i32)) -> Option<TreeID> {
    if peer == 0 && counter == 0 {
        None
    } else {
        Some(TreeID::new(peer, counter))
    }
}

impl OneDocFuzzer {
    pub fn new_with_peer_seed_and_targets(
        site_num: usize,
        peer_seed: u64,
        valid_targets: Vec<ContainerType>,
    ) -> Self {
        assert!(!valid_targets.is_empty());
        let doc = LoroDoc::new();
        doc.set_detached_editing(true);
        let mut fuzzer = Self {
            doc: doc.clone(),
            branches: (0..site_num).map(|_| Branch::default()).collect(),
            undo_managers: (0..site_num).map(|_| UndoManager::new(&doc)).collect(),
            peer_seed,
            valid_targets,
        };
        fuzzer.use_next_peer_id();
        fuzzer
    }

    fn next_peer_id(&mut self) -> u64 {
        self.peer_seed = self.peer_seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.peer_seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let peer = z ^ (z >> 31);
        if peer == u64::MAX {
            0
        } else {
            peer
        }
    }

    fn use_next_peer_id(&mut self) {
        let peer = self.next_peer_id();
        self.doc.set_peer_id(peer).unwrap();
    }

    fn checkout(&mut self, frontiers: &Frontiers) -> loro::LoroResult<()> {
        let result = self.doc.checkout(frontiers);
        if result.is_ok() {
            self.use_next_peer_id();
        }
        result
    }

    fn checkout_site(&mut self, site: u8) {
        let branch_frontiers = self.branches[site as usize].frontiers.clone();
        self.checkout(&branch_frontiers).unwrap();
    }

    fn undo_site(&mut self, site: u8, undo_len: u32) {
        if undo_len != 0 && self.undo_managers[site as usize].can_undo() {
            self.checkout_site(site);
            let undo = &mut self.undo_managers[site as usize];
            for _ in 0..undo_len {
                undo.undo().unwrap();
            }
            self.branches[site as usize].frontiers = self.doc.oplog_frontiers();
            undo.clear();
        }
    }

    fn site_num(&self) -> usize {
        self.branches.len()
    }

    fn pre_process(&mut self, action: &mut Action) {
        let max_users = self.site_num() as u8;
        match action {
            Action::Sync { from, to } | Action::DiffApply { from, to } => {
                wrap_distinct_pair(from, to, max_users);
            }
            Action::SyncAll | Action::Checkout { .. } => {}
            Action::Handle {
                site,
                target,
                action,
                ..
            } => {
                if matches!(action, ActionWrapper::Action(_)) {
                    return;
                }
                *site %= max_users;
                *target %= self.valid_targets.len() as u8;
                let target_ty = self.valid_targets[*target as usize];
                action.convert_to_inner(&target_ty);
                self.checkout_site(*site);
                if let Some(action) = action.as_action_mut() {
                    match action {
                        crate::actions::ActionInner::Map(..) => {}
                        crate::actions::ActionInner::Counter(..) => {}
                        crate::actions::ActionInner::List(list_action) => match list_action {
                            crate::container::list::ListAction::Insert { pos, .. } => {
                                let len = self.doc.get_list("list").len();
                                *pos %= (len as u8).saturating_add(1);
                            }
                            crate::container::list::ListAction::Delete { pos, len } => {
                                let length = self.doc.get_list("list").len();
                                clamp_delete_range(pos, len, length);
                            }
                            crate::container::list::ListAction::Push { .. } => {}
                            crate::container::list::ListAction::Pop => {
                                let len = self.doc.get_list("list").len();
                                if len == 0 {
                                    *list_action = crate::actions::ListAction::Insert {
                                        pos: 0,
                                        value: FuzzValue::I32(0),
                                    };
                                }
                            }
                            crate::container::list::ListAction::Clear => {}
                        },
                        crate::actions::ActionInner::MovableList(movable_list_action) => {
                            match movable_list_action {
                                crate::actions::MovableListAction::Insert { pos, .. } => {
                                    let len = self.doc.get_movable_list("movable_list").len();
                                    *pos %= (len as u8).saturating_add(1);
                                }
                                crate::actions::MovableListAction::Delete { pos, len } => {
                                    let length = self.doc.get_movable_list("movable_list").len();
                                    clamp_delete_range(pos, len, length);
                                }
                                crate::actions::MovableListAction::Move { from, to } => {
                                    let len = self.doc.get_movable_list("movable_list").len();
                                    if len == 0 {
                                        *movable_list_action =
                                            crate::actions::MovableListAction::Insert {
                                                pos: 0,
                                                value: FuzzValue::I32(0),
                                            };
                                    } else {
                                        *from %= len as u8;
                                        *to %= len as u8;
                                    }
                                }
                                crate::actions::MovableListAction::Set { pos, value } => {
                                    let len = self.doc.get_movable_list("movable_list").len();
                                    if len == 0 {
                                        *movable_list_action =
                                            crate::actions::MovableListAction::Insert {
                                                pos: 0,
                                                value: *value,
                                            };
                                    } else {
                                        *pos %= len as u8;
                                    }
                                }
                                crate::actions::MovableListAction::Push { .. } => {}
                                crate::actions::MovableListAction::Pop => {
                                    let len = self.doc.get_movable_list("movable_list").len();
                                    if len == 0 {
                                        *movable_list_action =
                                            crate::actions::MovableListAction::Insert {
                                                pos: 0,
                                                value: FuzzValue::I32(0),
                                            };
                                    }
                                }
                                crate::actions::MovableListAction::Clear => {}
                            }
                        }
                        crate::actions::ActionInner::Text(text_action) => {
                            let text = self.doc.get_text("text");
                            match text_action.action {
                                crate::container::TextActionInner::Insert => {
                                    let len = text.len_unicode();
                                    text_action.pos %= len.saturating_add(1);
                                }
                                crate::container::TextActionInner::Delete => {
                                    let len = text.len_unicode();
                                    clamp_text_range(
                                        text_action,
                                        len,
                                        crate::container::TextActionInner::Insert,
                                    );
                                }
                                crate::container::TextActionInner::InsertUtf8 => {
                                    let len = text.len_utf8();
                                    text_action.pos %= len.saturating_add(1);
                                }
                                crate::container::TextActionInner::DeleteUtf8 => {
                                    let len = text.len_utf8();
                                    clamp_text_range(
                                        text_action,
                                        len,
                                        crate::container::TextActionInner::InsertUtf8,
                                    );
                                }
                                crate::container::TextActionInner::Splice => {
                                    let len = text.len_unicode();
                                    clamp_text_range(
                                        text_action,
                                        len,
                                        crate::container::TextActionInner::Insert,
                                    );
                                }
                                crate::container::TextActionInner::Mark(_)
                                | crate::container::TextActionInner::Update
                                | crate::container::TextActionInner::MarkUtf8(_)
                                | crate::container::TextActionInner::Unmark(_) => {}
                            }
                        }
                        crate::actions::ActionInner::Tree(tree_action) => {
                            let tree = self.doc.get_tree("tree");
                            tree.enable_fractional_index(0);
                            let nodes = tree
                                .nodes()
                                .into_iter()
                                .filter(|x| !tree.is_node_deleted(x).unwrap())
                                .collect::<Vec<_>>();
                            let node_num = nodes.len();
                            let crate::container::TreeAction { target, action } = tree_action;
                            if node_num == 0
                                || node_num < 2
                                    && (matches!(
                                        action,
                                        crate::container::TreeActionInner::Move { .. }
                                            | crate::container::TreeActionInner::MoveBefore { .. }
                                            | crate::container::TreeActionInner::MoveAfter { .. }
                                            | crate::container::TreeActionInner::Meta { .. }
                                            | crate::container::TreeActionInner::MetaDelete { .. }
                                            | crate::container::TreeActionInner::MetaClear
                                            | crate::container::TreeActionInner::Mov { .. }
                                    ))
                            {
                                *action = crate::container::TreeActionInner::Create { index: 0 };
                            }
                            match action {
                                crate::container::TreeActionInner::Create { index } => {
                                    let id = tree.__internal__next_tree_id();
                                    let len = tree.children_num(None).unwrap_or(0);
                                    *index %= len + 1;
                                    *target = (id.peer, id.counter);
                                }
                                crate::container::TreeActionInner::Delete
                                | crate::container::TreeActionInner::MetaClear => {
                                    *target = pick_tree_node(&nodes, target.0).1;
                                }
                                crate::container::TreeActionInner::Move { parent, index } => {
                                    let (target_idx, picked) = pick_tree_node(&nodes, target.0);
                                    *target = picked;
                                    *parent = pick_other_tree_node(&nodes, target_idx, parent.0);
                                    *index %=
                                        tree.children_num(to_tree_id(*parent)).unwrap_or(0) + 1;
                                }
                                crate::container::TreeActionInner::MoveBefore {
                                    target,
                                    before: (p, c),
                                }
                                | crate::container::TreeActionInner::MoveAfter {
                                    target,
                                    after: (p, c),
                                } => {
                                    let (target_idx, picked) = pick_tree_node(&nodes, target.0);
                                    *target = picked;
                                    (*p, *c) = pick_other_tree_node(&nodes, target_idx, *p);
                                }
                                crate::container::TreeActionInner::Meta { meta: (_, v) } => {
                                    *target = pick_tree_node(&nodes, target.0).1;
                                    if matches!(v, FuzzValue::Container(_)) {
                                        *v = FuzzValue::I32(0);
                                    }
                                }
                                crate::container::TreeActionInner::MetaDelete { key } => {
                                    *target = pick_tree_node(&nodes, target.0).1;
                                    if key.is_empty() {
                                        *key = "0".to_string();
                                    }
                                }
                                crate::container::TreeActionInner::CreateWithoutIndex {
                                    parent,
                                } => {
                                    *parent = if node_num == 0 {
                                        (0, 0)
                                    } else {
                                        pick_tree_node(&nodes, parent.0).1
                                    };
                                    let id = tree.__internal__next_tree_id();
                                    *target = (id.peer, id.counter);
                                }
                                crate::container::TreeActionInner::Mov { parent } => {
                                    let (target_idx, picked) = pick_tree_node(&nodes, target.0);
                                    *target = picked;
                                    if node_num < 2 {
                                        *action =
                                            crate::container::TreeActionInner::Create { index: 0 };
                                    } else {
                                        *parent =
                                            pick_other_tree_node(&nodes, target_idx, parent.0);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Action::Query { site, target, .. } => {
                *site %= max_users;
                // target maps to container type index
                *target %= self.valid_targets.len() as u8;
            }
            Action::ImportShallow { site, from } => {
                wrap_distinct_pair(site, from, max_users);
            }
            Action::Undo { site, .. }
            | Action::SyncAllUndo { site, .. }
            | Action::ForkAt { site, .. }
            | Action::ExportShallow { site }
            | Action::StateOnlyRoundTrip { site }
            | Action::Commit { site }
            | Action::SetCommitOptions { site, .. } => {
                *site %= max_users;
            }
        }
    }

    fn apply_action(&mut self, action: &mut Action) {
        match action {
            Action::Handle { site, action, .. } => {
                self.checkout_site(*site);
                let doc = &mut self.doc;
                match action {
                    ActionWrapper::Action(action_inner) => match action_inner {
                        crate::actions::ActionInner::Map(map_action) => match map_action {
                            crate::actions::MapAction::Insert { key, value } => {
                                let map = doc.get_map("map");
                                map.insert(&key.to_string(), value.to_string()).unwrap();
                            }
                            crate::actions::MapAction::Delete { key } => {
                                let map = doc.get_map("map");
                                map.delete(&key.to_string()).unwrap();
                            }
                            crate::actions::MapAction::Clear => {
                                let map = doc.get_map("map");
                                map.clear().unwrap();
                            }
                            // Mergeable containers exercise multi-peer convergence, which the
                            // single-doc harness can't test; skip here.
                            #[cfg(feature = "mergeable")]
                            crate::actions::MapAction::EnsureMergeable { .. } => {}
                        },
                        crate::actions::ActionInner::Counter(counter_action) => {
                            let counter = doc.get_counter("counter");
                            if counter_action.decrement {
                                counter.decrement(counter_action.value as f64).unwrap();
                            } else {
                                counter.increment(counter_action.value as f64).unwrap();
                            }
                        }
                        crate::actions::ActionInner::List(list_action) => match list_action {
                            crate::actions::ListAction::Insert { pos, value } => {
                                let list = doc.get_list("list");
                                list.insert(*pos as usize, value.to_string()).unwrap();
                            }
                            crate::actions::ListAction::Delete { pos, len } => {
                                let list = doc.get_list("list");
                                list.delete(*pos as usize, *len as usize).unwrap();
                            }
                            crate::actions::ListAction::Push { value } => {
                                let list = doc.get_list("list");
                                list.push(value.to_string()).unwrap();
                            }
                            crate::actions::ListAction::Pop => {
                                let list = doc.get_list("list");
                                list.pop().unwrap();
                            }
                            crate::actions::ListAction::Clear => {
                                let list = doc.get_list("list");
                                list.clear().unwrap();
                            }
                        },
                        crate::actions::ActionInner::MovableList(movable_list_action) => {
                            match movable_list_action {
                                crate::actions::MovableListAction::Insert { pos, value } => {
                                    let list = doc.get_movable_list("movable_list");
                                    list.insert(*pos as usize, value.to_string()).unwrap();
                                }
                                crate::actions::MovableListAction::Delete { pos, len } => {
                                    let list = doc.get_movable_list("movable_list");
                                    list.delete(*pos as usize, *len as usize).unwrap();
                                }
                                crate::actions::MovableListAction::Move { from, to } => {
                                    let list = doc.get_movable_list("movable_list");
                                    list.mov(*from as usize, *to as usize).unwrap();
                                }
                                crate::actions::MovableListAction::Set { pos, value } => {
                                    let list = doc.get_movable_list("movable_list");
                                    list.set(*pos as usize, value.to_string()).unwrap();
                                }
                                crate::actions::MovableListAction::Push { value } => {
                                    let list = doc.get_movable_list("movable_list");
                                    list.push(value.to_string()).unwrap();
                                }
                                crate::actions::MovableListAction::Pop => {
                                    let list = doc.get_movable_list("movable_list");
                                    list.pop().unwrap();
                                }
                                crate::actions::MovableListAction::Clear => {
                                    let list = doc.get_movable_list("movable_list");
                                    list.clear().unwrap();
                                }
                            }
                        }
                        crate::actions::ActionInner::Text(text_action) => {
                            let text = doc.get_text("text");
                            match text_action.action {
                                crate::container::TextActionInner::Insert => {
                                    text.insert(text_action.pos, &text_action.len.to_string())
                                        .unwrap();
                                }
                                crate::container::TextActionInner::Delete => {
                                    text.delete(text_action.pos, text_action.len).unwrap();
                                }
                                crate::container::TextActionInner::Mark(_) => {}
                                crate::container::TextActionInner::Update => {
                                    let s = text_action.len.to_string();
                                    text.update(&s, loro::UpdateOptions::default()).unwrap();
                                }
                                crate::container::TextActionInner::InsertUtf8 => {
                                    let s = text_action.len.to_string();
                                    text.insert_utf8(text_action.pos, &s).unwrap();
                                }
                                crate::container::TextActionInner::DeleteUtf8 => {
                                    text.delete_utf8(text_action.pos, text_action.len).unwrap();
                                }
                                crate::container::TextActionInner::MarkUtf8(_) => {}
                                crate::container::TextActionInner::Splice => {
                                    let s = text_action.len.to_string();
                                    text.splice(text_action.pos, text_action.len, &s).unwrap();
                                }
                                crate::container::TextActionInner::Unmark(_) => {}
                            }
                        }
                        crate::actions::ActionInner::Tree(tree_action) => {
                            let tree = self.doc.get_tree("tree");
                            let crate::container::TreeAction { target, action } = tree_action;
                            let target = to_tree_id(*target);
                            match action {
                                crate::container::TreeActionInner::Create { index } => {
                                    tree.create_at(None, *index).unwrap();
                                }
                                crate::container::TreeActionInner::Delete => {
                                    tree.delete(target).unwrap();
                                }
                                crate::container::TreeActionInner::Move { parent, index } => {
                                    if let Err(LoroError::TreeError(e)) =
                                        tree.mov_to(target, Some(to_tree_id(*parent)), *index)
                                    {
                                        // cycle move
                                        tracing::warn!("move error {}", e);
                                    }
                                }
                                crate::container::TreeActionInner::MoveBefore {
                                    target,
                                    before,
                                } => {
                                    if let Err(LoroError::TreeError(e)) =
                                        tree.mov_before(to_tree_id(*target), to_tree_id(*before))
                                    {
                                        tracing::warn!("move before error {}", e);
                                    }
                                }
                                crate::container::TreeActionInner::MoveAfter { target, after } => {
                                    if let Err(LoroError::TreeError(e)) =
                                        tree.mov_after(to_tree_id(*target), to_tree_id(*after))
                                    {
                                        tracing::warn!("move after error {}", e);
                                    }
                                }
                                crate::container::TreeActionInner::Meta { meta: (k, v) } => {
                                    let meta = tree.get_meta(target).unwrap();
                                    meta.insert(k, v.to_string()).unwrap();
                                }
                                crate::container::TreeActionInner::MetaDelete { key } => {
                                    let meta = tree.get_meta(target).unwrap();
                                    meta.delete(key).unwrap();
                                }
                                crate::container::TreeActionInner::MetaClear => {
                                    let meta = tree.get_meta(target).unwrap();
                                    meta.clear().unwrap();
                                }
                                crate::container::TreeActionInner::CreateWithoutIndex {
                                    parent,
                                } => {
                                    tree.create(to_tree_parent(*parent)).unwrap();
                                }
                                crate::container::TreeActionInner::Mov { parent } => {
                                    if let Err(LoroError::TreeError(e)) =
                                        tree.mov(target, to_tree_parent(*parent))
                                    {
                                        tracing::warn!("mov error {}", e);
                                    }
                                }
                            }
                        }
                    },
                    _ => unreachable!(),
                }
            }
            Action::Checkout { .. } => {}
            Action::Sync { from, to } => {
                let mut f = self.branches[*from as usize].frontiers.clone();
                f.merge_with_greater(&self.branches[*to as usize].frontiers);
                self.branches[*to as usize].frontiers = self.doc.minimize_frontiers(&f).unwrap();
            }
            Action::SyncAll => {
                let f = self.doc.oplog_frontiers();
                for b in self.branches.iter_mut() {
                    b.frontiers = f.clone();
                }
            }
            Action::Undo { site, op_len } => {
                self.undo_site(*site, *op_len % 16);
            }
            Action::SyncAllUndo { site, op_len } => {
                let f = self.doc.oplog_frontiers();
                for b in self.branches.iter_mut() {
                    b.frontiers = f.clone();
                }
                self.undo_site(*site, *op_len % 8);
            }
            Action::ForkAt { site, to: _ } => {
                let frontiers = self.branches[*site as usize].frontiers.clone();
                let _forked = self.doc.fork_at(&frontiers);
            }
            Action::DiffApply { from, to } => {
                let from_frontiers = self.branches[*from as usize].frontiers.clone();
                let to_frontiers = self.branches[*to as usize].frontiers.clone();
                apply_diff_docs(&self.doc, &self.doc, &from_frontiers, &to_frontiers);
            }
            Action::Query {
                site,
                target,
                query_type,
            } => {
                self.checkout_site(*site);
                let ty = self.valid_targets[*target as usize % self.valid_targets.len()];
                query_container(&self.doc, ty, *query_type);
            }
            Action::ExportShallow { site } => {
                self.checkout_site(*site);
                export_shallow_at_oplog(&self.doc);
            }
            Action::ImportShallow { site, from } => {
                self.checkout_site(*from);
                let f = self.doc.oplog_frontiers();
                if !f.is_empty() {
                    if let Ok(bytes) = self.doc.export(loro::ExportMode::shallow_snapshot(&f)) {
                        self.checkout_site(*site);
                        let _ = self.doc.import(&bytes);
                    }
                }
            }
            Action::StateOnlyRoundTrip { site } => {
                self.checkout_site(*site);
                state_only_round_trip(&self.doc, *site);
            }
            Action::Commit { site: _ } => {
                self.doc.commit();
            }
            Action::SetCommitOptions { site, origin, msg } => {
                self.checkout_site(*site);
                set_commit_options(&self.doc, *origin, *msg);
            }
        }
    }

    fn check_sync(&mut self) {
        self.doc.checkout_to_latest();
        self.use_next_peer_id();
        self.doc.check_state_correctness_slow();
        for i in 0..self.branches.len() {
            let frontiers = self.branches[i].frontiers.clone();
            self.checkout(&frontiers).unwrap();
            self.doc.check_state_correctness_slow();
        }
    }
}

pub fn test_multi_sites_on_one_doc(site_num: u8, actions: &mut [Action]) {
    test_multi_sites_on_one_doc_with_peer_seed(site_num, 0, actions);
}

pub fn test_multi_sites_on_one_doc_with_peer_seed(
    site_num: u8,
    peer_seed: u64,
    actions: &mut [Action],
) {
    test_multi_sites_on_one_doc_with_peer_seed_and_targets(
        site_num,
        peer_seed,
        default_targets(),
        actions,
    );
}

pub fn test_multi_sites_on_one_doc_with_peer_seed_and_targets(
    site_num: u8,
    peer_seed: u64,
    valid_targets: Vec<ContainerType>,
    actions: &mut [Action],
) {
    let mut fuzzer =
        OneDocFuzzer::new_with_peer_seed_and_targets(site_num as usize, peer_seed, valid_targets);
    let mut applied = Vec::new();
    for action in actions.iter_mut() {
        fuzzer.pre_process(action);
        info_span!("ApplyAction", ?action).in_scope(|| {
            applied.push(action.clone());
            info!("OptionsTable \n{}", (&applied).table());
            // info!("Apply Action {:?}", applied);
            fuzzer.apply_action(action);
        });
    }

    // println!("OpTable \n{}", (&applied).table());
    info_span!("check synced").in_scope(|| {
        fuzzer.check_sync();
    });
}
