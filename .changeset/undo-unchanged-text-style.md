---
"loro-crdt": patch
---

Undoing or redoing a text mark no longer rewrites an unchanged neighboring style that could spread to a collaborator's text. Undo also restores earlier formatting on characters brought back by undoing a deletion. After a local edit made while recording is paused or with an excluded origin, undo now treats restored and untouched characters consistently. Undo keeps later formatting outside the style and range the step changed, even when a subscriber edits the document during sync.
