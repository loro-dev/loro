# Loro 

Loro is a high‑performance CRDT framework for local‑first apps that keeps state consistent across devices and users, works offline and in real time, automatically merges conflicts, and enables undo/redo and time travel.

[Loro](https://loro.dev) is a high-performance CRDTs library offering Rust, JavaScript and Swift APIs. 

## Common Tasks & Examples

### Getting Started

- Create a document: [`LoroDoc::new()`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.new) - Initialize a new collaborative document
- Add containers: [`get_text`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_text), [`get_list`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_list), [`get_map`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_map), [`get_tree`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_tree), [`get_movable_list`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_movable_list), [`get_counter` (feature "counter")](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_counter)
- Listen to changes: [`subscribe`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.subscribe) or [`subscribe_root`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.subscribe_root) - React to document/container modifications
- Export/Import state: [`export`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.export) and [`import`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.import) - Save and load documents

### Real-time Collaboration

- Sync between peers: [`export(ExportMode::updates(&vv))`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.export) + [`import`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.import) - Exchange incremental updates (see [`ExportMode::updates`](https://docs.rs/loro/latest/loro/enum.ExportMode.html#method.updates))
- Stream updates: [`subscribe_local_update`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.subscribe_local_update) - Send changes over WebSocket/WebRTC
- Set unique peer ID: [`set_peer_id`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.set_peer_id) - Ensure each client has a unique identifier
- Handle conflicts: Automatic - All Loro data types are CRDTs that merge concurrent edits

### Rich Text Editing

- Create rich text: [`get_text`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_text) - Initialize a collaborative text container
- Edit text: [`LoroText::insert`](https://docs.rs/loro/latest/loro/struct.LoroText.html#method.insert), [`LoroText::delete`](https://docs.rs/loro/latest/loro/struct.LoroText.html#method.delete), [`LoroText::apply_delta`](https://docs.rs/loro/latest/loro/struct.LoroText.html#method.apply_delta)
- Apply formatting: [`LoroText::mark`](https://docs.rs/loro/latest/loro/struct.LoroText.html#method.mark) - Add bold, italic, links, custom styles
- Track cursor positions: [`LoroText::get_cursor`](https://docs.rs/loro/latest/loro/struct.LoroText.html#method.get_cursor) + [`LoroDoc::get_cursor_pos`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_cursor_pos) - Stable positions across edits
- Configure styles: [`config_text_style`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.config_text_style) / [`config_default_text_style`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.config_default_text_style) - Define expand behavior for marks

### Data Structures

- Ordered lists: [`get_list`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_list) - Arrays with [`push`](https://docs.rs/loro/latest/loro/struct.LoroList.html#method.push), [`insert`](https://docs.rs/loro/latest/loro/struct.LoroList.html#method.insert), [`delete`](https://docs.rs/loro/latest/loro/struct.LoroList.html#method.delete)
- Key-value maps: [`get_map`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_map) - Objects with [`insert`](https://docs.rs/loro/latest/loro/struct.LoroMap.html#method.insert), [`get`](https://docs.rs/loro/latest/loro/struct.LoroMap.html#method.get), [`delete`](https://docs.rs/loro/latest/loro/struct.LoroMap.html#method.delete)
- Mergeable map-key children: [`ensure_mergeable_text`](https://docs.rs/loro/latest/loro/struct.LoroMap.html#method.ensure_mergeable_text), [`ensure_mergeable_map`](https://docs.rs/loro/latest/loro/struct.LoroMap.html#method.ensure_mergeable_map), and related `ensure_mergeable_*` methods - Lazy child containers that converge when peers create the same map-key child concurrently
- Hierarchical trees: [`get_tree`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_tree) - Trees with [`create`](https://docs.rs/loro/latest/loro/struct.LoroTree.html#method.create), [`mov`](https://docs.rs/loro/latest/loro/struct.LoroTree.html#method.mov), [`mov_to`](https://docs.rs/loro/latest/loro/struct.LoroTree.html#method.mov_to)
- Reorderable lists: [`get_movable_list`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_movable_list) - Drag-and-drop with [`mov`](https://docs.rs/loro/latest/loro/struct.LoroMovableList.html#method.mov), [`set`](https://docs.rs/loro/latest/loro/struct.LoroMovableList.html#method.set)
- Counters: [`get_counter` (feature "counter")](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_counter) - Distributed counters with [`increment`](https://docs.rs/loro/latest/loro/struct.LoroCounter.html#method.increment)

### Ephemeral State & Presence

- Ephemeral key-value store: [`loro::awareness::EphemeralStore`](https://docs.rs/loro/latest/loro/awareness/struct.EphemeralStore.html) - Timestamped, last-write-wins store for transient presence data (cursors, selections, online status)
- Per-key timeouts: Configure inactivity timeouts with [`EphemeralStore::new`](https://docs.rs/loro/latest/loro/awareness/struct.EphemeralStore.html#method.new); expired entries are skipped by [`encode`](https://docs.rs/loro/latest/loro/awareness/struct.EphemeralStore.html#method.encode)/[`encode_all`](https://docs.rs/loro/latest/loro/awareness/struct.EphemeralStore.html#method.encode_all) and removed by [`remove_outdated`](https://docs.rs/loro/latest/loro/awareness/struct.EphemeralStore.html#method.remove_outdated)
- Sync & subscriptions: Exchange payloads with [`encode`](https://docs.rs/loro/latest/loro/awareness/struct.EphemeralStore.html#method.encode) and [`apply`](https://docs.rs/loro/latest/loro/awareness/struct.EphemeralStore.html#method.apply), and listen via [`subscribe_local_updates`](https://docs.rs/loro/latest/loro/awareness/struct.EphemeralStore.html#method.subscribe_local_updates) (local update bytes) or [`subscribe`](https://docs.rs/loro/latest/loro/awareness/struct.EphemeralStore.html#method.subscribe) (merged local/import/timeout events)
- Cursor sharing: Share stable text positions across edits using [`LoroText::get_cursor`](https://docs.rs/loro/latest/loro/struct.LoroText.html#method.get_cursor)

### Version Control & History

- Undo/redo: [`UndoManager`](https://docs.rs/loro/latest/loro/struct.UndoManager.html) - Local undo of user’s own edits
- Time travel: [`checkout`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.checkout) to any [`Frontiers`](https://docs.rs/loro/latest/loro/enum.Frontiers.html) - Debug or review history
- Version tracking: [`oplog_vv`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.oplog_vv), [`state_frontiers`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.state_frontiers), [`VersionVector`](https://docs.rs/loro/latest/loro/struct.VersionVector.html)
- Fork documents: [`fork`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.fork) or [`fork_at`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.fork_at) - Create branches for experimentation
- Merge branches: [`import`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.import) - Combine changes from forked documents

### Performance & Storage

- Incremental updates: [`export(ExportMode::updates(&their_vv))`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.export) - Send only changes (see [`ExportMode::updates`](https://docs.rs/loro/latest/loro/enum.ExportMode.html#method.updates))
- Compact history: [`export(ExportMode::Snapshot)`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.export) - Full state with compressed history (see [`ExportMode::Snapshot`](https://docs.rs/loro/latest/loro/enum.ExportMode.html#variant.Snapshot))
- Shallow snapshots: [`export(ExportMode::shallow_snapshot(&frontiers))`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.export) - State without partial history (see [`ExportMode::shallow_snapshot`](https://docs.rs/loro/latest/loro/enum.ExportMode.html#method.shallow_snapshot))

## Documentation

- Start with the [Rust API docs for `LoroDoc`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html) (container management, versioning, import/export, events)
  That page hosts examples and details for most important methods you’ll use day-to-day.
- [Loro Website](https://loro.dev) for more details and guides
- [Loro Examples](https://github.com/loro-dev/loro-examples) for more examples and guides

## Getting Started

Add to your `Cargo.toml`:

```toml
[dependencies]
loro = "^1"
```

### LoroDoc quick tour

- Containers: [`get_text`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_text), [`get_map`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_map), [`get_list`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_list), [`get_movable_list`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_movable_list), [`get_tree`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_tree)
- Import/Export: [`export(ExportMode::…)`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.export), [`import`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.import), [`from_snapshot`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.from_snapshot)
- Versioning: [`oplog_vv`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.oplog_vv), [`state_frontiers`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.state_frontiers), [`checkout`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.checkout)/[`try_checkout_to_latest`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.try_checkout_to_latest), [`revert_to`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.revert_to), [`fork`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.fork)
- Events: [`subscribe`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.subscribe), [`subscribe_root`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.subscribe_root), [`subscribe_local_update`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.subscribe_local_update) (send deltas to peers)
- Paths/JSON: [`get_path_to_container`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_path_to_container), [`get_deep_value`](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.get_deep_value) / [`ToJson`](https://docs.rs/loro/latest/loro/trait.ToJson.html) (`to_json_value()`), optional [`jsonpath` (feature)](https://docs.rs/loro/latest/loro/struct.LoroDoc.html#method.jsonpath)

Optional cargo features:

```toml
[dependencies]
loro = { version = "^1", features = ["jsonpath"] }
```

## Quick Examples

1) Local edits, change events, and two-peer sync

```rust
use loro::{LoroDoc, ExportMode};
use std::sync::Arc;

let a = LoroDoc::new();
let b = LoroDoc::new();

// Listen for container diffs on `a`
let _changes = a.subscribe_root(Arc::new(|e| {
    println!("changed containers: {}", e.events.len());
}));

a.get_text("text").insert(0, "Hello, Loro!").unwrap();
a.commit(); // events fire on commit/export/import/checkout

// Sync via export/import (send `updates` via your transport)
let updates = a.export(ExportMode::all_updates()).unwrap();
b.import(&updates).unwrap();

assert_eq!(a.get_deep_value(), b.get_deep_value());
```

2) Time travel and revert

```rust
use loro::LoroDoc;

let doc = LoroDoc::new();
let text = doc.get_text("text");
text.insert(0, "Hello").unwrap();
let v0 = doc.state_frontiers();

text.insert(5, ", world").unwrap();
assert_eq!(text.to_string(), "Hello, world");

// Time travel to v0 (read-only)
doc.checkout(&v0).unwrap();
assert_eq!(text.to_string(), "Hello");

// Return to latest and revert
doc.try_checkout_to_latest().unwrap();
doc.revert_to(&v0).unwrap();
assert_eq!(text.to_string(), "Hello");
```
