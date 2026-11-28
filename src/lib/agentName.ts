/** How an agent is named in the UI. Mirrors the backend's
 *  `engine::acp::tidy_agent_name`, so a name is spelled the same way whether
 *  it arrives through the registry (`label`) or the status grid
 *  (`display_name`). */

/** Transport suffixes a display name may end with. How an agent is reached
 *  (a CLI, the ACP protocol) is not part of its name: "Kiro CLI" / "pi ACP"
 *  read as two different kinds of thing next to "Claude Code". */
const NAME_TRANSPORT_SUFFIXES = [" acp", "(acp)", " cli", "(cli)", "-cli", "-acp"];

/** One suffix removed from the end of a name (case-insensitive), else the
 *  name unchanged. */
function stripTransportSuffix(name: string): string {
  const lower = name.toLowerCase();
  const suffix = NAME_TRANSPORT_SUFFIXES.find((s) => lower.endsWith(s));
  return suffix ? name.slice(0, name.length - suffix.length) : name;
}

/** The name an agent is shown under: every trailing transport suffix removed
 *  ("pi ACP" → "pi", "Kiro CLI" → "Kiro", "Crow (CLI)" → "Crow"), repeatedly
 *  ("Foo CLI ACP" → "Foo"), with surrounding whitespace trimmed. A name that
 *  is nothing but a suffix ("CLI") is kept whole rather than emptied. Pure;
 *  the stored label is never rewritten. */
export function tidyAgentName(label: string): string {
  const trimmed = label.trim();
  let name = trimmed;
  for (let next = stripTransportSuffix(name); next !== name; next = stripTransportSuffix(name)) {
    name = next.trimEnd();
  }
  return name || trimmed;
}
