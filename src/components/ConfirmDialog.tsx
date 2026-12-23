import { useEffect, useId, useRef, type ReactNode } from "react";
import { createPortal } from "react-dom";

const FOCUSABLE =
  'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

/**
 * In-app confirmation for an action that cannot be undone (replaces the
 * webview's blocking `confirm()`): a modal dialog that explains the
 * consequence, opens with the SAFE answer focused, keeps Tab inside itself,
 * closes on Escape, and hands focus back to what opened it.
 *
 * `returnFocusTo` names that element. Without it the dialog restores whatever
 * had focus when it opened — which, in WebKit (macOS, iOS), is NOT the button
 * that was just clicked, because a click does not focus a button there. A
 * dialog opened from a button should therefore pass that button.
 */
export default function ConfirmDialog({
  open,
  title,
  body,
  confirmLabel,
  busyLabel,
  cancelLabel,
  danger = false,
  busy = false,
  onConfirm,
  onCancel,
  returnFocusTo,
}: {
  open: boolean;
  title: string;
  /** What the action does — shown under the title. */
  body?: ReactNode;
  confirmLabel: string;
  /** Label while the action runs (the buttons are disabled meanwhile). */
  busyLabel?: string;
  cancelLabel: string;
  /** Red confirm button, for a destructive action. */
  danger?: boolean;
  busy?: boolean;
  onConfirm: () => void;
  onCancel: () => void;
  /** The element focus returns to on close. Must be a stable function (it
   *  only reads a ref): a new identity re-runs the focus logic. */
  returnFocusTo?: () => HTMLElement | null | undefined;
}) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  /** Element to hand focus back to on close. */
  const restoreRef = useRef<HTMLElement | null>(null);
  const titleId = useId();
  const bodyId = useId();

  useEffect(() => {
    if (!open) return;
    const trigger = returnFocusTo?.();
    restoreRef.current =
      trigger ?? (document.activeElement instanceof HTMLElement ? document.activeElement : null);
    // The safe answer first: a destructive dialog must not open on its
    // dangerous button, where a reflexive Enter would confirm.
    cancelRef.current?.focus();
    return () => {
      restoreRef.current?.focus();
      restoreRef.current = null;
    };
  }, [open, returnFocusTo]);

  if (!open) return null;

  const onKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    if (e.key === "Escape") {
      // Not also a "stop generation" for whatever runs behind the dialog.
      e.preventDefault();
      e.stopPropagation();
      if (!busy) onCancel();
      return;
    }
    if (e.key !== "Tab") return;
    const root = dialogRef.current;
    const nodes = Array.from(root?.querySelectorAll<HTMLElement>(FOCUSABLE) ?? []);
    if (nodes.length === 0) return;
    const first = nodes[0];
    const last = nodes[nodes.length - 1];
    const outside = !root?.contains(document.activeElement);
    if (e.shiftKey && (outside || document.activeElement === first)) {
      e.preventDefault();
      last.focus();
    } else if (!e.shiftKey && (outside || document.activeElement === last)) {
      e.preventDefault();
      first.focus();
    }
  };

  return createPortal(
    <div
      className="confirm-backdrop fixed inset-0 z-[70] flex items-center justify-center bg-black/50 p-4"
      onKeyDown={onKeyDown}
    >
      <div
        ref={dialogRef}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={titleId}
        aria-describedby={body ? bodyId : undefined}
        tabIndex={-1}
        className="confirm-dialog w-full max-w-md rounded-2xl border border-[var(--border-color)] bg-[var(--bg-secondary)] p-5 shadow-2xl"
      >
        <h2 id={titleId} className="text-base font-semibold text-[var(--text-primary)]">
          {title}
        </h2>
        {body && (
          <div
            id={bodyId}
            className="mt-2 text-sm leading-relaxed text-[var(--text-secondary)] [overflow-wrap:anywhere]"
          >
            {body}
          </div>
        )}
        <div className="mt-5 flex justify-end gap-2">
          <button
            ref={cancelRef}
            type="button"
            onClick={onCancel}
            disabled={busy}
            className="rounded-lg bg-[var(--bg-tertiary)] px-3.5 py-2 text-xs font-medium text-[var(--text-primary)] transition-colors hover:opacity-80 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)] disabled:cursor-not-allowed disabled:opacity-50"
          >
            {cancelLabel}
          </button>
          <button
            type="button"
            onClick={onConfirm}
            disabled={busy}
            className={`rounded-lg px-3.5 py-2 text-xs font-medium text-white transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)] focus-visible:ring-offset-2 focus-visible:ring-offset-[var(--bg-secondary)] disabled:cursor-not-allowed disabled:opacity-50 ${
              danger ? "bg-red-600 hover:bg-red-700" : "bg-[var(--accent)] hover:bg-[var(--accent-hover)]"
            }`}
          >
            {busy && busyLabel ? busyLabel : confirmLabel}
          </button>
        </div>
      </div>
    </div>,
    document.body
  );
}
