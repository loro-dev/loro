---
{}
---

Add Rust `LoroTree::index(target)` and `LoroTree::child_at(parent, index)` to read a node's index among its siblings, or the child at an index, without copying the children list through `children(parent)`. Both delegate to the existing `TreeHandler::get_index_by_tree_id` and `TreeHandler::get_child_at`.
