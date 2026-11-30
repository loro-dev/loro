# Context Discoverability Gaps (backlog)

Append a line when you discovered something important the hard way but could not
fix the docs in that change.

Format:
`YYYY-MM-DD | <question an agent would ask> | <answer + file anchors> | why it was hard | suggested home`
2026-09-30 | Does `fuzz::actor::assert_value_eq` / `Actor::check_tracker` fail on a mismatch? | No: since #953 it only `tracing::warn!`s (`crates/fuzz/src/actor.rs`), so tracker and value checks in the fuzz crate (including `crates/fuzz/tests/checkout_path.rs`, which `context/tree-checkout-window.md` describes as comparing values) fail only when the tracker panics | a randomized repro of loro-dev/loro#1157 passed on the old code | `context/tree-checkout-window.md` Tests section, or make it assert
2026-11-30 | Can `UndoManager::undo` fail on a tree move? | Yes: when a peer has since moved the node's old parent below the node, moving it back is refused with `LoroTreeError::CyclicMoveError` (`TreeState::mov`), the step is put back on its stack (`UndoManager::perform`, `restore_popped`) and every later `undo()` fails the same way. `random_tree_undo_with_a_concurrent_peer_converges` in `crates/loro/tests/undo_tree_subtree_revive.rs` hits it at seed 2299 of `UNDO_TREE_SEEDS=3000`, on main as well as after loro-dev/loro#1361's fix, and tolerates it. The fuzz crate's undo targets `unwrap()` undo and have not reported it | found by a randomized test written for another change | context/undo-tree-revive.md or a tree-move section of context/undo-log.md, once it is decided whether such a step should be skipped
