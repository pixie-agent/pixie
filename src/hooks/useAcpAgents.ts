import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { allEngines, type AcpAgentConfig, type AgentEngineId } from "../types";
import { setAcpAgentLabels } from "../lib/i18nFormat";

/** App-wide "the ACP registry changed" signal. useChat listens for it to
 *  re-run check_engines_available, so a freshly enabled agent flows into
 *  engineStatuses → installedEngineIds → pickers without a restart. */
export const ACP_AGENTS_CHANGED_EVENT = "pixie:acp-agents-changed";

// Module-level singleton + subscriber set: every hook instance shares one
// registry snapshot, so an edit in Settings is visible to pickers immediately.
let cachedAgents: AcpAgentConfig[] | null = null;
const listeners = new Set<(agents: AcpAgentConfig[]) => void>();
let inFlight: Promise<AcpAgentConfig[]> | null = null;

// Startup auto-enable runs once per process: detect installed binary ACP
// agents (from the catalog) and enable them. It needs the network, so it must
// NOT hold up the first registry read — the bundled agents are in the
// registry from the backend's own startup (`load_registry`), which is what
// makes an installed agent selectable right after a cold start, offline too.
// Started on the first mount, in the background; when it finishes the
// registry is re-read, and a changed one notifies every consumer.
let autoEnableStarted = false;
function startAutoEnable(): void {
  if (autoEnableStarted) return;
  autoEnableStarted = true;
  invoke<AcpAgentConfig[]>("auto_enable_installed_acp_agents")
    // Offline (bounded catalog fetch) or a backend race: nothing was
    // added, and the re-read simply returns the registry unchanged.
    .then(() => refreshAcpAgents())
    .catch(() => undefined);
}

async function fetchAgents(): Promise<AcpAgentConfig[]> {
  try {
    const agents = await invoke<AcpAgentConfig[]>("list_acp_agents");
    return Array.isArray(agents) ? agents : [];
  } catch {
    // Backend unavailable (dev reload race): keep the previous cache —
    // empty on first load, which leaves only the builtin engine.
    return cachedAgents ?? [];
  }
}

/** Shared refresh: re-reads the registry, updates the shared cache, notifies
 *  every hook instance, and broadcasts the change event. Concurrent callers
 *  share one in-flight request. */
export async function refreshAcpAgents(): Promise<AcpAgentConfig[]> {
  if (!inFlight) {
    inFlight = fetchAgents().finally(() => {
      inFlight = null;
    });
  }
  const agents = await inFlight;
  // Order-independent signature comparison: a spurious event would make
  // useChat re-run check_engines_available, resetting every engine's auth_state
  // and re-triggering billable readiness probes. Every field that changes what
  // the backend spawns, or how it is listed, counts — a launch command edited
  // in Settings must refresh the statuses, or the row keeps the old CLI's state.
  // (env entries are sorted: object key order from the backend is not meaningful).
  const signature = (a: AcpAgentConfig) =>
    JSON.stringify([
      a.key,
      a.label,
      a.command,
      a.args ?? null,
      Object.entries(a.env ?? {}).sort(([x], [y]) => x.localeCompare(y)),
      a.enabled !== false,
    ]);
  const prevSigs = new Set((cachedAgents ?? []).map(signature));
  const nextSigs = new Set(agents.map(signature));
  const changed =
    cachedAgents === null ||
    prevSigs.size !== nextSigs.size ||
    [...nextSigs].some((s) => !prevSigs.has(s));
  cachedAgents = agents;
  for (const l of listeners) l(agents);
  if (changed) {
    window.dispatchEvent(new CustomEvent(ACP_AGENTS_CHANGED_EVENT));
  }
  return agents;
}

/**
 * Loads the backend ACP agent registry (one generic "meta-engine" entry per
 * protocol-compatible agent) and exposes the merged engine list — the builtin
 * engine plus every enabled registry agent. Registry entries are data, so new
 * engines appear without any frontend change (Zed's agent_servers model).
 *
 * State is shared module-wide: a registry edit in Settings propagates to all
 * mounted consumers on the next tick, not just the instance that saved.
 */
export function useAcpAgents() {
  const [acpAgents, setAcpAgents] = useState<AcpAgentConfig[]>(cachedAgents ?? []);

  useEffect(() => {
    const listener = (agents: AcpAgentConfig[]) => setAcpAgents(agents);
    listeners.add(listener);
    // Seed the shared label map so pickers/badges can name every agent.
    if (cachedAgents) setAcpAgentLabels(cachedAgents);
    // First consumer to mount triggers the initial load; later ones reuse it.
    if (cachedAgents === null) {
      void refreshAcpAgents();
      startAutoEnable();
    }
    return () => {
      listeners.delete(listener);
    };
  }, []);

  const refresh = useCallback(() => refreshAcpAgents(), []);

  // Registry labels feed engineLabel() wherever an agent is named.
  useEffect(() => setAcpAgentLabels(acpAgents), [acpAgents]);

  /** Builtin + ACP engines, ready for engine pickers. */
  const engines: { id: AgentEngineId; label: string }[] = allEngines(acpAgents);

  return { acpAgents, engines, refresh };
}
