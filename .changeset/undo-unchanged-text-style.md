---
"loro-crdt": patch
---

Undoing a text style leaves other style keys and ranges alone. This prevents formatting from spreading to a collaborator's text. Undo also preserves a collaborator's later changes on characters restored after a deletion, including when recording was paused or an edit's origin was excluded.

Undo now targets the right characters when a subscriber edits the document or previews an older version while processing an import.
