import type { AgentEngineId } from "../types";
import { useTranslation } from "../hooks/useTranslation";
import { engineLabel } from "../lib/i18nFormat";

const CURSOR_ICON = new URL("../assets/engine-icons/cursor.svg", import.meta.url).href;
const CLAUDE_ICON = new URL("../assets/engine-icons/claude.svg", import.meta.url).href;
const CODEBUDDY_ICON = new URL("../assets/engine-icons/codebuddy.svg", import.meta.url).href;
const BUILTIN_ICON = new URL("../assets/engine-icons/builtin.svg", import.meta.url).href;
const CODEX_ICON = new URL("../assets/engine-icons/codex.svg", import.meta.url).href;

function engineAbbr(id: AgentEngineId): string {
  // ACP agents get their registry key's first two letters (e.g. "acp/gemini" → "Ge").
  if (id.startsWith("acp/")) {
    const key = id.slice(4);
    return key.slice(0, 2).toUpperCase() || "Ac";
  }
  return "Px";
}

function engineColorClasses(id: AgentEngineId): string {
  if (id === "builtin") return "bg-violet-500/15 text-violet-200 ring-violet-400/30";
  return "bg-sky-500/15 text-sky-200 ring-sky-400/30";
}

/** Brand icons for the ACP agents that ship with one (keyed by registry key).
 *  Other agents fall back to their two-letter abbreviation. */
const ACP_AGENT_ICONS: Record<string, string> = {
  claude: CLAUDE_ICON,
  cursor: CURSOR_ICON,
  codebuddy: CODEBUDDY_ICON,
  codex: CODEX_ICON,
};

function engineIconHref(id: AgentEngineId): string | null {
  if (id === "builtin") return BUILTIN_ICON;
  if (!id.startsWith("acp/")) return null;
  return ACP_AGENT_ICONS[id.slice(4)] ?? null;
}

export default function EngineBadge({
  engine,
  showLabel = false,
  tone = "color",
  className = "",
}: {
  engine: AgentEngineId;
  showLabel?: boolean;
  /** "color" (default) renders the engine's brand-tinted pill; "onAccent"
   *  renders a white/translucent chip for placement on a colored (accent)
   *  background where the brand tint would wash out. */
  tone?: "color" | "onAccent";
  className?: string;
}) {
  const { t } = useTranslation();
  const label = engineLabel(engine, t);
  const abbr = engineAbbr(engine);
  const colors =
    tone === "onAccent"
      ? "bg-white/15 text-white ring-white/25"
      : engineColorClasses(engine);
  const iconHref = engineIconHref(engine);
  return (
    <span
      className={`inline-flex items-center gap-0.5 px-1 py-0.5 rounded text-[9px] leading-none ring-1 ${colors} ${className}`}
      title={label}
      aria-label={label}
    >
      {iconHref ? (
        <img src={iconHref} alt="" className={tone === "onAccent" ? "w-3 h-3" : "w-2.5 h-2.5"} draggable={false} />
      ) : (
        <span className="font-mono font-semibold tracking-tight">{abbr}</span>
      )}
      {showLabel && <span className="truncate max-w-[120px]">{label}</span>}
    </span>
  );
}

