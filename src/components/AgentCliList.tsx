import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { AcpAgentConfig, AgentEngineId, EngineStatus } from "../types";
import { engineInstallState, isCliEngine } from "../types";
import { engineLabel } from "../lib/i18nFormat";
import { useTranslation } from "../hooks/useTranslation";

export interface AgentCliListProps {
  /** Engine grid from `check_engines_available` (null while loading). One row
   *  per ACP registry agent; `builtin` is skipped. */
  statuses: EngineStatus[] | null;
  /** Engines known ready (probe or persisted memory) — a cached-ready agent
   *  is not asked to log in again. */
  readyEngineIds: AgentEngineId[];
  /** Agents with a readiness probe in flight: the only state that renders as
   *  "checking". A not-yet-probed agent is "not checked" instead — probes are
   *  lazy, so nothing is coming on its own. */
  probingEngineIds: Set<string>;
  /** Current registry, for re-enabling a disabled agent in place. */
  agents: AcpAgentConfig[];
  onAgentsChanged: () => Promise<unknown>;
  onInstall: (engine: AgentEngineId) => Promise<{ success: boolean; output: string }>;
  onLogin: (engine: AgentEngineId) => Promise<string | null>;
  onRedetect: (engine: AgentEngineId) => Promise<void>;
}

const chipCls = (tone: "ok" | "warn" | "muted" | "accent") =>
  `shrink-0 text-[10px] px-2 py-0.5 rounded-lg whitespace-nowrap ${
    tone === "ok"
      ? "bg-emerald-500/15 text-emerald-300"
      : tone === "warn"
        ? "bg-amber-500/15 text-amber-300"
        : tone === "accent"
          ? "bg-[var(--accent)]/15 text-[var(--accent)]"
          : "bg-[var(--bg-tertiary)] text-[var(--text-secondary)]"
  }`;

const actionCls =
  "shrink-0 text-[11px] px-2.5 py-1 rounded-lg bg-[var(--accent)] text-white disabled:opacity-40 disabled:cursor-not-allowed";
const ghostCls =
  "shrink-0 text-[11px] px-2.5 py-1 rounded-lg text-[var(--text-secondary)] hover:text-[var(--text-primary)] border border-[var(--border-color)]";

/** Where the agent came from, in the UI language; `undefined` for a status
 *  without one (older backend). */
function sourceLabel(source: string | undefined, t: (key: string) => string): string | undefined {
  const key = source && SOURCE_LABEL_KEYS[source];
  return key ? t(key) : undefined;
}

/** Max installer output kept for the error box; the rest is noise. */
const MAX_OUTPUT_CHARS = 2000;

function clip(text: string): string {
  return text.length > MAX_OUTPUT_CHARS ? `${text.slice(0, MAX_OUTPUT_CHARS)}…` : text;
}

/**
 * Settings → ACP Agents: one row per agent CLI with its live state —
 * installed / not installed / needs login / ready — and the action that
 * moves it forward: one-click install (reuses `install_engine`), login
 * (`engine_login`), detect (first probe) or re-detect. Rows follow the
 * registry order — the owner's agents first, the bundled entries last — each
 * tagged with where it came from; the recommended agent (Claude Code) keeps
 * its badge so a user with nothing installed has an obvious path.
 *
 * State is read from the engine grid, never cached: an install refreshes the
 * grid (and the backend invalidates its login-shell PATH cache), so the row
 * flips as soon as the CLI is detected.
 */
const SOURCE_LABEL_KEYS: Record<string, string> = {
  builtin: "settings.acpSourceBuiltin",
  catalog: "settings.acpSourceCatalog",
  custom: "settings.acpSourceCustom",
};

export default function AgentCliList({
  statuses,
  readyEngineIds,
  probingEngineIds,
  agents,
  onAgentsChanged,
  onInstall,
  onLogin,
  onRedetect,
}: AgentCliListProps) {
  const { t } = useTranslation();
  const [installing, setInstalling] = useState<string | null>(null);
  const [installCommand, setInstallCommand] = useState<string | null>(null);
  const [installError, setInstallError] = useState<{ id: string; text: string } | null>(null);
  /** Login flow started (browser/terminal in the user's hands). */
  const [loginPending, setLoginPending] = useState<string | null>(null);
  /** Backend message when the flow could not be started (interactive-only). */
  const [loginHint, setLoginHint] = useState<{ id: string; text: string } | null>(null);
  const [busy, setBusy] = useState<string | null>(null);

  const rows = (statuses ?? []).filter((s) => isCliEngine(s.id));

  const install = async (s: EngineStatus) => {
    if (!s.install_command) return;
    setInstalling(s.id);
    setInstallCommand(s.install_command);
    setInstallError(null);
    try {
      const res = await onInstall(s.id as AgentEngineId);
      if (!res.success) {
        setInstallError({ id: s.id, text: res.output || t("settings.acpInstallFailed") });
      }
    } catch (e) {
      setInstallError({ id: s.id, text: String(e) });
    } finally {
      setInstalling(null);
      setInstallCommand(null);
    }
  };

  /** Fire-and-forget in the backend: the browser flow is now in the user's
   *  hands; the row keeps a "re-detect when done" hint. An agent that only
   *  signs in interactively returns an instruction instead — show that. */
  const login = async (s: EngineStatus) => {
    setLoginHint(null);
    const message = await onLogin(s.id as AgentEngineId);
    if (message) {
      setLoginHint({ id: s.id, text: message });
    } else {
      setLoginPending(s.id);
    }
  };

  const enable = async (s: EngineStatus) => {
    const key = s.id.startsWith("acp/") ? s.id.slice(4) : s.id;
    const next = agents.map((a) => (a.key === key ? { ...a, enabled: true } : a));
    setBusy(s.id);
    try {
      await invoke("save_acp_agents", { agents: next });
      await onAgentsChanged();
    } catch (e) {
      setInstallError({ id: s.id, text: String(e) });
    } finally {
      setBusy(null);
    }
  };

  if (statuses === null) {
    return (
      <p className="text-xs text-[var(--text-secondary)]">{t("settings.acpChecking")}</p>
    );
  }

  return (
    <div className="space-y-2">
      {rows.map((s) => {
        const id = s.id as AgentEngineId;
        const name = s.display_name || engineLabel(id, t);
        const ready = readyEngineIds.includes(id);
        const probing = probingEngineIds.has(s.id);
        const state = engineInstallState(s, ready, probing);
        const isInstalling = installing === s.id;
        const busyHere = busy === s.id || probing;
        const canInstall = !!s.install_command && state === "not-installed";
        // Without a known login command the row can only re-detect.
        const canLogin = state === "needs-login" && !!s.login_command;
        // "Check" starts the first probe for an installed, never-probed agent;
        // a settled non-ready state offers a re-detect instead.
        const canDetect = state === "unchecked";
        const showRedetect =
          state === "needs-login" || state === "error" || loginPending === s.id;
        const source = sourceLabel(s.source, t);

        return (
          <div
            key={s.id}
            className="flex items-start gap-3 rounded-xl border border-[var(--border-color)] bg-[var(--bg-primary)] p-3"
            title={s.error ?? s.probe_error ?? undefined}
          >
            <span className="w-4 h-4 mt-0.5 shrink-0 rounded bg-sky-500/20 text-sky-300 grid place-items-center text-[9px] font-mono">
              {name.slice(0, 1).toUpperCase()}
            </span>
            <div className="min-w-0 flex-1">
              <div className="flex flex-wrap items-center gap-2">
                <span className="text-sm font-medium text-[var(--text-primary)] truncate">
                  {name}
                </span>
                {s.recommended && (
                  <span className={chipCls("accent")}>{t("settings.acpRecommended")}</span>
                )}
                {source && <span className={chipCls("muted")}>{source}</span>}
                {state === "ready" && <span className={chipCls("ok")}>{t("settings.acpReady")}</span>}
                {state === "checking" && <span className={chipCls("muted")}>{t("settings.acpChecking")}</span>}
                {state === "unchecked" && <span className={chipCls("muted")}>{t("settings.acpUnchecked")}</span>}
                {state === "needs-login" && <span className={chipCls("warn")}>{t("settings.acpNeedsLogin")}</span>}
                {state === "not-installed" && <span className={chipCls("warn")}>{t("engines.notInstalled")}</span>}
                {state === "disabled" && <span className={chipCls("muted")}>{t("settings.acpDisabled")}</span>}
                {state === "error" && (
                  <span className={chipCls("warn")} title={s.probe_error ?? undefined}>
                    {t("common.error")}
                  </span>
                )}
              </div>
              {/* Not installed: the command the button will run (or the manual
                  hint below). Otherwise the resolved CLI path. The full
                  detection error rides on the row's tooltip. */}
              {state === "not-installed" ? (
                s.install_command && (
                  <p className="text-[10px] text-[var(--text-secondary)] mt-0.5 font-mono break-all">
                    {s.install_command}
                  </p>
                )
              ) : (
                s.path && (
                  <p className="text-[10px] text-[var(--text-secondary)] mt-0.5 break-all">
                    {s.path}
                  </p>
                )
              )}
              {isInstalling && (
                <p className="text-[10px] text-[var(--text-secondary)] mt-1 font-mono break-all">
                  {t("settings.acpInstalling")} {installCommand}
                </p>
              )}
              {installError?.id === s.id && (
                <pre className="mt-1 max-h-28 overflow-auto rounded-lg bg-[var(--bg-secondary)] border border-[var(--border-color)] p-2 text-[10px] text-red-300 whitespace-pre-wrap break-all">
                  {t("settings.acpInstallFailed")}: {clip(installError.text)}
                </pre>
              )}
              {state === "not-installed" && !s.install_command && (
                <p className="text-[10px] text-[var(--text-secondary)] mt-1">
                  {t("settings.acpInstallManual")}
                </p>
              )}
              {loginPending === s.id && s.login_command && (
                <p className="text-[10px] text-[var(--text-secondary)] mt-1">
                  {t("settings.acpLoginPending", { command: s.login_command })}
                </p>
              )}
              {loginHint?.id === s.id && (
                <p className="text-[10px] text-[var(--text-secondary)] mt-1">{loginHint.text}</p>
              )}
            </div>
            <div className="shrink-0 flex items-center gap-1.5">
              {state === "disabled" && (
                <button
                  type="button"
                  disabled={busy === s.id}
                  onClick={() => void enable(s)}
                  className={actionCls}
                >
                  {t("settings.acpEnable")}
                </button>
              )}
              {canDetect && (
                <button
                  type="button"
                  disabled={probing}
                  onClick={() => {
                    setBusy(s.id);
                    void onRedetect(id).finally(() => setBusy(null));
                  }}
                  className={ghostCls}
                  title={t("settings.acpDetectHint")}
                >
                  {t("settings.acpDetect")}
                </button>
              )}
              {canInstall && (
                <button
                  type="button"
                  disabled={installing !== null}
                  onClick={() => void install(s)}
                  className={actionCls}
                >
                  {isInstalling ? t("settings.acpInstalling") : t("settings.acpInstall")}
                </button>
              )}
              {canLogin && (
                <button
                  type="button"
                  disabled={busyHere}
                  onClick={() => void login(s)}
                  className={actionCls}
                >
                  {t("settings.acpLogin")}
                </button>
              )}
              {showRedetect && (
                <button
                  type="button"
                  disabled={busyHere}
                  onClick={() => {
                    setBusy(s.id);
                    setLoginPending(null);
                    void onRedetect(id).finally(() => setBusy(null));
                  }}
                  className={ghostCls}
                >
                  {t("settings.acpRedetect")}
                </button>
              )}
            </div>
          </div>
        );
      })}
      {rows.length === 0 && (
        <p className="text-xs text-[var(--text-secondary)]">{t("settings.acpNoAgents")}</p>
      )}
    </div>
  );
}
