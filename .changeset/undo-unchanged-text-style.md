---
"loro-crdt": patch
---

Undoing or redoing a text mark no longer rewrites an unchanged neighboring style that could spread to a collaborator's text. Undo also restores earlier formatting on characters brought back by undoing a deletion.
