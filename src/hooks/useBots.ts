import { useState, useEffect, useCallback } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { Bot } from "../types";

/**
 * Thin hook over the bot Tauri commands. Bots are conversational entities
 * (persona + chat) — CRUD only, no scheduling: timed work lives in
 * ScheduledTask (`useScheduledTasks`).
 */
export function useBots() {
  const [bots, setBots] = useState<Bot[]>([]);

  const refresh = useCallback(async () => {
    try {
      setBots(await invoke<Bot[]>("list_bots"));
    } catch (e) {
      console.error("useBots load failed", e);
    }
  }, []);

  useEffect(() => {
    const t = window.setTimeout(() => { void refresh(); }, 0);
    return () => window.clearTimeout(t);
  }, [refresh]);

  const create = useCallback(
    async (input: {
      name: string;
      avatar?: string | null;
      persona: string;
      workspace: string;
      engine: Bot["engine"];
    }) => {
      const bot = await invoke<Bot>("create_bot", {
        bot: {
          id: "",
          name: input.name,
          avatar: input.avatar ?? null,
          persona: input.persona,
          workspace: input.workspace,
          engine: input.engine,
          created_at: "",
        },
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

  return { bots, refresh, create, update, remove };
}
