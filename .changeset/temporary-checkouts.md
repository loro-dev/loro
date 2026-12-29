---
"loro-crdt": patch
---

Fix wrong reads and failed edits when several threads use a document (Rust and the native
bindings), and a panic in JSONPath.

- While one thread ran `diff()`, `fork_at()` or some exports, other threads could read the
  content of an old version, and `fork()` could copy it. They now wait for the operation.
- `revert_to()` and `apply_diff()` keep other threads' edits out while they run. `revert_to()`
  could fail, panic or change the wrong positions, and a failed `apply_diff()` could leave a part
  of the diff behind. Called in a pre-commit callback, they return an error.
- A JSONPath query that needs something that is not implemented (`match()`, `search()`, the
  children of a tree) returns an error instead of a panic. Rust also gets `try_jsonpath_parsed()`.
