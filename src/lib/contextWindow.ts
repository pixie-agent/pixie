import type { AgentEngineId } from "../types";

/**
 * Static context window (tokens) for the builtin engine (Anthropic models
 * default to 200k, with the "[1m]" suffix marking 1M-context variants). ACP
 * agents report their real window via usage_update, so this returns null for
 * them — and when the window is unknown the indicator is hidden.
 */
export function contextWindowFor(
  engine: AgentEngineId | undefined,
  model?: string,
): number | null {
  if (engine !== "builtin") return null;
  if (model && model.includes("[1m]")) return 1_000_000;
  return 200_000;
}
