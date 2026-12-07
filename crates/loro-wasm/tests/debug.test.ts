import { afterEach, describe, expect, it } from "vitest";
import { LoroDoc, setDebug } from "../bundler/index";

describe("setDebug performance timings", () => {
  afterEach(() => {
    performance.clearMarks();
    performance.clearMeasures();
  });

  it("emits performance.measure entries for debug tracing spans", () => {
    setDebug();
    performance.clearMarks();
    performance.clearMeasures();

    const doc = new LoroDoc();
    doc.setPeerId("1");
    doc.getText("t").insert(0, "hello");
    doc.commit();
    const snapshot = doc.export({ mode: "snapshot" });
    const doc2 = new LoroDoc();
    doc2.import(snapshot);

    const measures = performance.getEntriesByType("measure");
    expect(measures.length).toBeGreaterThan(0);

    doc2.free();
    doc.free();
  });
});
