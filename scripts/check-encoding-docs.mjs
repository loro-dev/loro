#!/usr/bin/env node
// Fast offline static guardrails for `docs/encoding.md`.
// Verifies that every relative file link resolves to an existing repository
// file and that no fragile `Cargo.lock#L` line-number anchors are present.
// Run via `node scripts/check-encoding-docs.mjs` or in CI (`.github/workflows/rust.yml`).

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const docPath = path.join(root, "docs", "encoding.md");
const docRel = path.relative(root, docPath);
const docDir = path.dirname(docPath);
const errors = [];

if (!fs.existsSync(docPath)) {
  console.error(`Encoding doc guardrail check failed: missing ${docRel}`);
  process.exit(1);
}

const text = fs.readFileSync(docPath, "utf8");
const lines = text.split(/\r?\n/);

const markdownLinkRe = /!?\[[^\]]*\]\(([^)\s]+)(?:\s+"[^"]*")?\)/g;
const cargoLockLineAnchorRe = /Cargo\.lock#L/i;

let inFence = false;
let checkedLinks = 0;

for (let i = 0; i < lines.length; i++) {
  const line = lines[i];
  const lineNo = i + 1;

  if (/^\s*```/.test(line)) {
    inFence = !inFence;
    continue;
  }
  if (inFence) continue;

  if (cargoLockLineAnchorRe.test(line)) {
    errors.push(
      `${docRel}:${lineNo}: fragile \`Cargo.lock#L\` line-number anchor is forbidden; use an unanchored \`Cargo.lock\` reference with crate name and version`,
    );
  }

  for (const match of line.matchAll(markdownLinkRe)) {
    const rawTarget = match[1];
    if (
      /^(?:https?:|mailto:)/i.test(rawTarget) ||
      rawTarget.startsWith("#")
    ) {
      continue;
    }

    checkedLinks++;
    const filePart = rawTarget.split("#")[0].split("?")[0];
    if (!filePart) continue;

    const resolved = path.resolve(docDir, filePart);
    const relToRoot = path.relative(root, resolved);
    if (relToRoot.startsWith("..") || path.isAbsolute(relToRoot)) {
      errors.push(
        `${docRel}:${lineNo}: relative link \`${rawTarget}\` escapes repository root`,
      );
      continue;
    }

    if (!fs.existsSync(resolved)) {
      errors.push(
        `${docRel}:${lineNo}: broken relative link \`${rawTarget}\` (resolved to \`${relToRoot}\`)`,
      );
    }
  }
}

if (errors.length > 0) {
  console.error("Encoding doc guardrail checks failed:");
  for (const err of errors) {
    console.error(`  - ${err}`);
  }
  process.exit(1);
}

console.log(
  `Encoding doc guardrails passed (${checkedLinks} relative links verified in ${docRel}).`,
);
