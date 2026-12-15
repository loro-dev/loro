#!/usr/bin/env node
// Fast static guardrails for Loro's unified low-memory architecture and repo docs.
// Run via `pnpm check-guardrails` or in CI (`.github/workflows/rust.yml`).

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const errors = [];

const IGNORE_DIRS = new Set([
  ".git",
  "target",
  "node_modules",
  "bundler",
  "browser",
  "nodejs",
  "web",
  "base64",
  "dist",
  "pkg",
]);

function walk(dir, visit) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (IGNORE_DIRS.has(entry.name)) continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      walk(full, visit);
    } else {
      visit(full, entry);
    }
  }
}

// 1. Ensure `feature = "low-memory"` conditional compilation gates are never
// re-introduced in Rust sources (`low-memory` in Cargo.toml is strictly a
// no-op semver compatibility feature; low-memory behavior is always enabled).
const lowMemoryCfgRe = /feature\s*=\s*"low-memory"/;

walk(path.join(root, "crates"), (full, entry) => {
  if (!entry.name.endsWith(".rs")) return;
  const rel = path.relative(root, full);
  const text = fs.readFileSync(full, "utf8");
  if (lowMemoryCfgRe.test(text)) {
    errors.push(
      `${rel}: forbidden \`feature = "low-memory"\` gate re-introduced`,
    );
  }
});

// 2. Ensure every `AGENTS.md` has a valid sibling `CLAUDE.md -> AGENTS.md` symlink.
walk(root, (full, entry) => {
  if (entry.name !== "AGENTS.md") return;
  const dir = path.dirname(full);
  const claudePath = path.join(dir, "CLAUDE.md");
  const relDir = path.relative(root, dir) || ".";
  let stat;
  try {
    stat = fs.lstatSync(claudePath);
  } catch {
    errors.push(`${relDir}: missing \`CLAUDE.md\` symlink to \`AGENTS.md\``);
    return;
  }
  if (!stat.isSymbolicLink()) {
    errors.push(`${relDir}/CLAUDE.md: expected symlink to \`AGENTS.md\``);
    return;
  }
  const target = fs.readlinkSync(claudePath);
  if (target !== "AGENTS.md") {
    errors.push(
      `${relDir}/CLAUDE.md: symlink points to \`${target}\`, expected \`AGENTS.md\``,
    );
  }
});

if (errors.length > 0) {
  console.error("Memory/repo guardrail checks failed:");
  for (const err of errors) {
    console.error(`  - ${err}`);
  }
  process.exit(1);
}

console.log("All memory & repo static guardrails passed.");
