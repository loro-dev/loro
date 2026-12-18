import { walk } from "https://deno.land/std@0.224.0/fs/mod.ts";

const DIRS_TO_SCAN = [
  "./nodejs",
  "./bundler",
  "./browser",
  "./web",
];
const FILES_TO_PROCESS = ["index.js", "index.d.ts"];

async function replaceInFile(filePath: string) {
  try {
    let content = await Deno.readTextFile(filePath);

    // Replace various import/require patterns for 'loro-wasm'
    const isWebIndexJs =
      filePath.includes("web") && filePath.endsWith("index.js");
    const target = isWebIndexJs ? "./loro_wasm.js" : "./loro_wasm";

    content = content.replace(/from ["']loro-wasm["']/g, `from "${target}"`);
    content = content.replace(
      /require\(["']loro-wasm["']\)/g,
      `require("${target}")`,
    );
    content = content.replace(
      /import\(["']loro-wasm["']\)/g,
      `import("${target}")`,
    );

    if (
      filePath.endsWith("index.js") &&
      !filePath.includes("nodejs") &&
      !filePath.includes("base64")
    ) {
      content = await injectExplicitWasmReexports(content, filePath, target);
    }

    await Deno.writeTextFile(filePath, content);
    console.log(`✓ Processed: ${filePath}`);
  } catch (error) {
    console.error(`Error processing ${filePath}:`, error);
  }
}

async function injectExplicitWasmReexports(
  content: string,
  filePath: string,
  target: string,
): Promise<string> {
  const marker = "loro-explicit-wasm-reexports";
  if (content.includes(marker)) {
    return content;
  }

  const dir = filePath.slice(0, filePath.lastIndexOf("/"));
  const wasmBgPath = `${dir}/loro_wasm_bg.js`;
  const wasmPath = `${dir}/loro_wasm.js`;
  const exportSource = await readFirstExisting([wasmBgPath, wasmPath]);
  const names = extractExportNames(exportSource.content);
  if (names.length === 0) {
    throw new Error(`Could not find WASM exports in ${exportSource.path}`);
  }

  const explicitExports = names.map((name) => `  ${name},`).join("\n");
  const block = `// ${marker}\nexport {\n${explicitExports}\n} from "${target}";`;
  const sourceMapPattern = /(\n\/\/# sourceMappingURL=.*?)(\s*)$/;
  if (sourceMapPattern.test(content)) {
    return content.replace(
      sourceMapPattern,
      (_match, sourceMapComment: string, trailingWhitespace: string) =>
        `\n${block}${sourceMapComment}${trailingWhitespace}`,
    );
  }

  return `${content}\n${block}\n`;
}

async function readFirstExisting(
  paths: string[],
): Promise<{ path: string; content: string }> {
  for (const path of paths) {
    try {
      return { path, content: await Deno.readTextFile(path) };
    } catch (error) {
      if (!(error instanceof Deno.errors.NotFound)) {
        throw error;
      }
    }
  }

  throw new Error(`None of these files exist: ${paths.join(", ")}`);
}

export function extractExportNames(source: string): string[] {
  const names = new Set<string>();
  const declaration =
    /^export\s+(?:async\s+)?(?:function|class|const|let|var)\s+([A-Za-z_$][\w$]*)/gm;
  let match: RegExpExecArray | null;

  while ((match = declaration.exec(source)) != null) {
    names.add(match[1]);
  }

  const exportList = /^export\s*\{\s*([^}]+)\s*\}/gm;
  while ((match = exportList.exec(source)) != null) {
    for (const part of match[1].split(",")) {
      const name = part
        .trim()
        .split(/\s+as\s+/)
        .pop();
      if (name != null && /^[A-Za-z_$][\w$]*$/.test(name)) {
        names.add(name);
      }
    }
  }

  return [...names].sort();
}

async function transform(dir: string) {
  try {
    for await (const entry of walk(dir, {
      includeDirs: false,
      match: [/index\.(js|d\.ts)$/],
    })) {
      if (FILES_TO_PROCESS.includes(entry.name)) {
        // The path checks below expect "/" separators; Windows gives "\".
        await replaceInFile(entry.path.replaceAll("\\", "/"));
      }
    }
  } catch (error) {
    console.error(`Error scanning directory ${dir}:`, error);
  }
}

async function rollupBase64() {
  // On Windows the package's `rollup` is a .cmd shim, which only a shell runs.
  const rollupArgs = ["--config", "./rollup.base64.config.mjs"];
  const command =
    Deno.build.os === "windows"
      ? new Deno.Command("cmd", { args: ["/c", "rollup", ...rollupArgs] })
      : new Deno.Command("rollup", { args: rollupArgs });

  const { code, stdout, stderr } = await command.output();
  if (code !== 0) {
    console.error("Error running rollup base64 build:");
    console.error(new TextDecoder().decode(stdout));
    console.error(new TextDecoder().decode(stderr));
    throw new Error(`rollup base64 build failed with code ${code}`);
  }
  console.log("✓ Rollup base64 build completed successfully");

  for (const [base64Dir, bundlerDts] of [
    ["./base64", "./bundler/loro_wasm.d.ts"],
  ] as const) {
    const base64IndexPath = `${base64Dir}/index.js`;
    const content = await Deno.readTextFile(base64IndexPath);
    let nextContent = simplifyBase64WasmInitialization(
      content,
      base64IndexPath,
    );
    nextContent = patchBase64NodeRequires(nextContent, base64IndexPath);
    await Deno.writeTextFile(base64IndexPath, nextContent);
    await Deno.copyFile(bundlerDts, `${base64Dir}/loro_wasm.d.ts`);
  }
}

function simplifyBase64WasmInitialization(
  content: string,
  filePath: string,
): string {
  const startMarker =
    "// Normalize how bundlers expose the wasm module/exports.";
  const endMarkers = [
    "// End bundler wasm initialization.",
    `\n\n/**
 * @deprecated Please use LoroDoc
 */`,
  ];
  const start = content.indexOf(startMarker);
  let end = -1;
  let endLength = 0;
  if (start !== -1) {
    for (const marker of endMarkers) {
      const idx = content.indexOf(marker, start);
      if (idx !== -1) {
        end = idx;
        endLength = marker === endMarkers[0] ? marker.length : 0;
        break;
      }
    }
  }
  if (start === -1 || end === -1) {
    throw new Error(
      `Could not locate wasm initialization block while patching ${filePath}`,
    );
  }

  const replacement = `// Instantiate the inlined base64 wasm synchronously.
const wasmModuleOrInstance = rawWasm.default({
  "./loro_wasm_bg.js": imports,
});
const wasmInstance =
  wasmModuleOrInstance instanceof WebAssembly.Instance
    ? wasmModuleOrInstance
    : new WebAssembly.Instance(wasmModuleOrInstance, {
      "./loro_wasm_bg.js": imports,
    });
const wasmExports = wasmInstance.exports ?? wasmInstance;
__wbg_set_wasm(wasmExports);
// __wbindgen_start is an export of the wasm module, not of the JS glue
// namespace; checking the JS namespace would silently skip the start hook.
if (typeof wasmExports.__wbindgen_start === "function") {
  wasmExports.__wbindgen_start();
}`;

  return content.slice(0, start) + replacement + content.slice(end + endLength);
}

function patchBase64NodeRequires(content: string, filePath: string): string {
  const directRequires = `var fs = require("fs");
var path = require("path");`;
  const indirectRequires = `var nodeRequire = typeof require === "function" ? require : null;
var fs = nodeRequire && nodeRequire("fs");
var path = nodeRequire && nodeRequire("path");`;
  const browserSafeRequires = `var fs = null;
var path = null;`;

  if (content.includes(browserSafeRequires)) {
    return content;
  }

  if (content.includes(directRequires)) {
    return content.replace(directRequires, browserSafeRequires);
  }

  if (content.includes(indirectRequires)) {
    return content.replace(indirectRequires, browserSafeRequires);
  }

  throw new Error(
    `Could not locate Node require block while patching ${filePath}`,
  );
}

async function main() {
  for (const dir of DIRS_TO_SCAN) {
    await transform(dir);
  }

  await rollupBase64();
  await transform("./base64");
}

if (import.meta.main) {
  main();
}
