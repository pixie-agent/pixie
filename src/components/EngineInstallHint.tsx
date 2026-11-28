import { useState } from "react";
import type { AgentEngineId, EngineStatus } from "../types";
import { engineInstallState } from "../types";
import { engineLabel } from "../lib/i18nFormat";
import { useTranslation } from "../hooks/useTranslation";

export interface EngineInstallHintProps {
  /** Engine the hint is about: picked in the switcher but not installed, or
   *  the conversation's own engine whose CLI went missing. */
  engine: AgentEngineId;
  /** Its status row (null only before the grid loaded). */
  status: EngineStatus | undefined;
  /** Engines known ready (probe or persisted memory). */
  readyEngineIds: AgentEngineId[];
  /** The "no agent CLI installed yet" reminder points at this engine. */
  isReminder: boolean;
  onInstall: (engine: AgentEngineId) => Promise<{ success: boolean; output: string }>;
  onLogin: (engine: AgentEngineId) => Promise<string | null>;
  /** Re-run the readiness probe — the "done" step after a login started here. */
  onRedetect?: (engine: AgentEngineId) => Promise<void>;
  onOpenSettings: () => void;
  /** Pixie without an API key: open Settings with its environment block
   *  expanded — the one action of the "not configured" row. */
  onConfigure?: () => void;
  onDismiss: () => void;
}

/** Max installer output kept for the inline error. */
const MAX_OUTPUT_CHARS = 600;

/**
 * Contextual, non-blocking install hint under the composer: "X 未安装" with
 * an action — one-click install (reuses `install_engine`), login when the CLI
 * is there but not signed in, or a jump to Settings. No modal: it is a row
 * the user can dismiss.
 */
export default function EngineInstallHint({
  engine,
  status,
  readyEngineIds,
  isReminder,
  onInstall,
  onLogin,
  onRedetect,
  onOpenSettings,
  onConfigure,
  onDismiss,
}: EngineInstallHintProps) {
  const { t } = useTranslation();
  const [installing, setInstalling] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [loginStarted, setLoginStarted] = useState(false);
  const [redetecting, setRedetecting] = useState(false);

  const redetect = async () => {
    if (!onRedetect) return;
    setRedetecting(true);
    try {
      await onRedetect(engine);
    } finally {
      setRedetecting(false);
      setLoginStarted(false);
    }
  };
  /** Backend instruction when the login could not be started. */
  const [loginHint, setLoginHint] = useState<string | null>(null);

  const name = status?.display_name || engineLabel(engine, t);
  const state = engineInstallState(status, readyEngineIds.includes(engine));
  const canInstall = state === "not-installed" && !!status?.install_command;
  const canLogin = state === "needs-login" && !!status?.login_command;
  // Pixie is compiled in: nothing to install, only an API key to configure.
  const needsConfig = state === "unconfigured";

  const install = async () => {
    if (!canInstall) return;
    setInstalling(true);
    setError(null);
    try {
      const res = await onInstall(engine);
      if (!res.success) {
        setError(res.output || t("settings.acpInstallFailed"));
      }
    } catch (e) {
      setError(String(e));
    } finally {
      setInstalling(false);
    }
  };

  const login = async () => {
    const message = await onLogin(engine);
    if (message) {
      setLoginHint(message);
    } else {
      setLoginStarted(true);
    }
  };

  const message = isReminder
    ? t("inputBar.noAgentInstalled", { name })
    : state === "needs-login"
      ? t("inputBar.engineNeedsLogin", { name })
      : needsConfig
        ? t("inputBar.engineNotConfigured", { name })
        : t("inputBar.engineNotInstalled", { name });

  return (
    <div className="mt-1 px-1 flex flex-wrap items-center gap-1.5 text-[11px] text-[var(--text-secondary)]">
      <span className="inline-flex items-center gap-1">{message}</span>
      {needsConfig && (
        <button
          type="button"
          onClick={onConfigure ?? onOpenSettings}
          className="px-2 py-0.5 rounded-md bg-[var(--accent)] text-white"
        >
          {t("inputBar.engineConfigure")}
        </button>
      )}
      {canInstall && (
        <button
          type="button"
          disabled={installing}
          onClick={() => void install()}
          className="px-2 py-0.5 rounded-md bg-[var(--accent)] text-white disabled:opacity-40"
        >
          {installing ? t("settings.acpInstalling") : t("settings.acpInstall")}
        </button>
      )}
      {canLogin && (
        <button
          type="button"
          disabled={loginStarted}
          onClick={() => void login()}
          className="px-2 py-0.5 rounded-md bg-[var(--accent)] text-white disabled:opacity-40"
        >
          {t("settings.acpLogin")}
        </button>
      )}
      {loginStarted && onRedetect && (
        <button
          type="button"
          disabled={redetecting}
          onClick={() => void redetect()}
          className="px-2 py-0.5 rounded-md border border-[var(--border-color)] hover:text-[var(--text-primary)] disabled:opacity-40"
        >
          {redetecting ? t("settings.acpChecking") : t("settings.acpRedetect")}
        </button>
      )}
      {/* Not configured: the row's one action is Configure, so the plain
          Settings link is not repeated next to it. */}
      {!needsConfig && (
        <button
          type="button"
          onClick={onOpenSettings}
          className="px-2 py-0.5 rounded-md border border-[var(--border-color)] hover:text-[var(--text-primary)]"
        >
          {t("inputBar.goToSettings")}
        </button>
      )}
      {error && (
        <span
          className="text-red-300 max-w-[420px] truncate"
          title={error.slice(0, MAX_OUTPUT_CHARS)}
        >
          {t("settings.acpInstallFailed")}
        </span>
      )}
      {loginStarted && status?.login_command && (
        <span className="text-[10px]">
          {t("settings.acpLoginPending", { command: status.login_command })}
        </span>
      )}
      {loginHint && <span className="text-[10px]">{loginHint}</span>}
      <button
        type="button"
        onClick={onDismiss}
        aria-label={t("common.dismiss")}
        title={t("common.dismiss")}
        className="p-1 rounded-md hover:text-[var(--text-primary)]"
      >
        <svg width="10" height="10" viewBox="0 0 14 14" fill="none">
          <path d="M3 3l8 8M11 3l-8 8" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
        </svg>
      </button>
    </div>
  );
}
