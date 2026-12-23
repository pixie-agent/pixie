import { botInitial, nameHue } from "../lib/humans";

const SIZES = {
  /** Inline, inside a line of text. */
  xs: "w-5 h-5 text-xs",
  /** Sidebar rows and chips. */
  sm: "w-7 h-7 text-lg",
  /** Cards' meta rows. */
  md: "w-10 h-10 text-2xl",
  /** Home cards. */
  lg: "w-16 h-16 text-5xl",
  /** Chat start screen and wizard preview. */
  xl: "w-20 h-20 text-6xl",
} as const;

/**
 * A digital human's avatar: its emoji (or short glyph) on a disc tinted with a
 * color derived from its name, or — when it has no glyph — the first letter
 * of its name on the same disc. The tint is stable per name, so the same
 * digital human looks the same everywhere and across restarts.
 *
 * Always decorative (`aria-hidden`): the name is rendered as text next to it
 * wherever it appears.
 */
export default function BotAvatar({
  name,
  avatar,
  size = "sm",
  className = "",
}: {
  name: string;
  avatar?: string | null;
  size?: keyof typeof SIZES;
  className?: string;
}) {
  const glyph = (avatar ?? "").trim();
  const hue = nameHue(name);
  return (
    <span
      aria-hidden="true"
      style={{
        backgroundColor: `hsl(${hue} 70% 55% / 0.18)`,
        boxShadow: `inset 0 0 0 1px hsl(${hue} 70% 60% / 0.4)`,
      }}
      className={`inline-flex shrink-0 items-center justify-center rounded-full leading-none select-none ${SIZES[size]} ${className}`}
    >
      {glyph ? (
        <span className="leading-none">{glyph}</span>
      ) : (
        <span className="font-semibold leading-none" style={{ color: `hsl(${hue} 65% 50%)` }}>
          {botInitial(name)}
        </span>
      )}
    </span>
  );
}
