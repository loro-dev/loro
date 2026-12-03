---
"loro-crdt": patch
---

`mark`/`unmark` now reject UTF-16 or UTF-8 positions inside a character, like `insert`/`delete` already do. Before, such a mark was accepted locally but produced an update other peers could not import.
