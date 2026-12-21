import type { ScheduleSpec } from "../types";

/**
 * Translate a 5-field cron expression onto one of Pixie's ScheduleSpec types,
 * for the "import an agent-created cron job into a Pixie scheduled task"
 * flow. Returns null when the expression has no Pixie equivalent (monthly,
 * yearly, arbitrary lists/steps) — the UI disables Import for those.
 *
 * Supported subset (the shapes agents actually emit for "every day/weekday/
 * every N minutes/hours" requests):
 *   `m h * * *`     → daily_time
 *   `m h * * 1-5`   → weekdays_time
 *   star-slash-n `* * * *`   → every_n_minutes (step in the minute field)
 *   `0 ` star-slash-n `* * *` → every_n_hours (step in the hour field)
 */
export function cronToSpec(expr: string): ScheduleSpec | null {
  const parts = expr.trim().split(/\s+/);
  if (parts.length !== 5) return null;
  const [min, hour, dom, mon, dow] = parts;

  if (/^\d+$/.test(min) && /^\d+$/.test(hour) && dom === "*" && mon === "*") {
    const h = Number(hour);
    const m = Number(min);
    if (h > 23 || m > 59) return null;
    if (dow === "*") return { type: "daily_time", hour: h, minute: m };
    if (dow === "1-5") return { type: "weekdays_time", hour: h, minute: m };
    return null;
  }

  const everyMin = min.match(/^\*\/(\d+)$/);
  if (everyMin && hour === "*" && dom === "*" && mon === "*" && dow === "*") {
    const n = Number(everyMin[1]);
    return n >= 1 ? { type: "every_n_minutes", minutes: n } : null;
  }

  const everyHour = hour.match(/^\*\/(\d+)$/);
  if (everyHour && min === "0" && dom === "*" && mon === "*" && dow === "*") {
    const n = Number(everyHour[1]);
    return n >= 1 ? { type: "every_n_hours", hours: n } : null;
  }

  return null;
}
