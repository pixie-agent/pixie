// The frontend has no test runner (the project's tests are Rust unit tests);
// this runs the pure-function checks under scripts/tests with Node's own
// `node:test`. Usage: `node scripts/tests/run.mjs` (exit code 1 on failure)
import { readdirSync } from "node:fs";
import { spawnSync } from "node:child_process";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = (name) => fileURLToPath(new URL(name, import.meta.url));
// 交给 node ESM 机器的值不能是 Windows 裸路径：--import 的值和测试文件被 loader
// 当模块说明符解析，`D:\…` 会读成 'd:' 协议（CI 实测 ERR_UNSUPPORTED_ESM_URL_SCHEME，
// 六个测试文件全部加载失败）。--import 给 file:// URL；测试文件给相对 cwd、
// 正斜杠的路径——它既是合法的 --test 文件参数，也是合法的相对模块说明符，
// 哪条路解析都通。POSIX 上两种形式都一直兼容。
const asFileUrl = (p) => pathToFileURL(p).href;
const relFromCwd = (p) => path.relative(process.cwd(), p).split(path.sep).join("/");

// Every *.test.ts next to this runner.
const dir = new URL(".", import.meta.url);
const files = readdirSync(dir)
  .filter((name) => name.endsWith(".test.ts"))
  .sort()
  .map((name) => relFromCwd(here(`./${name}`)));

const run = spawnSync(
  process.execPath,
  ["--import", asFileUrl(here("./register.mjs")), "--test", ...files],
  { stdio: "inherit" },
);
process.exit(run.status ?? 1);
