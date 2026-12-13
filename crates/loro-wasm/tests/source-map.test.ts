import { readFileSync } from "node:fs";
import { SourceMap } from "node:module";
import { expect, it } from "vitest";

it.each(["web", "browser", "bundler", "nodejs"])(
  "keeps %s source map positions within the generated JavaScript",
  (target) => {
    const script = new URL(`../${target}/index.js`, import.meta.url);
    const lines = readFileSync(script, "utf8").split(/\r?\n/);
    const sourceMap = new SourceMap(
      JSON.parse(readFileSync(new URL("index.js.map", script), "utf8")),
    );
    const last = sourceMap.findEntry(Number.MAX_SAFE_INTEGER, Number.MAX_SAFE_INTEGER);
    if (!("generatedLine" in last)) {
      throw new Error(`${target}/index.js.map did not return a final mapping`);
    }
    expect(last.generatedLine).toBeGreaterThanOrEqual(0);
    expect(last.generatedLine).toBeLessThan(lines.length);

    for (const [line, text] of lines.entries()) {
      // Look past the end of the line to find its last mapping.
      const entry = sourceMap.findEntry(line, Number.MAX_SAFE_INTEGER);
      // A line without mappings can resolve to an entry on an earlier line.
      if (!("generatedLine" in entry) || entry.generatedLine !== line) continue;

      expect(
        entry.generatedColumn,
        `${target}/index.js.map points outside generated line ${line + 1}`,
      ).toBeLessThanOrEqual(text.length);
    }
  },
);
