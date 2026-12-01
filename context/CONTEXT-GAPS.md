# Context Discoverability Gaps (backlog)

Append a line when you discovered something important the hard way but could not
fix the docs in that change.

Format:
`YYYY-MM-DD | <question an agent would ask> | <answer + file anchors> | why it was hard | suggested home`
2026-09-30 | Does `fuzz::actor::assert_value_eq` / `Actor::check_tracker` fail on a mismatch? | No: since #953 it only `tracing::warn!`s (`crates/fuzz/src/actor.rs`), so tracker and value checks in the fuzz crate (including `crates/fuzz/tests/checkout_path.rs`, which `context/tree-checkout-window.md` describes as comparing values) fail only when the tracker panics | a randomized repro of loro-dev/loro#1157 passed on the old code | `context/tree-checkout-window.md` Tests section, or make it assert
2026-12-01 | Why does a random undo test fail `LORO_VERIFY_UNDO_LOG` on a map step, or get `OutOfBound` after a movable-list element comes back? | Two open issues found while writing `crates/loro-internal/src/undo/dead_steps_tests.rs`, not fixed there: (1) a local step that deletes an already deleted map key, or writes a mergeable map's marker key next to another edit, makes `undo::assert_same_undo_diff` fail (recorded inverse and checkout carry different `idlp`s for the unset key); (2) undoing a text edit inside a movable-list element that a concurrent move revived returns `OutOfBound`, and a map edit there returns `false`, because the revival's event is the child's whole content and the step is rebased over it (a tree node's revival is fine) | each looked like a bug of the change under test until it reproduced with dropping off | `context/undo-log.md` ("Not recorded yet" / verification) and `context/movable-list-apply-diff.md`
