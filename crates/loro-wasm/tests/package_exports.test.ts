import path from "node:path";
import { fileURLToPath } from "node:url";
import * as esbuild from "esbuild";
import { describe, expect, it } from "vitest";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const packageRoot = path.resolve(__dirname, "..");

async function bundleLoroEntry(
  conditions: string[],
  platform: esbuild.Platform = "neutral",
  specifier = "loro-crdt",
) {
  const result = await esbuild.build({
    absWorkingDir: packageRoot,
    stdin: {
      contents: `import { LoroDoc } from "${specifier}"; export { LoroDoc };`,
      resolveDir: packageRoot,
      loader: "js",
    },
    bundle: true,
    write: false,
    metafile: true,
    format: "esm",
    platform,
    mainFields: ["module", "main"],
    conditions,
    loader: {
      ".wasm": "empty",
    },
  });

  const inputs = Object.keys(result.metafile.inputs).map((input) =>
    input.replace(/\\/g, "/"),
  );
  const code = result.outputFiles.map((file) => file.text).join("\n");
  return { inputs, code };
}

describe("loro-crdt package exports", () => {
  it("resolves workerd + worker + browser conditions to bundler entry without browser XHR loader", async () => {
    const { inputs, code } = await bundleLoroEntry([
      "workerd",
      "worker",
      "browser",
    ]);

    expect(inputs).toContain("bundler/index.js");
    expect(inputs).toContain("bundler/loro_wasm.js");
    expect(inputs.some((input) => input.startsWith("browser/"))).toBe(false);
    expect(code).not.toContain("XMLHttpRequest");
  });

  it("resolves worker + browser conditions to bundler entry without browser XHR loader", async () => {
    const { inputs, code } = await bundleLoroEntry(["worker", "browser"]);

    expect(inputs).toContain("bundler/index.js");
    expect(inputs).toContain("bundler/loro_wasm.js");
    expect(inputs.some((input) => input.startsWith("browser/"))).toBe(false);
    expect(code).not.toContain("XMLHttpRequest");
  });

  it("keeps browser production condition mapped to browser entry", async () => {
    const { inputs } = await bundleLoroEntry(["browser"], "browser");

    expect(inputs).toContain("browser/index.js");
    expect(inputs).toContain("browser/loro_wasm.js");
    expect(inputs.some((input) => input.startsWith("bundler/"))).toBe(false);
  });

  it("keeps browser development condition mapped to bundler entry", async () => {
    const { inputs } = await bundleLoroEntry(
      ["browser", "development"],
      "browser",
    );

    expect(inputs).toContain("bundler/index.js");
    expect(inputs).toContain("bundler/loro_wasm.js");
    expect(inputs.some((input) => input.startsWith("browser/"))).toBe(false);
  });

  it("keeps node conditions mapped to nodejs entry", async () => {
    for (const conditions of [
      ["node", "import"],
      ["node", "require"],
    ]) {
      const { inputs } = await bundleLoroEntry(conditions, "node");

      expect(inputs).toContain("nodejs/index.js");
      expect(inputs.some((input) => input.startsWith("browser/"))).toBe(false);
      expect(inputs.some((input) => input.startsWith("bundler/"))).toBe(false);
    }
  });
});

describe("loro-crdt/min package exports", () => {
  it("resolves workerd + worker + browser conditions to min bundler entry", async () => {
    const { inputs, code } = await bundleLoroEntry(
      ["workerd", "worker", "browser"],
      "neutral",
      "loro-crdt/min",
    );

    expect(inputs).toContain("min/bundler/index.js");
    expect(inputs).toContain("min/bundler/loro_wasm.js");
    expect(inputs.some((input) => input.startsWith("min/browser/"))).toBe(false);
    expect(code).not.toContain("XMLHttpRequest");
  });

  it("resolves worker + browser conditions to min bundler entry", async () => {
    const { inputs, code } = await bundleLoroEntry(
      ["worker", "browser"],
      "neutral",
      "loro-crdt/min",
    );

    expect(inputs).toContain("min/bundler/index.js");
    expect(inputs).toContain("min/bundler/loro_wasm.js");
    expect(inputs.some((input) => input.startsWith("min/browser/"))).toBe(false);
    expect(code).not.toContain("XMLHttpRequest");
  });

  it("keeps browser production condition mapped to min browser entry", async () => {
    const { inputs } = await bundleLoroEntry(["browser"], "browser", "loro-crdt/min");

    expect(inputs).toContain("min/browser/index.js");
    expect(inputs).toContain("min/browser/loro_wasm.js");
    expect(inputs.some((input) => input.startsWith("min/bundler/"))).toBe(false);
  });

  it("keeps browser development condition mapped to min bundler entry", async () => {
    const { inputs } = await bundleLoroEntry(
      ["browser", "development"],
      "browser",
      "loro-crdt/min",
    );

    expect(inputs).toContain("min/bundler/index.js");
    expect(inputs).toContain("min/bundler/loro_wasm.js");
    expect(inputs.some((input) => input.startsWith("min/browser/"))).toBe(false);
  });

  it("keeps node conditions mapped to min nodejs entry", async () => {
    for (const conditions of [
      ["node", "import"],
      ["node", "require"],
    ]) {
      const { inputs } = await bundleLoroEntry(conditions, "node", "loro-crdt/min");

      expect(inputs).toContain("min/nodejs/index.js");
      expect(inputs.some((input) => input.startsWith("min/browser/"))).toBe(false);
      expect(inputs.some((input) => input.startsWith("min/bundler/"))).toBe(false);
    }
  });
});
