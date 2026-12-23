import { memo, useState, useCallback, useEffect, useRef, useMemo, type ReactNode, type ComponentPropsWithoutRef } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import rehypeRaw from "rehype-raw";
import { Prism as SyntaxHighlighter } from "react-syntax-highlighter";
import { oneDark } from "react-syntax-highlighter/dist/esm/styles/prism";
import { appLocale, formatTokenCount, formatDurationMs, formatCostUsd } from "../lib/i18nFormat";
import type { Message, MessageUsage, PreviewRequest, ToolStep, PendingPermission, PlanEntry, SubagentState } from "../types";
import { isPreviewableFile } from "../preview";
import { convertFileSrc } from "@tauri-apps/api/core";
import type { TFunction } from "i18next";
import { useTranslation } from "../hooks/useTranslation";
import RichCard from "./RichCard";
import BotAvatar from "./BotAvatar";

/** Who answers in a digital human's conversation. Passed as one stable object
 *  per conversation: it must not change identity on a stream flush, or the
 *  message memo below would re-render the whole transcript. */
export interface ChatSpeaker {
  name: string;
  avatar?: string | null;
}

interface MessageBubbleProps {
  message: Message;
  onOpenPreview: (t: PreviewRequest) => void;
  onRespondPermission?: (convId: string, requestId: string, allow: boolean) => void;
  /** Retry the failed turn that ends this conversation (dropped + resent). */
  onRetry?: (convId: string) => void;
  conversationId?: string;
  /** The digital human whose conversation this is (its replies carry its
   *  name and avatar); undefined for a plain agent chat. */
  speaker?: ChatSpeaker;
}

/** Render user message content, detecting and collapsing KB context blocks. */
function UserContent({ content }: { content: string }) {
  const { t } = useTranslation();
  const ctxMatch = content.match(/^<details\b[\s\S]*?<\/details>\s*/);
  if (ctxMatch) {
    const ctxRaw = ctxMatch[0];
    const question = content.slice(ctxMatch[0].length);

    const sanitizeKbSnippet = (snippet: string): string => {
      let s = snippet ?? "";
      s = s.replace(/<details\b[\s\S]*?<\/details>/gi, " ");
      s = s.replace(/<\/?[^>]+>/g, " ");
      s = s.replace(/!\[\[[^\]]+?\]\]/g, " ");
      s = s.replace(/\s+/g, " ").trim();
      return s;
    };

    // Parse the summary line.
    const summaryMatch = ctxRaw.match(/<summary>(.*?)<\/summary>/);
    const summary = summaryMatch?.[1] ?? t("messageBubble.kbContext");

    // Parse individual kb-entry divs: <strong> title / strong content <br> snippet.
    const entries = [...ctxRaw.matchAll(
      /<div class="kb-entry"><strong>([\d]+)\. (.*?)<\/strong>\s*\((.*?)\)<br>(.*?)<\/div>/g
    )].map((m) => ({
      index: m[1],
      title: m[2],
      date: m[3],
      snippet: sanitizeKbSnippet(m[4]),
    }));

    return (
      <KbContextBlock summary={summary} entries={entries} question={question} />
    );
  }

  return (
    <p className="whitespace-pre-wrap [overflow-wrap:anywhere] text-[var(--text-primary)] text-sm leading-relaxed m-0">
      {content}
    </p>
  );
}

/** Collapsible knowledge base context block — pure React, no innerHTML. */
function KbContextBlock({
  summary,
  entries,
  question,
}: {
  summary: string;
  entries: { index: string; title: string; date: string; snippet: string }[];
  question: string;
}) {
  const [open, setOpen] = useState(false);

  return (
    <div>
      <div className="mb-1">
        <button
          onClick={() => setOpen((v) => !v)}
          className="text-xs text-[var(--text-secondary)] opacity-80 hover:opacity-100 transition-opacity flex items-center gap-1 cursor-pointer select-none"
        >
          <span className="text-[10px] leading-none">{open ? "▼" : "▶"}</span>
          {summary}
        </button>
      </div>
      {open && (
        <div className="mb-2">
          {entries.map((e) => (
            <div key={e.index} className="kb-entry">
              <strong>
                {e.index}. {e.title}
              </strong>{" "}
              ({e.date})
              <br />
              <span className="kb-entry-snippet" title={e.snippet}>
                {e.snippet}
              </span>
            </div>
          ))}
        </div>
      )}
      {question && (
        <p className="whitespace-pre-wrap [overflow-wrap:anywhere] text-[var(--text-primary)] text-sm leading-relaxed m-0">
          {question}
        </p>
      )}
    </div>
  );
}

function CopyButton({ text }: { text: string }) {
  const { t } = useTranslation();
  const [copied, setCopied] = useState(false);

  const handleCopy = useCallback(() => {
    navigator.clipboard.writeText(text).then(() => {
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    });
  }, [text]);

  return (
    <button onClick={handleCopy} className="copy-code-btn">
      {copied ? t("messageBubble.copied") : t("messageBubble.copy")}
    </button>
  );
}

/** Inline `<code>` that opens a file path or URL in the right preview when it's
 *  something we can preview; otherwise renders as plain inert code. */
function OpenableCode({
  value,
  kind,
  onOpenPreview,
}: {
  value: string;
  kind: "file" | "url";
  onOpenPreview: (t: PreviewRequest) => void;
}) {
  const { t } = useTranslation();
  if (!value || (kind === "file" && !isPreviewableFile(value))) {
    return <code>{value}</code>;
  }
  return (
    <code
      title={t("messageBubble.openPreview")}
      onClick={(e) => {
        e.stopPropagation();
        onOpenPreview(kind === "url" ? { kind: "url", url: value } : { kind: "file", path: value });
      }}
      className="cursor-pointer hover:underline"
      style={{ color: "var(--accent)" }}
    >
      {value}
    </code>
  );
}

const EXTERNAL_LINK_RE = /^(https?:\/\/|mailto:|tel:|obsidian:\/\/)/i;
const WINDOWS_ABSOLUTE_PATH_RE = /^[a-zA-Z]:[\\/]/;
const LINE_SUFFIX_RE = /:\d+(?::\d+)?$/;

function decodeHrefPath(value: string): string {
  try {
    return decodeURI(value);
  } catch {
    return value;
  }
}

function fileUrlToPath(value: string): string | null {
  if (!/^file:\/\//i.test(value)) return null;
  try {
    const url = new URL(value);
    const decoded = decodeURIComponent(url.pathname);
    if (/^\/[a-zA-Z]:\//.test(decoded)) return decoded.slice(1);
    return decoded;
  } catch {
    return null;
  }
}

function previewablePathFromHref(href: string): string | null {
  const raw = href.trim();
  if (!raw || raw.startsWith("#")) return null;

  const base = fileUrlToPath(raw) ?? decodeHrefPath(raw);
  const withoutFragment = base.split("#", 1)[0].split("?", 1)[0];
  const candidates = [base, withoutFragment, withoutFragment.replace(LINE_SUFFIX_RE, "")];
  for (const candidate of candidates) {
    const hasUnsafeScheme =
      /^[a-zA-Z][a-zA-Z\d+.-]*:/.test(candidate) && !WINDOWS_ABSOLUTE_PATH_RE.test(candidate);
    if (candidate && !hasUnsafeScheme && isPreviewableFile(candidate)) {
      return candidate;
    }
  }
  return null;
}

// ---------------------------------------------------------------------------
// Tool activity rendering (live progress of what Claude is doing)
// ---------------------------------------------------------------------------

/** Short emoji icon per tool family. */
function iconForTool(name: string): string {
  const n = name.toLowerCase();
  if (n === "bash") return "⚡";
  if (n === "read") return "📖";
  if (n === "edit" || n === "multiedit") return "✏️";
  if (n === "write") return "📝";
  if (n === "glob") return "🔍";
  if (n === "grep") return "🔎";
  if (n === "task" || n === "agent") return "🤖";
  if (n === "webfetch" || n === "websearch") return "🌐";
  if (n === "notebookedit") return "📓";
  return "🛠️";
}

/** Truncate a long string to `max` chars (whitespace-collapsed), adding an ellipsis when cut. */
function truncateText(s: string, max: number): string {
  const single = s.replace(/\s+/g, " ").trim();
  return single.length > max ? single.slice(0, max) + " …" : single;
}

/** Colored status pill for the Task* todo tools (pending / in_progress / completed / deleted). */
function taskStatusChip(status: string, t: TFunction): ReactNode {
  const cls =
    status === "in_progress"
      ? "task-status--running"
      : status === "completed"
        ? "task-status--done"
        : status === "deleted"
          ? "task-status--deleted"
          : "task-status--pending";
  const label = t(`messageBubble.taskStatus.${status}`, { defaultValue: status.replace("_", " ") });
  return <span className={`task-status ${cls}`}>{label}</span>;
}

/**
 * Human description of a tool step, split into a short "label" (the verb),
 * an optional "target" (the file / command / pattern it acts on), and an
 * optional "subtitle" (free-text reasoning — e.g. the Bash tool's explicit
 * `description`). Keeping the label short and the reasoning in the subtitle
 * gives every tool bar a consistent shape while still reading as a trace.
 */
function describeTool(step: ToolStep, t: TFunction): { label: string; target?: string; subtitle?: string; open?: { kind: "file" | "url"; value: string } } {
  const input = (step.input ?? null) as Record<string, unknown> | null;
  const pick = (...keys: string[]): string | undefined => {
    for (const k of keys) {
      const v = input?.[k];
      if (typeof v === "string" && v.trim()) return v;
    }
    return undefined;
  };
  const fileOpen = (v?: string) => (v ? { kind: "file" as const, value: v } : undefined);
  const urlOpen = (v?: string) => (v ? { kind: "url" as const, value: v } : undefined);
  const n = step.name.toLowerCase();
  const purpose = pick("description", "reason");

  switch (n) {
    case "bash":         return { label: t("messageBubble.tools.runCommand"), target: pick("command"), subtitle: purpose };
    case "read":         return { label: t("messageBubble.tools.readFile"),                    target: pick("file_path"), open: fileOpen(pick("file_path")) };
    case "edit":         return { label: t("messageBubble.tools.editFile"),                    target: pick("file_path"), open: fileOpen(pick("file_path")) };
    case "multiedit":    return { label: t("messageBubble.tools.editFile"),                    target: pick("file_path"), open: fileOpen(pick("file_path")) };
    case "write":        return { label: t("messageBubble.tools.writeFile"),                   target: pick("file_path"), open: fileOpen(pick("file_path")) };
    case "notebookedit": return { label: t("messageBubble.tools.editNotebook"),                target: pick("notebook_path"), open: fileOpen(pick("notebook_path")) };
    case "glob":         return { label: t("messageBubble.tools.findFiles"),                   target: pick("pattern") };
    case "grep":         return { label: t("messageBubble.tools.searchCode"),                  target: pick("pattern") };
    case "task":
    case "agent":        return { label: t("messageBubble.tools.delegateAgent"), target: pick("description", "prompt") };
    case "webfetch":     return { label: t("messageBubble.tools.fetchUrl"),                    target: pick("url"), open: urlOpen(pick("url")) };
    case "websearch":    return { label: t("messageBubble.tools.webSearch"),                   target: pick("query") };
    case "taskcreate":   return { label: t("messageBubble.tools.createTask"),                  target: pick("subject") };
    case "taskupdate": {
      const st = pick("status");
      const verb =
        st === "in_progress" ? t("messageBubble.tools.startTask")
        : st === "completed" ? t("messageBubble.tools.completeTask")
        : st === "deleted" ? t("messageBubble.tools.deleteTask")
        : st === "pending" ? t("messageBubble.tools.resetTask")
        : t("messageBubble.tools.updateTask");
      return { label: verb, target: pick("subject") };
    }
    case "taskget":      return { label: t("messageBubble.tools.readTask") };
    case "tasklist":     return { label: t("messageBubble.tools.listTasks") };
    case "taskoutput":   return { label: t("messageBubble.tools.readTaskOutput") };
    case "taskstop":     return { label: t("messageBubble.tools.stopTask") };
    default: {
      // Unknown/generic tool: show the tool's own name (or a translated
      // fallback when the agent sent none) and surface the most descriptive
      // scalar input field as the target, so the row still reads as
      // "what + on what" without a dedicated renderer.
      const genericTarget =
        pick("file_path", "path", "url", "command", "query", "pattern", "description", "prompt", "subject", "task") ??
        (() => {
          if (!input) return undefined;
          for (const v of Object.values(input)) {
            if (typeof v === "string" && v.trim()) return v;
          }
          for (const v of Object.values(input)) {
            if (typeof v === "number" || typeof v === "boolean") return String(v);
          }
          return undefined;
        })();
      const meaningful = n && n !== "tool" && n !== "unknown";
      return {
        label: meaningful ? step.name : t("messageBubble.tools.unknownTool"),
        target: genericTarget,
      };
    }
  }
}

function ToolField({ label, value }: { label: string; value: ReactNode }) {
  return (
    <div className="tool-field">
      <span className="tool-field-label">{label}</span>
      <span className="tool-field-value">{value}</span>
    </div>
  );
}

type DiffLine = { type: "ctx" | "add" | "del"; text: string };

/** Lightweight LCS line diff between two strings. Falls back to plain
 *  remove/add blocks when the inputs are too large for the O(n·m) table. */
function lineDiff(oldStr: string, newStr: string): DiffLine[] {
  const a = oldStr.split("\n");
  const b = newStr.split("\n");
  if (a.length > 200 || b.length > 200) {
    return [
      ...a.map((text) => ({ type: "del" as const, text })),
      ...b.map((text) => ({ type: "add" as const, text })),
    ];
  }
  const n = a.length;
  const m = b.length;
  const dp: number[][] = Array.from({ length: n + 1 }, () => new Array(m + 1).fill(0));
  for (let i = n - 1; i >= 0; i--) {
    for (let j = m - 1; j >= 0; j--) {
      dp[i][j] = a[i] === b[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1]);
    }
  }
  const out: DiffLine[] = [];
  let i = 0;
  let j = 0;
  while (i < n && j < m) {
    if (a[i] === b[j]) {
      out.push({ type: "ctx", text: a[i] });
      i++;
      j++;
    } else if (dp[i + 1][j] >= dp[i][j + 1]) {
      out.push({ type: "del", text: a[i] });
      i++;
    } else {
      out.push({ type: "add", text: b[j] });
      j++;
    }
  }
  while (i < n) out.push({ type: "del", text: a[i++] });
  while (j < m) out.push({ type: "add", text: b[j++] });
  return out;
}

function DiffBlock({ diff, title }: { diff: DiffLine[]; title: string }) {
  return (
    <div className="tool-diff-section">
      <div className="tool-diff-title">{title}</div>
      <pre className="tool-diff">
        {diff.map((d, i) => (
          <span key={i} className={`diff-line diff-line--${d.type}`}>
            <span className="diff-marker">{d.type === "add" ? "+" : d.type === "del" ? "-" : " "}</span>
            <span className="diff-text">{d.text || " "}</span>
          </span>
        ))}
      </pre>
    </div>
  );
}

/** Added/removed line counts for an Edit/MultiEdit/Write step, for the header badge. */
function diffStats(step: ToolStep): { added: number; removed: number } | null {
  const input = (step.input ?? null) as Record<string, unknown> | null;
  if (!input) return null;
  const n = step.name.toLowerCase();
  const str = (k: string) => (typeof input[k] === "string" ? (input[k] as string) : undefined);

  if (n === "edit") {
    const o = str("old_string");
    const nw = str("new_string");
    if (o == null || nw == null) return null;
    const d = lineDiff(o, nw);
    return {
      added: d.filter((x) => x.type === "add").length,
      removed: d.filter((x) => x.type === "del").length,
    };
  }
  if (n === "multiedit") {
    const edits = input.edits;
    if (!Array.isArray(edits)) return null;
    let added = 0;
    let removed = 0;
    for (const e of edits) {
      if (e && typeof e === "object") {
        const ee = e as Record<string, unknown>;
        if (typeof ee.old_string === "string" && typeof ee.new_string === "string") {
          const d = lineDiff(ee.old_string, ee.new_string);
          added += d.filter((x) => x.type === "add").length;
          removed += d.filter((x) => x.type === "del").length;
        }
      }
    }
    return { added, removed };
  }
  if (n === "write") {
    const c = str("content");
    if (c == null) return null;
    return { added: c.split("\n").length, removed: 0 };
  }
  return null;
}

/**
 * Structured preview of a tool's INPUT, shown while the step is running so the
 * user can watch what it is about to do (command, target file, search pattern…).
 */
function renderToolInput(step: ToolStep, onOpenPreview: (t: PreviewRequest) => void, t: TFunction): ReactNode {
  const input = (step.input ?? null) as Record<string, unknown> | null;
  if (!input) return <span className="tool-field-empty">{t("messageBubble.starting")}</span>;

  const n = step.name.toLowerCase();
  const str = (...keys: string[]): string | undefined => {
    for (const k of keys) {
      const v = input[k];
      if (typeof v === "string" && v.trim()) return v;
    }
    return undefined;
  };
  const num = (k: string): number | undefined =>
    typeof input[k] === "number" ? (input[k] as number) : undefined;

  const rows: ReactNode[] = [];
  const f = (key: string) => t(`messageBubble.fields.${key}`);
  const push = (label: string, value: ReactNode) =>
    rows.push(<ToolField key={label} label={label} value={value} />);

  if (n === "bash") {
    push(f("command"), <code>{str("command")}</code>);
  } else if (n === "read") {
    push(f("file"), <OpenableCode value={str("file_path") ?? ""} kind="file" onOpenPreview={onOpenPreview} />);
    if (num("offset") != null) push(f("offset"), String(num("offset")));
    if (num("limit") != null) push(f("limit"), String(num("limit")));
  } else if (n === "edit") {
    push(f("file"), <OpenableCode value={str("file_path") ?? ""} kind="file" onOpenPreview={onOpenPreview} />);
    const oldS = str("old_string");
    const newS = str("new_string");
    if (oldS != null && newS != null) {
      rows.push(<DiffBlock key="changes" diff={lineDiff(oldS, newS)} title={f("changes")} />);
    } else if (newS != null) {
      push(f("new"), truncateText(newS, 200));
    }
  } else if (n === "multiedit") {
    push(f("file"), <OpenableCode value={str("file_path") ?? ""} kind="file" onOpenPreview={onOpenPreview} />);
    const edits = input.edits;
    if (Array.isArray(edits)) {
      edits.forEach((e, idx) => {
        if (e && typeof e === "object") {
          const ee = e as Record<string, unknown>;
          if (typeof ee.old_string === "string" && typeof ee.new_string === "string") {
            rows.push(
              <DiffBlock
                key={`change-${idx}`}
                diff={lineDiff(ee.old_string, ee.new_string)}
                title={edits.length > 1 ? t("messageBubble.fields.changeN", { n: idx + 1 }) : f("changes")}
              />,
            );
          }
        }
      });
    }
  } else if (n === "write") {
    push(f("file"), <OpenableCode value={str("file_path") ?? ""} kind="file" onOpenPreview={onOpenPreview} />);
    const content = str("content");
    if (content) {
      const lines = content.split("\n");
      const cap = 200;
      const shown: DiffLine[] = lines.slice(0, cap).map((text) => ({ type: "add", text }));
      const diff: DiffLine[] =
        lines.length > cap
          ? [...shown, { type: "ctx", text: t("messageBubble.moreLinesNotShown", { count: lines.length - cap }) }]
          : shown;
      rows.push(<DiffBlock key="content" diff={diff} title={f("content")} />);
    }
  } else if (n === "notebookedit") {
    push(f("notebook"), <code>{str("notebook_path")}</code>);
  } else if (n === "glob") {
    push(f("pattern"), <code>{str("pattern")}</code>);
    if (str("path")) push(f("path"), <code>{str("path")}</code>);
  } else if (n === "grep") {
    push(f("pattern"), <code>{str("pattern")}</code>);
    if (str("path")) push(f("path"), <code>{str("path")}</code>);
    if (str("glob")) push(f("glob"), <code>{str("glob")}</code>);
  } else if (n === "task" || n === "agent") {
    if (str("subagent_type")) push(f("agent"), <code>{str("subagent_type")}</code>);
    if (str("description")) push(f("task"), str("description"));
    const prompt = str("prompt");
    if (prompt) push(f("prompt"), truncateText(prompt, 160));
  } else if (n === "webfetch") {
    push(f("url"), <OpenableCode value={str("url") ?? ""} kind="url" onOpenPreview={onOpenPreview} />);
    if (str("prompt")) push(f("prompt"), str("prompt"));
  } else if (n === "websearch") {
    push(f("query"), <code>{str("query")}</code>);
  } else if (n === "taskcreate") {
    if (str("subject")) push(f("task"), str("subject"));
    if (str("activeForm")) push(f("doing"), str("activeForm"));
    if (str("description")) push(f("detail"), truncateText(str("description")!, 160));
  } else if (n === "taskupdate") {
    const st = str("status");
    if (st) push(f("status"), taskStatusChip(st, t));
    if (str("activeForm")) push(f("doing"), str("activeForm"));
    if (str("subject")) push(f("renameTo"), str("subject"));
    if (str("owner")) push(f("owner"), <code>{str("owner")}</code>);
    const tid = str("taskId") ?? str("task_id");
    if (tid) push(f("id"), <code>{tid.slice(0, 8)}</code>);
  } else if (n === "taskget" || n === "taskoutput" || n === "taskstop") {
    const tid = str("taskId") ?? str("task_id");
    if (tid) push(f("id"), <code>{tid.slice(0, 8)}</code>);
  } else {
    // Unknown/generic tool: flatten the input into readable key/value rows
    // instead of a raw JSON blob, so "what it did" is visible at a glance.
    if (input && typeof input === "object" && !Array.isArray(input)) {
      const entries = Object.entries(input).filter(([, v]) => v !== null && v !== undefined);
      if (entries.length > 0) {
        const MAX_ROWS = 6;
        const shown = entries.slice(0, MAX_ROWS).map(([k, v]) => {
          const text =
            typeof v === "string"
              ? v
              : typeof v === "number" || typeof v === "boolean"
                ? String(v)
                : JSON.stringify(v);
          return <ToolField key={k} label={k} value={<code>{truncateText(text, 160)}</code>} />;
        });
        if (entries.length > MAX_ROWS) {
          shown.push(
            <ToolField
              key="__more__"
              label=""
              value={t("messageBubble.moreFields", { count: entries.length - MAX_ROWS })}
            />,
          );
        }
        return <div className="tool-fields">{shown}</div>;
      }
    }
    if (typeof step.input === "string" && step.input.trim()) {
      return <pre className="tool-detail">{truncateText(step.input, 300)}</pre>;
    }
    return <span className="tool-field-empty">{t("messageBubble.starting")}</span>;
  }

  return <div className="tool-fields">{rows}</div>;
}

function ToolStepCardImpl({ step, onOpenPreview }: { step: ToolStep; onOpenPreview: (t: PreviewRequest) => void }) {
  const { t } = useTranslation();
  // Convention: a running step is expanded (watch it work); once it has a
  // result it auto-collapses to keep the transcript readable. The user can
  // still click any card to expand/collapse manually.
  const [open, setOpen] = useState(step.status === "running");
  const prevStatus = useRef(step.status);
  useEffect(() => {
    if (step.status === prevStatus.current) return;
    prevStatus.current = step.status;
    setOpen(step.status === "running");
  }, [step.status]);

  const { label, target, subtitle, open: openable } = describeTool(step, t);
  const diffStat = useMemo(() => diffStats(step), [step]);
  const isRunning = step.status === "running";
  const hasResult = Boolean(step.result);
  const lname = step.name.toLowerCase();
  // Edit/Write steps are most useful as a diff of their input (old→new), shown
  // both while running and after completion; other tools show input while
  // running and their result text once done.
  const isEditLike = lname === "edit" || lname === "multiedit" || lname === "write";
  const showInput = isRunning || (isEditLike && step.input != null);
  const taskStatusRaw =
    lname === "taskupdate" &&
    step.input != null &&
    typeof (step.input as Record<string, unknown>).status === "string"
      ? ((step.input as Record<string, unknown>).status as string)
      : undefined;
  const hasBody = isRunning || hasResult;

  const body = showInput ? (
    renderToolInput(step, onOpenPreview, t)
  ) : (
    <pre className={`tool-detail${step.status === "error" ? " tool-detail--error" : ""}`}>
      {step.result}
    </pre>
  );

  // Live partial output (ACP in_progress / client-managed terminal stream):
  // rendered under the input while the step runs, separate from the result.
  const liveOut = isRunning && step.liveOutput ? step.liveOutput.trim() : undefined;

  return (
    <div
      className={`tool-step tool-step--${step.status}${open && hasBody ? " tool-step--open" : ""}`}
    >
      <button
        className="tool-step-header"
        onClick={() => hasBody && setOpen((o) => !o)}
        type="button"
        aria-expanded={open}
      >
        <span className="tool-icon">{iconForTool(step.name)}</span>
        <span className="tool-header-body">
          <span className="tool-header-line">
            <span className="tool-purpose">{label}</span>
            {target && (
              openable && (openable.kind === "url" || isPreviewableFile(openable.value)) ? (
                <span
                  className="tool-target"
                  title={t("messageBubble.openPreview")}
                  style={{ color: "var(--accent)", cursor: "pointer", textDecoration: "underline" }}
                  onClick={(e) => {
                    e.stopPropagation();
                    onOpenPreview(
                      openable.kind === "url"
                        ? { kind: "url", url: openable.value }
                        : { kind: "file", path: openable.value }
                    );
                  }}
                >
                  {target}
                </span>
              ) : (
                <span className="tool-target" title={target}>{target}</span>
              )
            )}
          </span>
          {subtitle && (
            <span className="tool-subtitle" title={subtitle}>{subtitle}</span>
          )}
        </span>
        {diffStat && (diffStat.added > 0 || diffStat.removed > 0) && (
          <span
            className="tool-diff-stat"
            title={t("messageBubble.diffStat", { added: diffStat.added, removed: diffStat.removed })}
          >
            {diffStat.added > 0 && <span className="tool-diff-stat-add">+{diffStat.added}</span>}
            {diffStat.removed > 0 && <span className="tool-diff-stat-del">-{diffStat.removed}</span>}
          </span>
        )}
        {taskStatusRaw && taskStatusChip(taskStatusRaw, t)}
        <span className="tool-status">
          {isRunning && <span className="tool-spinner" aria-label={t("messageBubble.statusRunning")} />}
          {step.status === "done" && <span className="tool-check" title={t("common.done")}>✓</span>}
          {step.status === "error" && <span className="tool-x" title={t("common.error")}>✕</span>}
        </span>
        {hasBody && <span className="tool-chevron">{open ? "▾" : "▸"}</span>}
      </button>
      {open && hasBody && body}
      {liveOut && (
        <div className="px-3 pb-2">
          <div className="text-[10px] text-[var(--text-secondary)] opacity-70 mb-0.5">
            {t("messageBubble.liveOutput")}
          </div>
          <pre className="tool-detail m-0 max-h-40 overflow-y-auto whitespace-pre-wrap [overflow-wrap:anywhere] text-[11px]">
            {liveOut}
          </pre>
        </div>
      )}
    </div>
  );
}

const ToolStepCard = memo(ToolStepCardImpl);

function ToolActivity({ tools, onOpenPreview }: { tools: ToolStep[]; onOpenPreview: (t: PreviewRequest) => void }) {
  const { t } = useTranslation();
  if (!tools || tools.length === 0) return null;
  const running = tools.filter((s) => s.status === "running").length;
  const done = tools.filter((s) => s.status === "done").length;
  const errored = tools.filter((s) => s.status === "error").length;
  return (
    <div className="tool-activity">
      <div className="tool-activity-summary">
        {running > 0 ? (
          <span className="tool-summary-running">
            <span className="tool-spinner" /> {t("messageBubble.running", { count: running })}
          </span>
        ) : (
          <span className="tool-summary-done">{t("messageBubble.toolsCompleted", { count: done + errored })}</span>
        )}
        {running > 0 && (done > 0 || errored > 0) && (
          <span className="tool-summary-count">
            {t("messageBubble.toolsProgress", { done })}
            {errored > 0 ? t("messageBubble.toolsFailed", { count: errored }) : ""}
          </span>
        )}
      </div>
      {tools.map((step) => (
        <ToolStepCard key={step.id} step={step} onOpenPreview={onOpenPreview} />
      ))}
    </div>
  );
}

// ---------------------------------------------------------------------------
// Permission request card
// ---------------------------------------------------------------------------

/** Describe a tool permission request for display. */
function describePermissionRequest(perm: PendingPermission, t: TFunction): { label: string; detail?: string } {
  const n = perm.toolName.toLowerCase();
  const input = perm.input as Record<string, unknown> | null;
  const pick = (...keys: string[]): string | undefined => {
    for (const k of keys) {
      const v = input?.[k];
      if (typeof v === "string" && v.trim()) return v;
    }
    return undefined;
  };

  switch (n) {
    case "bash": return { label: t("messageBubble.tools.runCommand"), detail: pick("command") };
    case "edit": case "multiedit": return { label: t("messageBubble.tools.editFile"), detail: pick("file_path") };
    case "write": return { label: t("messageBubble.tools.writeFile"), detail: pick("file_path") };
    case "read": return { label: t("messageBubble.tools.readFile"), detail: pick("file_path") };
    case "askuserquestion": return { label: t("messageBubble.tools.askQuestion"), detail: pick("question") };
    default: return { label: perm.toolName };
  }
}

function PermissionCard({
  perm,
  onRespond,
}: {
  perm: PendingPermission;
  onRespond: (requestId: string, allow: boolean) => void;
}) {
  const { t } = useTranslation();
  const { label, detail } = describePermissionRequest(perm, t);
  const input = perm.input as Record<string, unknown> | null;
  return (
    <div className="permission-card">
      <div className="permission-card-header">
        <span className="permission-icon">🔒</span>
        <span className="permission-label">{label}</span>
        {detail && <span className="permission-detail">{detail.length > 120 ? detail.slice(0, 120) + " …" : detail}</span>}
      </div>
      {perm.toolName.toLowerCase() === "bash" && input?.command && typeof input.command === "string" ? (
        <pre className="permission-command">{input.command}</pre>
      ) : null}
      {perm.toolName.toLowerCase() === "askuserquestion" && input?.question && typeof input.question === "string" ? (
        <p className="permission-question">{input.question}</p>
      ) : null}
      <div className="permission-actions">
        <button
          className="permission-btn permission-btn--deny"
          onClick={() => onRespond(perm.requestId, false)}
          type="button"
        >
          {t("messageBubble.deny")}
        </button>
        <button
          className="permission-btn permission-btn--allow"
          onClick={() => onRespond(perm.requestId, true)}
          type="button"
        >
          {t("messageBubble.allow")}
        </button>
      </div>
    </div>
  );
}

function ThinkingCard({ message }: { message: Message }) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const hasRunningTool = (message.tools ?? []).some((t) => t.status === "running");
  // Show the card while the model is reasoning (streaming, no answer text yet,
  // no tool actively running) AND/OR once reasoning text has arrived. Unlike the
  // old indicator, this is NOT suppressed just because completed tools exist —
  // the post-tool thinking gap is exactly when it matters most.
  const isThinking =
    message.status === "streaming" && !message.content && !hasRunningTool;
  const hasText = Boolean(message.thinking && message.thinking.length > 0);
  if (!isThinking && !hasText) return null;

  return (
    <div className={`thinking-card${isThinking ? " thinking-card--active" : ""}`}>
      <button
        className="thinking-card-header"
        type="button"
        onClick={() => hasText && setOpen((o) => !o)}
        aria-expanded={open}
      >
        {isThinking ? (
          <span className="tool-spinner" />
        ) : (
          <span className="thinking-card-icon">💭</span>
        )}
        <span className="thinking-card-title">{t("chat.thinking")}</span>
        {hasText && <span className="tool-chevron">{open ? "▾" : "▸"}</span>}
      </button>
      {open && hasText && <pre className="thinking-card-body">{message.thinking}</pre>}
    </div>
  );
}

// ---------------------------------------------------------------------------
// Agent plan (ACP `plan`) — a live checklist, replaced wholesale per update
// ---------------------------------------------------------------------------

function PlanCard({ plan }: { plan: PlanEntry[] }) {
  const { t } = useTranslation();
  const done = plan.filter((e) => e.status === "completed").length;
  const active = plan.some((e) => e.status === "in_progress");
  return (
    <div className="tool-activity mb-2">
      <div className="tool-activity-summary">
        <span className={active ? "tool-summary-running" : "tool-summary-done"}>
          {active && <span className="tool-spinner" />} {t("messageBubble.plan")}
          <span className="tool-summary-count">
            {" "}
            · {t("messageBubble.planProgress", { done, total: plan.length })}
          </span>
        </span>
      </div>
      {plan.map((entry, i) => {
        const key = `${i}:${entry.content.slice(0, 40)}`;
        const statusKey = ["pending", "in_progress", "completed"].includes(entry.status)
          ? entry.status
          : "pending";
        return (
          <div key={key} className="flex items-start gap-2 px-3 py-1 text-xs">
            <span
              className={`mt-0.5 shrink-0 ${
                entry.status === "completed"
                  ? "text-[var(--accent)]"
                  : entry.status === "in_progress"
                    ? "text-[var(--accent)]"
                    : "text-[var(--text-secondary)] opacity-60"
              }`}
            >
              {entry.status === "completed" ? "✓" : entry.status === "in_progress" ? (
                <span className="tool-spinner" />
              ) : (
                "○"
              )}
            </span>
            <span
              className={`${
                entry.status === "completed"
                  ? "text-[var(--text-secondary)] line-through opacity-70"
                  : "text-[var(--text-primary)]"
              }`}
            >
              {entry.content}
              <span className="ml-1.5 text-[10px] text-[var(--text-secondary)] opacity-60">
                {t(`messageBubble.planStatus.${statusKey}`)}
              </span>
            </span>
          </div>
        );
      })}
    </div>
  );
}

// ---------------------------------------------------------------------------
// Agent notice (ACP `notice`) — an inline banner per notice
// ---------------------------------------------------------------------------

function NoticeBanner({ notice }: { notice: { severity: string; title: string; description?: string } }) {
  const { t } = useTranslation();
  const sev = ["info", "warning", "error"].includes(notice.severity)
    ? notice.severity
    : "info";
  const tone =
    sev === "error"
      ? "border-red-500/30 bg-red-500/10 text-red-300"
      : sev === "warning"
        ? "border-amber-500/30 bg-amber-500/10 text-amber-300"
        : "border-[var(--border-color)] bg-[var(--bg-tertiary)] text-[var(--text-primary)]";
  return (
    <div className={`mb-2 rounded-lg border px-3 py-2 text-xs ${tone}`}>
      <span className="font-medium">{t(`messageBubble.notice.${sev}`)}: {notice.title}</span>
      {notice.description && (
        <div className="mt-0.5 opacity-80 whitespace-pre-wrap [overflow-wrap:anywhere]">
          {notice.description}
        </div>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// Subagent card (ACP subagents RFD) — an expandable child-session card
// ---------------------------------------------------------------------------

function SubagentCard({ subagent, onOpenPreview }: { subagent: SubagentState; onOpenPreview: (t: PreviewRequest) => void }) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(subagent.state === "running");
  const hasBody =
    subagent.text.length > 0 || subagent.tools.length > 0 || Boolean(subagent.thinking);

  const stateLabel = (() => {
    switch (subagent.state) {
      case "requires_action": return t("messageBubble.subagentRequiresAction");
      case "idle":
        return subagent.stateDetail
          ? t("messageBubble.subagentFailed", { detail: subagent.stateDetail })
          : t("messageBubble.subagentIdle");
      case "running": return t("messageBubble.subagentRunning");
      default: return t("messageBubble.subagentUnknown");
    }
  })();
  const isWorking = subagent.state === "running" || subagent.state === "requires_action" || !subagent.state;

  return (
    <div className="mb-2 rounded-lg border border-[var(--border-color)] bg-[var(--bg-tertiary)] overflow-hidden">
      <button
        type="button"
        className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-xs transition-colors hover:bg-[var(--bg-secondary)]"
        onClick={() => hasBody && setOpen((o) => !o)}
        aria-expanded={open}
      >
        <span className="shrink-0 text-[11px]">🤖</span>
        <span className="truncate font-medium text-[var(--text-primary)]">
          {subagent.title ?? t("messageBubble.subagent")}
        </span>
        {subagent.description && (
          <span className="truncate text-[var(--text-secondary)] opacity-70">
            {subagent.description}
          </span>
        )}
        <span className="ml-auto flex shrink-0 items-center gap-1 text-[10px] text-[var(--text-secondary)]">
          {isWorking && <span className="tool-spinner" aria-label={stateLabel} />}
          <span className={subagent.state === "idle" && subagent.stateDetail ? "text-red-400" : ""}>
            {stateLabel}
          </span>
        </span>
        {hasBody && <span className="tool-chevron shrink-0">{open ? "▾" : "▸"}</span>}
      </button>
      {open && hasBody && (
        <div className="border-t border-[var(--border-color)] px-2 py-1.5">
          {subagent.tools.length > 0 && (
            <ToolActivity tools={subagent.tools} onOpenPreview={onOpenPreview} />
          )}
          {subagent.text && (
            <p className="whitespace-pre-wrap [overflow-wrap:anywhere] text-xs text-[var(--text-primary)]">
              {subagent.text}
            </p>
          )}
        </div>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// Usage stats
// ---------------------------------------------------------------------------

function Stat({ label, value, accent }: { label: string; value: string; accent?: boolean }) {
  return (
    <span className={`stat-chip${accent ? " stat-chip--accent" : ""}`} title={label}>
      <span className="stat-chip-label">{label}</span>
      <span className="stat-chip-value">{value}</span>
    </span>
  );
}

function UsageStats({ usage }: { usage: MessageUsage }) {
  const { t, currentLanguage } = useTranslation();
  const locale = appLocale(currentLanguage);
  const totalIn = usage.inputTokens + usage.cacheReadTokens + usage.cacheCreationTokens;
  const chips = [
    <Stat key="in" label={t("messageBubble.usage.input")} value={formatTokenCount(usage.inputTokens, currentLanguage)} />,
    usage.cacheReadTokens > 0 && (
      <Stat key="cr" label={t("messageBubble.usage.cacheRead")} value={formatTokenCount(usage.cacheReadTokens, currentLanguage)} />
    ),
    usage.cacheCreationTokens > 0 && (
      <Stat key="cc" label={t("messageBubble.usage.cacheWrite")} value={formatTokenCount(usage.cacheCreationTokens, currentLanguage)} />
    ),
    <Stat key="out" label={t("messageBubble.usage.output")} value={formatTokenCount(usage.outputTokens, currentLanguage)} accent />,
    usage.costUsd != null && <Stat key="cost" label={t("messageBubble.usage.cost")} value={formatCostUsd(usage.costUsd, currentLanguage)} />,
    usage.durationMs != null && (
      <Stat key="dur" label={t("messageBubble.usage.time")} value={formatDurationMs(usage.durationMs, t)} />
    ),
    usage.numTurns != null && usage.numTurns > 1 && (
      <Stat key="turns" label={t("messageBubble.usage.turns")} value={usage.numTurns.toLocaleString(locale)} />
    ),
  ].filter(Boolean);

  if (chips.length === 0) return null;
  return (
    <div className={`usage-stats${usage.live ? " usage-stats--live" : ""}`}>
      <span className="usage-stats-arrow" title={t("messageBubble.usage.totalIn", { value: formatTokenCount(totalIn, currentLanguage) })}>↗</span>
      {chips}
      {usage.model && (
        <span className="usage-stats-model" title={t("messageBubble.usage.model")}>{usage.model}</span>
      )}
    </div>
  );
}

function MessageBubbleImpl({ message, onOpenPreview, onRespondPermission, onRetry, conversationId, speaker }: MessageBubbleProps) {
  const { t, currentLanguage } = useTranslation();
  const isUser = message.role === "user";
  const isStreamingAssistant = !isUser && message.status === "streaming";
  const locale = appLocale(currentLanguage);
  const time = isUser
    ? new Date(message.timestamp).toLocaleTimeString(locale, {
        hour: "2-digit",
        minute: "2-digit",
      })
    : new Date(message.timestamp).toLocaleString(locale, {
        month: "2-digit",
        day: "2-digit",
        hour: "2-digit",
        minute: "2-digit",
        second: "2-digit",
      });

  const markdownComponents = useMemo(
    () => ({
      a({ href, children, ...props }: ComponentPropsWithoutRef<"a"> & { href?: string }) {
        if (typeof href !== "string") {
          return <span {...props}>{children}</span>;
        }

        const filePath = previewablePathFromHref(href);
        if (filePath) {
          return (
            <a
              href={href}
              onClick={(e) => {
                e.preventDefault();
                e.stopPropagation();
                onOpenPreview({ kind: "file", path: filePath });
              }}
              className="text-[var(--accent)] hover:underline"
              {...props}
            >
              {children}
            </a>
          );
        }

        if (EXTERNAL_LINK_RE.test(href)) {
          return (
            <a
              href={href}
              onClick={(e) => {
                e.preventDefault();
                e.stopPropagation();
                onOpenPreview({ kind: "url", url: href });
              }}
              className="text-[var(--accent)] hover:underline"
              {...props}
            >
              {children}
            </a>
          );
        }

        return (
          <a
            href={href}
            onClick={(e) => {
              e.preventDefault();
              e.stopPropagation();
            }}
            className="text-[var(--accent)]"
            {...props}
          >
            {children}
          </a>
        );
      },
      code({
        className,
        children,
        ...props
      }: ComponentPropsWithoutRef<"code"> & { className?: string }) {
        // [\w-] so hyphenated fence labels like `pixie-html` match in full
        // (\w alone would capture just "pixie").
        const match = /language-([\w-]+)/.exec(className || "");
        const codeString = String(children).replace(/\n$/, "");

        // `pixie-html` blocks (requested from the agent by the rendering
        // contract, see RENDERING_CONTRACT in lib.rs) render as sandboxed
        // cards, not as highlighted code. Streaming messages render as plain
        // text (see isStreamingAssistant above), so a card only ever mounts
        // for a complete block.
        if (match && match[1] === "pixie-html") {
          return <RichCard html={codeString} />;
        }

        if (match) {
          return (
            <div className="code-block-wrapper">
              <div className="code-block-header">
                <span>{match[1]}</span>
                <CopyButton text={codeString} />
              </div>
              <SyntaxHighlighter
                style={oneDark}
                language={match[1]}
                PreTag="div"
                customStyle={{
                  margin: 0,
                  borderRadius: "0 0 8px 8px",
                  fontSize: "0.85em",
                  overflowX: "auto",
                  maxWidth: "100%",
                }}
              >
                {codeString}
              </SyntaxHighlighter>
            </div>
          );
        }

        return (
          <code className={className} {...props}>
            {children}
          </code>
        );
      },
    }),
    [onOpenPreview],
  );

  return (
    <div
      className={`message-enter flex ${isUser ? "justify-end" : "justify-start"} mb-4`}
    >
      <div
        className={`min-w-0 overflow-hidden ${
          isUser
            ? "max-w-[90%] rounded-2xl px-4 py-3 bg-[var(--bg-user-msg)] rounded-br-sm"
            : "max-w-full"
        }`}
      >
        {isUser ? (
          <div className="flex flex-col gap-2">
            {message.images && message.images.length > 0 && (
              <div className="flex flex-wrap gap-1.5">
                {message.images.map((p) => (
                  <img
                    key={p}
                    src={convertFileSrc(p)}
                    alt={p.split(/[/\\]/).pop() ?? p}
                    className="max-w-[200px] max-h-[160px] rounded-lg object-cover border border-[var(--border-color)]"
                  />
                ))}
              </div>
            )}
            {message.content && (
              <UserContent content={message.content} />
            )}
          </div>
        ) : (
          <>
            {speaker && (
              <div className="mb-1.5 flex items-center gap-1.5">
                <BotAvatar name={speaker.name} avatar={speaker.avatar} size="xs" />
                <span className="text-[11px] font-medium text-[var(--text-primary)]">{speaker.name}</span>
              </div>
            )}

            {message.plan && message.plan.length > 0 && <PlanCard plan={message.plan} />}

            {message.notices?.map((n, i) => <NoticeBanner key={i} notice={n} />)}

            {message.subagents &&
              Object.values(message.subagents).length > 0 &&
              Object.values(message.subagents).map((s) => (
                <SubagentCard key={s.id} subagent={s} onOpenPreview={onOpenPreview} />
              ))}

            {message.tools && message.tools.length > 0 && (
              <ToolActivity tools={message.tools} onOpenPreview={onOpenPreview} />
            )}

            {message.pendingPermissions && message.pendingPermissions.length > 0 && conversationId && onRespondPermission && (
              <div className="permission-requests">
                {message.pendingPermissions.map((perm) => (
                  <PermissionCard
                    key={perm.requestId}
                    perm={perm}
                    onRespond={(requestId, allow) => onRespondPermission(conversationId, requestId, allow)}
                  />
                ))}
              </div>
            )}

            <ThinkingCard message={message} />

            <div
              className={`markdown-body text-sm text-[var(--text-primary)] ${
                isStreamingAssistant ? "streaming-cursor" : ""
              }`}
            >
            {isStreamingAssistant ? (
              <p className="whitespace-pre-wrap [overflow-wrap:anywhere] m-0">
                {message.content || "\u00a0"}
              </p>
            ) : (
            <ReactMarkdown
              remarkPlugins={[remarkGfm]}
              rehypePlugins={[rehypeRaw]}
              components={markdownComponents}
            >
              {message.content || "\u00a0"}
            </ReactMarkdown>
            )}
            </div>
          </>
        )}

        <div className="flex items-center gap-2 mt-2">
          <span className="text-[10px] text-[var(--text-secondary)] opacity-70">
            {time}
          </span>
          {message.status === "error" && (
            <span className="text-[10px] text-red-400">{t("common.error")}</span>
          )}
          {message.status === "streaming" && (
            <span className="text-[10px] text-[var(--accent)]">{t("chat.streaming")}</span>
          )}
        </div>

        {/* Inline failure card — the error must be visible in the conversation
            itself (with a retry affordance), not only in the transient global
            banner. Otherwise a crashed turn just looks like it silently stopped. */}
        {!isUser && message.status === "error" && (
          <div className="mt-2 rounded-xl border border-red-500/30 bg-red-500/10 px-3 py-2.5 flex items-start gap-2.5">
            <svg
              width="16"
              height="16"
              viewBox="0 0 16 16"
              fill="none"
              className="shrink-0 mt-0.5 text-red-400"
            >
              <path
                d="M8 5.5v3.5M8 11h.01M6.86 2.86a1.3 1.3 0 0 1 2.28 0l5.08 8.8A1.3 1.3 0 0 1 12.1 13.6H3.9a1.3 1.3 0 0 1-1.13-1.94l5.09-8.8z"
                stroke="currentColor"
                strokeWidth="1.4"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </svg>
            <div className="flex-1 min-w-0">
              <p className="text-xs font-medium text-red-300">{t("chat.errorOccurred")}</p>
              <p className="text-xs text-red-300/80 whitespace-pre-wrap break-words mt-0.5">
                {message.errorText || t("chat.errors.agentCrashed")}
              </p>
              {onRetry && conversationId && (
                <button
                  type="button"
                  onClick={() => onRetry(conversationId)}
                  className="mt-1.5 inline-flex items-center gap-1 px-2 py-1 rounded-lg border border-red-400/40 text-[11px] text-red-300 hover:bg-red-500/20 hover:text-red-200 transition-colors"
                >
                  <svg width="12" height="12" viewBox="0 0 14 14" fill="none">
                    <path
                      d="M12 7a5 5 0 1 1-1.6-3.67M12 1.5V4h-2.5"
                      stroke="currentColor"
                      strokeWidth="1.5"
                      strokeLinecap="round"
                      strokeLinejoin="round"
                    />
                  </svg>
                  {t("chat.retry")}
                </button>
              )}
            </div>
          </div>
        )}

        {!isUser && message.usage && <UsageStats usage={message.usage} />}
      </div>
    </div>
  );
}

/**
 * Memoized so a streaming flush re-renders only the active (last) message.
 *
 * `useChat` rebuilds the whole conversation tree on every stream batch, but
 * `applyStreamBatch` only creates a new object for the streaming message — every
 * earlier message keeps its reference, so a shallow memo skips re-running
 * ReactMarkdown / Prism for the entire history. Without this, a verbose engine
 * (e.g. CodeBuddy with live deltas, code blocks and many tool steps) re-parses
 * the whole transcript ~60×/s and freezes the page.
 */
const MessageBubble = memo(MessageBubbleImpl);

export default MessageBubble;
