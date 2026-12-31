---
"loro-crdt": patch
---

Fix importing a tree move of a node that has no create in the history, as written by versions before 1.0.0-beta.5. With a subscriber the import panicked and left the document unusable, and without one the metadata imported with the node could be missing from the document (#1487).
