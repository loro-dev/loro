import { describe, expect, test } from "vitest";

import { LoroDoc, LoroText } from "../src/index";

/**
 * A local insert takes, per key, what its displayed neighbours and their
 * expand settings imply, whatever anchors lie between them
 * (loro-dev/loro#1240). Same cases as Rust's
 * `crates/loro/tests/richtext_insert_styles.rs`.
 */
type Expand = "before" | "after" | "both" | "none";

const docWith = (peer: number, styles: Record<string, Expand>): LoroDoc => {
  const doc = new LoroDoc();
  doc.setPeerId(peer);
  doc.configTextStyle(
    Object.fromEntries(Object.entries(styles).map(([k, expand]) => [k, { expand }])),
  );
  return doc;
};

describe("local insert styles (#1240)", () => {
  test("shape 1: unmarked both-expanding highlight does not come back", () => {
    const doc = docWith(1, { hl: "both" });
    const t = doc.getText("t");
    t.insert(0, "ab");
    doc.commit();
    t.mark({ start: 0, end: 2 }, "hl", true);
    doc.commit();
    t.unmark({ start: 0, end: 2 }, "hl");
    doc.commit();
    t.insert(0, "X");
    t.insert(3, "Y");
    expect(t.toDelta()).toEqual([{ insert: "XabY" }]);
  });

  test("shape 1: typing where the only styled char was deleted is plain", () => {
    for (const expand of ["both", "none", "after", "before"] as const) {
      const doc = docWith(1, { hl: expand });
      const t = doc.getText("t");
      t.insert(0, "abc");
      t.mark({ start: 1, end: 2 }, "hl", true);
      doc.commit();
      t.delete(1, 1);
      t.insert(1, "X");
      expect(t.toDelta()).toEqual([{ insert: "aXc" }]);
    }
  });

  test("shape 2: left edge of an unstyled hole follows expand", () => {
    const run = (key: string, expand: Expand) => {
      const doc = docWith(1, { [key]: expand });
      const t = doc.getText("t");
      t.insert(0, "abc");
      doc.commit();
      t.mark({ start: 0, end: 3 }, key, true);
      doc.commit();
      t.unmark({ start: 1, end: 2 }, key);
      doc.commit();
      t.insert(1, "X");
      return t.toDelta();
    };
    expect(run("link", "none")).toEqual([
      { insert: "a", attributes: { link: true } },
      { insert: "Xb" },
      { insert: "c", attributes: { link: true } },
    ]);
    expect(run("bold", "after")).toEqual([
      { insert: "aX", attributes: { bold: true } },
      { insert: "b" },
      { insert: "c", attributes: { bold: true } },
    ]);
  });

  test("shape 3: split marks with one value behave like one mark", () => {
    for (const split of [true, false]) {
      const doc = docWith(1, { link: "none" });
      const t = doc.getText("t");
      t.insert(0, "ab");
      if (split) {
        t.mark({ start: 0, end: 1 }, "link", "u");
        t.mark({ start: 1, end: 2 }, "link", "u");
      } else {
        t.mark({ start: 0, end: 2 }, "link", "u");
      }
      doc.commit();
      t.insert(1, "X");
      expect(t.toDelta()).toEqual([{ insert: "aXb", attributes: { link: "u" } }]);
    }
  });

  test("shape 4: concurrent styles at one boundary, independent of anchor order", () => {
    const config = { bold: "after", sup: "before" } as const;
    const run = (k1: string, k2: string) => {
      const d1 = docWith(1, config);
      d1.getText("t").insert(0, "y");
      d1.commit();
      const d2 = docWith(2, config);
      d2.import(d1.export({ mode: "snapshot" }));
      d1.getText("t").mark({ start: 0, end: 1 }, k1, true);
      d1.commit();
      d2.getText("t").mark({ start: 0, end: 1 }, k2, true);
      d2.commit();
      d1.import(d2.export({ mode: "update", from: d1.oplogVersion() }));
      d1.getText("t").insert(0, "X");
      d1.commit();
      const d3 = docWith(3, config);
      d3.import(d1.export({ mode: "snapshot" }));
      expect(d3.getText("t").toDelta()).toEqual(d1.getText("t").toDelta());
      return d1.getText("t").toDelta();
    };
    const expected = [
      { insert: "X", attributes: { sup: true } },
      { insert: "y", attributes: { bold: true, sup: true } },
    ];
    expect(run("bold", "sup")).toEqual(expected);
    expect(run("sup", "bold")).toEqual(expected);
  });

  test("detached text follows the same rule", () => {
    const t = new LoroText();
    t.insert(0, "abc");
    t.mark({ start: 0, end: 3 }, "bold", true);
    t.unmark({ start: 1, end: 2 }, "bold");
    t.insert(1, "X");
    expect(t.toDelta()).toEqual([
      { insert: "aX", attributes: { bold: true } },
      { insert: "b" },
      { insert: "c", attributes: { bold: true } },
    ]);
  });

  test("the run closing the left winner still sees the older style", () => {
    const doc = docWith(1, { link: "none" });
    const t = doc.getText("t");
    t.insert(0, "abcd");
    doc.commit();
    t.mark({ start: 0, end: 4 }, "link", 1);
    doc.commit();
    t.mark({ start: 0, end: 2 }, "link", 2);
    doc.commit();
    t.insert(2, "X");
    doc.commit();
    expect(t.toDelta()).toEqual([
      { insert: "ab", attributes: { link: 2 } },
      { insert: "X" },
      { insert: "cd", attributes: { link: 1 } },
    ]);
  });

  test("several corrective marks each cover exactly the new text", () => {
    // Per key, the newer mark ends between `b` and `c` while the older one
    // covers both, so every key needs an unmark over the new text. Each mark
    // adds anchors; the next one must still cover exactly the new text.
    for (const [prefix, typed] of [
      ["", "X"],
      ["😀", "s"],
      ["", "XYZ"],
      ["😀", "😀t"],
    ] as const) {
      const doc = docWith(1, { a: "none", b: "none" });
      const t = doc.getText("t");
      t.insert(0, `${prefix}abcd`);
      doc.commit();
      const n = prefix.length;
      for (const key of ["a", "b"]) {
        t.mark({ start: n, end: n + 4 }, key, 1);
        t.mark({ start: n, end: n + 2 }, key, 2);
      }
      doc.commit();
      t.insert(n + 2, typed);
      doc.commit();
      const expected = [
        ...(prefix === "" ? [] : [{ insert: prefix }]),
        { insert: "ab", attributes: { a: 2, b: 2 } },
        { insert: typed },
        { insert: "cd", attributes: { a: 1, b: 1 } },
      ];
      expect(t.toDelta()).toEqual(expected);
      const replica = docWith(2, { a: "none", b: "none" });
      replica.import(doc.export({ mode: "snapshot" }));
      expect(replica.getText("t").toDelta()).toEqual(expected);
    }
  });

  test("corrective mark and unmark together cover exactly the new text", () => {
    // `s` expands before, so the new text takes `c`'s sup 1 while link
    // (expand none) must be dropped: one mark and one unmark.
    const doc = docWith(1, { link: "none", sup: "before" });
    const t = doc.getText("t");
    t.insert(0, "abcd");
    doc.commit();
    t.mark({ start: 0, end: 4 }, "link", 1);
    t.mark({ start: 0, end: 2 }, "link", 2);
    t.mark({ start: 2, end: 4 }, "sup", 1);
    doc.commit();
    t.insert(2, "XY");
    doc.commit();
    expect(t.toDelta()).toEqual([
      { insert: "ab", attributes: { link: 2 } },
      { insert: "XY", attributes: { sup: 1 } },
      { insert: "cd", attributes: { link: 1, sup: 1 } },
    ]);
  });

  test("typed text takes what its displayed neighbours imply (random)", () => {
    const styles: [string, Expand][] = [
      ["b", "after"],
      ["l", "none"],
      ["s", "before"],
      ["h", "both"],
    ];
    const config = Object.fromEntries(styles) as Record<string, Expand>;
    type Attrs = Record<string, unknown>;
    // The attributes of each displayed character, from `toDelta`.
    // The attributes of each displayed character, from `toDelta` (the text
    // is ASCII, so one UTF-16 unit per character).
    const perChar = (t: ReturnType<LoroDoc["getText"]>): Attrs[] => {
      const ans: Attrs[] = [];
      for (const d of t.toDelta() as { insert?: string; attributes?: Attrs }[]) {
        for (let i = 0; i < (d.insert ?? "").length; i += 1) ans.push(d.attributes ?? {});
      }
      return ans;
    };
    const implied = (left: Attrs | undefined, right: Attrs | undefined): Attrs => {
      const ans: Attrs = {};
      for (const key of new Set([
        ...Object.keys(left ?? {}),
        ...Object.keys(right ?? {}),
      ])) {
        const l = left?.[key];
        const r = right?.[key];
        const expand = config[key]!;
        if (
          l !== undefined &&
          r !== undefined &&
          JSON.stringify(l) === JSON.stringify(r)
        ) {
          ans[key] = l;
        } else if (l !== undefined && (expand === "after" || expand === "both")) {
          ans[key] = l;
        } else if (r !== undefined && (expand === "before" || expand === "both")) {
          ans[key] = r;
        }
      }
      return ans;
    };
    let seed = 0x2545f491;
    const next = (n: number): number => {
      seed ^= seed << 13;
      seed ^= seed >>> 17;
      seed ^= seed << 5;
      return (seed >>> 0) % n;
    };
    for (let round = 0; round < 600; round += 1) {
      const doc = docWith(1, config);
      const t = doc.getText("t");
      t.insert(0, "abcdefgh");
      for (let step = 0, steps = 1 + next(10); step < steps; step += 1) {
        const len = t.length;
        if (len < 2) {
          t.insert(0, "xyz");
          continue;
        }
        const start = next(len);
        const end = start + 1 + next(len - start);
        const key = styles[next(styles.length)]![0];
        const op = next(5);
        if (op === 0) t.unmark({ start, end }, key);
        else if (op === 1) t.delete(start, Math.min(end - start, 2));
        else if (op === 2) t.insert(start, "pq");
        else t.mark({ start, end }, key, next(3));
        doc.commit();
      }
      const before = perChar(t);
      const pos = next(before.length + 1);
      t.insert(pos, "X");
      doc.commit();
      // `round` and `pos` name the failing case.
      expect({ round, pos, attributes: perChar(t)[pos] }).toEqual({
        round,
        pos,
        attributes: implied(before[pos - 1], before[pos]),
      });
    }
  });

  test("a style start without its end covers nothing (forkAt an op-level version)", () => {
    // Rust's `unclosed_style_start_does_not_cover_insert_gaps`: the fork holds
    // the unmark's start (op 8) but not its end, so `cd` keeps link 1 and `X`
    // typed between `b` (link 2) and `c` (link 1) is not linked.
    const doc = docWith(1, { l: "none" });
    const t = doc.getText("t");
    t.insert(0, "abcd");
    t.mark({ start: 0, end: 4 }, "l", 1);
    t.mark({ start: 0, end: 2 }, "l", 2);
    doc.commit();
    t.unmark({ start: 2, end: 4 }, "l");
    doc.commit();
    const fork = doc.forkAt([{ peer: "1", counter: 8 }]);
    fork.setPeerId(3);
    fork.configTextStyle({ l: { expand: "none" } });
    expect(fork.getText("t").toDelta()).toEqual([
      { insert: "ab", attributes: { l: 2 } },
      { insert: "cd", attributes: { l: 1 } },
    ]);
    fork.getText("t").insert(2, "X");
    fork.commit();
    expect(fork.getText("t").toDelta()).toEqual([
      { insert: "ab", attributes: { l: 2 } },
      { insert: "X" },
      { insert: "cd", attributes: { l: 1 } },
    ]);
    // Once the unmark's end arrives, the fork converges with the source.
    fork.import(doc.export({ mode: "update", from: fork.oplogVersion() }));
    doc.import(fork.export({ mode: "update", from: doc.oplogVersion() }));
    expect(fork.getText("t").toDelta()).toEqual(doc.getText("t").toDelta());
    expect(doc.getText("t").toDelta()).toEqual([
      { insert: "ab", attributes: { l: 2 } },
      { insert: "Xcd" },
    ]);
  });

  test("typing next to many anchors is not quadratic in their number", () => {
    // Many marks of one key on `a` leave that many end anchors after it.
    // Typing there resolved every gap's whole cover, which made one
    // keystroke quadratic in the number of anchors. 8x the marks: linear
    // work (inserted text inherits every covering style) takes ~8x the time,
    // quadratic ~64x.
    const typingMs = (expand: Expand, marks: number, after: string): number => {
      const doc = docWith(1, { k: expand });
      const t = doc.getText("t");
      t.insert(0, `a${after}`);
      for (let i = 0; i < marks; i += 1) t.mark({ start: 0, end: 1 }, "k", i);
      doc.commit();
      let best = Infinity;
      for (let run = 0; run < 3; run += 1) {
        const started = performance.now();
        for (let i = 0; i < 5; i += 1) t.insert(1, "X");
        best = Math.min(best, performance.now() - started);
        t.delete(1, 5);
      }
      return best;
    };
    for (const [expand, after] of [
      ["after", ""],
      ["none", ""],
      ["none", "b"],
      ["before", "b"],
    ] as const) {
      const small = typingMs(expand, 150, after);
      const large = typingMs(expand, 1_200, after);
      // `expand` and `after` name the failing case.
      expect({ expand, after, fast: large / Math.max(small, 0.05) < 24 }).toEqual({
        expand,
        after,
        fast: true,
      });
    }
  }, 60_000);
});
