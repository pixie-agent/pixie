import { useState, useEffect, useCallback, useMemo, useRef, lazy, Suspense } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useDragRegion } from "./hooks/useDragRegion";
import { useTranslation } from "./hooks/useTranslation";
import { formatShortDate } from "./lib/i18nFormat";
import { formatShortcut, shortcutMatches, type ShortcutsConfig } from "./lib/shortcuts";
import Sidebar from "./components/Sidebar";
import InputBar from "./components/InputBar";
import ConfirmDialog from "./components/ConfirmDialog";
import BotAvatar from "./components/BotAvatar";
import QueueTray from "./components/QueueTray";
import { openExternal } from "./openExternal";
import { useChat } from "./hooks/useChat";
import EngineBadge from "./components/EngineBadge";

// Lazy-load heavy panels that aren't needed on initial render or during
// workspace/conversation switches.  React renders the fallback (loading
// indicator) immediately, giving the user a responsive feel while the chunk
// loads or the component re-mounts after a workspace switch.
const ChatView = lazy(() => import("./components/ChatView"));
const CliTerminal = lazy(() => import("./components/CliTerminal"));
const Settings = lazy(() => import("./components/Settings"));
const MarketplacePanel = lazy(() => import("./components/MarketplacePanel"));
const ScheduledTasksPanel = lazy(() => import("./components/ScheduledTasksPanel"));
const HumanStudio = lazy(() => import("./components/HumanStudio"));
const HumanHome = lazy(() => import("./components/HumanHome"));
const LoopTasksPanel = lazy(() => import("./components/LoopTasksPanel"));
const FileExplorer = lazy(() => import("./components/RightPanel"));
const SearchPalette = lazy(() => import("./components/SearchPalette"));
const ApplicationChat = lazy(() => import("./components/ApplicationChat"));
const PageFind = lazy(() => import("./components/PageFind"));
import { useScheduledTasks } from "./hooks/useScheduledTasks";
import { useBots } from "./hooks/useBots";
import { useCompanionNavigate } from "./hooks/useCompanionNavigate";
import { useCompanionDispatch } from "./hooks/useCompanionDispatch";
import { useLoopTasks } from "./hooks/useLoopTasks";
import type {
  AgentEngineId,
  EngineModelConfigs,
  KbSearchResult,
  PreviewRequest,
  PreviewTarget,
  SkillEntry,
  TaskRunRecord,
  Bot,
} from "./types";
import { canonicalEngineId, enginePickNote, pickDefaultEngine, shouldAutoProbe } from "./types";
import { engineLabel, engineNoteLabel } from "./lib/i18nFormat";
import type { ApplicationChatTarget } from "./components/ApplicationChat";
import type { ChatHuman } from "./components/ChatView";
import type { HumanStudioMode, StudioResume } from "./components/HumanStudio";
import type { ConversationEntry } from "./hooks/useChat";
import { botGreeting, botPrompt, botStarters, botTagline, isDedicatedBotWorkspace } from "./lib/humans";
import { bootstrap, getConfig, getHistory, updateConfig, UI_SCALE_OPTIONS, type AppTheme, type UiScale } from "./lib/storage";

type MainView = "chat" | "tasks" | "human-studio" | "loops" | "skills" | "applications" | "settings";

const ABSOLUTE_PATH_RE = /^(\/|\\\\|[a-zA-Z]:[\\/])/;
const MAIN_VIEW_MOUNT_DELAY_MS = 45;
const APPLICATION_STUDIO_TITLE = "Application Studio";
const applicationStudioPrompt = (brief: string) => `Build an AI-native Pixie Application in this workspace.

User request:
${brief.trim()}

This is an Application Studio session. The right panel's App tab previews only the entry declared by pixie.application.json. Keep the user-visible application UI in that entry file and assets it imports.

Create or update these files at the application root:
- pixie.application.json
- ui/index.html
- agent/instructions.md

Product definition:
- This must be an AI application, not a static page.
- The application must contain an in-app chat box.
- The user should provide data, describe what they want to do with it, and let AI generate or reshape the page content.
- Treat the application as data + intent + AI-generated state + dynamic UI.
- Keep the visible page flexible: sections, cards, summaries, scripts, layouts, and next actions should be driven by AI output.

Rules:
- Use pixie.application.json as the source of truth.
- Do not create alternate preview entry files unless you also update manifest.entry.
- Keep manifest.entry immediately previewable.
- Make visible UI changes in manifest.entry so the user can see what changed in the App tab.
- Keep inputs, outputs, actions, and permissions explicit.
- Before finishing, summarize changed files and what the user should inspect in the preview and git diff.`;

function resolvePreviewFilePath(path: string, workspacePath: string | null | undefined): string {
  if (!workspacePath || ABSOLUTE_PATH_RE.test(path)) return path;
  const base = workspacePath.replace(/[\\/]+$/, "");
  const rel = path.replace(/^\.?[\\/]+/, "");
  return `${base}/${rel}`;
}

// Brand mark — same art as the app/README icon.
const iconUrl = new URL("./assets/icon.svg", import.meta.url).href;

/** Lightweight loading indicator shown while lazy-loaded panels mount. */
function LoadingPanel({ onCancel }: { onCancel?: () => void }) {
  const { t } = useTranslation();
  return (
    <div className="flex flex-col items-center justify-center gap-3 flex-1 h-full">
      <div className="w-5 h-5 border-2 border-[var(--accent)] border-t-transparent rounded-full animate-spin" />
      <span className="text-xs text-[var(--text-secondary)]">{t("common.loading")}</span>
      {onCancel && (
        <button
          type="button"
          onClick={onCancel}
          className="px-2 py-1 rounded text-xs text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-tertiary)] transition-colors"
        >
          {t("common.cancel")}
        </button>
      )}
    </div>
  );
}

function SplashScreen() {
  const { t } = useTranslation();
  return (
    <div className="flex flex-col items-center justify-center h-screen bg-[var(--bg-primary)]">
      <img
        src={iconUrl}
        alt={t('app.name')}
        className="w-16 h-16 rounded-2xl mb-6"
      />
      <div className="flex items-center gap-3">
        <h1 className="text-xl font-semibold text-[var(--text-primary)]">{t('app.name')}</h1>
      </div>
      <div className="flex items-center gap-2">
        <div className="w-4 h-4 border-2 border-[var(--accent)] border-t-transparent rounded-full animate-spin" />
        <span className="text-sm text-[var(--text-secondary)]">{t('splash.initializing')}</span>
      </div>
    </div>
  );
}

function AppShell() {
  const { t, currentLanguage } = useTranslation();
  const [sidebarOpen, setSidebarOpen] = useState(true);
  const [fileExplorerOpen, setFileExplorerOpen] = useState(false);
  const [applicationToOpen, setApplicationToOpen] = useState<string | null>(null);
  // Active application for the system-level floating chat. Set by whichever
  // host (MarketplacePanel / RightPanel) currently shows a running app.
  const [appChatTarget, setAppChatTarget] = useState<ApplicationChatTarget | null>(null);
  const [headerEditing, setHeaderEditing] = useState(false);
  const [headerEditValue, setHeaderEditValue] = useState("");
  const headerEditRef = useRef<HTMLInputElement>(null);
  const handleDragRegion = useDragRegion();
  // Externally-requested preview target (a path/URL clicked in a chat message).
  const [previewTarget, setPreviewTarget] = useState<PreviewTarget | null>(null);
  // Which full-page view the main column shows. The sidebar buttons switch
  // this; New Agent / selecting a conversation returns to "chat".
  const [mainView, setMainView] = useState<MainView>("chat");
  /** Settings opened for this engine's environment block — where the composer's
   *  "Pixie is not configured" row lands. null = plain Settings. */
  const [settingsFocusEngine, setSettingsFocusEngine] = useState<AgentEngineId | null>(null);
  /** The view the main column shows. `mainViewLoading` is derived from it and
   *  `mainView`, so a change shows the loading state from its first frame and
   *  can never be left on: returning to the view still shown within the delay
   *  (Escape, then ⌘D) used to leave the flag set with no timer to clear it. */
  const [displayMainView, setDisplayMainView] = useState<MainView>("chat");
  const mainViewLoading = mainView !== displayMainView;
  const mainViewLoadTokenRef = useRef(0);
  const [theme, setTheme] = useState<AppTheme>(() => getConfig().theme);
  const [uiScale, setUiScale] = useState<UiScale>(() => getConfig().uiScale);
  const [systemPrompt, setSystemPrompt] = useState(() => getConfig().systemPrompt);
  const [richRender, setRichRender] = useState(() => getConfig().richRender);
  const [shortcuts, setShortcuts] = useState<ShortcutsConfig>(
    () => getConfig().keyboardShortcuts,
  );
  const [engineModelConfigs, setEngineModelConfigs] = useState<EngineModelConfigs>(
    () => getConfig().engineModelConfigs,
  );
  const [skills, setSkills] = useState<SkillEntry[]>([]);
  const skillsCacheRef = useRef<Map<string, SkillEntry[]>>(new Map());
  const skillsRequestSeqRef = useRef(0);
  const [defaultVaultPath, setDefaultVaultPath] = useState<string | null>(null);
  const [backfillStatus, setBackfillStatus] = useState<string | null>(null);
  // Composer drafts are kept per conversation (keyed by conversation id, derived
  // below once activeId is known) so each session binds its own input and
  // switching between them never clears what you've typed.
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const composerRef = useRef<HTMLTextAreaElement>(null);
  const [searchOpen, setSearchOpen] = useState(false);
  const [kbEnabled, setKbEnabled] = useState(false);

  // The digital-human studio. Its state and opener sit with the other state
  // because the keyboard-shortcut handler, further down, opens it.
  /** The studio's current visit; `key` gives every visit a fresh mount. */
  const [studio, setStudio] = useState<{ mode: HumanStudioMode; key: number } | null>(null);
  const openHumanStudio = useCallback((mode: HumanStudioMode) => {
    // A fresh mount for every visit: another digital human, or "create" again.
    setStudio((prev) => ({ mode, key: (prev?.key ?? 0) + 1 }));
    setMainView("human-studio");
  }, []);

  // Digital humans first: `useChat` reads them (a conversation takes its
  // digital human's current prompt when it starts), so they must exist before it.
  const {
    bots,
    loaded: botsLoaded,
    error: botsError,
    refresh: refreshBots,
    create: createBot,
    update: updateBot,
    remove: deleteBot,
  } = useBots();

  const {
    unifiedConversations,
    activeConversation,
    activeId,
    isGenerating,
    generatingIds,
    engineStatuses,
    installReminder,
    installedEngineIds,
    readyEngineIds,
    knownReadyEngines,
    probingEngineIds,
    isProbeBackedOff,
    defaultEngine,
    setDefaultEngine,
    defaultWorkspacePath,
    changeDefaultWorkspace,
    workspaces,
    recentWorkspaces,
    activeWorkspace,
    activeWorkspaceId,
    activeConversationWorkspaceId,
    newConversationWorkspaceId,
    chooseActiveConversationWorkspace,
    selectExistingWorkspace,
    error,
    addWorkspacePath,
    createConversation,
    switchConversation,
    clearActiveConversation,
    renameConversation,
    setConversationModel,
    setConversationEngine,
    setConversationInteraction,
    deleteConversation,
    sendMessage,
    retryFailedMessage,
    stopGeneration,
    respondPermission,
    resetSession,
    adoptAgentTitle,
    probeEngineStatus,
    installEngine,
    engineLogin,
    clearError,
    addScheduledRun,
    addRunningTask,
    messageQueues,
    enqueueMessage,
    clearQueue,
    removeQueuedMessage,
    restampBot,
  } = useChat(engineModelConfigs, bots);

  // Latest assistant usage carries the context-occupancy snapshot the input
  // bar's indicator renders (turn usage is refreshed throughout streaming).
  const lastAssistantUsage = useMemo(() => {
    const msgs = activeConversation?.messages ?? [];
    for (let i = msgs.length - 1; i >= 0; i--) {
      const m = msgs[i];
      if (m.role === "assistant" && m.usage) return m.usage;
    }
    return undefined;
  }, [activeConversation]);

  // A changed view shows a brief loading state first, then mounts. (Mounting
  // a panel is itself work, and without it the click looks ignored.)
  useEffect(() => {
    if (!mainViewLoading) return;
    mainViewLoadTokenRef.current += 1;
    const token = mainViewLoadTokenRef.current;
    const mountTimer = window.setTimeout(() => {
      if (mainViewLoadTokenRef.current !== token) return;
      setDisplayMainView(mainView);
    }, MAIN_VIEW_MOUNT_DELAY_MS);
    return () => window.clearTimeout(mountTimer);
  }, [mainView, mainViewLoading]);

  /** The loading state has a way out: Cancel stays on the view still shown. */
  const cancelMainViewLoad = useCallback(() => {
    mainViewLoadTokenRef.current += 1;
    setMainView(displayMainView);
  }, [displayMainView]);

  /** Engine a brand-new conversation starts on: the preferred engine when it
   *  is installed, else the first installed agent, else builtin (same rule as
   *  the sidebar's "new" button). The stored preference may name an engine
   *  whose CLI is gone — a removed native id mapped onto its ACP agent, or an
   *  agent since disabled — and a fresh chat must not silently open on a dead
   *  engine. Readiness is not the test: an installed agent is usable from the
   *  first frame, login state shows as a note. */
  const newConversationEngine: AgentEngineId = pickDefaultEngine(defaultEngine, installedEngineIds);

  // Stable sidebar callbacks: the sidebar's rows are memoized, but App
  // re-renders on every stream flush (useChat state lives here). Inline arrows
  // would hand every row a fresh callback each flush and defeat that memo.
  const handleSelectConversation = useCallback((id: string, workspaceId: string) => {
    setMainView("chat");
    switchConversation(id, workspaceId);
  }, [switchConversation]);

  const handleNewConversation = useCallback((opts?: { workspaceId?: string; engine?: AgentEngineId; model?: string }) => {
    setMainView("chat");
    createConversation(opts?.workspaceId, opts?.engine ?? newConversationEngine, opts?.model);
  }, [createConversation, newConversationEngine]);

  /** Show or hide the native CLI pane on the conversation already open on this
   *  page. The pane uses that conversation's engine and workspace, which its
   *  own bar lets the user change. With no conversation yet, start one on the
   *  page's default engine with the pane open. */
  const handleToggleCliTerminal = useCallback(() => {
    setMainView("chat");
    if (!activeConversation) {
      const id = createConversation(undefined, newConversationEngine);
      setConversationInteraction(id, "terminal");
      return;
    }
    setConversationInteraction(
      activeConversation.id,
      activeConversation.interaction === "terminal" ? "acp" : "terminal",
    );
  }, [activeConversation, createConversation, newConversationEngine, setConversationInteraction]);

  /** The engine the terminal toggle acts on: the open conversation's, else the
   *  one a new conversation would start on. `builtin` is in-process and has no
   *  CLI, and an agent whose binary is missing cannot be launched, so in those
   *  cases the toggle is disabled rather than failing after a click. */
  const cliTargetEngine: AgentEngineId = activeConversation
    ? (canonicalEngineId(activeConversation.engine) as AgentEngineId)
    : newConversationEngine;
  const canToggleCli = (engineStatuses ?? []).some(
    (s) => s.id === cliTargetEngine && s.available && !s.disabled,
  );
  const cliTerminalOpen = activeConversation?.interaction === "terminal";

  const openMainView = useCallback((view: MainView, focusEngine: AgentEngineId | null = null) => {
    setSettingsFocusEngine(focusEngine);
    setMainView(view);
  }, []);
  const closeSidebar = useCallback(() => setSidebarOpen(false), []);

  // 托盘菜单「Remote Office…」→ 打开设置页（远程办公区块在里面）
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    void listen("remote-office-open", () => openMainView("settings")).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [openMainView]);

  // Per-conversation composer draft. Keyed by the active conversation id so each
  // session keeps its own input; a workspace-level scratch key covers the brief
  // window before any conversation exists (e.g. a brand-new workspace).
  const draftKey = activeId ?? `ws:${activeWorkspaceId ?? ""}`;
  const draft = drafts[draftKey] ?? "";
  const handleDraftChange = useCallback(
    (value: string) => setDrafts((prev) => ({ ...prev, [draftKey]: value })),
    [draftKey]
  );

  // Lazy readiness probe. A probe is a real prompt through the agent (usage,
  // 2–15 s, a CLI process), so the app starts at most ONE on its own: the
  // agent the active conversation runs on, and only while its readiness is
  // unknown (see `shouldAutoProbe`). Agents remembered as ready are never
  // re-pinged; recently failed ones back off; everything else is probed on
  // request from Settings or proves itself when a real turn completes. The
  // backend runs one probe per agent at a time, so a re-run after a dev
  // remount joins the in-flight one instead of spawning a second process.
  const autoProbedRef = useRef<Set<string>>(new Set());

  useEffect(() => {
    if (!engineStatuses) return;
    const engine = activeConversation
      ? (canonicalEngineId(activeConversation.engine) as AgentEngineId)
      : null;
    if (!engine) return;
    if (probingEngineIds.has(engine)) return;
    const status = engineStatuses.find((s) => s.id === engine);
    const knownReady = knownReadyEngines.includes(engine);
    // Never re-probe an agent this session already settled (ready, or not):
    // a settled state only changes through an explicit re-detect or a turn.
    if (autoProbedRef.current.has(engine)) return;
    if (!shouldAutoProbe(status, knownReady, isProbeBackedOff(engine))) return;
    autoProbedRef.current.add(engine);
    void probeEngineStatus(engine);
  }, [engineStatuses, activeConversation, probeEngineStatus, knownReadyEngines, isProbeBackedOff, probingEngineIds]);

  const isApplicationStudioSession =
    activeConversation?.mode === "application-studio" ||
    activeConversation?.title === APPLICATION_STUDIO_TITLE;

  const startApplicationStudio = useCallback(async (brief: string) => {
    const path = await invoke<string | null>("pick_folder");
    if (!path) return;
    await invoke("application_ensure_studio_defaults", { path });
    const workspaceId = addWorkspacePath(path);
    if (!workspaceId) return;
    const id = createConversation(workspaceId, newConversationEngine, undefined, {
      mode: "application-studio",
      applicationPath: path,
      templateId: "single-action-form",
    });
    if (!id) return;
    renameConversation(id, APPLICATION_STUDIO_TITLE);
    setDrafts((prev) => ({ ...prev, [id]: applicationStudioPrompt(brief) }));
    setFileExplorerOpen(true);
    setMainView("chat");
  }, [addWorkspacePath, createConversation, newConversationEngine, renameConversation]);

  const commitHeaderEdit = useCallback(() => {
    const trimmed = headerEditValue.trim();
    if (trimmed && activeConversation && trimmed !== activeConversation.title) {
      renameConversation(activeConversation.id, trimmed);
    }
    setHeaderEditing(false);
  }, [headerEditValue, activeConversation, renameConversation]);

  // Companion pet: open the conversation the user clicked in the pet card.
  useCompanionNavigate(switchConversation, setMainView);
  // Companion pet: dispatch an accepted task proposal into a fresh
  // conversation (marked origin="companion") and start it immediately.
  useCompanionDispatch(addWorkspacePath, createConversation, sendMessage, workspaces);

  const {
    tasks: scheduledTasks,
    runs: taskRuns,
    create: createTask,
    update: updateTask,
    remove: deleteTask,
    toggle: toggleTask,
    runNow: runTaskNow,
  } = useScheduledTasks();

  // Workspaces scanned for agent-created cron jobs (Claude Code's CronCreate
  // writes <ws>/.claude/scheduled_tasks.json): every Pixie workspace plus every
  // bot workspace, deduplicated, each with a display label and — for bot
  // workspaces — the bot's engine (used when importing a cron into Pixie).
  const cronSources = useMemo(() => {
    const m = new Map<string, { label: string; engine?: string }>();
    workspaces.forEach((w) => m.set(w.path, { label: w.name }));
    bots.forEach((b) => {
      if (b.workspace && !m.has(b.workspace)) m.set(b.workspace, { label: b.name, engine: b.engine });
    });
    return [...m.entries()].map(([path, v]) => ({ path, ...v }));
  }, [workspaces, bots]);

  const {
    tasks: loopTasks,
    iterations: loopIterations,
    create: createLoopTask,
    update: updateLoopTask,
    remove: deleteLoopTask,
    toggle: toggleLoopTask,
    start: startLoopTask,
    pause: pauseLoopTask,
    resume: resumeLoopTask,
    resumeWithPrompt: resumeLoopTaskWithPrompt,
    stop: stopLoopTask,
    discard: discardLoopTask,
    loadIterations: loadLoopIterations,
  } = useLoopTasks();

  // Surface completed scheduled runs as conversations in their workspace, so the
  // result is viewable like any chat. On first load we seed the seen-set with all
  // existing run ids so historical runs are NOT backfilled into the sidebar — only
  // runs that complete after the app started watching get injected.
  const seenRunIds = useRef<Set<string>>(new Set());
  const runsPrimed = useRef(false);
  useEffect(() => {
    if (!runsPrimed.current) {
      taskRuns.forEach((r) => seenRunIds.current.add(r.id));
      runsPrimed.current = true;
      return;
    }
    taskRuns.forEach((r: TaskRunRecord) => {
      if (!seenRunIds.current.has(r.id)) {
        seenRunIds.current.add(r.id);
        addScheduledRun(r);
      }
    });
  }, [taskRuns, addScheduledRun]);

  useEffect(() => {
    document.documentElement.setAttribute("data-theme", theme);
    updateConfig({ theme });
  }, [theme]);

  useEffect(() => {
    document.documentElement.style.setProperty("--ui-scale", String(uiScale));
    updateConfig({ uiScale });
  }, [uiScale]);

  useEffect(() => {
    updateConfig({ systemPrompt });
  }, [systemPrompt]);

  useEffect(() => {
    updateConfig({ richRender });
  }, [richRender]);

  useEffect(() => {
    updateConfig({ keyboardShortcuts: shortcuts });
  }, [shortcuts]);

  useEffect(() => {
    updateConfig({ engineModelConfigs });
  }, [engineModelConfigs]);

  // Fetch the default vault path (data_dir/kb) from the backend once.
  useEffect(() => {
    invoke<string | null>("get_default_vault_path")
      .then(setDefaultVaultPath)
      .catch(() => setDefaultVaultPath(null));
  }, []);

  // Load skills for the skills picker: user-level always, project-level when a
  // workspace is active. `reloadSkills` is reused after a plugin install/uninstall
  // so the ✨ dropdown picks up newly added skills.
  const reloadSkills = useCallback((opts?: { force?: boolean }) => {
    const workspacePath = activeWorkspace?.path ?? null;
    const cacheKey = workspacePath ?? "__global__";
    const seq = ++skillsRequestSeqRef.current;
    const cached = skillsCacheRef.current.get(cacheKey);
    if (cached && !opts?.force) {
      setSkills(cached);
      return;
    }
    if (!cached) setSkills(skillsCacheRef.current.get("__global__") ?? []);
    invoke<SkillEntry[]>("list_skills", { workspace: workspacePath, force: opts?.force ?? false })
      .then((entries) => {
        skillsCacheRef.current.set(cacheKey, entries);
        if (workspacePath !== null && !skillsCacheRef.current.has("__global__")) {
          skillsCacheRef.current.set(
            "__global__",
            entries.filter((skill) => skill.source !== "project"),
          );
        }
        if (seq === skillsRequestSeqRef.current) setSkills(entries);
      })
      .catch((err) => {
        if (seq !== skillsRequestSeqRef.current) return;
        console.error("list_skills failed", err);
        setSkills([]);
      });
  }, [activeWorkspace?.path]);

  useEffect(() => {
    reloadSkills();
  }, [reloadSkills]);

  // Global shortcuts — driven by the user-customizable config (Settings →
  // Keyboard shortcuts). Each combo is matched against the live KeyboardEvent;
  // unknown/invalid stored combos simply never match.
  useEffect(() => {
    const handleKeyDown = (e: KeyboardEvent) => {
      if (shortcutMatches(shortcuts.newChat, e)) {
        e.preventDefault();
        setMainView("chat");
        createConversation(undefined, newConversationEngine);
        return;
      }
      if (shortcutMatches(shortcuts.newDigitalHuman, e)) {
        e.preventDefault();
        openHumanStudio({ kind: "create" });
        return;
      }
      if (shortcutMatches(shortcuts.toggleSidebar, e)) {
        e.preventDefault();
        setSidebarOpen((prev) => !prev);
        return;
      }
      if (shortcutMatches(shortcuts.toggleSettings, e)) {
        e.preventDefault();
        setMainView((prev) => (prev === "settings" ? "chat" : "settings"));
        return;
      }
      if (shortcutMatches(shortcuts.toggleCliTerminal, e)) {
        if (!canToggleCli) return;
        e.preventDefault();
        handleToggleCliTerminal();
        return;
      }
      if (shortcutMatches(shortcuts.toggleSearch, e)) {
        e.preventDefault();
        setSearchOpen((prev) => !prev);
        return;
      }
      if (shortcutMatches(shortcuts.zoomIn, e)) {
        e.preventDefault();
        setUiScale((current) => {
          const index = UI_SCALE_OPTIONS.indexOf(current);
          return UI_SCALE_OPTIONS[Math.min(index + 1, UI_SCALE_OPTIONS.length - 1)];
        });
        return;
      }
      if (shortcutMatches(shortcuts.zoomOut, e)) {
        e.preventDefault();
        setUiScale((current) => {
          const index = UI_SCALE_OPTIONS.indexOf(current);
          return UI_SCALE_OPTIONS[Math.max(index - 1, 0)];
        });
        return;
      }
      if (shortcutMatches(shortcuts.resetZoom, e)) {
        e.preventDefault();
        setUiScale(1);
        return;
      }
      // Stop generation (default: Escape). Skipped while the search palette is
      // open — its own handler consumes Escape to close, and stopping a running
      // agent just because the user dismissed a dialog would be surprising.
      // Same for the digital-human studio, where Escape closes the studio.
      if (
        shortcutMatches(shortcuts.stopGeneration, e) &&
        isGenerating &&
        !searchOpen &&
        mainView !== "human-studio"
      ) {
        e.preventDefault();
        stopGeneration();
      }
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [createConversation, newConversationEngine, isGenerating, stopGeneration, shortcuts, searchOpen, canToggleCli, handleToggleCliTerminal, openHumanStudio, mainView]);

  const handleThemeChange = useCallback((t: AppTheme) => setTheme(t), []);
  const handleUiScaleChange = useCallback((scale: UiScale) => setUiScale(scale), []);
  const handleSystemPromptChange = useCallback((prompt: string) => setSystemPrompt(prompt), []);
  const handleEngineModelConfigChange = useCallback(
    (_engine: AgentEngineId, patch: Record<string, string | undefined>) => {
      // Only builtin carries env overrides now; the patch merges into it.
      setEngineModelConfigs((prev) => ({ ...prev, ...patch }));
    },
    [],
  );

  const handleModelChange = useCallback((model: string | undefined) => {
    if (activeConversation) setConversationModel(activeConversation.id, model);
  }, [activeConversation, setConversationModel]);

  // Picking an agent in the composer is also the remembered choice for NEW
  // conversations (persisted as `default_engine`): there is no separate
  // "preferred engine" setting any more. Existing conversations keep the agent
  // they are bound to; a new one starts on this choice when it is installed,
  // else on the first installed agent, else Pixie (`pickDefaultEngine`).
  const handleEngineChange = useCallback((engine: AgentEngineId) => {
    setDefaultEngine(engine);
    if (activeConversation) setConversationEngine(activeConversation.id, engine);
  }, [activeConversation, setConversationEngine, setDefaultEngine]);

  const handlePickDefaultWorkspace = useCallback(async () => {
    try {
      const path = await invoke<string | null>("pick_folder");
      if (path) await changeDefaultWorkspace(path);
    } catch { /* ignore */ }
  }, [changeDefaultWorkspace]);
  const handleResetDefaultWorkspace = useCallback(() => {
    changeDefaultWorkspace(null);
  }, [changeDefaultWorkspace]);

  const handlePickVault = useCallback(async () => {
    try {
      const path = await invoke<string | null>("pick_folder");
      if (path) {
        updateConfig({ vaultPath: path });
        // Immediately initialize .obsidian/ metadata so the folder is a
        // valid Obsidian vault right away — no need to wait for the first
        // conversation or "Open in Obsidian" click.
        invoke("initialize_kb_vault", { vaultPath: path }).catch(() => {});
      }
    } catch { /* ignore */ }
  }, []);
  const handleResetVault = useCallback(() => {
    updateConfig({ vaultPath: null });
  }, []);

  const handleBackfill = useCallback(async () => {
    setBackfillStatus(t('settings.backfill.scanning'));
    try {
      const vaultPath = getConfig().vaultPath ?? null;
      const missing = await invoke<
        { conversation_id: string; workspace_id: string; title: string }[]
      >("backfill_list", { vaultPath });
      if (missing.length === 0) {
        setBackfillStatus(t('settings.backfill.allDone'));
        return;
      }
      setBackfillStatus(t('settings.backfill.found', { count: missing.length }));
      const history = getHistory();
      let done = 0;
      for (const entry of missing) {
        const histEntry = history.find(
          (h) => h.conversation.id === entry.conversation_id,
        );
        if (!histEntry) continue;
        const conv = histEntry.conversation;
        // Build full conversation markdown with images, tools, thinking.
        const parts: string[] = [];
        for (const msg of conv.messages) {
          if (msg.role === "system") continue;
          const heading = msg.role === "user" ? `## ${t('chat.user')}` : `## ${t('chat.assistant')}`;
          const subParts: string[] = [];
          const text = msg.content.trim();
          if (text) subParts.push(text);
          if (msg.images?.length) {
            subParts.push(msg.images.map((img: string) => `![[${img.split("/").pop() ?? img}]]`).join("\n"));
          }
          if (msg.tools?.length) {
            subParts.push(msg.tools.map((tool: { name: string; rawInput?: string; input?: unknown; result?: string }) => {
              let line = `> **🔧 ${tool.name}**`;
              if (tool.rawInput) line += `\n> ${t('chat.kbToolInput')}: \`${tool.rawInput.slice(0, 200)}\``;
              else if (tool.input) line += `\n> ${t('chat.kbToolInput')}: \`${JSON.stringify(tool.input).slice(0, 200)}\``;
              if (tool.result) line += `\n> ${t('chat.kbToolResult')}: ${tool.result.slice(0, 300)}`;
              return line;
            }).join("\n\n"));
          }
          if (msg.thinking?.trim()) {
            subParts.push(`<details>\n<summary>${t('chat.thinking')}</summary>\n\n${msg.thinking.trim()}\n\n</details>`);
          }
          if (subParts.length === 0) continue;
          parts.push(`${heading}\n\n${subParts.join("\n\n")}`);
        }
        const transcript = parts.join("\n\n");
        if (!transcript.trim()) continue;
        try {
          await invoke("summarize_conversation", {
            conversationId: entry.conversation_id,
            workspacePath: entry.workspace_id,
            title: entry.title || null,
            vaultPath,
            engine: conv.engine ?? null,
            transcript,
            forceOverwrite: true,
          });
          done++;
          setBackfillStatus(t('settings.backfill.progress', { done, total: missing.length }));
        } catch {
          // Skip failed entries.
        }
      }
      setBackfillStatus(t('settings.backfill.complete', { done, total: missing.length }));
    } catch (e) {
      setBackfillStatus(t('settings.backfill.failed', { error: String(e) }));
    }
  }, [t]);

  function stripHtmlTags(input: string): string {
    return input.replace(/<\/?[^>]+>/g, " ");
  }

  function sanitizeKbText(input: string, maxChars: number): string {
    let s = input ?? "";
    // Remove nested KB context blocks (e.g. when a note contains copied Pixie prompts).
    s = s.replace(/<details\b[\s\S]*?<\/details>/gi, " ");
    // Remove any remaining HTML tags so they can't break our lightweight parser.
    s = stripHtmlTags(s);
    // Drop Obsidian embed syntax (images/PDFs/etc.) which is noisy in previews.
    s = s.replace(/!\[\[[^\]]+?\]\]/g, " ");
    // Collapse whitespace so the HTML wrapper stays single-line and regex-friendly.
    s = s.replace(/\s+/g, " ").trim();
    if (s.length > maxChars) s = s.slice(0, maxChars) + " …";
    return s;
  }

  const handleOpenObsidian = useCallback(async () => {
    try {
      const installed = await invoke<boolean>("check_obsidian_installed");
      if (!installed) {
        alert(t('settings.obsidianNotInstalled'));
        return;
      }
      const vaultPath = getConfig().vaultPath ?? null;
      await invoke("open_vault_in_obsidian", { vaultPath });
    } catch { /* ignore */ }
  }, [t]);

  // Open a file path or URL from a chat message. URLs are delegated to the
  // system default browser (Pixie no longer embeds a browser); file paths open
  // in the right-side preview panel. The nonce lets the same file be re-opened.
  const handleOpenPreview = useCallback((t: PreviewRequest) => {
    if (t.kind === "url") {
      void openExternal(t.url);
      return;
    }
    const nonce = Date.now();
    setPreviewTarget({
      kind: "file",
      path: resolvePreviewFilePath(t.path, activeWorkspace?.path),
      nonce,
    });
    setFileExplorerOpen(true);
  }, [activeWorkspace?.path]);

  /** Format KB search results as a collapsible context block. */
  function formatKbContext(results: KbSearchResult[]): string {
    const entries = results
      .slice(0, 3)
      .map(
        (r, i) => {
          const title = sanitizeKbText(r.title ?? t('chat.untitled'), 120);
          const date = r.created
            ? sanitizeKbText(formatShortDate(r.created, currentLanguage), 40)
            : sanitizeKbText(t('time.unknownDate'), 40);
          const snippet = sanitizeKbText(r.snippet ?? "", 800);
          return `<div class="kb-entry"><strong>${i + 1}. ${title}</strong> (${date})<br>${snippet}</div>`;
        },
      )
      .join("\n");
    return `\
<details class="user-msg-details">
<summary>${t('chat.kbContextNotes', { count: results.length })}</summary>

${entries}

</details>
`;
  }

  // -------------------------------------------------------------------------
  // Digital humans: the studio, the home, and talking to one
  // -------------------------------------------------------------------------

  /** What a studio visit left unfinished (a creation, or edits to one digital
   *  human), offered again next time. In memory only. */
  const [studioResume, setStudioResume] = useState<StudioResume | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<Bot | null>(null);
  const [deleting, setDeleting] = useState(false);
  const [deleteError, setDeleteError] = useState<string | null>(null);
  /** The delete button that opened the confirmation; focus goes back to it
   *  when the dialog closes without deleting. */
  const deleteTriggerRef = useRef<HTMLButtonElement | null>(null);
  const getDeleteTrigger = useCallback(() => deleteTriggerRef.current, []);

  // What the digital-human actions read when they run, behind one ref. The
  // callbacks below therefore keep a stable identity across stream flushes,
  // which is what keeps the sidebar's memoized rows from re-rendering.
  const humansNavRef = useRef({ entries: unifiedConversations, bots, t, createConversation, switchConversation });
  useEffect(() => {
    humansNavRef.current = { entries: unifiedConversations, bots, t, createConversation, switchConversation };
  });

  /** The digital-human home: the main column with no conversation open. */
  const openHumansHome = useCallback(() => {
    setMainView("chat");
    clearActiveConversation();
  }, [clearActiveConversation]);

  /** A brand-new conversation with a digital human. It opens on the digital
   *  human's own folder, which stays out of the workspace list on purpose —
   *  a plain chat started afterwards must not end up running there. */
  const startHumanConversation = useCallback((bot: Bot) => {
    const { createConversation, t } = humansNavRef.current;
    createConversation(bot.workspace, canonicalEngineId(bot.engine) as AgentEngineId, undefined, {
      botId: bot.id,
      botName: bot.name,
      botAvatar: bot.avatar ?? undefined,
      // The snapshot serves a conversation that outlives its digital human;
      //  while the digital human exists, its CURRENT prompt is read when the
      //  chat starts (see `sendMessage`).
      botPersona: botPrompt(bot, t),
      title: t("sidebar.newChat"),
    });
    setMainView("chat");
  }, []);

  /** Continue a digital human: its newest conversation — an empty one that is
   *  already open for it counts, so repeated clicks never stack drafts. */
  const continueHumanConversation = useCallback((botId: string) => {
    const nav = humansNavRef.current;
    if (!nav.bots.some((b) => b.id === botId)) return;
    const newest = nav.entries.reduce<ConversationEntry | null>(
      (best, entry) =>
        entry.conversation.botId === botId && (!best || entry.conversation.updatedAt > best.conversation.updatedAt)
          ? entry
          : best,
      null,
    );
    if (!newest) {
      const bot = nav.bots.find((b) => b.id === botId);
      if (bot) startHumanConversation(bot);
      return;
    }
    nav.switchConversation(newest.conversation.id, newest.workspaceId);
    setMainView("chat");
  }, [startHumanConversation]);

  const startHumanConversationById = useCallback((botId: string) => {
    const bot = humansNavRef.current.bots.find((b) => b.id === botId);
    if (bot) startHumanConversation(bot);
  }, [startHumanConversation]);

  /** Open the studio on a digital human — on a given step when the caller
   *  knows what needs attention (an engine that is not ready yet). */
  const editHuman = useCallback((botId: string, step?: "abilities") => {
    const bot = humansNavRef.current.bots.find((b) => b.id === botId);
    if (bot) openHumanStudio(step ? { kind: "edit", bot, step } : { kind: "edit", bot });
  }, [openHumanStudio]);

  const updateHuman = useCallback(async (next: Bot) => {
    await updateBot(next);
    // Conversations carry the name and avatar as a snapshot: keep them in step.
    restampBot(next);
  }, [updateBot, restampBot]);

  const requestDeleteHuman = useCallback((bot: Bot, trigger: HTMLButtonElement) => {
    setDeleteError(null);
    deleteTriggerRef.current = trigger;
    setDeleteTarget(bot);
  }, []);

  const confirmDeleteHuman = useCallback(async () => {
    if (!deleteTarget) return;
    const target = deleteTarget;
    setDeleting(true);
    setDeleteError(null);
    try {
      await deleteBot(target.id);
      setDeleteTarget(null);
      // Its conversations stay, to be found among the plain chats — except
      // the empty ones: nothing of them is lost, and left behind they would
      // only be so many "new chat" rows for a digital human that is gone.
      for (const { conversation } of unifiedConversations) {
        if (conversation.botId === target.id && conversation.messages.length === 0) {
          deleteConversation(conversation.id);
        }
      }
    } catch (e) {
      setDeleteError(typeof e === "string" ? e : e instanceof Error ? e.message : String(e));
    } finally {
      setDeleting(false);
    }
  }, [deleteTarget, deleteBot, unifiedConversations, deleteConversation]);

  /** The digital human behind the open conversation, as the chat shows it:
   *  the live one, else (it was deleted) the snapshot the conversation
   *  carries. Depends on values only, so a stream flush — which replaces the
   *  conversation object — does not replace this one (every reply's identity
   *  row is memoized against it). */
  const activeLiveBot = activeConversation?.botId ? bots.find((b) => b.id === activeConversation.botId) : undefined;
  const activeBotId = activeLiveBot?.id ?? "";
  const snapshotName = activeConversation?.botName;
  const snapshotAvatar = activeConversation?.botAvatar;
  const snapshotPersona = activeConversation?.botPersona;
  const activeHuman = useMemo<ChatHuman | null>(() => {
    if (!activeLiveBot && !snapshotName) return null;
    const name = activeLiveBot?.name ?? snapshotName ?? "";
    return {
      name,
      avatar: activeLiveBot?.avatar ?? snapshotAvatar ?? null,
      tagline: botTagline(activeLiveBot ?? { persona: snapshotPersona ?? "" }, t("humans.taglineFallback")),
      greeting: botGreeting(activeLiveBot ?? { name, greeting: null }, t),
      starters: botStarters(activeLiveBot, t),
      engineLabel: activeLiveBot ? engineLabel(activeLiveBot.engine, t) : undefined,
    };
  }, [activeLiveBot, snapshotName, snapshotAvatar, snapshotPersona, t]);
  /** Why the digital human behind the conversation cannot run yet — said on
   *  its start screen, before a message is typed and lost to an error. */
  const activeHumanEngine = activeLiveBot
    ? (canonicalEngineId(activeLiveBot.engine) as AgentEngineId)
    : null;
  const activeHumanEngineNote = useMemo(() => {
    if (!activeHumanEngine) return null;
    const status = engineStatuses?.find((s) => s.id === activeHumanEngine);
    return engineNoteLabel(enginePickNote(status, readyEngineIds.includes(activeHumanEngine)), t);
  }, [activeHumanEngine, engineStatuses, readyEngineIds, t]);
  /** The composer addresses a digital human by name. */
  const composerPlaceholder = activeHuman
    ? t("humans.composerPlaceholder", { name: activeHuman.name })
    : undefined;
  /** A start-screen question is sent like any typed message. */
  const sendToActiveConversation = useCallback((text: string) => {
    void sendMessage(text);
  }, [sendMessage]);
  const deleteTargetConversationCount = deleteTarget
    ? unifiedConversations.filter(
        (e) => e.conversation.botId === deleteTarget.id && e.conversation.messages.length > 0,
      ).length
    : 0;

  // Show splash while loading
  if (engineStatuses === null) {
    return <SplashScreen />;
  }

  const composerWorkspaceId =
    activeConversation?.pendingWorkspaceId ??
    (activeConversationWorkspaceId && activeConversationWorkspaceId !== "__pixie_unbound__"
      ? activeConversationWorkspaceId
      : null) ??
    newConversationWorkspaceId ??
    defaultWorkspacePath ??
    activeWorkspaceId ??
    workspaces[0]?.id ??
    null;
  const composerWorkspacePath =
    workspaces.find((w) => w.id === composerWorkspaceId)?.path ?? composerWorkspaceId;
  const composerWorkspaceName =
    workspaces.find((w) => w.id === composerWorkspaceId)?.name ??
    composerWorkspaceId?.replace(/\\/g, "/").split("/").filter(Boolean).pop() ??
    null;

  return (
    <div className="flex h-screen overflow-hidden bg-[var(--bg-primary)] text-[var(--text-primary)]">
        <Sidebar
          entries={unifiedConversations}
          workspaces={workspaces}
          defaultWorkspacePath={defaultWorkspacePath}
          activeId={activeId}
          generatingIds={generatingIds}
        onSelect={handleSelectConversation}
        onNew={handleNewConversation}
        defaultEngine={defaultEngine}
        installedEngineIds={installedEngineIds}
        onDelete={deleteConversation}
        onRename={renameConversation}
        onOpenSettings={() => openMainView("settings")}
        onOpenTasks={() => openMainView("tasks")}
        onOpenLoops={() => openMainView("loops")}
        onOpenSkills={() => openMainView("skills")}
        onOpenApplications={() => openMainView("applications")}
        isOpen={sidebarOpen}
        onClose={closeSidebar}
        loopTasks={loopTasks}
        bots={bots}
        botsLoaded={botsLoaded}
        botsError={botsError}
        humansOpen={displayMainView === "chat" && !activeConversation}
        onRetryHumans={() => void refreshBots()}
        onOpenHumans={openHumansHome}
        onCreateHuman={() => openHumanStudio({ kind: "create" })}
        onSelectHuman={continueHumanConversation}
        onNewHumanConversation={startHumanConversationById}
        onEditHuman={editHuman}
      />

      <div className="flex-1 flex flex-col min-w-[420px]" data-page-find-scope="main">
        {mainViewLoading && <LoadingPanel onCancel={cancelMainViewLoad} />}

        {/* Global error banner — rendered in EVERY main view (chat, tasks,
            loops, skills, settings), not just the chat column. An engine
            failure while the user is on another screen must still be visible
            instead of silently interrupting with no feedback anywhere. */}
        {!mainViewLoading && error && (
          <div className="shrink-0 px-4 py-2 bg-red-900/30 border-b border-red-800/50 text-red-300 text-xs flex items-center justify-between">
            <span className="break-all">{error}</span>
            <button onClick={clearError} className="shrink-0 ml-2 text-red-400 hover:text-red-200 transition-colors">{t('common.dismiss')}</button>
          </div>
        )}

        {!mainViewLoading && displayMainView === "chat" && (
          <>
            {/* Header — drag empty areas to move window */}
            <header
              className={`relative shrink-0 flex items-center px-4 py-3 border-b border-[var(--border-color)] bg-[var(--bg-primary)] ${navigator.platform?.includes("Mac") && !sidebarOpen ? "pl-20" : ""}`}
              onMouseDown={handleDragRegion}
            >
              <div className="flex items-center gap-3 flex-1 min-w-0">
                {!sidebarOpen && (
                  <button
                    onClick={() => {
                      setMainView("chat");
                      createConversation(undefined, newConversationEngine);
                    }}
                    className="p-1.5 rounded-lg hover:bg-[var(--bg-tertiary)] text-[var(--text-secondary)] transition-colors"
                    title={t('header.newSession', { shortcut: formatShortcut(shortcuts.newChat, t) })}
                    aria-label={t('header.newSession', { shortcut: formatShortcut(shortcuts.newChat, t) })}
                  >
                    <svg width="20" height="20" viewBox="0 0 20 20" fill="none">
                      <path d="M10 4v12M4 10h12" stroke="currentColor" strokeWidth="2" strokeLinecap="round" />
                    </svg>
                  </button>
                )}
                <button
                  onClick={() => setSidebarOpen((prev) => !prev)}
                  className="p-1.5 rounded-lg hover:bg-[var(--bg-tertiary)] text-[var(--text-secondary)] transition-colors"
                  title={sidebarOpen ? t('header.hideSidebar') : t('header.showSidebar')}
                  aria-label={sidebarOpen ? t('header.hideSidebar') : t('header.showSidebar')}
                >
                  <svg width="20" height="20" viewBox="0 0 20 20" fill="none">
                    <path d="M3 5h14M3 10h14M3 15h14" stroke="currentColor" strokeWidth="2" strokeLinecap="round" />
                  </svg>
                </button>
                <div className="min-w-0 flex-1">
                  {activeHuman ? (
                    /* A digital human's conversation: the digital human is the
                       title, the conversation's own title sits under it. */
                    <>
                      <div className="flex items-center gap-2">
                        <BotAvatar name={activeHuman.name} avatar={activeHuman.avatar} />
                        <h1 className="text-sm font-semibold text-[var(--text-primary)] truncate">
                          {activeHuman.name}
                        </h1>
                      </div>
                      {activeConversation && (headerEditing ? (
                        <input
                          ref={headerEditRef}
                          type="text"
                          value={headerEditValue}
                          onChange={(e) => setHeaderEditValue(e.target.value)}
                          onBlur={commitHeaderEdit}
                          onKeyDown={(e) => {
                            if (e.key === "Enter") commitHeaderEdit();
                            if (e.key === "Escape") setHeaderEditing(false);
                          }}
                          aria-label={t('header.editTitle')}
                          className="w-full rounded border border-[var(--accent)] bg-[var(--bg-primary)] px-1 py-0 text-xs text-[var(--text-primary)] outline-none"
                        />
                      ) : (
                        <button
                          type="button"
                          onClick={() => {
                            setHeaderEditValue(activeConversation.title);
                            setHeaderEditing(true);
                            setTimeout(() => headerEditRef.current?.select(), 0);
                          }}
                          className="-ml-1 flex max-w-full items-center gap-1 rounded px-1 text-[11px] text-[var(--text-secondary)] transition-colors hover:text-[var(--text-primary)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)]"
                          title={t('header.editTitle')}
                          aria-label={t('header.editTitle')}
                        >
                          <span className="truncate">{activeConversation.title}</span>
                          <svg width="12" height="12" viewBox="0 0 14 14" fill="none" className="shrink-0 opacity-60">
                            <path d="M10.5 1.5l2 2-9 9H1.5v-2l9-9zM13.5 4.5l-2-2" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round"/>
                          </svg>
                        </button>
                      ))}
                    </>
                  ) : (
                  <>
                  {headerEditing ? (
                    <input
                      ref={headerEditRef}
                      type="text"
                      value={headerEditValue}
                      onChange={(e) => setHeaderEditValue(e.target.value)}
                      onBlur={commitHeaderEdit}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") commitHeaderEdit();
                        if (e.key === "Escape") setHeaderEditing(false);
                      }}
                      aria-label={t('header.editTitle')}
                      className="text-sm font-semibold text-[var(--text-primary)] bg-[var(--bg-primary)] border border-[var(--accent)] rounded px-1 py-0 outline-none w-full"
                    />
                  ) : (
                    <div className="flex items-center gap-2">
                      <h1 className="text-sm font-semibold text-[var(--text-primary)] truncate">
                        {activeConversation?.title ?? t('app.name')}
                      </h1>
                      {activeConversation && (
                        <button
                          onClick={() => {
                            setHeaderEditValue(activeConversation.title);
                            setHeaderEditing(true);
                            setTimeout(() => headerEditRef.current?.select(), 0);
                          }}
                          className="p-0.5 rounded hover:bg-[var(--bg-tertiary)] text-[var(--text-secondary)] hover:text-[var(--text-primary)] transition-colors shrink-0"
                          title={t('header.editTitle')}
                          aria-label={t('header.editTitle')}
                        >
                          <svg width="14" height="14" viewBox="0 0 14 14" fill="none">
                            <path d="M10.5 1.5l2 2-9 9H1.5v-2l9-9zM13.5 4.5l-2-2" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round"/>
                          </svg>
                        </button>
                      )}
                    </div>
                  )}
                  </>
                  )}
                  {(activeWorkspace || activeConversation) && (
                    <p className="text-[10px] text-[var(--text-secondary)] truncate" title={activeWorkspace?.path ?? undefined}>
                      {activeWorkspace && defaultWorkspacePath && activeWorkspace.path !== defaultWorkspacePath && (
                        <>
                          📁 {activeWorkspace.name}
                          {activeConversation && <span className="mx-1">·</span>}
                        </>
                      )}
                      {activeConversation && (
                        <EngineBadge engine={activeConversation.engine} />
                      )}
                    </p>
                  )}
                </div>
              </div>
              {/* A digital human's conversation: start another one with it, or
                  change who it is */}
              {activeConversation && activeLiveBot && (
                <>
                  <button
                    type="button"
                    onClick={() => startHumanConversationById(activeBotId)}
                    className="shrink-0 ml-2 p-1.5 rounded-lg text-[var(--accent)] hover:bg-[var(--bg-tertiary)] transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)]"
                    title={t('humans.newConversationWith', { name: activeHuman?.name ?? "" })}
                    aria-label={t('humans.newConversationWith', { name: activeHuman?.name ?? "" })}
                  >
                    <svg width="18" height="18" viewBox="0 0 16 16" fill="none">
                      <path d="M2 3.5A1.5 1.5 0 013.5 2h9A1.5 1.5 0 0114 3.5v6a1.5 1.5 0 01-1.5 1.5H6.5L3 13.5V11h-.5A1.5 1.5 0 011 9.5v-6z" stroke="currentColor" strokeWidth="1.2" strokeLinejoin="round" />
                      <path d="M8 4.5v4M6 6.5h4" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
                    </svg>
                  </button>
                  <button
                    type="button"
                    onClick={() => editHuman(activeBotId)}
                    className="shrink-0 ml-1 p-1.5 rounded-lg text-[var(--accent)] hover:bg-[var(--bg-tertiary)] transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)]"
                    title={t('humans.editName', { name: activeHuman?.name ?? "" })}
                    aria-label={t('humans.editName', { name: activeHuman?.name ?? "" })}
                  >
                    <svg width="18" height="18" viewBox="0 0 14 14" fill="none">
                      <path d="M10.5 1.5l2 2-9 9H1.5v-2l9-9zM13.5 4.5l-2-2" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round"/>
                    </svg>
                  </button>
                </>
              )}
              <button
                onClick={() => setSearchOpen(true)}
                className="shrink-0 ml-2 p-1.5 rounded-lg text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)] transition-colors"
                title={t('header.searchKb', { shortcut: formatShortcut(shortcuts.toggleSearch, t) })}
                aria-label={t('header.searchKb', { shortcut: formatShortcut(shortcuts.toggleSearch, t) })}
              >
                <svg width="20" height="20" viewBox="0 0 20 20" fill="none">
                  <circle cx="8.5" cy="8.5" r="5.5" stroke="currentColor" strokeWidth="1.5" />
                  <path d="M13 13L17 17" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
                </svg>
              </button>
              <button
                onClick={handleOpenObsidian}
                className="shrink-0 ml-1 p-1.5 rounded-lg text-[var(--text-secondary)] hover:bg-[var(--text-secondary)]/10 hover:text-[var(--text-primary)] transition-colors"
                title={t('header.openKbObsidian')}
                aria-label={t('header.openKbObsidian')}
              >
                <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                  <ellipse cx="12" cy="6" rx="8" ry="3" />
                  <path d="M4 6v6c0 1.5 3.5 3 8 3s8-1.5 8-3V6" />
                  <path d="M4 12v6c0 1.5 3.5 3 8 3s8-1.5 8-3v-6" />
                </svg>
              </button>
              <button
                onClick={handleToggleCliTerminal}
                disabled={!canToggleCli}
                className={`shrink-0 ml-2 p-1.5 rounded-lg bg-[var(--bg-primary)] transition-colors disabled:opacity-30 disabled:cursor-not-allowed ${
                  cliTerminalOpen
                    ? "text-[var(--accent)] hover:bg-[var(--bg-tertiary)]"
                    : "text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)]"
                }`}
                title={
                  canToggleCli
                    ? `${t('header.toggleCliTerminal', { shortcut: formatShortcut(shortcuts.toggleCliTerminal, t) })} · ${engineLabel(cliTargetEngine, t)}`
                    : t('header.toggleCliTerminalNone')
                }
                aria-label={t('header.toggleCliTerminal')}
                aria-pressed={cliTerminalOpen}
              >
                <svg width="20" height="20" viewBox="0 0 20 20" fill="none">
                  <rect x="2.5" y="3.5" width="15" height="13" rx="2" stroke="currentColor" strokeWidth="1.5" />
                  <path d="M5.5 7.5l2.5 2.5-2.5 2.5M9.5 12.5h4" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
                </svg>
              </button>
              <button
                onClick={() => setFileExplorerOpen((prev) => !prev)}
                disabled={!activeWorkspace}
                className={`shrink-0 ml-2 p-1.5 rounded-lg bg-[var(--bg-primary)] transition-colors ${
                  fileExplorerOpen
                    ? "text-[var(--accent)] hover:bg-[var(--bg-tertiary)]"
                    : "text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)]"
                } disabled:opacity-30 disabled:cursor-not-allowed`}
                title={activeWorkspace ? t('header.togglePreview') : t('header.addWorkspaceFirst')}
                aria-label={activeWorkspace ? t('header.togglePreview') : t('header.addWorkspaceFirst')}
              >
                {/* Right side-panel toggle */}
                <svg width="20" height="20" viewBox="0 0 20 20" fill="none">
                  <rect x="3" y="4" width="14" height="12" rx="2" stroke="currentColor" strokeWidth="1.5" />
                  <line x1="13" y1="4" x2="13" y2="16" stroke="currentColor" strokeWidth="1.5" />
                </svg>
              </button>
            </header>

            {activeConversation?.interaction === "terminal" ? (
              composerWorkspacePath ? (
                <Suspense fallback={<LoadingPanel />}>
                  <CliTerminal
                    conversationId={activeConversation.id}
                    engineId={activeConversation.engine}
                    cwd={composerWorkspacePath}
                    // The CLI titles its own session; offer that title to the
                    // conversation (a user rename still wins).
                    onSessionTitle={(title) =>
                      adoptAgentTitle(activeConversation.id, title)
                    }
                    selectedWorkspaceId={composerWorkspaceId}
                    selectedWorkspaceName={composerWorkspaceName}
                    // What the header already names: only a NON-default
                    // workspace is shown there, so when it is the default the
                    // pane is the only place the workspace can be seen/switched.
                    headerWorkspaceId={
                      activeWorkspace && activeWorkspace.path !== defaultWorkspacePath
                        ? activeWorkspace.path
                        : null
                    }
                    workspaces={recentWorkspaces}
                    onPickWorkspace={chooseActiveConversationWorkspace}
                    onSelectWorkspace={selectExistingWorkspace}
                    // Same rule as the composer: once the conversation has
                    // messages and a workspace of its own, the CLI is running
                    // in that directory and a pick here would change nothing
                    // but the sidebar.
                    workspaceLocked={
                      activeConversation.messages.length > 0 &&
                      activeConversationWorkspaceId !== "__pixie_unbound__"
                    }
                    engineLocked={
                      activeConversation.messages.length > 0
                    }
                    onEngineChange={handleEngineChange}
                    engineStatuses={engineStatuses}
                  />
                </Suspense>
              ) : (
                <div className="flex-1 flex items-center justify-center text-xs text-[var(--text-secondary)]">
                  {t("cliTerminal.needWorkspace")}
                </div>
              )
            ) : (
              <>
              {/* No conversation open: the digital-human home. With one: the
                  conversation and the composer. */}
              {activeConversation ? (
                <>
                  <div className="flex-1 min-h-0 flex flex-col">
                    <Suspense fallback={<LoadingPanel />}>
                      <ChatView
                        conversation={activeConversation}
                        isGenerating={isGenerating}
                        onOpenPreview={handleOpenPreview}
                        onRespondPermission={respondPermission}
                        onRetry={retryFailedMessage}
                        human={activeHuman}
                        onSend={sendToActiveConversation}
                        onEditHuman={activeLiveBot ? () => editHuman(activeLiveBot.id) : undefined}
                        engineNote={activeHumanEngineNote}
                        onFixEngine={activeLiveBot ? () => editHuman(activeLiveBot.id, "abilities") : undefined}
                      />
                    </Suspense>
                  </div>

                  {activeId && (
                    <QueueTray
                      items={messageQueues[activeId] ?? []}
                      onRemove={(msgId) => removeQueuedMessage(activeId, msgId)}
                      onClearAll={() => clearQueue(activeId)}
                    />
                  )}

                  <InputBar
                    onSend={(msg, images) => {
                      if (kbEnabled) {
                        void (async () => {
                          try {
                            const vaultPath = getConfig().vaultPath ?? null;
                            const results = await invoke<KbSearchResult[]>("search_kb", {
                              query: msg.trim(),
                              vaultPath,
                            });
                            if (results.length > 0) {
                              const ctx = formatKbContext(results);
                              sendMessage(`${ctx}\n${msg}`, undefined, images);
                              return;
                            }
                          } catch (e) {
                            console.error("[kb-context] search failed:", e);
                          }
                          // Fallback: send without KB context.
                          sendMessage(msg, undefined, images);
                        })();
                      } else {
                        sendMessage(msg, undefined, images);
                      }
                    }}
                    onEnqueue={(msg, images) => {
                      if (kbEnabled) {
                        void (async () => {
                          try {
                            const vaultPath = getConfig().vaultPath ?? null;
                            const results = await invoke<KbSearchResult[]>("search_kb", {
                              query: msg.trim(),
                              vaultPath,
                            });
                            if (results.length > 0) {
                              const ctx = formatKbContext(results);
                              enqueueMessage(`${ctx}\n${msg}`, images);
                              return;
                            }
                          } catch (e) {
                            console.error("[kb-context] search failed:", e);
                          }
                          enqueueMessage(msg, images);
                        })();
                      } else {
                        enqueueMessage(msg, images);
                      }
                    }}
                    onInterruptSend={(msg, images) => {
                      void (async () => {
                        await stopGeneration();
                        // Same KB enrichment as a normal send for the interrupting
                        // message (it IS a normal send, just preceded by a stop).
                        if (kbEnabled) {
                          try {
                            const vaultPath = getConfig().vaultPath ?? null;
                            const results = await invoke<KbSearchResult[]>("search_kb", {
                              query: msg.trim(),
                              vaultPath,
                            });
                            if (results.length > 0) {
                              const ctx = formatKbContext(results);
                              sendMessage(`${ctx}\n${msg}`, undefined, images);
                              return;
                            }
                          } catch (e) {
                            console.error("[kb-context] search failed:", e);
                          }
                        }
                        sendMessage(msg, undefined, images);
                      })();
                    }}
                    onStop={() => stopGeneration()}
                    isGenerating={isGenerating}
                    disabled={false}
                    disabledHint={t('chat.addWorkspaceHint')}
                    value={draft}
                    onChange={handleDraftChange}
                    textareaRef={composerRef}
                    stopShortcutLabel={formatShortcut(shortcuts.stopGeneration, t)}
                    skills={skills}
                    workspacePath={composerWorkspacePath}
                    selectedWorkspaceId={composerWorkspaceId}
                    selectedWorkspaceName={composerWorkspaceName}
                    workspaceLocked={
                      !!activeConversation &&
                      activeConversation.messages.length > 0 &&
                      activeConversationWorkspaceId !== "__pixie_unbound__"
                    }
                    onPickWorkspace={chooseActiveConversationWorkspace}
                    workspaces={recentWorkspaces}
                    onSelectWorkspace={selectExistingWorkspace}
                    engine={activeConversation?.engine}
                    conversationId={activeId}
                    engineLocked={
                      !!activeConversation && activeConversation.messages.length > 0
                    }
                    onEngineChange={handleEngineChange}
                    readyEngineIds={readyEngineIds}
                    onRedetectEngine={probeEngineStatus}
                    engineStatuses={engineStatuses}
                    installReminder={installReminder}
                    onInstallEngine={installEngine}
                    onLoginEngine={engineLogin}
                    onOpenSettings={() => openMainView("settings")}
                    onConfigureEngine={(engine) => openMainView("settings", engine)}
                    model={activeConversation?.model}
                    onModelChange={handleModelChange}
                    engineModelConfigs={engineModelConfigs}
                    kbEnabled={kbEnabled}
                    onToggleKb={() => setKbEnabled((v) => !v)}
                    usage={lastAssistantUsage}
                    onNewSession={() => void resetSession(activeId ?? undefined)}
                    placeholder={composerPlaceholder}
                  />
                  </>
              ) : (
                <Suspense fallback={<LoadingPanel />}>
                  <HumanHome
                    bots={bots}
                    loaded={botsLoaded}
                    error={botsError}
                    conversations={unifiedConversations}
                    generatingIds={generatingIds}
                    engineStatuses={engineStatuses}
                    readyEngineIds={readyEngineIds}
                    onRetry={() => void refreshBots()}
                    onCreate={(templateId) => openHumanStudio(templateId ? { kind: "create", templateId } : { kind: "create" })}
                    onChat={continueHumanConversation}
                    onNewConversation={startHumanConversationById}
                    onEdit={editHuman}
                    onDelete={requestDeleteHuman}
                    onNewPlainChat={() => handleNewConversation()}
                  />
                </Suspense>
              )}
              </>
            )}
          </>
        )}

        {/* Scheduled Tasks panel — also lists (read-only) cron jobs that
            agents created inside their workspaces */}
        {!mainViewLoading && displayMainView === "tasks" && (
          <Suspense fallback={<LoadingPanel />}>
          <ScheduledTasksPanel
            workspaces={workspaces}
            tasks={scheduledTasks}
            runs={taskRuns}
            cronSources={cronSources}
            onCreate={createTask}
            onUpdate={updateTask}
            onDelete={deleteTask}
            onToggle={toggleTask}
            onRunNow={async (taskId) => {
              try {
                const convId = await runTaskNow(taskId);
                const task = scheduledTasks.find((t) => t.id === taskId);
                if (task && convId) {
                  addRunningTask({
                    id: convId,
                    taskName: task.name,
                    prompt: task.prompt,
                    workspace: task.workspace,
                  });
                  setMainView("chat");
                }
              } catch (e) {
                console.error("run now failed", e);
              }
            }}
            onClose={() => setMainView("chat")}
          />
          </Suspense>
        )}

        {/* The digital-human studio: create wizard and editor */}
        {!mainViewLoading && displayMainView === "human-studio" && studio && (
          <Suspense fallback={<LoadingPanel />}>
          <HumanStudio
            key={studio.key}
            mode={studio.mode}
            resume={studioResume}
            bots={bots}
            workspaces={workspaces}
            defaultEngine={newConversationEngine}
            engineStatuses={engineStatuses}
            readyEngineIds={readyEngineIds}
            onCreate={createBot}
            onUpdate={updateHuman}
            onInstallEngine={installEngine}
            onLoginEngine={engineLogin}
            onRedetectEngine={probeEngineStatus}
            onOpenSettings={() => openMainView("settings")}
            onConfigureEngine={(engine) => openMainView("settings", engine)}
            onStartChat={startHumanConversation}
            onClose={() => setMainView("chat")}
            onResumeChange={setStudioResume}
          />
          </Suspense>
        )}

        {!mainViewLoading && displayMainView === "loops" && (
          <Suspense fallback={<LoadingPanel />}>
          <LoopTasksPanel
            workspaces={workspaces}
            activeWorkspacePath={activeWorkspace?.path ?? null}
            tasks={loopTasks}
            iterations={loopIterations}
            onCreate={createLoopTask}
            onUpdate={updateLoopTask}
            onDelete={deleteLoopTask}
            onToggle={toggleLoopTask}
            onStart={startLoopTask}
            onPause={pauseLoopTask}
            onResume={resumeLoopTask}
            onResumeWithPrompt={resumeLoopTaskWithPrompt}
            onStop={stopLoopTask}
            onDiscard={discardLoopTask}
            onLoadIterations={loadLoopIterations}
            onClose={() => setMainView("chat")}
          />
          </Suspense>
        )}

        {!mainViewLoading && displayMainView === "skills" && (
          <Suspense fallback={<LoadingPanel />}>
          <MarketplacePanel
            onClose={() => setMainView("chat")}
            section="skills"
            onSkillsChanged={() => reloadSkills({ force: true })}
            onStartApplicationStudio={startApplicationStudio}
            defaultEngine={defaultEngine}
            installedEngineIds={installedEngineIds}
            engineModelConfigs={engineModelConfigs}
          />
          </Suspense>
        )}

        {!mainViewLoading && displayMainView === "applications" && (
          <Suspense fallback={<LoadingPanel />}>
          <MarketplacePanel
            onClose={() => setMainView("chat")}
            section="applications"
            onSkillsChanged={() => reloadSkills({ force: true })}
            onStartApplicationStudio={startApplicationStudio}
            defaultEngine={defaultEngine}
            installedEngineIds={installedEngineIds}
            engineModelConfigs={engineModelConfigs}
            openApplicationId={applicationToOpen}
            onOpenedApplication={() => setApplicationToOpen(null)}
            onAppChatTargetChange={setAppChatTarget}
          />
          </Suspense>
        )}

        {!mainViewLoading && displayMainView === "settings" && (
          <Suspense fallback={<LoadingPanel />}>
          <Settings
            readyEngineIds={readyEngineIds}
            probingEngineIds={probingEngineIds}
            engineStatuses={engineStatuses}
            installEngine={installEngine}
            engineLogin={engineLogin}
            probeEngineStatus={probeEngineStatus}
            theme={theme}
            onThemeChange={handleThemeChange}
            uiScale={uiScale}
            onUiScaleChange={handleUiScaleChange}
            onClose={() => setMainView("chat")}
            systemPrompt={systemPrompt}
            onSystemPromptChange={handleSystemPromptChange}
            richRender={richRender}
            onRichRenderChange={setRichRender}
            engineModelConfigs={engineModelConfigs}
            onEngineModelConfigChange={handleEngineModelConfigChange}
            defaultWorkspacePath={defaultWorkspacePath}
            onPickDefaultWorkspace={handlePickDefaultWorkspace}
            onResetDefaultWorkspace={handleResetDefaultWorkspace}
            vaultPath={getConfig().vaultPath}
            onPickVault={handlePickVault}
            onResetVault={handleResetVault}
            defaultVaultPath={defaultVaultPath}
            onBackfill={handleBackfill}
            backfillStatus={backfillStatus}
            shortcuts={shortcuts}
            onShortcutsChange={setShortcuts}
            focusEngine={settingsFocusEngine}
          />
          </Suspense>
        )}
      </div>

      {/* The right panel stays mounted while a workspace is active and is just
          hidden via `display` when closed, so its state survives close/reopen.
          It is NOT keyed by workspace, so the per-workspace terminals mounted
          inside it also persist across workspace switches. */}
      {activeWorkspace?.path && (
        <div className="h-full shrink-0" data-page-find-scope="right-panel" style={{ display: fileExplorerOpen ? "block" : "none" }}>
          <Suspense fallback={<LoadingPanel />}>
          <FileExplorer
            workspacePath={activeWorkspace.path}
            previewTarget={previewTarget}
            applicationMode={isApplicationStudioSession}
            defaultEngine={defaultEngine}
            installedEngineIds={installedEngineIds}
            engineModelConfigs={engineModelConfigs}
            onApplicationInstalled={(id) => {
              setApplicationToOpen(id);
              setMainView("applications");
              setFileExplorerOpen(false);
            }}
            onAppChatTargetChange={setAppChatTarget}
          />
          </Suspense>
        </div>
      )}

      {/* Search palette popup — fixed overlay, doesn't shift page content */}
      <Suspense fallback={null}>
        <SearchPalette
          open={searchOpen}
          onClose={() => setSearchOpen(false)}
          onOpenPreview={(path) => handleOpenPreview({ kind: "file", path })}
        />
      </Suspense>
      <Suspense fallback={null}>
        <PageFind />
      </Suspense>

      {/* System-level floating chat for the active application. Rendered in
          the host DOM (outside every app iframe) at z-[60] so it stays above
          fullscreen app views; identical for all applications. */}
      {appChatTarget && (
        <Suspense fallback={null}>
          <ApplicationChat
            target={appChatTarget}
            defaultEngine={defaultEngine}
            installedEngineIds={installedEngineIds}
          />
        </Suspense>
      )}

      {/* Removing a digital human cannot be undone: it is confirmed in-app
          (not with the webview's blocking confirm()), saying exactly what
          stays — its conversations and its folder. */}
      <ConfirmDialog
        open={deleteTarget !== null}
        title={t("humans.deleteTitle", { name: deleteTarget?.name ?? "" })}
        body={
          <>
            <p>{t("humans.deleteBody")}</p>
            {deleteTargetConversationCount > 0 && (
              <p className="mt-1.5">{t("humans.deleteKeepsChats", { count: deleteTargetConversationCount })}</p>
            )}
            {deleteTarget && isDedicatedBotWorkspace(deleteTarget.workspace) && (
              <p className="mt-1.5">{t("humans.deleteKeepsFolder")}</p>
            )}
            {deleteError && (
              <p role="alert" className="mt-2 text-red-300 [overflow-wrap:anywhere]">
                {t("humans.deleteFailed", { error: deleteError })}
              </p>
            )}
          </>
        }
        confirmLabel={t("common.delete")}
        busyLabel={t("humans.deleting")}
        cancelLabel={t("common.cancel")}
        danger
        busy={deleting}
        onConfirm={() => void confirmDeleteHuman()}
        onCancel={() => {
          if (!deleting) setDeleteTarget(null);
        }}
        returnFocusTo={getDeleteTrigger}
      />
    </div>
  );
}

/** Outer shell: load/migrate persisted state from disk before mounting AppShell.
 *  The real tree (including useChat, which seeds React state from getConfig()/
 *  getHistory()) only mounts once bootstrap() has resolved, so those reads see
 *  populated data instead of defaults. Shows the splash while loading. */
export default function App() {
  const [ready, setReady] = useState(false);
  useEffect(() => {
    let alive = true;
    bootstrap()
      .then(() => {
        if (alive) setReady(true);
      })
      .catch((e) => {
        // Don't hang on the splash forever — proceed with defaults so the app
        // is usable even if disk I/O fails.
        console.error("[storage] bootstrap failed", e);
        if (alive) setReady(true);
      });
    return () => {
      alive = false;
    };
  }, []);
  if (!ready) return <SplashScreen />;
  return <AppShell />;
}
