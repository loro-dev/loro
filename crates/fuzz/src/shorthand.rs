//! Compact constructors for fuzz regression traces.

pub use crate::actions::Action::SyncAll;
pub use crate::crdt_fuzzer::FuzzValue::{Container, I32};
pub use crate::{acts, h};
pub use loro::ContainerType::*;

use crate::{
    actions::{Action, ActionInner, ActionWrapper},
    container::{MapAction, TextAction, TextActionInner, TreeAction, TreeActionInner},
    crdt_fuzzer::FuzzValue,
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
    ($($item:expr),* $(,)?) => {{
        let mut v = ::std::vec::Vec::new();
        $($crate::shorthand::PushAction::push_into($item, &mut v);)*
        v
    }};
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
