import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { createServer } from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const packageDir = path.resolve(__dirname, "..");
const caseDir = path.join(packageDir, ".tmp", "cloudflare-worker");
const expectedSmokeJson = { map: { text: "mergeable-smoke" } };
const expectedSmokeJsonLiteral = JSON.stringify(expectedSmokeJson);

function findFreePort(start = 43500) {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.once("error", (error) => {
      if (error.code === "EADDRINUSE") {
        findFreePort(start + 1).then(resolve, reject);
      } else {
        reject(error);
      }
    });
    server.listen(start, "127.0.0.1", () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

async function runWorkerd() {
  if (!existsSync(caseDir)) {
    throw new Error(
      "Missing generated case cloudflare-worker. Run `pnpm --dir examples/bundler-smoke-tests run test:workerd` from the repo root.",
    );
  }

  const port = await findFreePort();
  const child = spawn(
    "pnpm",
    ["exec", "wrangler", "dev", "--local", "--ip", "127.0.0.1", "--port", String(port)],
    {
      cwd: caseDir,
      stdio: ["ignore", "pipe", "pipe"],
      env: { ...process.env },
    },
  );

  const logs = [];
  const collect = (chunk) => logs.push(chunk.toString());
  child.stdout.on("data", collect);
  child.stderr.on("data", collect);

  let exited = false;
  child.once("exit", (code, signal) => {
    exited = true;
    logs.push(`\n[wrangler exited code=${code} signal=${signal}]\n`);
  });

  const url = `http://127.0.0.1:${port}/`;
  const deadline = Date.now() + 60_000;
  let lastError;

  try {
    while (Date.now() < deadline) {
      if (exited) {
        throw new Error(`wrangler dev exited early:\n${logs.join("")}`);
      }
      try {
        const response = await fetch(url);
        const bodyText = await response.text();
        if (response.status !== 200) {
          throw new Error(`HTTP ${response.status}: ${bodyText}`);
        }
        const parsed = JSON.parse(bodyText);
        if (JSON.stringify(parsed) !== expectedSmokeJsonLiteral) {
          throw new Error(
            `Unexpected workerd response JSON: ${JSON.stringify(parsed)}`,
          );
        }
        console.log(
          `ok cloudflare-worker   workerd http://127.0.0.1:${port}/ body=${JSON.stringify(parsed)}`,
        );
        return;
      } catch (error) {
        lastError = error;
      }
      await new Promise((resolve) => setTimeout(resolve, 300));
    }

    throw new Error(
      `Timed out waiting for workerd at ${url}: ${lastError?.message ?? "unknown error"}\n${logs.join("")}`,
    );
  } finally {
    if (!exited) {
      child.kill("SIGTERM");
      await new Promise((resolve) => child.once("exit", resolve));
    }
  }
}

runWorkerd().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
