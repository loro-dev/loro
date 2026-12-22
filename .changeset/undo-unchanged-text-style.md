---
"loro-crdt": patch
---

Undo/redo no longer writes a text style again when its value does not change. Undoing one mark could re-mark another style sharing a boundary with it, and a collaborator's text next to it then took that style.
