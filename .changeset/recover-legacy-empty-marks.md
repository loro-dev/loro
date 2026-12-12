---
"loro-crdt": patch
---

Recover documents and updates from older Loro versions that recorded an empty style when a selection split a character (#1370). Import keeps the original text, formatting and later edits. Readers that reject the old style still need to upgrade.
