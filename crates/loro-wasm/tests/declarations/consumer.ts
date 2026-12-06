import { EphemeralStoreWasm, LoroDoc } from "loro-crdt";

// Check every published entry's declarations without loading its runtime.
import "loro-crdt/bundler";
import "loro-crdt/nodejs";
import "loro-crdt/web";
import "loro-crdt/browser";
import "loro-crdt/base64";
import { LoroDoc as MinLoroDoc } from "loro-crdt/min";
import "loro-crdt/min/bundler";
import "loro-crdt/min/nodejs";
import "loro-crdt/min/web";
import "loro-crdt/min/browser";
import "loro-crdt/min/base64";

// Issue #1179's consumer, plus the three affected public APIs.
const doc = new LoroDoc();
doc.getText("text").insert(0, "Hello");
console.log(doc.toJSON());

doc.toJsonWithReplacer((key, value) => {
  if (typeof key === "number") {
    key.toFixed();
  } else {
    key.toUpperCase();
  }
  return value;
});
doc.getText("text").iter((span: string): boolean => span.length > 0);
const store = new EphemeralStoreWasm(1000);
const removed: void = store.removeOutdated();

// Verify slim min declarations keep core APIs while omitting jsonpath & json-schema.
const minDoc = new MinLoroDoc();
minDoc.getText("text").insert(0, "Min");
console.log(minDoc.toJSON());
// @ts-expect-error JSONPath is omitted from loro-crdt/min
minDoc.JSONPath("$");
// @ts-expect-error exportJsonUpdates is omitted from loro-crdt/min
minDoc.exportJsonUpdates();
