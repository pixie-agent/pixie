import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "../hooks/useTranslation";
import { getConfig, updateConfig, type RemoteOfficePrefs } from "../lib/storage";
import { validateCloudUrl } from "../lib/cloudUrl";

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
  /** 云端信令状态（"" = 未启用；connecting/online/conflict/failed/stopped） */
  cloud: string;
  /** 云端配置无效的原因键（invalid-url / short-key）；null = 配置没问题 */
  cloudReason: string | null;
  /** 是否允许对方控制（鼠标/键盘） */
  control: boolean;
  /** 画面状态：real / pattern（DEV_SAFE 或非 macOS）/ no-permission（缺屏幕
   *  录制权限，跳帧 + 宿主每 5 秒重查）/ unavailable / off */
  screen: string;
  /** 可操作状态：ok / missing（缺「辅助功能」授权——只能看，不能操作，给
   *  「去授权」入口）/ not-installed（辅助进程缺失 = 安装不完整，只提示
   *  重装，没有「去授权」按钮） */
  accessibility: string;
  peers: HostPeer[];
}

interface PairInfo extends HostStatus {
  token: string;
  pairUrl: string;
  qrSvg: string;
  /** 公网配对链接（云端信令启用时才有；含 g=准入凭据 + k=配对令牌） */
  cloudPairUrl: string | null;
  cloudQrSvg: string | null;
  lanPort: number;
}

const IDLE: HostStatus = {
  running: false,
  room: "",
  codeLabel: "",
  signal: "",
  cloud: "",
  cloudReason: null,
  control: true,
  screen: "",
  accessibility: "",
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
  const [cloudPairUrl, setCloudPairUrl] = useState("");
  const [cloudQrSvg, setCloudQrSvg] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState<"lan" | "cloud" | "">("");
  const [joinUrl, setJoinUrl] = useState("");
  const [joinError, setJoinError] = useState<string | null>(null);
  // 公网信令偏好（config.json `remote_office` blob；改动下次「允许连接」生效）
  const [prefs, setPrefs] = useState<RemoteOfficePrefs>(() => ({
    ...getConfig().remoteOffice,
  }));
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
        cloud: info.cloud ?? "",
        cloudReason: info.cloudReason ?? null,
        control: info.control,
        screen: info.screen ?? "",
        accessibility: info.accessibility ?? "",
        peers: info.peers ?? [],
      });
      setPairUrl(info.pairUrl ?? "");
      setQrSvg(info.qrSvg ?? "");
      setCloudPairUrl(info.cloudPairUrl ?? "");
      setCloudQrSvg(info.cloudQrSvg ?? "");
      setError(null);
    } catch (e) {
      if (!mountedRef.current) return;
      const msg = String(e);
      // 还没开启被控时 pair_info 返回「宿主未启动」——那是正常空闲态，不显示成红字报错。
      if (msg.includes("宿主未启动")) {
        setStatus(IDLE);
        setPairUrl("");
        setQrSvg("");
        setCloudPairUrl("");
        setCloudQrSvg("");
        setError(null);
      } else {
        setError(msg);
      }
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

  // 「去授权」（屏幕录制）：后端请求系统授权（首次弹窗）或打开系统设置面板；
  // 授权后宿主泵每 5 秒重查自动恢复，状态经 2 秒轮询刷到这里的界面。
  const requestScreenPermission = async () => {
    try {
      await invoke("remote_host_request_screen_permission");
    } catch (e) {
      setError(String(e));
    }
    await refresh();
  };

  // 「去授权」（辅助功能）：打开系统设置面板（该权限没有编程请求接口）。
  const requestAccessibilityPermission = async () => {
    try {
      await invoke("remote_host_request_accessibility_permission");
    } catch (e) {
      setError(String(e));
    }
  };

  const copyLink = async (which: "lan" | "cloud") => {
    const url = which === "lan" ? pairUrl : cloudPairUrl;
    if (!url) return;
    try {
      await navigator.clipboard.writeText(url);
      setCopied(which);
      setTimeout(() => setCopied(""), 1500);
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
  const lanOnline = running && status.signal === "online";
  const cloudOnline = running && status.cloud === "online";
  const online = running && (lanOnline || cloudOnline);
  const hasCloud = running && status.cloud !== "";
  // 「连不上」：云端信令从未握手成功（或凭据被拒）。LAN 侧不受影响，仍可用。
  const cloudFailed = running && status.cloud === "failed";
  const cloudConflict = running && status.cloud === "conflict";
  // 失败原因键 → 专用文案（配置无效 ≠ 网络不通，提示怎么改配置）
  const cloudReasonKey =
    status.cloudReason === "short-key"
      ? "remoteOffice.cloudReasonShortKey"
      : status.cloudReason === "invalid-url"
        ? "remoteOffice.cloudReasonInvalidUrl"
        : null;
  // 云站点输入框的实时校验（与后端同一套规则，见 src/lib/cloudUrl.ts）
  const cloudUrlVerdict = validateCloudUrl(prefs.cloudUrl);

  const savePrefs = (next: RemoteOfficePrefs) => {
    setPrefs(next);
    updateConfig({ remoteOffice: next });
  };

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
            {running ? (
              online ? (
                lanOnline && cloudOnline
                  ? t("remoteOffice.hostOnlineCloud")
                  : cloudOnline
                    ? t("remoteOffice.hostOnline")
                    : t("remoteOffice.hostOnlineLanOnly")
              )
              : cloudFailed
                ? t("remoteOffice.cloudDownShort")
                : cloudConflict
                  ? t("remoteOffice.cloudConflict")
                  : t("remoteOffice.hostConnecting")
            ) : (
              t("remoteOffice.hostIdle")
            )}
            {hasCloud && (
              <span
                className={`ml-2 inline-block px-1.5 py-0.5 rounded text-[10px] align-middle ${
                  cloudOnline
                    ? "bg-[var(--accent)]/20 text-[var(--text-primary)]"
                    : "bg-[var(--bg-tertiary)] text-[var(--text-secondary)]"
                }`}
              >
                {t("remoteOffice.cloudBadge")}
              </span>
            )}
          </p>

          {/* 云端信令状态单独一行，三个状态都要看得见 */}
          {hasCloud && (
            <p className="text-xs mt-1">
              <span className="text-[var(--text-secondary)]">
                {t("remoteOffice.cloudStatusLabel")}
              </span>{" "}
              <span
                className={
                  cloudOnline
                    ? "text-[var(--text-primary)]"
                    : cloudFailed
                      ? "text-amber-500"
                      : "text-[var(--text-secondary)]"
                }
              >
                {cloudOnline
                  ? t("remoteOffice.cloudStatusOnline")
                  : cloudFailed
                    ? t("remoteOffice.cloudStatusFailed")
                    : cloudConflict
                      ? t("remoteOffice.cloudConflict")
                      : t("remoteOffice.cloudStatusConnecting")}
              </span>
            </p>
          )}
          {cloudFailed && (
            <p className="text-xs text-amber-500 mt-1">
              {cloudReasonKey ? t(cloudReasonKey) : t("remoteOffice.cloudDownHint")}
            </p>
          )}

          {/* 权限状态（醒目、可操作）：缺屏幕录制权限时对方连进来也看不到
              画面——给说明 + 去授权；授权后宿主自动恢复（系统若要求退出
              重开，小字里有说）。缺辅助功能：只看照常，操作不行，也给入口。 */}
          {running && status.screen === "no-permission" && (
            <div className="mt-2 rounded-lg border border-amber-500/50 bg-amber-500/10 px-3 py-2 space-y-1">
              <p className="text-xs text-amber-500 font-medium">
                {t("remoteOffice.screenPermMissing")}
              </p>
              <p className="text-[10px] text-[var(--text-secondary)]">
                {t("remoteOffice.screenPermAutoRestore")}
              </p>
              <button
                onClick={() => void requestScreenPermission()}
                className="px-2 py-1 rounded-md bg-amber-500/20 hover:bg-amber-500/30 text-[11px] text-amber-500 font-medium transition-colors"
              >
                {t("remoteOffice.goAuthorize")}
              </button>
            </div>
          )}
          {running && status.screen === "unavailable" && (
            <p className="text-xs text-amber-500 mt-1">
              {t("remoteOffice.screenUnavailable")}
            </p>
          )}
          {/* 辅助进程缺失 = 安装不完整：不是授权问题，不给「去授权」按钮
              （复核第 5 组——之前 misleading 地显示成「还没授予辅助功能」）。 */}
          {running && status.accessibility === "not-installed" && (
            <p className="text-xs text-amber-500 mt-1">
              {t("remoteOffice.axNotInstalled")}
            </p>
          )}
          {running && status.accessibility === "missing" && (
            <div className="mt-2 flex items-center gap-2 flex-wrap">
              <p className="text-xs text-[var(--text-secondary)]">
                {t("remoteOffice.axMissing")}
              </p>
              <button
                onClick={() => void requestAccessibilityPermission()}
                className="px-2 py-1 rounded-md bg-[var(--bg-tertiary)] hover:bg-[var(--accent)]/20 text-[11px] text-[var(--text-primary)] transition-colors"
              >
                {t("remoteOffice.goAuthorize")}
              </button>
            </div>
          )}

          {running && (
            <div className="mt-3 flex gap-4 items-start">
              {/* 配对码 + 二维码（云端启用时公网码优先：它同时含 g/k，两端都能用） */}
              <div className="shrink-0">
                <p className="text-[10px] uppercase tracking-wide text-[var(--text-secondary)] mb-1">
                  {cloudQrSvg ? t("remoteOffice.qrCloud") : t("remoteOffice.qrLocal")}
                </p>
                <div className="bg-white rounded-lg p-2 w-[132px] h-[132px] flex items-center justify-center">
                  {cloudQrSvg || qrSvg ? (
                    <div
                      className="w-[116px] h-[116px] [&>svg]:w-full [&>svg]:h-full"
                      dangerouslySetInnerHTML={{
                        __html: cloudQrSvg || qrSvg,
                      }}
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
                {cloudPairUrl && (
                  <div className="min-w-0">
                    <p className="text-[10px] uppercase tracking-wide text-[var(--text-secondary)] mb-0.5">
                      {t("remoteOffice.cloudLink")}
                    </p>
                    <p className="text-[11px] text-[var(--text-secondary)] font-mono break-all truncate">
                      {cloudPairUrl}
                    </p>
                    <button
                      onClick={() => void copyLink("cloud")}
                      className="mt-1 px-2 py-1 rounded-md bg-[var(--bg-tertiary)] hover:bg-[var(--accent)]/20 text-[11px] text-[var(--text-primary)] transition-colors"
                    >
                      {copied === "cloud"
                        ? t("remoteOffice.copied")
                        : t("remoteOffice.copyLink")}
                    </button>
                  </div>
                )}
                <div className="min-w-0">
                  <p className="text-[10px] uppercase tracking-wide text-[var(--text-secondary)] mb-0.5">
                    {hasCloud
                      ? t("remoteOffice.pairLinkLan")
                      : t("remoteOffice.pairLink")}
                  </p>
                  <p className="text-[11px] text-[var(--text-secondary)] font-mono break-all truncate">
                    {pairUrl || "—"}
                  </p>
                  <div className="flex items-center gap-2">
                    <button
                      onClick={() => void copyLink("lan")}
                      className="mt-1 px-2 py-1 rounded-md bg-[var(--bg-tertiary)] hover:bg-[var(--accent)]/20 text-[11px] text-[var(--text-primary)] transition-colors"
                    >
                      {copied === "lan"
                        ? t("remoteOffice.copied")
                        : t("remoteOffice.copyLink")}
                    </button>
                    {hasCloud && (
                      <span className="mt-1 text-[10px] text-[var(--text-secondary)]">
                        {t("remoteOffice.pairLinkLanNote")}
                      </span>
                    )}
                  </div>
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

        {running && !status.control && (
          <p className="text-xs text-amber-500">{t("remoteOffice.controlPaused")}</p>
        )}

        {/* ── 被控端选项：公网连接开关 ────────────────────────── */}
        <div className="pt-3 border-t border-[var(--border-color)]">
          <label className="flex items-start gap-2 cursor-pointer">
            <input
              type="checkbox"
              checked={prefs.cloudEnabled}
              onChange={(e) =>
                savePrefs({ ...prefs, cloudEnabled: e.target.checked })
              }
              className="mt-0.5 accent-[var(--accent)]"
            />
            <span className="text-xs min-w-0">
              <span className="text-[var(--text-primary)]">
                {t("remoteOffice.cloudToggle")}
              </span>
              <span className="block text-[var(--text-secondary)] mt-0.5">
                {prefs.cloudEnabled
                  ? t("remoteOffice.cloudToggleOnDesc")
                  : t("remoteOffice.cloudToggleOffDesc")}
              </span>
              <span className="block text-[10px] text-[var(--text-secondary)] opacity-75 mt-0.5">
                {t("remoteOffice.cloudToggleApply")}
              </span>
            </span>
          </label>
          {prefs.cloudEnabled && (
            <div className="mt-2 ml-6">
              <input
                value={prefs.cloudUrl}
                onChange={(e) => savePrefs({ ...prefs, cloudUrl: e.target.value })}
                placeholder={t("remoteOffice.cloudSitePlaceholder")}
                spellCheck={false}
                className={`w-full max-w-[420px] px-2 py-1 rounded-md bg-[var(--bg-tertiary)] text-[11px] font-mono outline-none focus:ring-1 ${
                  cloudUrlVerdict === "invalid"
                    ? "text-red-500 ring-1 ring-red-500/60"
                    : "text-[var(--text-primary)] focus:ring-[var(--accent)]"
                }`}
              />
              <p
                className={`text-[10px] mt-0.5 ${
                  cloudUrlVerdict === "invalid"
                    ? "text-red-500"
                    : cloudUrlVerdict === "upgrade"
                      ? "text-amber-500"
                      : "text-[var(--text-secondary)]"
                }`}
              >
                {cloudUrlVerdict === "invalid"
                  ? t("remoteOffice.cloudUrlInvalid")
                  : cloudUrlVerdict === "upgrade"
                    ? t("remoteOffice.cloudUrlUpgrade")
                    : t("remoteOffice.cloudSiteLabel")}
              </p>
            </div>
          )}
        </div>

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
