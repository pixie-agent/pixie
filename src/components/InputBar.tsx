import { useState, useRef, useEffect, useCallback } from "react";
import { useTranslation } from "../hooks/useTranslation";
import { appLocale } from "../lib/i18nFormat";
import { invoke, convertFileSrc } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { UnlistenFn } from "@tauri-apps/api/event";
import SkillsDropdown from "./SkillsDropdown";
import WorkspaceDropdown from "./WorkspaceDropdown";
import type { MessageUsage, SkillEntry, AgentEngineId, EngineModelConfigs, EngineStatus, ModelEntry, WorkspaceState } from "../types";
import { notInstalledEngineIds } from "../types";
import { useAcpAgents } from "../hooks/useAcpAgents";
import EngineInstallHint from "./EngineInstallHint";
import { engineLabel, formatTokenCount } from "../lib/i18nFormat";
import { contextWindowFor } from "../lib/contextWindow";
import { getExtension, IMAGE_EXTENSIONS } from "../preview";

interface InputBarProps {
  onSend: (message: string, images?: string[]) => void;
  onStop: () => void;
  /** Queue a message while generating (sent automatically when the current
   *  turn finishes). Absent ⇒ queueing unsupported (hard block as before). */
  onEnqueue?: (message: string, images?: string[]) => void;
  /** Stop the streaming turn and send this message immediately. */
  onInterruptSend?: (message: string, images?: string[]) => void;
  isGenerating: boolean;
  disabled?: boolean;
  disabledHint?: string;
  value: string;
  onChange: (value: string) => void;
  textareaRef: React.RefObject<HTMLTextAreaElement | null>;
  skills: SkillEntry[];
  /** Active workspace folder path (= Claude's CWD). Used to render @mentions
   *  relative to the project so they resolve cleanly. null when no workspace. */
  workspacePath?: string | null;
  selectedWorkspaceId: string | null;
  selectedWorkspaceName?: string | null;
  workspaceLocked: boolean;
  /** Recent workspaces for the quick-pick dropdown (most recent first). */
  workspaces: WorkspaceState[];
  /** Pick one of the recent workspaces from the dropdown. */
  onSelectWorkspace: (workspaceId: string) => void;
  /** Open the native folder picker (dropdown's "choose another folder" row). */
  onPickWorkspace: () => void;
  /** Engine of the active conversation. */
  engine?: AgentEngineId;
  /** True once the conversation has messages — the engine can no longer be
   *  switched (each engine keeps its own session continuity; mixing engines
   *  mid-conversation breaks resume). */
  engineLocked: boolean;
  /** Called when the user switches the conversation to another engine. */
  onEngineChange: (engine: AgentEngineId) => void;
  /** Engines that are installed + ready; the engine switcher is limited to these. */
  readyEngineIds: AgentEngineId[];
  /** Engine grid (null while loading). Present → the switcher also lists
   *  enabled-but-not-installed agents and shows an install hint for them. */
  engineStatuses?: EngineStatus[] | null;
  /** Engine id the "no agent CLI installed yet" reminder points at (or null). */
  installReminder?: string | null;
  /** One-click install of an engine's CLI. */
  onInstallEngine?: (engine: AgentEngineId) => Promise<{ success: boolean; output: string }>;
  /** Spawn an engine's login flow (opens a browser; fire-and-forget).
   *  Resolves null when started, else a message to show the user. */
  onLoginEngine?: (engine: AgentEngineId) => Promise<string | null>;
  /** Open the Settings page (install/login also lives there). */
  onOpenSettings?: () => void;
  /** Current model override for the active conversation. */
  model?: string;
  /** Called when the user picks a different model. */
  onModelChange: (model: string | undefined) => void;
  /** Global engine model configs (for showing default model label). */
  engineModelConfigs: EngineModelConfigs;
  /** Whether knowledge base context is enabled for the next message. */
  kbEnabled: boolean;
  /** Toggle knowledge base context on/off. */
  onToggleKb: () => void;
  /** Localized label of the customizable stop-generation shortcut. */
  stopShortcutLabel?: string;
  /** Active conversation id (probes live-session state for the context menu). */
  conversationId?: string;
  /** Latest assistant usage — carries the context-occupancy snapshot. */
  usage?: MessageUsage;
  /** True while a /compact turn is in flight on the active conversation. */
  compacting?: boolean;
  /** Run /compact on the conversation's live CLI session (claude/codebuddy). */
  onCompactContext?: () => void;
  /** Kill the session and rebind to a fresh one (next message starts clean). */
  onNewSession?: () => void;
}

const MAX_CHARS = 8000;

/** The "no agent CLI installed yet" reminder is dismissed once per app
 *  session, not per composer mount — switching conversations must not bring
 *  it back. */
let reminderDismissedSession = false;

/** Trailing path segment (cross-platform): the part after the last separator. */
function basename(p: string): string {
  const norm = p.replace(/\\/g, "/");
  const parts = norm.split("/").filter(Boolean);
  return parts[parts.length - 1] ?? p;
}

/** Express an absolute file path relative to the workspace when it lives inside
 *  it, otherwise return it unchanged (absolute). Claude Code resolves @mentions
 *  against its CWD — the workspace — so relative paths read cleanly and resolve. */
function toWorkspaceRelative(absPath: string, workspace?: string | null): string {
  if (!workspace) return absPath;
  const norm = (p: string) => p.replace(/\\/g, "/").replace(/\/+$/, "");
  const base = norm(workspace);
  const abs = norm(absPath);
  if (abs === base) return ".";
  if (abs.startsWith(base + "/")) return abs.slice(base.length + 1);
  return absPath;
}

/** Map an image MIME type to a file extension for the saved paste file. */
function mimeToExt(mime: string): string {
  const sub = mime.split("/")[1] ?? "";
  if (sub === "jpeg") return "jpg";
  return sub || "png";
}

/** Whether a staged attachment points at an image — previewable inline and
 *  eligible for a native image content block. Shares `IMAGE_EXTENSIONS` with the
 *  right-side preview panel so "image" means the same thing app-wide. */
const isImagePath = (path: string) => IMAGE_EXTENSIONS.has(getExtension(basename(path)));

/** Read a Blob as a bare base64 string (the data: URL prefix is stripped) so it
 *  can be sent compactly over IPC and decoded back to bytes by the backend. */
function blobToBase64(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const result = reader.result;
      if (typeof result !== "string") {
        reject(new Error("Failed to read image"));
        return;
      }
      const comma = result.indexOf(",");
      resolve(comma >= 0 ? result.slice(comma + 1) : result);
    };
    reader.onerror = () => reject(reader.error ?? new Error("FileReader error"));
    reader.readAsDataURL(blob);
  });
}

export default function InputBar({
  onSend,
  onStop,
  onEnqueue,
  onInterruptSend,
  isGenerating,
  disabled = false,
  disabledHint,
  value,
  onChange,
  textareaRef,
  skills,
  workspacePath,
  selectedWorkspaceId,
  selectedWorkspaceName,
  workspaceLocked,
  workspaces,
  onSelectWorkspace,
  onPickWorkspace,
  engine,
  engineLocked,
  onEngineChange,
  readyEngineIds,
  engineStatuses = null,
  installReminder = null,
  onInstallEngine,
  onLoginEngine,
  onOpenSettings,
  model,
  onModelChange,
  engineModelConfigs,
  kbEnabled,
  onToggleKb,
  stopShortcutLabel,
  conversationId,
  usage,
  compacting,
  onCompactContext,
  onNewSession,
}: InputBarProps) {
  const { t, currentLanguage } = useTranslation();
  const { engines: allEngines, acpAgents } = useAcpAgents();
  // --- Agent install hint (contextual, non-blocking) ----------------------
  // Enabled agents whose CLI is missing are listed as "(未安装)" so the user
  // can see them; picking one does not switch the conversation but shows the
  // hint row. The conversation's own engine, if its CLI went missing, and the
  // "nothing installed yet" reminder (Claude Code) get the same row.
  const [pendingInstall, setPendingInstall] = useState<AgentEngineId | null>(null);
  const [hintDismissed, setHintDismissed] = useState<AgentEngineId | null>(null);
  const statusById = new Map<string, EngineStatus>((engineStatuses ?? []).map((s) => [s.id, s]));
  const notInstalled = notInstalledEngineIds(allEngines, engineStatuses);
  // A picked-but-not-installed agent stops being the hint target once its
  // install went through (the grid refresh flips `available`).
  const pending =
    pendingInstall && statusById.get(pendingInstall)?.available === false ? pendingInstall : null;
  const reminder =
    installReminder && !reminderDismissedSession && statusById.get(installReminder)?.available === false
      ? (installReminder as AgentEngineId)
      : null;
  const hintEngine: AgentEngineId | null = engine
    ? (pending ??
      (statusById.get(engine)?.available === false ? engine : null) ??
      reminder)
    : null;
  const hintStatus = hintEngine ? statusById.get(hintEngine) : undefined;
  const showHint = hintEngine !== null && hintDismissed !== hintEngine;
  const numberLocale = appLocale(currentLanguage);
  const [dropdownOpen, setDropdownOpen] = useState(false);
  const [workspaceDropdownOpen, setWorkspaceDropdownOpen] = useState(false);
  const [modelDropdownOpen, setModelDropdownOpen] = useState(false);
  const [customModelInput, setCustomModelInput] = useState("");
  const [modelSearch, setModelSearch] = useState("");
  const [contextOpen, setContextOpen] = useState(false);
  const [sessionAlive, setSessionAlive] = useState(false);
  const [availableModels, setAvailableModels] = useState<ModelEntry[]>([]);
  const [dragActive, setDragActive] = useState(false);
  /** Absolute file paths staged as attachments. On send these become @mentions
   *  appended to the message so Claude Code pulls them in as context. */
  const [attachments, setAttachments] = useState<string[]>([]);
  const containerRef = useRef<HTMLDivElement>(null);
  const skillsWrapperRef = useRef<HTMLDivElement>(null);
  const workspaceWrapperRef = useRef<HTMLDivElement>(null);
  const modelWrapperRef = useRef<HTMLDivElement>(null);
  const modelDropdownListRef = useRef<HTMLDivElement>(null);
  const modelSearchInputRef = useRef<HTMLInputElement>(null);
  const contextWrapperRef = useRef<HTMLDivElement>(null);

  const configuredDefaultModelId = useCallback((): string | undefined => {
    // Only the builtin engine still reads a default model from the env map —
    // CLI engines pick models per-conversation via the configOptions dropdown.
    if (engine !== "builtin") return undefined;
    const v = engineModelConfigs?.ANTHROPIC_MODEL;
    const trimmed = typeof v === "string" ? v.trim() : "";
    return trimmed || undefined;
  }, [engine, engineModelConfigs]);

  // Close any open dropdown the moment the input becomes disabled (e.g. the
  // active workspace is removed). Adjusting state during render avoids a
  // setState-in-effect; React discards the in-progress render and re-renders.
  if (disabled && dropdownOpen) {
    setDropdownOpen(false);
  }

  // Same render-adjust pattern: clear the model search whenever the dropdown
  // closes (via selection, Escape, or outside click) so it reopens fresh.
  if (!modelDropdownOpen && modelSearch) {
    setModelSearch("");
  }

  // Auto-resize textarea
  useEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = "auto";
    const lineHeight = 24;
    const minLines = 1;
    const maxLines = 8;
    const min = lineHeight * minLines;
    const max = lineHeight * maxLines;
    el.style.height = `${Math.max(min, Math.min(el.scrollHeight, max))}px`;
  }, [value, textareaRef]);

  // Whether drops / pastes should currently be accepted. Read from a ref so the
  // window-wide drag listener (subscribed once, below) never holds a stale
  // closure as `disabled` toggles. Generation no longer gates this: staged
  // attachments belong to the next message.
  const acceptInputRef = useRef(false);
  useEffect(() => {
    acceptInputRef.current = !disabled;
  }, [disabled]);

  const addAttachments = useCallback((paths: string[]) => {
    if (paths.length === 0) return;
    setAttachments((prev) => {
      const seen = new Set(prev);
      const next = [...prev];
      for (const p of paths) {
        if (p && !seen.has(p)) {
          seen.add(p);
          next.push(p);
        }
      }
      return next;
    });
  }, []);

  const removeAttachment = useCallback((path: string) => {
    setAttachments((prev) => prev.filter((p) => p !== path));
  }, []);

  // Native file drag-and-drop. Tauri intercepts OS-level drops and emits the
  // real file paths here (the webview's own HTML5 drop event only yields fake
  // `C:\fakepath\...` paths). Subscribed once on mount; the accept gate lives
  // in acceptInputRef so we don't resubscribe on every state change.
  useEffect(() => {
    const win = getCurrentWindow();
    let unlisten: UnlistenFn | undefined;
    win.onDragDropEvent((event) => {
      const payload = event.payload;
      if (payload.type === "enter" || payload.type === "over") {
        setDragActive(true);
      } else if (payload.type === "leave") {
        setDragActive(false);
      } else if (payload.type === "drop") {
        setDragActive(false);
        if (!acceptInputRef.current) return;
        addAttachments(payload.paths);
      }
    }).then((un) => {
      unlisten = un;
    });
    return () => {
      unlisten?.();
    };
  }, [addAttachments]);

  const handleSend = useCallback(() => {
    const trimmed = value.trim();
    if (disabled) return;
    if (!trimmed && attachments.length === 0) return;
    // Image attachments are handed to the backend as paths (`images`): Claude/
    // CodeBuddy embed them as native image content blocks, Cursor as @mentions.
    // Other files still become @mentions relative to the workspace.
    const imagePaths = attachments.filter(isImagePath);
    const mentions = attachments
      .filter((p) => !isImagePath(p))
      .map((p) => "@" + toWorkspaceRelative(p, workspacePath))
      .join("\n");
    const finalMessage = trimmed
      ? mentions
        ? `${trimmed}\n\n${mentions}`
        : trimmed
      : mentions;
    // While generating: Enter queues the message (sent automatically when the
    // current turn finishes) instead of being silently dropped.
    if (isGenerating && onEnqueue) {
      onEnqueue(finalMessage, imagePaths.length > 0 ? imagePaths : undefined);
      onChange("");
      setAttachments([]);
      return;
    }
    if (isGenerating) return; // no queue support (e.g. loop conversation)
    onSend(finalMessage, imagePaths.length > 0 ? imagePaths : undefined);
    onChange("");
    setAttachments([]);
  }, [value, attachments, isGenerating, disabled, onSend, onEnqueue, onChange, workspacePath]);

  /** Interrupt-send: stop the streaming turn and send this message as the
   *  next one immediately (ChatGPT-style "send now"). */
  const handleInterruptSend = useCallback(() => {
    const trimmed = value.trim();
    if (disabled || !isGenerating || !onInterruptSend) return;
    if (!trimmed && attachments.length === 0) return;
    const imagePaths = attachments.filter(isImagePath);
    const mentions = attachments
      .filter((p) => !isImagePath(p))
      .map((p) => "@" + toWorkspaceRelative(p, workspacePath))
      .join("\n");
    const finalMessage = trimmed
      ? mentions
        ? `${trimmed}\n\n${mentions}`
        : trimmed
      : mentions;
    onInterruptSend(finalMessage, imagePaths.length > 0 ? imagePaths : undefined);
    onChange("");
    setAttachments([]);
  }, [value, attachments, isGenerating, disabled, onInterruptSend, onChange, workspacePath]);

  const handleKeyDown = useCallback(
    (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
      if (e.key === "Enter" && !e.shiftKey) {
        // While a CJK IME (e.g. pinyin) is mid-composition, Enter confirms the
        // candidate into the textarea — it must NOT submit the message. Allow
        // the default composition-confirm behavior by bailing out entirely.
        // `isComposing` is the standard signal; keyCode 229 is the legacy
        // fallback some platforms emit during composition.
        if (e.nativeEvent.isComposing || e.keyCode === 229) return;
        e.preventDefault();
        handleSend();
      }
    },
    [handleSend]
  );

  // Open the native multi-file picker; returned paths are staged as attachments.
  // Allowed while generating: staged attachments ride along with the NEXT
  // message, so preparing them mid-turn is safe and useful.
  const handlePickFiles = useCallback(async () => {
    if (disabled) return;
    try {
      const result = await invoke<string[] | null>("pick_files");
      if (result && result.length > 0) addAttachments(result);
    } catch {
      /* ignore picker errors / cancellations */
    }
  }, [disabled, addAttachments]);

  // Paste a screenshot / copied image. The clipboard image Blob is base64-encoded
  // and written to disk by the backend; the returned path is staged as an
  // attachment, so it ships to the agent as an absolute @mention just like a
  // dragged-in file. Honors the same accept gate as drag-and-drop.
  const handlePaste = useCallback(
    async (e: React.ClipboardEvent<HTMLTextAreaElement>) => {
      if (!acceptInputRef.current) return;
      const items = e.clipboardData?.items;
      if (!items) return;
      // Array.from: DataTransferItemList is not iterable (no Symbol.iterator)
      // on some webviews (e.g. macOS WebKit).
      let sawImage = false;
      for (const item of Array.from(items)) {
        if (item.kind === "file" && item.type.startsWith("image/")) {
          const file = item.getAsFile();
          if (!file) continue;
          sawImage = true;
          try {
            const base64 = await blobToBase64(file);
            const path = await invoke<string>("save_pasted_image", {
              data: base64,
              ext: mimeToExt(item.type),
            });
            addAttachments([path]);
          } catch {
            /* ignore decode/write failures — paste silently no-ops */
          }
        }
      }
      // Swallow the default paste ONLY when there was an image, so plain text
      // pastes still land in the textarea and raw image bytes never leak in.
      if (sawImage) e.preventDefault();
    },
    [addAttachments]
  );

  // Close the skills dropdown when clicking outside of it.
  useEffect(() => {
    if (!dropdownOpen) return;
    const onDown = (e: PointerEvent) => {
      const target = e.target as Node;
      // Close if click is outside the skills dropdown wrapper
      if (skillsWrapperRef.current && !skillsWrapperRef.current.contains(target)) {
        setDropdownOpen(false);
      }
    };
    const id = requestAnimationFrame(() => {
      document.addEventListener("pointerdown", onDown);
    });
    return () => {
      cancelAnimationFrame(id);
      document.removeEventListener("pointerdown", onDown);
    };
  }, [dropdownOpen]);

  // Close the workspace dropdown when clicking outside of it.
  useEffect(() => {
    if (!workspaceDropdownOpen) return;
    const onDown = (e: PointerEvent) => {
      const target = e.target as Node;
      if (workspaceWrapperRef.current && !workspaceWrapperRef.current.contains(target)) {
        setWorkspaceDropdownOpen(false);
      }
    };
    const id = requestAnimationFrame(() => {
      document.addEventListener("pointerdown", onDown);
    });
    return () => {
      cancelAnimationFrame(id);
      document.removeEventListener("pointerdown", onDown);
    };
  }, [workspaceDropdownOpen]);

  // Close the model dropdown when clicking outside of it.
  useEffect(() => {
    if (!modelDropdownOpen) return;
    const onDown = (e: PointerEvent) => {
      const target = e.target as Node;
      if (modelWrapperRef.current && !modelWrapperRef.current.contains(target)) {
        setModelDropdownOpen(false);
        setCustomModelInput("");
      }
    };
    const id = requestAnimationFrame(() => {
      document.addEventListener("pointerdown", onDown);
    });
    return () => {
      cancelAnimationFrame(id);
      document.removeEventListener("pointerdown", onDown);
    };
  }, [modelDropdownOpen]);

  // Close the context popover when clicking outside of it.
  useEffect(() => {
    if (!contextOpen) return;
    const onDown = (e: PointerEvent) => {
      const target = e.target as Node;
      if (contextWrapperRef.current && !contextWrapperRef.current.contains(target)) {
        setContextOpen(false);
      }
    };
    const id = requestAnimationFrame(() => {
      document.addEventListener("pointerdown", onDown);
    });
    return () => {
      cancelAnimationFrame(id);
      document.removeEventListener("pointerdown", onDown);
    };
  }, [contextOpen]);

  // Probe live-session state when the context popover opens — it decides
  // whether /compact can run right now.
  useEffect(() => {
    if (!contextOpen || !conversationId) return;
    let cancelled = false;
    invoke<boolean>("has_live_session", { conversationId })
      .then((alive) => { if (!cancelled) setSessionAlive(alive); })
      .catch(() => { if (!cancelled) setSessionAlive(false); });
    return () => { cancelled = true; };
  }, [contextOpen, conversationId]);

  // Ensure the model dropdown always opens scrolled to the top (avoid focusing
  // the custom input at the bottom auto-scrolling the list), with the search
  // field taking focus immediately.
  useEffect(() => {
    if (!modelDropdownOpen) return;
    requestAnimationFrame(() => {
      modelDropdownListRef.current?.scrollTo({ top: 0 });
      modelSearchInputRef.current?.focus();
    });
  }, [modelDropdownOpen]);

  const fetchModelsForEngine = useCallback((engineId: AgentEngineId) => {
    invoke<ModelEntry[]>("list_models", { engine: engineId })
      .then((models) => {
        const seen = new Set<string>();
        const deduped: ModelEntry[] = [];
        for (const m of models) {
          const id = (m.id ?? "").trim();
          if (!id || seen.has(id)) continue;
          seen.add(id);
          deduped.push({ ...m, id });
        }
        setAvailableModels(deduped);
      })
      .catch(() => {
        setAvailableModels([]);
      });
  }, []);

  // Keep a model list for the active engine so the default model label can be
  // shown even when the dropdown is closed.
  useEffect(() => {
    if (!engine) return;
    fetchModelsForEngine(engine);
  }, [engine, fetchModelsForEngine]);

  useEffect(() => {
    if (modelDropdownOpen && engine) {
      fetchModelsForEngine(engine);
    }
  }, [modelDropdownOpen, engine, fetchModelsForEngine]);

  const handleSelectModel = useCallback((modelId: string | undefined) => {
    onModelChange(modelId);
    setModelDropdownOpen(false);
    setCustomModelInput("");
  }, [onModelChange]);

  // Insert the picked skill's invocation ("/skill-name ") into the draft.
  const handleSelectSkill = useCallback((skill: SkillEntry) => {
    const inv = skill.invocation;
    const next =
      value.trim().length === 0
        ? inv
        : value + (value.endsWith(" ") || value.endsWith("\n") ? "" : " ") + inv;
    onChange(next);
    setDropdownOpen(false);
    // Refocus the textarea and place the caret at the end. The auto-resize
    // effect (keyed on `value`) re-runs after onChange commits.
    requestAnimationFrame(() => {
      const el = textareaRef.current;
      if (!el) return;
      el.focus();
      el.setSelectionRange(el.value.length, el.value.length);
    });
  }, [value, onChange, textareaRef]);

  const toggleDropdown = useCallback(() => setDropdownOpen((v) => !v), []);

  const charCount = value.length;
  const nearLimit = charCount > MAX_CHARS * 0.9;
  const canSend = (value.trim().length > 0 || attachments.length > 0) && !disabled;

  // Filter the model list as the user types in the dropdown's search field
  // (matches both the display label and the raw id).
  const filteredModels = (() => {
    const q = modelSearch.trim().toLowerCase();
    if (!q) return availableModels;
    return availableModels.filter(
      (m) => m.label.toLowerCase().includes(q) || m.id.toLowerCase().includes(q)
    );
  })();

  const defaultModelLabel = (() => {
    if (!engine) return t('common.auto');
    const configured = configuredDefaultModelId();
    const fallback = availableModels[0]?.id;
    const id = configured ?? fallback;
    if (!id) return t('common.auto');
    return availableModels.find((m) => m.id === id)?.label ?? id;
  })();

  return (
    <div className="border-t border-[var(--border-color)] bg-[var(--bg-primary)] px-4 py-3">
      <div ref={containerRef} className="max-w-4xl mx-auto w-full">
        {attachments.length > 0 && (
          <div className="flex flex-wrap gap-1.5 mb-2 px-1">
            {attachments.map((path) => {
              const rel = toWorkspaceRelative(path, workspacePath);
              const isImg = isImagePath(path);
              return (
                <span
                  key={path}
                  className="inline-flex items-center gap-1 max-w-[240px] pl-2 pr-1 py-1 rounded-lg bg-[var(--bg-tertiary)] border border-[var(--border-color)] text-xs text-[var(--text-primary)]"
                  title={rel}
                >
                  {isImg ? (
                    // convertFileSrc routes through the Tauri asset protocol
                    // (enabled in tauri.conf.json) — a raw file:// <img> is
                    // blocked by the webview as cross-origin, which is why the
                    // thumbnail was blank before.
                    <img
                      src={convertFileSrc(path)}
                      alt={basename(path)}
                      className="shrink-0 w-6 h-6 rounded object-cover border border-[var(--border-color)]"
                    />
                  ) : (
                    <svg
                      width="13"
                      height="13"
                      viewBox="0 0 24 24"
                      fill="none"
                      stroke="currentColor"
                      strokeWidth="2"
                      strokeLinecap="round"
                      strokeLinejoin="round"
                      className="shrink-0 opacity-70"
                    >
                      <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z" />
                      <polyline points="14 2 14 8 20 8" />
                    </svg>
                  )}
                  <span className="truncate">{basename(path)}</span>
                  <button
                    type="button"
                    onClick={() => removeAttachment(path)}
                    title={t('inputBar.removeAttachment')}
                    aria-label={t('inputBar.removeAttachment')}
                    className="shrink-0 flex items-center justify-center w-4 h-4 rounded text-[var(--text-secondary)] hover:bg-[var(--border-color)] hover:text-[var(--text-primary)] transition-colors"
                  >
                    <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round">
                      <path d="M1 1l8 8M9 1l-8 8" />
                    </svg>
                  </button>
                </span>
              );
            })}
          </div>
        )}

        <div
          className={`flex items-end bg-[var(--bg-secondary)] border rounded-2xl focus-within:border-[var(--accent)] transition-colors ${
            dragActive
              ? "border-[var(--accent)] ring-2 ring-[var(--accent)]/40 bg-[var(--bg-tertiary)]"
              : "border-[var(--border-color)]"
          }`}
        >
          <textarea
            ref={textareaRef}
            value={value}
            onChange={(e) => onChange(e.target.value)}
            onKeyDown={handleKeyDown}
            onPaste={handlePaste}
            placeholder={
              disabled
                ? (disabledHint ?? t('chat.addWorkspaceHint'))
                : isGenerating
                  ? t('chat.queuePlaceholder')
                  : t('chat.newMessage')
            }
            rows={3}
            className="flex-1 bg-transparent text-[var(--text-primary)] placeholder-[var(--text-secondary)] resize-none outline-none text-sm leading-6 max-h-[192px] px-4 py-2.5"
          />

          {isGenerating ? (
            <>
              {/* Interrupt-send: stop the current turn and send the draft
                  immediately (visible only with a non-empty draft). */}
              {onInterruptSend && (value.trim().length > 0 || attachments.length > 0) && (
                <button
                  onClick={handleInterruptSend}
                  className="shrink-0 flex items-center justify-center w-8 h-8 rounded-xl bg-[var(--accent)] hover:bg-[var(--accent-hover)] text-white transition-colors mr-1.5 self-end mb-2"
                  title={t('chat.interruptSend')}
                  aria-label={t('chat.interruptSend')}
                >
                  <svg width="14" height="14" viewBox="0 0 16 16" fill="currentColor">
                    <path d="M2 8L8 3V6L14 6V10L8 10V13L2 8Z" />
                  </svg>
                </button>
              )}
              <button
                onClick={onStop}
                className="shrink-0 flex items-center justify-center w-8 h-8 rounded-xl bg-red-600 hover:bg-red-700 text-white transition-colors mr-2 self-end mb-2"
                title={t('inputBar.stopTitle', { key: stopShortcutLabel ?? t('keys.escape') })}
                aria-label={t('chat.stop')}
              >
                <svg width="14" height="14" viewBox="0 0 16 16" fill="currentColor">
                  <rect x="3" y="3" width="10" height="10" rx="1" />
                </svg>
              </button>
            </>
          ) : (
            <button
              onClick={handleSend}
              disabled={!canSend}
              className="shrink-0 flex items-center justify-center w-8 h-8 rounded-xl bg-[var(--accent)] hover:bg-[var(--accent-hover)] disabled:opacity-30 disabled:cursor-not-allowed text-white transition-colors mr-2 self-end mb-2"
              title={t('inputBar.sendTitle', { key: t('keys.enter') })}
              aria-label={t('chat.send')}
            >
              <svg width="14" height="14" viewBox="0 0 16 16" fill="currentColor">
                <path d="M8 2L14 9H10V14H6V9H2L8 2Z" />
              </svg>
            </button>
          )}
        </div>

        {/* Bottom action bar: Attach, Skills, Model */}
        {showHint && hintEngine && onInstallEngine && onLoginEngine && onOpenSettings && (
          <EngineInstallHint
            engine={hintEngine}
            status={hintStatus}
            readyEngineIds={readyEngineIds}
            isReminder={hintEngine === installReminder}
            onInstall={onInstallEngine}
            onLogin={onLoginEngine}
            onOpenSettings={onOpenSettings}
            onDismiss={() => {
              setHintDismissed(hintEngine);
              if (hintEngine === installReminder) reminderDismissedSession = true;
            }}
          />
        )}
        <div className="flex items-center gap-0.5 mt-1 px-1">
          <div ref={workspaceWrapperRef} className="relative">
            <button
              type="button"
              onClick={() => setWorkspaceDropdownOpen((v) => !v)}
              disabled={workspaceLocked || isGenerating}
              className={`flex items-center gap-1 h-6 px-1.5 rounded-md text-[11px] transition-colors ${
                workspaceLocked
                  ? "text-[var(--text-secondary)] opacity-70"
                  : "text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)]"
              } disabled:cursor-not-allowed`}
              title={workspacePath ?? selectedWorkspaceId ?? t('common.workspace')}
              aria-label={t('common.workspace')}
            >
              <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" className="shrink-0">
                <path d="M3 6.5A2.5 2.5 0 0 1 5.5 4H9l2 2h7.5A2.5 2.5 0 0 1 21 8.5v8A2.5 2.5 0 0 1 18.5 19h-13A2.5 2.5 0 0 1 3 16.5z" />
              </svg>
              <span className="truncate max-w-[160px]">
                {selectedWorkspaceName ?? (selectedWorkspaceId ? basename(selectedWorkspaceId) : t('common.workspace'))}
              </span>
            </button>
            {workspaceDropdownOpen && (
              <WorkspaceDropdown
                workspaces={workspaces}
                selectedId={selectedWorkspaceId}
                onSelect={(ws) => {
                  setWorkspaceDropdownOpen(false);
                  onSelectWorkspace(ws.id);
                }}
                onBrowse={() => {
                  setWorkspaceDropdownOpen(false);
                  onPickWorkspace();
                }}
                onClose={() => setWorkspaceDropdownOpen(false)}
              />
            )}
          </div>

          <button
            type="button"
            onClick={handlePickFiles}
            disabled={disabled}
            title={t('inputBar.attachFiles')}
            aria-label={t('inputBar.attachFiles')}
            className="flex items-center justify-center w-7 h-6 rounded-md text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)] disabled:opacity-30 disabled:cursor-not-allowed transition-colors"
          >
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
              <path d="M21.44 11.05l-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48" />
            </svg>
          </button>

          {/* Skills button + dropdown */}
          <div ref={skillsWrapperRef} className="relative">
            <button
              type="button"
              onClick={toggleDropdown}
              disabled={disabled}
              title={t('inputBar.browseSkills')}
              aria-label={t('inputBar.browseSkills')}
              className="flex items-center justify-center w-7 h-6 rounded-md text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)] disabled:opacity-30 disabled:cursor-not-allowed transition-colors"
            >
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                <path d="M12 3l1.9 4.8L18.7 9.7l-4.8 1.9L12 16.4l-1.9-4.8L5.3 9.7l4.8-1.9L12 3z" />
              </svg>
            </button>
            {dropdownOpen && (
              <SkillsDropdown
                skills={skills}
                onSelect={handleSelectSkill}
                onClose={() => setDropdownOpen(false)}
              />
            )}
          </div>

          {/* KB context toggle */}
          <button
            type="button"
            onClick={onToggleKb}
            disabled={disabled}
            title={kbEnabled ? t('inputBar.kbActive') : t('inputBar.kbInclude')}
            aria-label={kbEnabled ? t('inputBar.kbActive') : t('inputBar.kbInclude')}
            className={`flex items-center justify-center w-7 h-6 rounded-md transition-colors ${
              kbEnabled
                ? "text-[var(--accent)] bg-[var(--accent)]/15"
                : "text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)]"
            } disabled:opacity-30 disabled:cursor-not-allowed`}
          >
            {/* Database icon — knowledge base retrieval */}
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
              <ellipse cx="12" cy="6" rx="8" ry="3" />
              <path d="M4 6v6c0 1.5 3.5 3 8 3s8-1.5 8-3V6" />
              <path d="M4 12v6c0 1.5 3.5 3 8 3s8-1.5 8-3v-6" />
            </svg>
          </button>
          {engine && readyEngineIds.length > 0 && (
            <select
              value={engine}
              onChange={(e) => {
                const next = e.target.value as AgentEngineId;
                if (notInstalled.has(next)) {
                  // Not installed: surface the install hint instead of
                  // switching the conversation to an unusable engine.
                  setPendingInstall(next);
                  setHintDismissed(null);
                  return;
                }
                onEngineChange(next);
              }}
              disabled={engineLocked}
              title={engineLocked
                ? t('inputBar.engineLocked')
                : isGenerating
                  ? `${t('inputBar.selectEngine')} · ${t('inputBar.appliesNextTurn')}`
                  : t('inputBar.selectEngine')}
              aria-label={t('inputBar.selectEngine')}
              className={`flex items-center h-6 rounded-md bg-transparent px-1 text-[11px] text-[var(--text-secondary)] outline-none transition-colors ${
                engineLocked
                  ? "opacity-60 cursor-not-allowed"
                  : "hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)] cursor-pointer"
              }`}
            >
              {allEngines
                .filter(
                  (e) =>
                    readyEngineIds.includes(e.id) ||
                    e.id === engine ||
                    notInstalled.has(e.id),
                )
                .map((e) => (
                  <option key={e.id} value={e.id}>
                    {engineLabel(e.id, t)}
                    {notInstalled.has(e.id)
                      ? ` (${t("engines.notInstalled")})`
                      : readyEngineIds.includes(e.id)
                        ? ""
                        : ` (${t("engines.notReady")})`}
                  </option>
                ))}
            </select>
          )}
          {engine && (
            <div ref={modelWrapperRef} className="relative">
              <button
                type="button"
                onClick={() => {
                  setModelDropdownOpen((v) => {
                    const next = !v;
                    if (next) setCustomModelInput("");
                    return next;
                  });
                }}
                title={isGenerating
                  ? `${t('inputBar.selectModel')} · ${t('inputBar.appliesNextTurn')}`
                  : t('inputBar.selectModel')}
                aria-label={t('inputBar.selectModel')}
                className={`flex items-center gap-1 h-6 px-1.5 rounded-md text-[11px] transition-colors ${
                  model
                    ? "text-[var(--accent)] bg-[var(--accent)]/10"
                    : "text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)]"
                }`}
              >
                <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                  <rect x="4" y="4" width="16" height="16" rx="2" />
                  <rect x="9" y="9" width="6" height="6" />
                  <line x1="9" y1="2" x2="9" y2="4" />
                  <line x1="15" y1="2" x2="15" y2="4" />
                  <line x1="9" y1="20" x2="9" y2="22" />
                  <line x1="15" y1="20" x2="15" y2="22" />
                  <line x1="2" y1="9" x2="4" y2="9" />
                  <line x1="2" y1="15" x2="4" y2="15" />
                  <line x1="20" y1="9" x2="22" y2="9" />
                  <line x1="20" y1="15" x2="22" y2="15" />
                </svg>
                <span className="truncate max-w-[100px]">
                  {model
                    ? (availableModels.find((m) => m.id === model)?.label ?? model)
                    : defaultModelLabel}
                </span>
              </button>
              {modelDropdownOpen && (
                <div
                  ref={modelDropdownListRef}
                  className="absolute bottom-full left-0 mb-1 w-52 bg-[var(--bg-secondary)] border border-[var(--border-color)] rounded-lg shadow-lg z-50 pb-1 max-h-64 overflow-y-auto"
                >
                  <div className="sticky top-0 z-10 bg-[var(--bg-secondary)] border-b border-[var(--border-color)] p-1.5">
                    <input
                      ref={modelSearchInputRef}
                      type="text"
                      value={modelSearch}
                      onChange={(e) => setModelSearch(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === "Enter" && filteredModels.length > 0) {
                          e.preventDefault();
                          handleSelectModel(filteredModels[0].id);
                        } else if (e.key === "Escape") {
                          e.preventDefault();
                          setModelDropdownOpen(false);
                          setModelSearch("");
                        }
                      }}
                      placeholder={t('inputBar.searchModels')}
                      aria-label={t('inputBar.searchModels')}
                      className="w-full text-xs bg-[var(--bg-primary)] border border-[var(--border-color)] rounded px-2 py-1 text-[var(--text-primary)] placeholder:text-[var(--text-secondary)]/50 outline-none focus:border-[var(--accent)]"
                    />
                  </div>
                  <button
                    type="button"
                    onClick={() => handleSelectModel(undefined)}
                    className={`w-full text-left px-3 py-1.5 text-xs hover:bg-[var(--bg-tertiary)] transition-colors ${
                      !model ? "text-[var(--accent)] font-medium" : "text-[var(--text-primary)]"
                    }`}
                  >
                    {defaultModelLabel} {t('inputBar.autoSuffix')}
                  </button>
                  {filteredModels.map((m) => (
                    <button
                      key={m.id}
                      type="button"
                      onClick={() => handleSelectModel(m.id)}
                      className={`w-full text-left px-3 py-1.5 text-xs hover:bg-[var(--bg-tertiary)] transition-colors ${
                        model === m.id ? "text-[var(--accent)] font-medium" : "text-[var(--text-primary)]"
                      }`}
                    >
                      {m.label}
                      {m.id !== m.label && <span className="ml-1.5 text-[var(--text-secondary)] opacity-60">{m.id}</span>}
                    </button>
                  ))}
                  {filteredModels.length === 0 && modelSearch.trim() && (
                    <div className="px-3 py-1.5 text-xs text-[var(--text-secondary)]">
                      {t('newAgent.noModelsFound')}
                    </div>
                  )}
                  <div className="border-t border-[var(--border-color)] mt-1 pt-1 px-2">
                    <div className="flex items-center gap-1">
                      <input
                        type="text"
                        value={customModelInput}
                        onChange={(e) => setCustomModelInput(e.target.value)}
                        onKeyDown={(e) => {
                          if (e.key === "Enter" && customModelInput.trim()) {
                            e.preventDefault();
                            handleSelectModel(customModelInput.trim());
                          }
                        }}
                        placeholder={t('inputBar.customModelPlaceholder')}
                        className="flex-1 text-xs bg-[var(--bg-primary)] border border-[var(--border-color)] rounded px-2 py-1 text-[var(--text-primary)] placeholder:text-[var(--text-secondary)]/50 outline-none focus:border-[var(--accent)]"
                      />
                      {customModelInput.trim() && (
                        <button
                          type="button"
                          onClick={() => handleSelectModel(customModelInput.trim())}
                          className="text-[10px] text-[var(--accent)] hover:underline shrink-0"
                        >
                          {t('common.apply')}
                        </button>
                      )}
                    </div>
                  </div>
                </div>
              )}
            </div>
          )}

          <span className="flex-1" />
          {(() => {
            const ctxTokens = usage?.contextTokens;
            if (!ctxTokens) return null;
            // ACP agents report their real window via usage_update (parsed
            // into usage.contextWindow); native engines fall back to the
            // static table.
            const win = usage?.contextWindow ?? contextWindowFor(engine, model ?? configuredDefaultModelId());
            if (!win) return null;
            const pct = Math.round((ctxTokens / win) * 100);
            const tone =
              pct >= 80 ? "text-red-400" : pct >= 65 ? "text-amber-400" : "text-[var(--text-secondary)] opacity-60";
            // ACP has no client-initiated compaction request in the spec
            // (agents report compaction_update on their own) — hide the
            // button for acp/* ids AND for native ids aliased through the
            // ACP registry (their live sessions are ACP sessions too).
            const acpAliased = engine !== undefined && acpAgents.some((a) => a.key === engine);
            const compactSupported =
              (engine === "claude" || engine === "codebuddy") && !acpAliased;
            const compactBlocked = !onCompactContext || !compactSupported || !sessionAlive;
            return (
              <div ref={contextWrapperRef} className="relative">
                <button
                  type="button"
                  onClick={() => setContextOpen((v) => !v)}
                  title={t('inputBar.contextTitle')}
                  aria-label={t('inputBar.contextTitle')}
                  className={`text-[10px] px-1.5 py-0.5 rounded-md hover:bg-[var(--bg-tertiary)] hover:opacity-100 transition-colors tabular-nums ${tone} ${
                    pct >= 80 ? "opacity-100" : ""
                  }`}
                >
                  {formatTokenCount(ctxTokens, currentLanguage)} · {pct}%
                </button>
                {contextOpen && (
                  <div className="absolute bottom-full right-0 mb-1 w-56 bg-[var(--bg-secondary)] border border-[var(--border-color)] rounded-lg shadow-lg z-50 py-1">
                    <div className="px-3 py-1.5 space-y-1">
                      <div className="flex justify-between text-[10px] text-[var(--text-secondary)]">
                        <span>{t('messageBubble.usage.input')}</span>
                        <span>{formatTokenCount(usage?.inputTokens ?? 0, currentLanguage)}</span>
                      </div>
                      <div className="flex justify-between text-[10px] text-[var(--text-secondary)]">
                        <span>{t('messageBubble.usage.cacheRead')}</span>
                        <span>{formatTokenCount(usage?.cacheReadTokens ?? 0, currentLanguage)}</span>
                      </div>
                      <div className="flex justify-between text-[10px] text-[var(--text-secondary)]">
                        <span>{t('messageBubble.usage.cacheWrite')}</span>
                        <span>{formatTokenCount(usage?.cacheCreationTokens ?? 0, currentLanguage)}</span>
                      </div>
                      <div className="flex justify-between text-[10px] text-[var(--text-secondary)]">
                        <span>{t('messageBubble.usage.output')}</span>
                        <span>{formatTokenCount(usage?.outputTokens ?? 0, currentLanguage)}</span>
                      </div>
                      <div className="flex justify-between text-[10px] border-t border-[var(--border-color)] pt-1 mt-1">
                        <span className="text-[var(--text-secondary)]">{t('inputBar.contextWindow')}</span>
                        <span className={tone}>{formatTokenCount(ctxTokens, currentLanguage)} / {formatTokenCount(win, currentLanguage)}</span>
                      </div>
                    </div>
                    <div className="border-t border-[var(--border-color)] py-1">
                      <button
                        type="button"
                        disabled={compactBlocked || compacting || isGenerating}
                        title={sessionAlive ? undefined : t('inputBar.contextNoSession')}
                        onClick={() => {
                          setContextOpen(false);
                          onCompactContext?.();
                        }}
                        className="w-full text-left px-3 py-1.5 text-xs text-[var(--text-primary)] hover:bg-[var(--bg-tertiary)] disabled:opacity-40 disabled:hover:bg-transparent"
                      >
                        {compacting ? t('inputBar.contextCompacting') : t('inputBar.contextCompact')}
                      </button>
                      <button
                        type="button"
                        disabled={!onNewSession || isGenerating || compacting}
                        onClick={() => {
                          setContextOpen(false);
                          onNewSession?.();
                        }}
                        className="w-full text-left px-3 py-1.5 text-xs text-[var(--text-primary)] hover:bg-[var(--bg-tertiary)] disabled:opacity-40 disabled:hover:bg-transparent"
                      >
                        {t('inputBar.contextNewSession')}
                      </button>
                    </div>
                  </div>
                )}
              </div>
            );
          })()}
          {charCount > 0 && (
            <span
              className={`text-[10px] ${
                nearLimit ? "text-red-400" : "text-[var(--text-secondary)] opacity-60"
              }`}
            >
              {charCount.toLocaleString(numberLocale)} / {MAX_CHARS.toLocaleString(numberLocale)}
            </span>
          )}
        </div>
      </div>
    </div>
  );
}
