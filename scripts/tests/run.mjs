// The frontend has no test runner (the project's tests are Rust unit tests);
// this runs the pure-function checks under scripts/tests with Node's own
// `node:test`. Usage: `node scripts/tests/run.mjs` (exit code 1 on failure)
import { readdirSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const here = (name) => fileURLToPath(new URL(name, import.meta.url));

// Every *.test.ts next to this runner.
const dir = new URL(".", import.meta.url);
const files = readdirSync(dir)
  .filter((name) => name.endsWith(".test.ts"))
  .sort()
  .map((name) => here(`./${name}`));

const run = spawnSync(
  process.execPath,
  ["--import", here("./register.mjs"), "--test", ...files],
  { stdio: "inherit" },
);
process.exit(run.status ?? 1);
