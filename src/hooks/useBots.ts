import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { Bot } from "../types";

/** What the studio sends when saving a digital human: everything but the id
 *  and creation time, which the backend assigns on create. */
export type BotInput = Omit<Bot, "id" | "created_at">;

/**
 * Thin hook over the digital-human Tauri commands (stored as `Bot`). Digital
 * humans are conversational entities (persona + chat) — CRUD only, no
 * scheduling: timed work lives in ScheduledTask (`useScheduledTasks`).
 */
export function useBots() {
  const [bots, setBots] = useState<Bot[]>([]);
  /** False until the first read of bots.json has settled, either way. Until
   *  then an empty list means "not known yet", not "no digital humans" — the
   *  UI shows a placeholder instead of "create your first". */
  const [loaded, setLoaded] = useState(false);
  /** Why the last read or write failed. The previous list is kept, so a
   *  failed refresh never blanks the sidebar. */
  const [error, setError] = useState<string | null>(null);
  /** Latest request wins: a slow earlier read must not overwrite a newer one. */
  const requestSeqRef = useRef(0);

  const refresh = useCallback(async () => {
    const seq = ++requestSeqRef.current;
    try {
      const list = await invoke<Bot[]>("list_bots");
      if (seq !== requestSeqRef.current) return;
      setBots(Array.isArray(list) ? list : []);
      setError(null);
    } catch (e) {
      console.error("useBots load failed", e);
      if (seq === requestSeqRef.current) setError(typeof e === "string" ? e : String(e));
    } finally {
      if (seq === requestSeqRef.current) setLoaded(true);
    }
  }, []);

  useEffect(() => {
    const timer = window.setTimeout(() => {
      void refresh();
    }, 0);
    return () => window.clearTimeout(timer);
  }, [refresh]);

  const create = useCallback(
    async (input: BotInput): Promise<Bot> => {
      const bot = await invoke<Bot>("create_bot", {
        bot: { ...input, id: "", created_at: "" },
      });
      await refresh();
      return bot;
    },
    [refresh]
  );

  const update = useCallback(
    async (bot: Bot) => {
      await invoke<void>("update_bot", { bot });
      await refresh();
    },
    [refresh]
  );

  const remove = useCallback(
    async (botId: string) => {
      await invoke<void>("delete_bot", { botId });
      await refresh();
    },
    [refresh]
  );

  return { bots, loaded, error, refresh, create, update, remove };
}
