---
"loro-crdt": patch
---

Preserve a collaborator's formatting or style removal when undoing several local formatting changes in succession.
Avoid redundant marks that could override a concurrent edit when both peers choose the same formatting. Keep redo working across equal styles and respect marks made while tracking is paused or excluded.
