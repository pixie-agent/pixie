// Installs the resolver for the pure-frontend checks (see resolve-ts.mjs).
// Loaded with `--import` so Node's test runner passes it on to the child
// process that runs each test file.
import { register } from "node:module";

register(new URL("./resolve-ts.mjs", import.meta.url));
