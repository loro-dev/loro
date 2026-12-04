---
"loro-crdt": patch
---

Route `workerd` and `worker` export conditions in `loro-crdt` to `./bundler/index.js` before `browser`, preventing Cloudflare Workers / `workerd` startup crashes caused by the browser synchronous `XMLHttpRequest` WASM loader.
