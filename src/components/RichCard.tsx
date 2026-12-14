import { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "../hooks/useTranslation";
import { openExternal } from "../openExternal";

/**
 * RichCard — renders a model-emitted ```pixie-html fenced block as a visual
 * card inside a sandboxed iframe.
 *
 * Security model (this is the load-bearing comment — CLAUDE.md marks the
 * permission surface as security-sensitive):
 *
 *  - Model output is UNTRUSTED. The HTML never touches the host DOM: it is
 *    the srcdoc of an iframe with `sandbox="allow-scripts"` and no
 *    `allow-same-origin`, so the frame gets an opaque origin ("null"), cannot
 *    read the host document, and cannot reach `window.__TAURI_INTERNALS__`.
 *  - The only way out is `window.parent.postMessage`. The host accepts a
 *    message only when `event.origin === "null"` AND `event.source ===` this
 *    card's own contentWindow, and then only for allowlisted methods:
 *      · ui.resize  — layout housekeeping, auto-granted, clamped
 *      · ui.openUrl — http/https/mailto/obsidian only, via open_external
 *    Anything else is dropped (and logged).
 *  - The iframe never calls Tauri commands directly. If cards later need
 *    real capabilities (calendar writes, …) those go through host-rendered
 *    confirmation cards, never through markup the model produced.
 */

/** Injected into every card frame: height reporting + a request() helper. */
const BRIDGE_SDK = `
(function () {
  var seq = 0, pending = {};
  window.addEventListener("message", function (e) {
    if (e.source !== window.parent) return;
    var m = e.data;
    if (!m || m.type !== "pixie-response") return;
    var p = pending[m.id];
    if (!p) return;
    delete pending[m.id];
    if (m.ok) p.resolve(m.result); else p.reject(new Error(m.error || "bridge error"));
  });
  window.Pixie = {
    request: function (method, params) {
      return new Promise(function (resolve, reject) {
        var id = "r" + (++seq);
        pending[id] = { resolve: resolve, reject: reject };
        window.parent.postMessage({ type: "pixie-request", id: id, method: method, params: params || {} }, "*");
      });
    }
  };
  var last = -1;
  var post = function () {
    var h = Math.ceil(document.documentElement.getBoundingClientRect().height);
    if (h === last) return;
    last = h;
    window.parent.postMessage({ type: "pixie-request", id: "ready", method: "ui.resize", params: { height: h } }, "*");
  };
  window.Pixie.ready = post;
  if (document.fonts && document.fonts.ready) document.fonts.ready.then(post); else post();
  window.addEventListener("load", post);
  if (window.ResizeObserver) new ResizeObserver(post).observe(document.documentElement);
}());
`;

/** Base stylesheet every card frame gets; tokens arrive as literal values.
 *  html/body stay transparent so the card floats on the chat background
 *  instead of exposing the iframe's default white canvas beside fixed-width
 *  fragments. */
const BASE_CSS = `
  * { box-sizing: border-box; }
  html, body { margin: 0; background: transparent; }
  body {
    color: var(--text-primary, #e8e8f0);
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif;
    font-size: 13px; line-height: 1.5;
    -webkit-font-smoothing: antialiased;
    padding: 2px 0;
  }
  /* Models habitually emit fixed-width roots (max-width:520~640px, often
     without margin:auto), leaving dead canvas beside a left-aligned slab.
     Normalize top-level elements to span the full card width; the fragment's
     own inner layout decides everything below that. !important beats the
     inline styles the model authored. */
  body > * { width: 100% !important; max-width: none !important; margin: 0 !important; }
  table { border-collapse: collapse; }
  img, svg { max-width: 100%; }
`;

const THEME_TOKENS = [
  "--bg-primary",
  "--bg-secondary",
  "--bg-tertiary",
  "--text-primary",
  "--text-secondary",
  "--border-color",
  "--accent",
] as const;

/** Chart hues beside the accent: validated categorical palette steps, one set
 *  per color-scheme (see the dataviz note in prototypes/ if adjusting). */
const PALETTE = {
  dark: { s2: "#d95926", s3: "#199e70", s4: "#c98500", good: "#0ca30c", critical: "#e66767" },
  light: { s2: "#eb6834", s3: "#1baf7a", s4: "#eda100", good: "#006300", critical: "#d03b3b" },
} as const;

function buildSrcDoc(html: string): string {
  const style = getComputedStyle(document.documentElement);
  const light = style.colorScheme === "light";
  const vars: string[] = [];
  for (const name of THEME_TOKENS) {
    const value = style.getPropertyValue(name).trim();
    if (value) vars.push(`${name}: ${value};`);
  }
  const p = light ? PALETTE.light : PALETTE.dark;
  vars.push(
    `--s1: ${style.getPropertyValue("--accent").trim() || "#6c63ff"};`,
    `--s2: ${p.s2};`,
    `--s3: ${p.s3};`,
    `--s4: ${p.s4};`,
    `--good-text: ${p.good};`,
    `--critical: ${p.critical};`,
  );
  // srcDoc is an attribute value, so a literal </script> here is safe (it
  // only closes the card frame's own SDK script inside the frame document).
  return `<!doctype html><html><head><meta charset="utf-8"><style>:root { ${vars.join(" ")} }\n${BASE_CSS}</style></head><body>${html}<script>${BRIDGE_SDK}</script></body></html>`;
}

const MIN_HEIGHT = 40;
const MAX_HEIGHT = 1200;

export default function RichCard({ html }: { html: string }) {
  const { t } = useTranslation();
  const iframeRef = useRef<HTMLIFrameElement>(null);
  const lastHeightRef = useRef(0);
  const [height, setHeight] = useState(MIN_HEIGHT);
  // Bumped by the theme observer so srcDoc rebuilds with fresh token values.
  const [themeEpoch, setThemeEpoch] = useState(0);

  // Host-chrome escape hatch: writes the card html to a temp file and opens
  // it in the default browser. The sandboxed frame itself cannot trigger
  // this — the click happens outside it, in the header this component owns.
  const openInBrowser = () => {
    invoke("open_html_in_browser", { html }).catch((e) =>
      console.error("[RichCard] open in browser failed:", e),
    );
  };

  // Rebuilds when the html changes OR the theme observer bumps the epoch
  // (tokens are read from live CSS at build time).
  const srcDoc = useMemo(() => {
    void themeEpoch;
    return buildSrcDoc(html);
  }, [html, themeEpoch]);

  // The card's only outbound channel: postMessage from its own contentWindow.
  // Origin "null" = sandboxed frame without allow-same-origin; anything else
  // is not one of ours.
  useEffect(() => {
    const onMessage = (event: MessageEvent) => {
      const iframe = iframeRef.current;
      if (!iframe || event.origin !== "null" || event.source !== iframe.contentWindow) return;
      const msg = event.data as
        | { type?: string; id?: string; method?: string; params?: Record<string, unknown> }
        | null;
      if (!msg || msg.type !== "pixie-request" || typeof msg.id !== "string") return;

      const reply = (ok: boolean, result?: unknown, error?: string) => {
        iframe.contentWindow?.postMessage(
          { type: "pixie-response", id: msg.id, ok, result, error },
          "*",
        );
      };

      if (msg.method === "ui.resize") {
        const h = Math.max(MIN_HEIGHT, Math.min(MAX_HEIGHT, Number(msg.params?.height) || 0));
        if (h !== lastHeightRef.current) {
          lastHeightRef.current = h;
          setHeight(h);
        }
        reply(true, { ok: true });
        return;
      }
      if (msg.method === "ui.openUrl") {
        const url = String(msg.params?.url ?? "");
        // openExternal re-validates the scheme and the Rust command re-checks
        // again; this guard is fast feedback for the frame.
        if (/^(https?:\/\/|mailto:|obsidian:\/\/)/i.test(url)) {
          void openExternal(url);
          reply(true, { ok: true });
        } else {
          console.warn("[RichCard] blocked non-URL openUrl request:", url.slice(0, 80));
          reply(false, null, "url scheme not allowed");
        }
        return;
      }
      console.warn("[RichCard] dropped non-allowlisted bridge method:", msg.method);
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, []);

  // Follow the app theme (App.tsx sets data-theme on <html>).
  useEffect(() => {
    const observer = new MutationObserver(() => setThemeEpoch((v) => v + 1));
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
    return () => observer.disconnect();
  }, []);

  return (
    <div
      className="my-2 rounded-lg border border-[var(--border-color)] overflow-hidden"
      data-rich-card
    >
      <div className="flex items-center justify-between px-3 py-1.5 bg-[var(--bg-tertiary)] border-b border-[var(--border-color)]">
        <span className="text-[10px] text-[var(--text-secondary)] select-none">pixie-html</span>
        <span className="flex items-center gap-2">
          <button
            type="button"
            onClick={openInBrowser}
            className="text-[10px] text-[var(--text-secondary)] hover:text-[var(--accent)] select-none cursor-pointer"
          >
            {t("messageBubble.openInBrowser")}
          </button>
          <span className="text-[10px] text-[var(--text-secondary)] opacity-70 select-none">
            sandboxed
          </span>
        </span>
      </div>
      <iframe
        ref={iframeRef}
        title="Rich content card"
        sandbox="allow-scripts"
        srcDoc={srcDoc}
        style={{
          height,
          width: "100%",
          border: "0",
          display: "block",
          background: "transparent",
        }}
      />
    </div>
  );
}
