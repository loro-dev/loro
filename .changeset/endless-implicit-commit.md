---
"loro-crdt": patch
---

fix: `export`, `import`, `checkout` and other calls that commit first no longer hang when a subscriber writes a new value for every event, and commits no longer crawl while a callback waits for a lock that the committing thread holds
