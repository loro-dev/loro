---
"loro-crdt": patch
---

`mark`/`unmark` now snap UTF-16 or UTF-8 positions inside a Unicode code point to the enclosing code point boundaries (rounding `start` down and `end` up). Before, such a mark was accepted locally as a zero-length style whose update other peers could not import.
