---
"loro-crdt": patch
---

`exportJsonInIdSpan` returns `null` for `null` values, like `exportJsonUpdates` does. It returned `undefined`, and `JSON.stringify` drops such keys: a map entry or movable list item set to `null`, `{ a: null }` and `unmark` lost their value. The text then failed to import or was imported without the key, and `{ a: null }` gave the same hash as `{}`. Hashes of changes with such a value, including every `unmark`, are different now. A `null` directly inside a list keeps its hash.
