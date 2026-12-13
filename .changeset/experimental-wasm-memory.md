---
"loro-crdt": minor
---

Use compact plain text pages, smaller transaction buffers and segmented snapshot output in the standard WASM package. Single-threaded WASM reads snapshots of at least 4 MiB in blocks from a private JS buffer. Use `LoroDoc.fromSnapshotPaged(bytes, true)` to transfer a dedicated buffer, or keep using `fromSnapshot(bytes)` to retain ownership.

Repeated large document and container reads can now reuse private JS templates automatically. This trades JS memory and setup time for faster repeated reads. Each result remains independently mutable. Use `setJsonCacheEnabled(false)` to disable caching on a handle. The experimental Node document pool for keeping inactive documents in a local temporary file remains opt-in. Pooled root reads keep the document resident until nested callbacks return or throw.

Stream cold history when building indexes, checking out old versions or merging concurrent updates. Resolve recent concurrent map writes from a bounded range of history when possible. Keep newly encoded blocks of paged documents in private JS buffers and move cold state there after bursts of imports. Large string and binary map writes can start a new history block and use host storage even in a new document.

Adapt the amount of decoded history retained per peer during checkout. This reduces repeated decoding when many authors take turns editing, while keeping the same estimated replay cache budget.

Read historical map values in storage order across all affected maps during checkout and concurrent imports. Avoid extra copies of decoded maps during large JSON reads. Keep accepting plain byte arrays in the JavaScript `fromSnapshot` API.

Use segmented output for full and shallow snapshots. Avoid decoding superseded large values when saving a snapshot. Allow `text.push()` through the same handle during `text.iter()`.
