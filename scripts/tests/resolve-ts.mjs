// Loader for the pure-frontend checks: lets Node (which strips the type
// annotations itself) resolve the app's extensionless relative imports the
// way Vite does. Used by `scripts/tests/run.mjs` only — nothing here is
// bundled into the app.
export async function resolve(specifier, context, next) {
  try {
    return await next(specifier, context);
  } catch (err) {
    if (specifier.startsWith(".") || specifier.startsWith("/")) {
      return next(`${specifier}.ts`, context);
    }
    throw err;
  }
}
