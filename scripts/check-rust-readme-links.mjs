#!/usr/bin/env node
// Fast static guardrail ensuring `crates/loro/README.md` does not contain
// relative `.html` rustdoc links (which 404 on GitHub and crates.io).
// Run directly via `node scripts/check-rust-readme-links.mjs` or in CI
// (`.github/workflows/rust.yml`).

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const targetPath = process.argv[2]
  ? path.resolve(process.argv[2])
  : path.join(root, "crates", "loro", "README.md");

const relPath = path.relative(root, targetPath) || targetPath;
const text = fs.readFileSync(targetPath, "utf8");
const lines = text.split(/\r?\n/);

const hasSchemeRe = /^[a-zA-Z][a-zA-Z0-9+.-]*:/;
const htmlTargetRe = /\.html(?:$|[#?])/i;
const inlineLinkRe = /\[[^\]]*\]\(\s*<?([^)\s>]+)>?(?:\s+["'][^"']*["'])?\s*\)/g;
const refLinkRe = /^\s*\[[^\]]+\]:\s*<?(\S+?)>?(?:\s|$)/;
const htmlHrefRe = /\bhref\s*=\s*["']([^"']+)["']/gi;

function isRelativeHtmlLink(url) {
  return !hasSchemeRe.test(url) && htmlTargetRe.test(url);
}

const errors = [];
let inFence = false;
let fenceChar = "";

for (let i = 0; i < lines.length; i += 1) {
  const line = lines[i];
  const fenceMatch = line.match(/^\s*(`{3,}|~{3,})/);
  if (fenceMatch) {
    const ch = fenceMatch[1][0];
    if (!inFence) {
      inFence = true;
      fenceChar = ch;
    } else if (ch === fenceChar) {
      inFence = false;
      fenceChar = "";
    }
    continue;
  }
  if (inFence) continue;

  const lineNo = i + 1;

  for (const match of line.matchAll(inlineLinkRe)) {
    const url = match[1];
    if (isRelativeHtmlLink(url)) {
      errors.push(`${relPath}:${lineNo}: relative .html link \`${url}\``);
    }
  }

  const refMatch = line.match(refLinkRe);
  if (refMatch && isRelativeHtmlLink(refMatch[1])) {
    errors.push(`${relPath}:${lineNo}: relative .html link \`${refMatch[1]}\``);
  }

  for (const match of line.matchAll(htmlHrefRe)) {
    const url = match[1];
    if (isRelativeHtmlLink(url)) {
      errors.push(`${relPath}:${lineNo}: relative .html href \`${url}\``);
    }
  }
}

if (errors.length > 0) {
  console.error(
    `Relative .html rustdoc links found in ${relPath} (use https://docs.rs/loro/latest/loro/... instead):`,
  );
  for (const err of errors) {
    console.error(`  - ${err}`);
  }
  process.exit(1);
}

console.log(`Rust README link guardrails passed (${relPath}).`);
