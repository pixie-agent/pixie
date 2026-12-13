import { useEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { Terminal as XTerm } from "xterm";
import { FitAddon } from "@xterm/addon-fit";
import "xterm/css/xterm.css";
import i18n from "../i18n";

/** A command to run instead of the login shell. `env` is layered over the
 *  process environment by the backend (the agent's API keys and base URLs). */
export interface TerminalCommand {
  program: string;
  args: string[];
  env: [string, string][];
}

export interface TerminalExit {
  id: string;
  /** How long the process ran before exiting, in ms. */
  ranMs: number;
  /** Rough output size — a CLI that fails before drawing its UI emits little. */
  bytes: number;
}

interface TerminalProps {
  id: string;
  cwd: string;
  /** When set, the PTY runs this program directly instead of a login shell.
   *  Changing it respawns the PTY (it is part of the effect's identity). */
  command?: TerminalCommand;
  onExit?: (exit: TerminalExit) => void;
}

export default function Terminal({ id, cwd, command, onExit }: TerminalProps) {
  const containerRef = useRef<HTMLDivElement>(null);
  const termRef = useRef<XTerm | null>(null);
  const fitRef = useRef<FitAddon | null>(null);
  // True once the backend reported the child process exited, so `onExit` fires
  // at most once per spawn.
  const exitedRef = useRef(false);
  // Keep the latest onExit without adding it to the effect deps — an inline
  // parent callback would otherwise retrigger the effect (and respawn the PTY)
  // on every RightPanel render. Read via ref at the call site instead.
  const onExitRef = useRef(onExit);
  useEffect(() => {
    onExitRef.current = onExit;
  }, [onExit]);
  // Counts effect runs, so each one gets its own backend session id. The
  // same `id` can run twice in a row (React StrictMode's mount-unmount-mount
  // in dev, a hot reload): the first run's cleanup sends `pty_kill(id)` while
  // the second is still about to `pty_spawn(id)`, and the two IPC calls race.
  // A kill that lands first finds nothing, and the spawn then starts a
  // process nobody will ever end. Distinct ids make them independent.
  const runRef = useRef(0);

  useEffect(() => {
    // Reset on each (re)spawn — a remount with a new id starts a fresh process.
    exitedRef.current = false;
    const container = containerRef.current;
    if (!container) return;
    runRef.current += 1;
    // The id the backend knows this PTY by. Events and IPC all use it; the
    // caller still receives `id` in `onExit`, which is what it compares.
    const ptyId = `${id}#${runRef.current}`;

    const term = new XTerm({
      cursorBlink: true,
      cursorStyle: "bar",
      fontSize: 13,
      fontFamily: "'JetBrains Mono', 'Fira Code', 'Cascadia Code', 'Menlo', monospace",
      theme: {
        background: "#1a1b26",
        foreground: "#a9b1d6",
        cursor: "#c0caf5",
        selectionBackground: "#33467c",
        black: "#32344a",
        red: "#f7768e",
        green: "#9ece6a",
        yellow: "#e0af68",
        blue: "#7aa2f7",
        magenta: "#ad8ee6",
        cyan: "#449dab",
        white: "#787c99",
        brightBlack: "#444b6a",
        brightRed: "#ff7a93",
        brightGreen: "#b9f27c",
        brightYellow: "#ff9e64",
        brightBlue: "#7da6ff",
        brightMagenta: "#bb9af7",
        brightCyan: "#0db9d7",
        brightWhite: "#acb0d0",
      },
      allowProposedApi: true,
    });

    const fitAddon = new FitAddon();
    term.loadAddon(fitAddon);
    term.open(container);

    // WKWebView can drop the trailing `mouseup` (released outside the
    // viewport, native window drag, focus steal): xterm attaches its
    // document-level `mousemove` drag listener on mousedown and only removes
    // it on `mouseup`, and its move handler never checks `e.buttons` — so a
    // lost release leaves the selection following the cursor forever. Track
    // press state and, on the first buttonless move after a press on this
    // terminal, synthesize the missing `mouseup` so the drag ends (and the
    // selection freezes) where the user actually released. Capture-phase on
    // document: runs before xterm's bubble-phase listeners, and the
    // synthetic event never reaches the PTY's element-level mouse-report
    // handlers (dispatched on document, not the screen element).
    let pressActive = false;
    const markPressDown = () => {
      pressActive = true;
    };
    const markPressUp = () => {
      pressActive = false;
    };
    const guardMove = (e: MouseEvent) => {
      if (pressActive && e.buttons === 0) {
        pressActive = false;
        document.dispatchEvent(
          new MouseEvent("mouseup", {
            bubbles: true,
            clientX: e.clientX,
            clientY: e.clientY,
            button: 0,
          }),
        );
      }
    };
    container.addEventListener("mousedown", markPressDown, true);
    document.addEventListener("mouseup", markPressUp, true);
    document.addEventListener("mousemove", guardMove, true);

    fitRef.current = fitAddon;

    // Fit on mount and resize. xterm renders asynchronously (requestAnimationFrame),
    // and its RenderService dereferences the renderer on every resize/char-size
    // event — including ones queued just before a dispose. Fitting a 0-size
    // container (hidden, mid-unmount) is what queues those, so skip it, and
    // cancel any pending fit on cleanup rather than letting it run after dispose.
    let disposed = false;
    let fitFrame = 0;
    const fit = () => {
      if (disposed) return;
      if (container.clientWidth === 0 || container.clientHeight === 0) return;
      cancelAnimationFrame(fitFrame);
      fitFrame = requestAnimationFrame(() => {
        if (disposed) return;
        try { fitAddon.fit(); } catch { /* ignore */ }
      });
    };

    const resizeObserver = new ResizeObserver(() => {
      fit();
      // Notify Rust of resize
      const dims = fitAddon.proposeDimensions();
      if (dims && !disposed) {
        invoke("pty_resize", { id: ptyId, rows: dims.rows, cols: dims.cols }).catch(() => {});
      }
    });
    resizeObserver.observe(container);

    termRef.current = term;

    // Listen for PTY output.
    let unlisten: UnlistenFn | null = null;
    // Output size and start time let the caller tell a CLI that failed before
    // drawing its UI (a bad resume id) from one the user used and left.
    let outputBytes = 0;
    let startedAt = 0;
    const outputReady = listen<{ id: string; data: string }>("pty-output", (event) => {
      if (event.payload.id === ptyId) {
        outputBytes += event.payload.data.length;
        term.write(event.payload.data);
      }
    }).then((fn) => { unlisten = fn; });

    // A respawn (cwd, engine, resume) kills this process on purpose. That
    // exit must not surface as "the CLI exited". Only an exit while this
    // effect is still the live one should. The flag is local to the effect:
    // the next spawn's listener is a different closure, and it filters on its own id.
    let ignoreExit = false;
    let unlistenExit: UnlistenFn | null = null;
    const exitReady = listen<{ id: string }>("pty-exit", (event) => {
      if (event.payload.id === ptyId && !exitedRef.current && !ignoreExit) {
        exitedRef.current = true;
        onExitRef.current?.({
          id,
          ranMs: startedAt ? Date.now() - startedAt : 0,
          bytes: outputBytes,
        });
      }
    }).then((fn) => { unlistenExit = fn; });

    // Send user input to PTY
    term.onData((data) => {
      invoke("pty_write", { id: ptyId, data }).catch(() => {});
    });

    // Spawn only once (a) the terminal has its real size, so the CLI draws
    // its first frame for the actual viewport instead of 80x24 and then
    // resizing, and (b) both listeners are registered, so no early output or
    // exit is missed.
    // The promise is kept so cleanup can order `pty_kill` AFTER the spawn:
    // both are async IPC, and a kill that reaches the backend first finds no
    // session — the process then starts and nothing ever ends it.
    const spawned: Promise<unknown> = Promise.all([outputReady, exitReady]).then(() => {
      if (disposed) return;
      try { fitAddon.fit(); } catch { /* ignore */ }
      if (disposed) return;
      startedAt = Date.now();
      return invoke("pty_spawn", {
        id: ptyId,
        cwd,
        rows: term.rows,
        cols: term.cols,
        command: command ?? null,
      });
    }).catch((e) => {
      if (disposed) return;
      term.write(`\r\n${i18n.t("terminal.spawnFailed", { error: e })}\r\n`);
    });

    return () => {
      ignoreExit = true;
      disposed = true;
      cancelAnimationFrame(fitFrame);
      container.removeEventListener("mousedown", markPressDown, true);
      document.removeEventListener("mouseup", markPressUp, true);
      document.removeEventListener("mousemove", guardMove, true);
      resizeObserver.disconnect();
      // Always ask the backend to end this PTY — `kill_pty` is a no-op for an
      // id it does not know (the process exited on its own), so there is
      // nothing to guard. Await the spawn first: a spawn still in flight must
      // land before the kill, or the backend would have nothing to kill and
      // the CLI would outlive this terminal.
      void spawned.then(() => invoke("pty_kill", { id: ptyId })).catch(() => {});
      if (unlisten) unlisten();
      if (unlistenExit) unlistenExit();
      term.dispose();
    };
  }, [id, cwd, command]);

  return (
    <div
      ref={containerRef}
      className="flex-1 min-h-0"
      style={{ backgroundColor: "#1a1b26" }}
    />
  );
}