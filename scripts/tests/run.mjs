// The frontend has no test runner (the project's tests are Rust unit tests);
// this runs the pure-function checks under scripts/tests with Node's own
// `node:test`. Usage: `node scripts/tests/run.mjs` (exit code 1 on failure)
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const here = (name) => fileURLToPath(new URL(name, import.meta.url));

const run = spawnSync(
  process.execPath,
  ["--import", here("./register.mjs"), "--test", here("./agentName.test.ts")],
  { stdio: "inherit" },
);
process.exit(run.status ?? 1);
