import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "../hooks/useTranslation";

/** Wire shapes mirrored from `src-tauri/src/remote/{host.rs,commands.rs}`. */
interface HostPeer {
  id: string;
  name: string;
  state: string;
}

interface HostStatus {
  running: boolean;
  room: string;
  codeLabel: string;
  signal: string;
  control: boolean;
  peers: HostPeer[];
}

interface PairInfo extends HostStatus {
  token: string;
  pairUrl: string;
  qrSvg: string;
  lanPort: number;
}

const IDLE: HostStatus = {
  running: false,
  room: "",
  codeLabel: "",
  signal: "",
  control: true,
  peers: [],
};

/** 「远程办公」设置区块：本机作为被控端（宿主）的开关 + 配对二维码，
 *  以及作为控制端连接其他电脑的入口。协议与 p2p-screen 完全兼容
 *  （PROTOCOL.md v2），宿主在 Rust 侧跑（src-tauri/src/remote/）。
 *
 *  安全说明：`pairUrl` 里的 `k=` 令牌只经本地 IPC 给本 UI，绝不进日志；
 *  二维码 SVG 由本地 qrcode 库从该 URL 渲染，不落盘、不上传。 */
export default function RemoteOffice() {
  const { t } = useTranslation();
  const [status, setStatus] = useState<HostStatus>(IDLE);
  const [pairUrl, setPairUrl] = useState("");
  const [qrSvg, setQrSvg] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [joinUrl, setJoinUrl] = useState("");
  const [joinError, setJoinError] = useState<string | null>(null);
  const mountedRef = useRef(true);

  const refresh = useCallback(async () => {
    try {
      const info = await invoke<PairInfo>("remote_host_pair_info");
      if (!mountedRef.current) return;
      setStatus({
        running: info.running,
        room: info.room,
        codeLabel: info.codeLabel,
        signal: info.signal,
        control: info.control,
        peers: info.peers ?? [],
      });
      setPairUrl(info.pairUrl ?? "");
      setQrSvg(info.qrSvg ?? "");
      setError(null);
    } catch (e) {
      if (mountedRef.current) setError(String(e));
    }
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    // 首次拉取放到宏任务里（react-hooks/set-state-in-effect 要求不在 effect
    // 体内同步触发 setState；await 之后的更新本来就是异步的）
    const kick = setTimeout(() => void refresh(), 0);
    const timer = setInterval(() => void refresh(), 2000);
    return () => {
      mountedRef.current = false;
      clearTimeout(kick);
      clearInterval(timer);
    };
  }, [refresh]);

  const startHost = async () => {
    setBusy(true);
    setError(null);
    try {
      await invoke<HostStatus>("remote_host_start");
      await refresh();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const stopHost = async () => {
    setBusy(true);
    try {
      await invoke("remote_host_stop");
      await refresh();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const toggleControl = async () => {
    try {
      await invoke("remote_host_set_control", { on: !status.control });
      await refresh();
    } catch (e) {
      setError(String(e));
    }
  };

  const rotateCode = async () => {
    try {
      await invoke("remote_host_rotate_code");
      await refresh();
    } catch (e) {
      setError(String(e));
    }
  };

  const copyPairUrl = async () => {
    if (!pairUrl) return;
    try {
      await navigator.clipboard.writeText(pairUrl);
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } catch {
      // 剪贴板被安全策略挡住时退化为不提示
    }
  };

  const connectToComputer = async () => {
    setJoinError(null);
    try {
      await invoke("remote_view_open", { url: joinUrl });
      setJoinUrl("");
    } catch (e) {
      setJoinError(String(e));
    }
  };

  const running = status.running;
  const online = running && status.signal === "online";

  return (
    <section data-testid="remote-office">
      <h3 className="text-sm font-semibold text-[var(--text-primary)] mb-3">
        {t("remoteOffice.title")}
      </h3>
      <div className="bg-[var(--bg-primary)] rounded-xl p-4 border border-[var(--border-color)] space-y-4">
        {/* ── 被控端：允许远程连接 ───────────────────────────── */}
        <div>
          <div className="flex items-center justify-between gap-2 mb-2">
            <p className="text-xs font-medium text-[var(--text-primary)]">
              {t("remoteOffice.hostSection")}
            </p>
            <button
              onClick={running ? stopHost : startHost}
              disabled={busy}
              className={
                running
                  ? "px-3 py-1.5 rounded-lg bg-[var(--bg-tertiary)] hover:bg-[var(--bg-primary)] text-xs text-[var(--text-secondary)] border border-[var(--border-color)] transition-colors"
                  : "px-3 py-1.5 rounded-lg bg-[var(--accent)] hover:bg-[var(--accent-hover)] text-white text-xs font-medium transition-colors"
              }
            >
              {running ? t("remoteOffice.stop") : t("remoteOffice.start")}
            </button>
          </div>
          <p className="text-xs text-[var(--text-secondary)]">
            {running
              ? online
                ? t("remoteOffice.hostOnline")
                : t("remoteOffice.hostConnecting")
              : t("remoteOffice.hostIdle")}
          </p>

          {running && (
            <div className="mt-3 flex gap-4 items-start">
              {/* 配对码 + 二维码 */}
              <div className="shrink-0">
                <div className="bg-white rounded-lg p-2 w-[132px] h-[132px] flex items-center justify-center">
                  {qrSvg ? (
                    <div
                      className="w-[116px] h-[116px] [&>svg]:w-full [&>svg]:h-full"
                      dangerouslySetInnerHTML={{ __html: qrSvg }}
                    />
                  ) : (
                    <div className="text-xs text-gray-400">{t("common.loading")}</div>
                  )}
                </div>
              </div>
              <div className="min-w-0 flex-1 space-y-2">
                <div>
                  <p className="text-[10px] uppercase tracking-wide text-[var(--text-secondary)] mb-0.5">
                    {t("remoteOffice.pairCode")}
                  </p>
                  <p className="font-mono text-lg font-semibold text-[var(--text-primary)] tracking-wider">
                    {status.codeLabel || "—"}
                  </p>
                </div>
                <div className="min-w-0">
                  <p className="text-[10px] uppercase tracking-wide text-[var(--text-secondary)] mb-0.5">
                    {t("remoteOffice.pairLink")}
                  </p>
                  <p className="text-[11px] text-[var(--text-secondary)] font-mono break-all truncate">
                    {pairUrl || "—"}
                  </p>
                  <button
                    onClick={copyPairUrl}
                    className="mt-1 px-2 py-1 rounded-md bg-[var(--bg-tertiary)] hover:bg-[var(--accent)]/20 text-[11px] text-[var(--text-primary)] transition-colors"
                  >
                    {copied ? t("remoteOffice.copied") : t("remoteOffice.copyLink")}
                  </button>
                </div>
              </div>
            </div>
          )}

          {running && status.peers.length > 0 && (
            <div className="mt-3 space-y-1">
              {status.peers.map((p) => (
                <div
                  key={p.id}
                  className="flex items-center justify-between text-xs bg-[var(--bg-tertiary)] rounded-lg px-3 py-1.5"
                >
                  <span className="text-[var(--text-primary)] truncate">{p.name}</span>
                  <span className="text-[var(--text-secondary)] shrink-0 ml-2">
                    {t(`remoteOffice.peer_${p.state}`, p.state)}
                  </span>
                </div>
              ))}
            </div>
          )}
        </div>

        {/* ── 被控端选项：允许控制 / 换配对码 ─────────────────── */}
        {running && (
          <div className="flex gap-2 flex-wrap">
            <button
              onClick={toggleControl}
              className={
                status.control
                  ? "px-3 py-1.5 rounded-lg bg-[var(--accent)]/20 text-xs text-[var(--text-primary)] transition-colors"
                  : "px-3 py-1.5 rounded-lg bg-[var(--bg-tertiary)] text-xs text-[var(--text-secondary)] transition-colors"
              }
            >
              {status.control
                ? t("remoteOffice.controlOn")
                : t("remoteOffice.controlOff")}
            </button>
            <button
              onClick={rotateCode}
              className="px-3 py-1.5 rounded-lg bg-[var(--bg-tertiary)] hover:bg-[var(--bg-primary)] text-xs text-[var(--text-secondary)] border border-[var(--border-color)] transition-colors"
            >
              {t("remoteOffice.rotateCode")}
            </button>
          </div>
        )}

        {/* ── 控制端：连接到电脑 ──────────────────────────────── */}
        <div className="pt-3 border-t border-[var(--border-color)]">
          <p className="text-xs font-medium text-[var(--text-primary)] mb-2">
            {t("remoteOffice.controllerSection")}
          </p>
          <div className="flex gap-2">
            <input
              value={joinUrl}
              onChange={(e) => setJoinUrl(e.target.value)}
              placeholder={t("remoteOffice.joinPlaceholder")}
              className="flex-1 min-w-0 px-3 py-1.5 rounded-lg bg-[var(--bg-tertiary)] text-xs text-[var(--text-primary)] placeholder:text-[var(--text-secondary)] outline-none focus:ring-1 focus:ring-[var(--accent)]"
              onKeyDown={(e) => {
                if (e.key === "Enter" && joinUrl.trim()) void connectToComputer();
              }}
            />
            <button
              onClick={connectToComputer}
              disabled={!joinUrl.trim()}
              className="px-3 py-1.5 rounded-lg bg-[var(--accent)] hover:bg-[var(--accent-hover)] disabled:opacity-40 text-white text-xs font-medium transition-colors"
            >
              {t("remoteOffice.connect")}
            </button>
          </div>
          {joinError && (
            <p className="text-xs text-red-500 mt-2 break-all">{joinError}</p>
          )}
          <p className="text-xs text-[var(--text-secondary)] mt-2">
            {t("remoteOffice.joinHint")}
          </p>
        </div>

        {error && <p className="text-xs text-red-500 break-all">{error}</p>}
      </div>
      <p className="text-xs text-[var(--text-secondary)] mt-2">
        {t("remoteOffice.hint")}
      </p>
    </section>
  );
}
