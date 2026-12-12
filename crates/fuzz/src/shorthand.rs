//! Compact constructors for fuzz regression traces.

pub use crate::actions::Action::SyncAll;
pub use crate::crdt_fuzzer::FuzzValue::{Container, I32};
pub use crate::{acts, fuzz_case, h};
pub use loro::ContainerType::*;

use crate::{
    actions::{Action, ActionInner, ActionWrapper},
    container::{MapAction, TextAction, TextActionInner, TreeAction, TreeActionInner},
    crdt_fuzzer::{test_multi_sites, test_multi_sites_with_gc, FuzzTarget, FuzzValue},
    one_doc_fuzzer::test_multi_sites_on_one_doc,
};

/// Build a generic `Action::Handle` on a single line without rustfmt wrapping.
#[macro_export]
macro_rules! h {
    ($s:expr, $t:expr, $c:expr; $v:expr, $b:expr, $k:expr; $p:expr, $l:expr, $r:expr) => {
        $crate::actions::Action::Handle {
            site: $s,
            target: $t,
            container: $c,
            action: $crate::actions::ActionWrapper::Generic($crate::actions::GenericAction {
                value: $v,
                bool: $b,
                key: $k,
                pos: $p,
                length: $l,
                prop: $r,
            }),
        }
    };
}

/// Build a `Vec<Action>` from individual `Action`s and `rep(action, n)` runs.
#[macro_export]
macro_rules! acts {
    () => {
        ::std::vec::Vec::<$crate::actions::Action>::new()
    };
    ($($item:expr),+ $(,)?) => {{
        let mut v = ::std::vec::Vec::new();
        $($crate::shorthand::PushAction::push_into($item, &mut v);)+
        v
    }};
}

/// Declare a `#[test]` case from a sequence of actions without rustfmt wrapping.
#[macro_export]
macro_rules! fuzz_case {
    ($(#[$meta:meta])* $name:ident => $sites:expr, [$($target:expr),+ $(,)?]; $($item:expr),* $(,)?) => {
        $(#[$meta])*
        #[test]
        fn $name() {
            let mut actions = $crate::acts![$($item),*];
            $crate::crdt_fuzzer::test_multi_sites(
                $sites,
                ::std::vec![$($target),+],
                &mut actions,
            );
        }
    };
    ($(#[$meta:meta])* $name:ident => $runner:expr; $($item:expr),* $(,)?) => {
        $(#[$meta])*
        #[test]
        fn $name() {
            let mut actions = $crate::acts![$($item),*];
            let slice: &mut [$crate::actions::Action] = &mut actions;
            let runner = $runner;
            runner(slice);
        }
    };
    ($(#[$meta:meta])* kv $name:ident; $($item:expr),* $(,)?) => {
        $(#[$meta])*
        #[test]
        fn $name() {
            let mut actions = [$($item),*];
            $crate::test_mem_kv_fuzzer(&mut actions);
        }
    };
}

pub fn run_all(actions: &mut [Action]) {
    test_multi_sites(5, vec![FuzzTarget::All], actions);
}

pub fn run_gc(actions: &mut [Action]) {
    test_multi_sites_with_gc(5, vec![FuzzTarget::All], actions);
}

pub fn run_tree(actions: &mut [Action]) {
    test_multi_sites(5, vec![FuzzTarget::Tree], actions);
}

pub fn run_text(actions: &mut [Action]) {
    test_multi_sites(5, vec![FuzzTarget::Text], actions);
}

pub fn run_one(actions: &mut [Action]) {
    test_multi_sites_on_one_doc(5, actions);
}

pub fn run_no_counter(actions: &mut [Action]) {
    test_multi_sites(
        5,
        vec![
            FuzzTarget::Map,
            FuzzTarget::List,
            FuzzTarget::Text,
            FuzzTarget::Tree,
            FuzzTarget::MovableList,
        ],
        actions,
    );
}

pub fn run_four(actions: &mut [Action]) {
    test_multi_sites(
        5,
        vec![
            FuzzTarget::Map,
            FuzzTarget::List,
            FuzzTarget::Tree,
            FuzzTarget::Text,
        ],
        actions,
    );
}

pub trait PushAction {
    fn push_into(self, out: &mut Vec<Action>);
}

impl PushAction for Action {
    fn push_into(self, out: &mut Vec<Action>) {
        out.push(self);
    }
}

pub struct Repeat(pub Action, pub usize);

impl PushAction for Repeat {
    fn push_into(self, out: &mut Vec<Action>) {
        out.resize(out.len() + self.1, self.0);
    }
}

pub fn rep(action: Action, n: usize) -> Repeat {
    Repeat(action, n)
}

pub fn co(site: u8, to: u32) -> Action {
    Action::Checkout { site, to }
}

pub fn un(site: u8, op_len: u32) -> Action {
    Action::Undo { site, op_len }
}

pub fn sau(site: u8, op_len: u32) -> Action {
    Action::SyncAllUndo { site, op_len }
}

pub fn sy(from: u8, to: u8) -> Action {
    Action::Sync { from, to }
}

pub fn fk(site: u8, to: u32) -> Action {
    Action::ForkAt { site, to }
}

pub fn da(from: u8, to: u8) -> Action {
    Action::DiffApply { from, to }
}

pub fn qr(site: u8, target: u8, query_type: u8) -> Action {
    Action::Query {
        site,
        target,
        query_type,
    }
}

pub fn es(site: u8) -> Action {
    Action::ExportShallow { site }
}

pub fn is(site: u8, from: u8) -> Action {
    Action::ImportShallow { site, from }
}

pub fn so(site: u8) -> Action {
    Action::StateOnlyRoundTrip { site }
}

pub fn cm(site: u8) -> Action {
    Action::Commit { site }
}

pub fn opt(site: u8, origin: u8, msg: u8) -> Action {
    Action::SetCommitOptions { site, origin, msg }
}

fn handle_inner(site: u8, target: u8, container: u8, inner: ActionInner) -> Action {
    Action::Handle {
        site,
        target,
        container,
        action: ActionWrapper::Action(inner),
    }
}

pub fn tc(site: u8, target: u8, container: u8, node: (u64, i32), index: usize) -> Action {
    handle_inner(
        site,
        target,
        container,
        ActionInner::Tree(TreeAction {
            target: node,
            action: TreeActionInner::Create { index },
        }),
    )
}

pub fn td(site: u8, target: u8, container: u8, node: (u64, i32)) -> Action {
    handle_inner(
        site,
        target,
        container,
        ActionInner::Tree(TreeAction {
            target: node,
            action: TreeActionInner::Delete,
        }),
    )
}

pub fn tm(
    site: u8,
    target: u8,
    container: u8,
    node: (u64, i32),
    parent: (u64, i32),
    index: usize,
) -> Action {
    handle_inner(
        site,
        target,
        container,
        ActionInner::Tree(TreeAction {
            target: node,
            action: TreeActionInner::Move { parent, index },
        }),
    )
}

pub fn tmeta(
    site: u8,
    target: u8,
    container: u8,
    node: (u64, i32),
    key: &str,
    value: FuzzValue,
) -> Action {
    handle_inner(
        site,
        target,
        container,
        ActionInner::Tree(TreeAction {
            target: node,
            action: TreeActionInner::Meta {
                meta: (key.into(), value),
            },
        }),
    )
}

pub fn map_ins(site: u8, target: u8, container: u8, key: u8, value: FuzzValue) -> Action {
    handle_inner(
        site,
        target,
        container,
        ActionInner::Map(MapAction::Insert { key, value }),
    )
}

pub fn txt_ins(site: u8, target: u8, container: u8, pos: usize, len: usize) -> Action {
    handle_inner(
        site,
        target,
        container,
        ActionInner::Text(TextAction {
            pos,
            len,
            action: TextActionInner::Insert,
        }),
    )
}
