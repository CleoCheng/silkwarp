import { useEffect, useMemo, useRef, useState } from "react";
import { ArrowDownToLine, ExternalLink, Laptop, LogOut, Monitor, Network, RefreshCw, ShieldAlert } from "lucide-react";
import { getBridge } from "./bridge";
import { AdminView } from "./components/AdminView";
import { BrandLogo } from "./components/BrandLogo";
import { DevicesView } from "./components/DevicesView";
import { HostModeView } from "./components/HostModeView";
import { LoginView } from "./components/LoginView";
import type { AppRuntimeState, UpdateCheckResult, UpdateDownloadProgress } from "../electron/types";

type TabId = "devices" | "host" | "admin";

export default function App() {
  const bridge = useMemo(() => getBridge(), []);
  const [state, setState] = useState<AppRuntimeState | null>(null);
  const [tab, setTab] = useState<TabId>("devices");
  const [toastMsg, setToastMsg] = useState("");
  const [checkingUpdate, setCheckingUpdate] = useState(false);
  const [updateCheck, setUpdateCheck] = useState<UpdateCheckResult | null>(null);
  const [downloadProgress, setDownloadProgress] = useState<UpdateDownloadProgress | null>(null);
  const [downloadedPath, setDownloadedPath] = useState("");
  const [installingUpdate, setInstallingUpdate] = useState(false);
  const autoCheckedRef = useRef(false);

  function notify(msg: string) {
    setToastMsg(msg);
    setTimeout(() => setToastMsg((cur) => (cur === msg ? "" : cur)), 5500);
  }

  useEffect(() => {
    void bridge.getState().then(setState);
    const unsubState = bridge.onStateChanged(setState);
    const unsubProgress = bridge.onUpdateProgress((progress) => {
      setDownloadProgress(progress);
      if (progress.phase === "ready" && progress.filePath) {
        setDownloadedPath(progress.filePath);
      }
    });
    return () => {
      unsubState();
      unsubProgress();
    };
  }, [bridge]);

  useEffect(() => {
    if (!state?.authenticated) {
      autoCheckedRef.current = false;
      return;
    }
    if (autoCheckedRef.current) return;
    autoCheckedRef.current = true;
    const timer = window.setTimeout(() => {
      void bridge
        .checkForUpdates()
        .then((res) => {
          if (res.hasUpdate && res.release) {
            setUpdateCheck(res);
            // Silent background pre-download (resumable, SHA-256 verified) so the
            // user only has to click "立即安装" once it is ready.
            void startUpdateDownload(res.release, true);
          }
        })
        .catch(() => {});
    }, 8000);
    return () => window.clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [bridge, state?.authenticated]);

  async function handleManualCheckUpdate() {
    setCheckingUpdate(true);
    try {
      const res = await bridge.checkForUpdates();
      setUpdateCheck(res);
      if (res.status !== "available") {
        setDownloadedPath("");
        setDownloadProgress(null);
        notify(res.message);
      }
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err));
    } finally {
      setCheckingUpdate(false);
    }
  }

  async function startUpdateDownload(release: NonNullable<UpdateCheckResult["release"]>, silent = false) {
    setDownloadedPath("");
    setDownloadProgress({
      phase: "downloading",
      version: release.version,
      downloadedBytes: 0,
      totalBytes: release.sizeBytes,
      percent: 0,
    });
    try {
      const res = await bridge.downloadUpdate(release);
      if (res.ok && res.filePath) {
        setDownloadedPath(res.filePath);
        if (!silent) notify(res.message);
      } else {
        setDownloadProgress(null);
        if (!silent) notify(res.message);
      }
    } catch (err) {
      setDownloadProgress(null);
      if (!silent) notify(err instanceof Error ? err.message : String(err));
    }
  }

  async function handleDownloadUpdate() {
    if (!updateCheck?.release) return;
    await startUpdateDownload(updateCheck.release, false);
  }

  async function handleInstallUpdate() {
    if (!downloadedPath) return;
    setInstallingUpdate(true);
    try {
      const res = await bridge.installUpdate(downloadedPath);
      notify(res.message);
      if (!res.ok) setInstallingUpdate(false);
    } catch (err) {
      setInstallingUpdate(false);
      notify(err instanceof Error ? err.message : String(err));
    }
  }

  if (!state) {
    return (
      <div className="min-h-screen flex items-center justify-center bg-obsidian text-slate-400 text-sm">
        正在初始化 SilkWarp...
      </div>
    );
  }

  if (!state.authenticated || !state.user) {
    return (
      <LoginView
        initialApiUrl={state.settings.apiUrl}
        onInspectInvite={(text) => bridge.inspectInvite(text)}
        onRedeemInvite={async (args) => {
          const next = await bridge.redeemInvite(args);
          setState(next);
        }}
        onLogin={async (args) => {
          const next = await bridge.login(args);
          setState(next);
        }}
      />
    );
  }

  return (
    <div className="h-screen w-full overflow-hidden flex bg-obsidian text-slate-100">
      {/* Sidebar */}
      <aside className="w-[232px] shrink-0 border-r border-edge/80 bg-[#0c1220] flex flex-col justify-between p-4 overflow-y-auto">
        <div className="space-y-6">
          <div className="flex items-center gap-3 px-1.5 pt-1">
            <BrandLogo size={38} className="shadow-lg shadow-sky-500/15 rounded-xl" />
            <div className="min-w-0">
              <div className="flex items-center gap-1.5">
                <span className="font-bold text-[15px] tracking-tight text-slate-50">SilkWarp</span>
                <span className="rounded-md bg-sky-500/15 border border-sky-400/30 px-1.5 py-px text-[9px] font-bold text-sky-300 tracking-wide">
                  PRO
                </span>
              </div>
              <div className="text-[11px] text-slate-400">高刷低延迟极速远控</div>
            </div>
          </div>

          <nav className="space-y-1.5">
            {(
              [
                { id: "devices" as const, label: "我的设备", icon: Monitor, badge: state.devices.filter((d) => d.online).length || undefined },
                { id: "host" as const, label: "本机受控", icon: Laptop, dot: state.settings.isHost ? (state.host.provisionStage === "ready" ? "bg-emerald-400" : "bg-amber-400") : undefined },
                { id: "admin" as const, label: "网络与账号", icon: Network },
              ] as Array<{ id: TabId; label: string; icon: typeof Monitor; badge?: number; dot?: string }>
            ).map((item) => {
              const Icon = item.icon;
              const active = tab === item.id;
              return (
                <button
                  key={item.id}
                  type="button"
                  onClick={() => setTab(item.id)}
                  className={`relative w-full flex items-center justify-between gap-2.5 px-3 py-2.5 rounded-xl text-xs font-semibold transition-all duration-150 ${
                    active
                      ? "bg-sky-500/15 text-sky-200 border border-sky-400/35 shadow-sm shadow-sky-500/10"
                      : "border border-transparent text-slate-300 hover:bg-panelHover/80 hover:text-slate-100"
                  }`}
                >
                  <span className="flex items-center gap-2.5 min-w-0">
                    <Icon className={`w-4 h-4 shrink-0 ${active ? "text-sky-300" : "text-slate-400"}`} />
                    <span className="truncate">{item.label}</span>
                  </span>
                  {item.badge !== undefined && (
                    <span
                      className={`rounded-full px-1.5 py-px text-[10px] font-bold tabular-nums ${
                        active ? "bg-sky-400/20 text-sky-200" : "bg-slate-800 text-slate-400"
                      }`}
                    >
                      {item.badge}
                    </span>
                  )}
                  {item.dot && <span className={`h-2 w-2 rounded-full shrink-0 ${item.dot}`} />}
                </button>
              );
            })}
          </nav>
        </div>

        <div className="space-y-3 pt-4 border-t border-edge/80">
          <div className="rounded-xl bg-obsidian/90 border border-edge/80 p-3 text-[11px] space-y-1.5">
            <div className="flex items-center justify-between gap-2">
              <span className="text-slate-400">当前账号</span>
              <span className="font-semibold text-slate-100 truncate">{state.user.display_name}</span>
            </div>
            <div className="flex items-center justify-between gap-2">
              <span className="text-slate-400">虚拟内网</span>
              <span className="font-mono text-sky-300 tabular-nums">{state.easytier.meshIp || state.bootstrap?.mesh_ip || "-"}</span>
            </div>
            <div className="flex items-center justify-between gap-2">
              <span className="text-slate-400">受控状态</span>
              <span
                className={`inline-flex items-center gap-1.5 font-medium ${
                  state.host.provisionStage === "ready" ? "text-emerald-300" : "text-amber-300"
                }`}
              >
                <span
                  className={`h-1.5 w-1.5 rounded-full ${
                    !state.settings.isHost
                      ? "bg-slate-500"
                      : state.host.provisionStage === "ready"
                        ? "bg-emerald-400"
                        : "bg-amber-400"
                  }`}
                />
                {!state.settings.isHost
                  ? "未开启"
                  : state.host.provisionStage === "ready"
                    ? "已就绪"
                    : !state.host.isElevated || state.easytier.needsElevation
                      ? "待授权"
                      : "准备中"}
              </span>
            </div>
          </div>

          {updateCheck?.hasUpdate && updateCheck.release && (
            <div className="rounded-xl border border-sky-500/40 bg-sky-500/10 p-2.5 text-[11px] space-y-2">
              <div className="flex items-center justify-between gap-2">
                <span className="inline-flex items-center gap-1.5 font-bold text-sky-200">
                  发现新版本 v{updateCheck.release.version}
                  {updateCheck.release.source === "mirror" && (
                    <span
                      className="rounded-full border border-emerald-400/40 bg-emerald-500/15 px-1.5 py-px text-[9px] font-semibold text-emerald-200"
                      title="从自建国内服务器下载，无需翻墙；失败时自动切换 GitHub"
                    >
                      国内镜像
                    </span>
                  )}
                </span>
                <button
                  type="button"
                  onClick={() => void bridge.openExternal(updateCheck.release!.releaseUrl)}
                  className="inline-flex items-center gap-0.5 text-slate-300 hover:text-white"
                  title={updateCheck.release.notes || "查看更新说明"}
                >
                  详情 <ExternalLink className="w-3 h-3" />
                </button>
              </div>
              {downloadProgress &&
                (downloadProgress.phase === "downloading" || downloadProgress.phase === "verifying") && (
                  <div className="space-y-1">
                    <div className="h-1.5 w-full rounded-full bg-slate-800 overflow-hidden">
                      <div
                        className="h-full bg-sky-400 transition-all duration-150"
                        style={{ width: `${downloadProgress.percent}%` }}
                      />
                    </div>
                    <div className="flex items-center justify-between gap-2 text-[10px] text-slate-300">
                      <span className="truncate">
                        {downloadProgress.phase === "verifying"
                          ? "正在校验完整性..."
                          : downloadProgress.message || "正在下载安装包..."}
                      </span>
                      <span className="font-mono shrink-0">
                        {downloadProgress.totalBytes > 0
                          ? `${(downloadProgress.downloadedBytes / 1048576).toFixed(0)}/${(downloadProgress.totalBytes / 1048576).toFixed(0)}MB`
                          : `${downloadProgress.percent}%`}
                      </span>
                    </div>
                  </div>
                )}
              {downloadedPath ? (
                <button
                  type="button"
                  disabled={installingUpdate}
                  onClick={() => void handleInstallUpdate()}
                  className="w-full rounded-lg bg-emerald-400 py-1.5 text-[11px] font-bold text-slate-950 hover:bg-emerald-300 disabled:opacity-50"
                >
                  {installingUpdate ? "正在启动安装程序..." : "立即安装升级"}
                </button>
              ) : (
                <button
                  type="button"
                  disabled={downloadProgress?.phase === "downloading" || downloadProgress?.phase === "verifying"}
                  onClick={() => void handleDownloadUpdate()}
                  className="w-full inline-flex items-center justify-center gap-1 rounded-lg bg-sky-400 py-1.5 text-[11px] font-bold text-slate-950 hover:bg-sky-300 disabled:opacity-50"
                >
                  <ArrowDownToLine className="w-3.5 h-3.5" />
                  {downloadProgress?.phase === "downloading"
                    ? "下载中..."
                    : updateCheck.release.sizeBytes > 0
                      ? `下载更新 (${Math.round(updateCheck.release.sizeBytes / (1024 * 1024))} MB)`
                      : "下载更新"}
                </button>
              )}
            </div>
          )}

          <div className="flex items-center justify-between px-1 text-[11px] text-slate-400">
            <span className="font-mono">v{state.appVersion || "4.0.0"}</span>
            <button
              type="button"
              disabled={checkingUpdate}
              onClick={() => void handleManualCheckUpdate()}
              className="inline-flex items-center gap-1 text-sky-300 hover:text-sky-200 disabled:opacity-50"
            >
              <RefreshCw className={`w-3 h-3 ${checkingUpdate ? "animate-spin" : ""}`} />
              {checkingUpdate ? "检查中..." : "检查更新"}
            </button>
          </div>

          <button
            type="button"
            onClick={() => void bridge.logout().then(setState)}
            className="w-full inline-flex items-center justify-center gap-1.5 rounded-xl border border-edge bg-panelHover py-2 text-xs text-slate-300 hover:text-white"
          >
            <LogOut className="w-3.5 h-3.5" />
            退出登录
          </button>
        </div>
      </aside>

      {/* Main Content */}
      <main className="flex-1 min-w-0 p-6 overflow-y-auto space-y-5">
        {(state.easytier.needsElevation || (state.settings.isHost && state.host.provisionStage === "needs_admin")) && (
          <div className="rounded-2xl border border-amber-500/40 bg-amber-500/10 px-4 py-3 flex flex-wrap items-center justify-between gap-3">
            <div className="flex items-center gap-2 text-xs text-amber-100">
              <ShieldAlert className="w-4 h-4 text-amber-300 shrink-0" />
              <span>开启虚拟内网与后台自动部署需要系统管理员授权（仅需点一次）。</span>
            </div>
            <button
              type="button"
              onClick={() => void bridge.relaunchAsAdmin().catch((e) => notify(e instanceof Error ? e.message : String(e)))}
              className="rounded-xl bg-amber-400 px-4 py-1.5 text-xs font-bold text-slate-950 hover:bg-amber-300 transition-colors"
            >
              一键授权启用
            </button>
          </div>
        )}

        {tab === "devices" && (
          <DevicesView
            devices={state.devices}
            selfDeviceId={state.settings.deviceId}
            preset={state.settings.preset}
            streamQuality={state.streamQuality}
            onUpdatePreset={async (p) => setState(await bridge.updatePreset(p))}
            onConnect={(d, opts) => bridge.connectDevice(d, opts)}
            onStream={(d, opts) => bridge.streamDevice(d, opts)}
            onRustDesk={(d, opts) => bridge.connectRustDesk(d, opts)}
            onWake={async (d) => {
              await bridge.wakeDevice(d);
            }}
            onUpdateDevice={async (deviceId, patch) => setState(await bridge.updateDevice({ deviceId, patch }))}
            onDeleteDevice={async (deviceId) => setState(await bridge.deleteDevice(deviceId))}
            onRefresh={async () => setState(await bridge.refresh())}
            notify={notify}
          />
        )}

        {tab === "host" && (
          <HostModeView
            state={state}
            onUpdateHostSettings={async (patch) => setState(await bridge.updateHostSettings(patch))}
            onSetAccessPassword={async (payload) => setState(await bridge.setAccessPassword(payload))}
            onRotateTempPassword={async () => setState(await bridge.rotateTempPassword())}
            onSetAntiUdpQos={async (enabled) => setState(await bridge.setAntiUdpQos(enabled))}
            onRetryProvision={async () => setState(await bridge.retryProvision())}
            onConfigureFirewall={async () => setState(await bridge.configureFirewall())}
            onConfigureRustDesk={async () => {
              await bridge.configureRustDesk();
            }}
            onInstallApollo={async () => {
              await bridge.installApollo();
            }}
            onInstallRustDesk={async () => {
              await bridge.installRustDesk();
            }}
            onOpenExternal={(url) => bridge.openExternal(url)}
            notify={notify}
          />
        )}

        {tab === "admin" && (
          <AdminView
            currentUser={state.user}
            apiUrl={state.bootstrap?.api_url || state.settings.apiUrl}
            bootstrap={state.bootstrap}
            easytier={state.easytier}
            onStartEasyTier={async () => setState(await bridge.startEasyTier())}
            onReconnectUdp={async () => setState(await bridge.reconnectEasyTierUdp())}
            onSetAntiUdpQos={async (enabled) => setState(await bridge.setAntiUdpQos(enabled))}
            onDiagnoseNetwork={() => bridge.diagnoseNetwork()}
            onRelaunchAdmin={() => bridge.relaunchAsAdmin()}
            onRefresh={async () => setState(await bridge.refresh())}
            onListUsers={() => bridge.adminListUsers()}
            onCreateUser={(payload) => bridge.adminCreateUser(payload)}
            onCreateUserInvite={(payload) => bridge.adminCreateUserInvite(payload)}
            onCreateInvite={(userId) => bridge.adminCreateInvite(userId)}
            onUpdateUser={(userId, patch) => bridge.adminUpdateUser({ userId, patch })}
            onDeleteUser={(userId) => bridge.adminDeleteUser(userId)}
            notify={notify}
          />
        )}
      </main>

      {toastMsg && (
        <div className="fixed right-5 bottom-5 z-50 max-w-md rounded-xl border border-sky-400/60 bg-panel px-4 py-2.5 text-xs font-medium text-slate-100 shadow-xl">
          {toastMsg}
        </div>
      )}
    </div>
  );
}
