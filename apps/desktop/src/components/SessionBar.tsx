import { useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  ArrowDownToLine,
  ArrowUpFromLine,
  AudioLines,
  ChevronLeft,
  ChevronUp,
  CircleDot,
  ClipboardCheck,
  ClipboardCopy,
  Cpu,
  Crosshair,
  EyeOff,
  File as FileIcon,
  Folder,
  FolderOpen,
  GripVertical,
  Keyboard,
  Layers,
  Loader2,
  Lock,
  Maximize2,
  Minimize2,
  Monitor,
  MonitorOff,
  MousePointer2,
  PanelTop,
  Power,
  Radio,
  RefreshCw,
  SlidersHorizontal,
  Sparkles,
  Terminal,
  Unplug,
  Upload,
  Wifi,
  Zap,
} from "lucide-react";
import { getBridge } from "../bridge";
import {
  QUALITY_PROFILES,
  applyQualityProfile,
  detectQualityProfile,
  pickOptimalFpsForDisplay,
  type QualityProfileId,
} from "../../electron/services/streamOptions";
import type {
  ActiveSessionState,
  ClipboardKind,
  DisplayMode,
  FullscreenHotkeyPreset,
  RemoteFileListing,
  ResolutionMode,
  StreamAppTarget,
  StreamPreset,
  SystemActionType,
  SystemKeyCaptureMode,
  TransferTaskItem,
} from "../../electron/types";

type HubTabId = "quality" | "display" | "input" | "actions" | "files";

const RESOLUTION_PRESETS: Array<{ label: string; value: string }> = [
  { label: "720P", value: "1280x720" },
  { label: "1080P", value: "1920x1080" },
  { label: "2K", value: "2560x1440" },
  { label: "4K", value: "3840x2160" },
];

const FPS_PRESETS: Array<StreamPreset["fps"]> = [30, 60, 120, 144];

const FULLSCREEN_HOTKEY_LABELS: Record<FullscreenHotkeyPreset, string> = {
  ctrl_alt_f: "Ctrl+Alt+F",
  alt_enter: "Alt+Enter",
  ctrl_shift_f11: "Ctrl+Shift+F11",
};

function routeLabel(routeType: string, lowLatencyRelay = false): string {
  const r = routeType.toLowerCase();
  if (r === "lan_direct") return "局域网直连";
  if (r === "ipv6_direct") return "IPv6 直连";
  if (r.startsWith("relay")) return lowLatencyRelay ? "局域网中继" : "私有中继";
  if (r === "p2p") return "极速直连";
  if (r === "local") return "局域网";
  return routeType || "连接中";
}

function shortResBadge(resolution: string): string {
  if (resolution === "3840x2160") return "4K";
  if (resolution === "2560x1440") return "2K";
  if (resolution === "1920x1080") return "1080P";
  if (resolution === "1280x720") return "720P";
  return resolution.split("x")[1] ? `${resolution.split("x")[1]}P` : resolution;
}

function Segmented<T extends string>({
  value,
  options,
  onChange,
}: {
  value: T;
  options: Array<{ value: T; label: string }>;
  onChange: (next: T) => void;
}) {
  return (
    <div className="flex rounded-lg border border-slate-600/80 bg-slate-900 p-0.5">
      {options.map((opt) => (
        <button
          key={opt.value}
          type="button"
          onClick={() => onChange(opt.value)}
          className={`flex-1 rounded-md px-2 py-1 text-[11px] font-semibold transition-colors ${
            value === opt.value
              ? "bg-sky-400 text-slate-950 font-bold"
              : "text-slate-200 hover:bg-slate-800 hover:text-white"
          }`}
        >
          {opt.label}
        </button>
      ))}
    </div>
  );
}

function Toggle({
  checked,
  onChange,
  label,
  hint,
  title,
  disabled,
}: {
  checked: boolean;
  onChange: (next: boolean) => void;
  label: string;
  hint?: string;
  title?: string;
  disabled?: boolean;
}) {
  return (
    <button
      type="button"
      title={title}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className="flex w-full items-center justify-between gap-2 rounded-xl border border-slate-600/80 bg-[#152033] px-3 py-2 text-left transition-colors hover:border-slate-500 disabled:cursor-not-allowed disabled:opacity-50"
    >
      <span className="min-w-0">
        <span className="block text-[12px] font-semibold text-white">{label}</span>
        {hint && <span className="mt-0.5 block text-[10px] leading-snug text-slate-300">{hint}</span>}
      </span>
      <span
        className={`relative shrink-0 rounded-full transition-colors ${checked ? "bg-sky-400" : "bg-slate-600"}`}
        style={{ height: 18, width: 32 }}
      >
        <span
          className={`absolute top-[2px] h-[14px] w-[14px] rounded-full bg-white shadow transition-all ${
            checked ? "left-[16px]" : "left-[2px]"
          }`}
        />
      </span>
    </button>
  );
}

const CONFIRM_TIMEOUT_MS = 4000;

const CLIPBOARD_KIND_LABELS: Record<ClipboardKind, string> = {
  empty: "空",
  text: "文本",
  image: "图片",
  files: "文件",
};

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 KB";
  if (bytes >= 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${Math.max(1, Math.round(bytes / 1024))} KB`;
}

function resolveDroppedPath(bridge: ReturnType<typeof getBridge>, file: File): string {
  try {
    const resolved = bridge.getPathForFile(file);
    if (resolved) return resolved;
  } catch {
    // webUtils unavailable outside Electron
  }
  return (file as { path?: string }).path || "";
}

function collectDroppedPaths(bridge: ReturnType<typeof getBridge>, data: DataTransfer | null): string[] {
  if (!data) return [];
  const paths: string[] = [];
  for (const file of Array.from(data.files)) {
    const resolved = resolveDroppedPath(bridge, file);
    if (resolved) paths.push(resolved);
  }
  return paths;
}

function isFileDrag(data: DataTransfer | null): boolean {
  if (!data) return false;
  if (data.files.length > 0) return true;
  return Array.from(data.types).includes("Files");
}

function TransferRow({ task }: { task: TransferTaskItem }) {
  const percent =
    task.total > 0 ? Math.min(100, Math.round((task.transferred / task.total) * 100)) : task.status === "done" ? 100 : 0;
  const statusClass =
    task.status === "done"
      ? "border-emerald-400/40 bg-emerald-500/15 text-emerald-200"
      : task.status === "error"
        ? "border-rose-400/40 bg-rose-500/15 text-rose-200"
        : "border-sky-400/40 bg-sky-500/15 text-sky-200";
  const statusLabel = task.status === "done" ? "完成" : task.status === "error" ? "失败" : `${percent}%`;

  return (
    <div className="rounded-lg border border-slate-700 bg-slate-900/90 px-2.5 py-1.5">
      <div className="flex items-center gap-1.5">
        {task.direction === "upload" ? (
          <ArrowUpFromLine className="h-3 w-3 shrink-0 text-sky-300" />
        ) : (
          <ArrowDownToLine className="h-3 w-3 shrink-0 text-emerald-300" />
        )}
        <span className="min-w-0 flex-1 truncate text-[11px] font-semibold text-slate-100" title={task.filename}>
          {task.filename}
        </span>
        <span className={`shrink-0 rounded-full border px-1.5 py-0.5 text-[9px] font-bold ${statusClass}`}>
          {task.status === "running" && <Loader2 className="mr-0.5 inline h-2 w-2 animate-spin" />}
          {statusLabel}
        </span>
      </div>
      <div className="mt-1 h-1 overflow-hidden rounded-full bg-slate-800">
        <div
          className={`h-full rounded-full transition-all ${
            task.status === "error" ? "bg-rose-400" : task.status === "done" ? "bg-emerald-400" : "bg-sky-400"
          }`}
          style={{ width: `${task.status === "error" ? 100 : percent}%` }}
        />
      </div>
      <div className="mt-0.5 flex items-center justify-between text-[10px] text-slate-400">
        <span>
          {formatBytes(task.transferred)} / {task.total > 0 ? formatBytes(task.total) : "未知大小"}
        </span>
        {task.message && <span className="max-w-[60%] truncate text-rose-300">{task.message}</span>}
      </div>
    </div>
  );
}

function FileBrowser({
  bridge,
  notifyError,
}: {
  bridge: ReturnType<typeof getBridge>;
  notifyError: (message: string) => void;
}) {
  const [listing, setListing] = useState<RemoteFileListing | null>(null);
  const [loading, setLoading] = useState(false);
  const [uploading, setUploading] = useState(false);

  async function load(dirPath?: string) {
    setLoading(true);
    try {
      setListing(await bridge.listSessionFiles(dirPath));
    } catch (err) {
      notifyError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoading(false);
    }
  }

  useEffect(() => {
    void load();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  async function handleUpload() {
    if (uploading) return;
    setUploading(true);
    try {
      await bridge.pickAndUploadSessionFiles(listing?.currentPath);
      await load(listing?.currentPath);
    } catch (err) {
      notifyError(err instanceof Error ? err.message : String(err));
    } finally {
      setUploading(false);
    }
  }

  return (
    <div className="space-y-2">
      <div className="flex flex-wrap items-center gap-1.5">
        {listing?.roots.map((root) => (
          <button
            key={root.path}
            type="button"
            onClick={() => void load(root.path)}
            className={`rounded-md border px-2 py-0.5 text-[10px] font-semibold transition-colors ${
              listing.currentPath === root.path
                ? "border-sky-400 bg-sky-400 text-slate-950 font-bold"
                : "border-slate-600 bg-slate-800 text-slate-200 hover:text-white"
            }`}
          >
            {root.label}
          </button>
        ))}
        <button
          type="button"
          disabled={uploading}
          onClick={() => void handleUpload()}
          className="ml-auto inline-flex items-center gap-1 rounded-md border border-sky-400/70 bg-sky-500/20 px-2.5 py-0.5 text-[10px] font-bold text-sky-100 hover:bg-sky-500/30 disabled:opacity-40"
        >
          {uploading ? <Loader2 className="h-3 w-3 animate-spin" /> : <Upload className="h-3 w-3" />}
          上传文件
        </button>
      </div>

      <div className="flex items-center gap-1.5 text-[10px] text-slate-300">
        <button
          type="button"
          disabled={loading || !listing?.parentPath}
          onClick={() => listing?.parentPath && void load(listing.parentPath)}
          className="inline-flex items-center gap-0.5 rounded-md border border-slate-600 bg-slate-800 px-2 py-0.5 text-slate-200 hover:text-white disabled:opacity-35"
        >
          <ChevronLeft className="h-3 w-3" /> 上级
        </button>
        <span className="min-w-0 flex-1 truncate font-mono text-slate-300" title={listing?.currentPath}>
          {listing?.currentPath || "加载中…"}
        </span>
        <button
          type="button"
          disabled={loading}
          onClick={() => void load(listing?.currentPath)}
          className="rounded-md border border-slate-600 bg-slate-800 p-1 text-slate-200 hover:text-white disabled:opacity-40"
          title="刷新目录"
        >
          <RefreshCw className={`h-3 w-3 ${loading ? "animate-spin" : ""}`} />
        </button>
      </div>

      <div className="max-h-44 space-y-0.5 overflow-y-auto rounded-xl border border-slate-700 bg-slate-900/90 p-1.5">
        {!listing || listing.entries.length === 0 ? (
          <div className="px-2 py-5 text-center text-[11px] text-slate-400">
            {loading ? "正在读取远端目录…" : "此目录为空"}
          </div>
        ) : (
          listing.entries.map((entry) => (
            <div
              key={entry.path}
              className="flex items-center gap-2 rounded-lg px-2 py-1.5 hover:bg-slate-800/80"
            >
              {entry.isDirectory ? (
                <Folder className="h-3.5 w-3.5 shrink-0 text-amber-300" />
              ) : (
                <FileIcon className="h-3.5 w-3.5 shrink-0 text-slate-400" />
              )}
              {entry.isDirectory ? (
                <button
                  type="button"
                  onClick={() => void load(entry.path)}
                  className="min-w-0 flex-1 truncate text-left text-[11px] font-medium text-slate-100 hover:text-sky-300"
                  title={entry.path}
                >
                  {entry.name}
                </button>
              ) : (
                <span className="min-w-0 flex-1 truncate text-[11px] text-slate-200" title={entry.path}>
                  {entry.name}
                </span>
              )}
              {!entry.isDirectory && (
                <>
                  <span className="shrink-0 font-mono text-[10px] text-slate-400">{formatBytes(entry.size)}</span>
                  <button
                    type="button"
                    onClick={() =>
                      void bridge
                        .downloadSessionFile(entry.path, entry.name)
                        .catch((err) => notifyError(err instanceof Error ? err.message : String(err)))
                    }
                    className="shrink-0 rounded-md border border-emerald-400/50 bg-emerald-500/15 px-2 py-0.5 text-[10px] font-semibold text-emerald-200 hover:bg-emerald-500/25"
                  >
                    下载
                  </button>
                </>
              )}
            </div>
          ))
        )}
      </div>
    </div>
  );
}

export function SessionBar() {
  const bridge = useMemo(() => getBridge(), []);
  const [state, setState] = useState<ActiveSessionState | null>(null);
  const [expanded, setExpanded] = useState(false);
  const [activeTab, setActiveTab] = useState<HubTabId>("quality");
  const [pulse, setPulse] = useState(false);
  const [draftBitrate, setDraftBitrate] = useState<number | null>(null);
  const [busy, setBusy] = useState(false);
  const [pendingConfirm, setPendingConfirm] = useState<SystemActionType | null>(null);
  const [actionBanner, setActionBanner] = useState<{ ok: boolean; text: string } | null>(null);
  const [dragActive, setDragActive] = useState(false);
  const [clipboardBusy, setClipboardBusy] = useState(false);
  const [upgradingRoute, setUpgradingRoute] = useState(false);
  const [barDragging, setBarDragging] = useState(false);
  const [bubbleDragging, setBubbleDragging] = useState(false);
  const dragDepthRef = useRef(0);
  const confirmTimerRef = useRef<number | null>(null);
  const bannerTimerRef = useRef<number | null>(null);

  useEffect(() => {
    void bridge.getSessionState().then(setState);
    return bridge.onSessionChanged(setState);
  }, [bridge]);

  useEffect(() => {
    if (state && typeof state.bubbleExpanded === "boolean") {
      setExpanded(state.bubbleExpanded);
    }
  }, [state?.bubbleExpanded]);

  useEffect(() => {
    if (!expanded) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        setExpanded(false);
        void bridge.setSessionBarExpanded(false);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [bridge, expanded]);

  useEffect(() => {
    if (!state?.reconnecting) return;
    const timer = setInterval(() => setPulse((v) => !v), 600);
    return () => clearInterval(timer);
  }, [state?.reconnecting]);

  useEffect(() => {
    setDraftBitrate(null);
  }, [state?.preset.bitrateMbps]);

  useEffect(() => {
    return () => {
      if (confirmTimerRef.current !== null) window.clearTimeout(confirmTimerRef.current);
      if (bannerTimerRef.current !== null) window.clearTimeout(bannerTimerRef.current);
    };
  }, []);

  function patchOptions(patch: Partial<StreamPreset>) {
    void bridge
      .updateSessionOptions(patch)
      .then((next) => {
        if (next) setState(next);
      })
      .catch((err) => showBanner(false, err instanceof Error ? err.message : String(err)));
  }

  function applySession(next: ActiveSessionState | null) {
    if (next) setState(next);
  }

  function reportSessionError(err: unknown) {
    showBanner(false, err instanceof Error ? err.message : String(err));
  }

  function openHubTo(tab?: HubTabId) {
    if (tab) setActiveTab(tab);
    setExpanded(true);
    void bridge.setSessionBarExpanded(true);
  }

  function toggleExpanded() {
    const next = !expanded;
    setExpanded(next);
    void bridge.setSessionBarExpanded(next);
  }

  function showBanner(ok: boolean, text: string) {
    setActionBanner({ ok, text });
    if (bannerTimerRef.current !== null) window.clearTimeout(bannerTimerRef.current);
    bannerTimerRef.current = window.setTimeout(() => setActionBanner(null), 4000);
  }

  async function handleHostMute(next: boolean) {
    if (busy) return;
    setBusy(true);
    try {
      applySession(await bridge.setSessionHostMute(next));
    } catch (err) {
      showBanner(false, err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }

  async function handlePrivacy(next: boolean) {
    if (busy) return;
    setBusy(true);
    try {
      applySession(await bridge.setSessionPrivacy(next));
    } catch (err) {
      showBanner(false, err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }

  async function handleAutoLock(next: boolean) {
    try {
      applySession(await bridge.setSessionAutoLock(next));
    } catch (err) {
      showBanner(false, err instanceof Error ? err.message : String(err));
    }
  }

  async function handleUpgradeRoute() {
    if (upgradingRoute) return;
    setUpgradingRoute(true);
    try {
      const next = await bridge.upgradeSessionRoute();
      applySession(next);
      showBanner(true, "已切换至 P2P 满帧高清链路");
    } catch (err) {
      showBanner(false, err instanceof Error ? err.message : String(err));
    } finally {
      setUpgradingRoute(false);
    }
  }

  async function handleRefreshDisplays() {
    if (busy) return;
    setBusy(true);
    try {
      applySession(await bridge.refreshSessionDisplays());
    } catch (err) {
      showBanner(false, err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }

  async function handleSelectDisplay(displayId: string) {
    if (busy || displayId === state?.selectedDisplayId) return;
    setBusy(true);
    try {
      applySession(await bridge.selectSessionDisplay(displayId));
    } catch (err) {
      showBanner(false, err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }

  async function handleSystemAction(action: SystemActionType) {
    if (busy) return;
    const guarded = action === "reboot" || action === "shutdown";
    if (guarded && pendingConfirm !== action) {
      setPendingConfirm(action);
      if (confirmTimerRef.current !== null) window.clearTimeout(confirmTimerRef.current);
      confirmTimerRef.current = window.setTimeout(() => setPendingConfirm(null), CONFIRM_TIMEOUT_MS);
      return;
    }
    if (confirmTimerRef.current !== null) {
      window.clearTimeout(confirmTimerRef.current);
      confirmTimerRef.current = null;
    }
    setPendingConfirm(null);
    setBusy(true);
    try {
      const res = await bridge.runSessionSystemAction(action);
      showBanner(res.ok, res.message);
    } catch (err) {
      showBanner(false, err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }

  function startSurfaceDrag(e: React.PointerEvent<HTMLElement>) {
    if (e.button !== 0) return;
    if ((e.target as HTMLElement | null)?.closest("button, input, select, a, [data-no-drag='true']")) return;
    e.preventDefault();

    const targetEl = e.currentTarget;
    try {
      targetEl.setPointerCapture(e.pointerId);
    } catch {
      // ignore in synthetic tests
    }

    const startScreenX = e.screenX;
    const startScreenY = e.screenY;
    let started = false;
    let ended = false;
    let rafId: number | null = null;

    const flushMove = () => {
      rafId = null;
      if (ended || !started) return;
      void bridge.moveSessionFloatingDrag();
    };

    const onMove = (ev: PointerEvent) => {
      if (ended) return;
      if (!started) {
        if (Math.hypot(ev.screenX - startScreenX, ev.screenY - startScreenY) < 2) return;
        started = true;
        setBarDragging(true);
        void bridge.startSessionFloatingDrag();
      }
      if (rafId === null) {
        rafId = window.requestAnimationFrame(flushMove);
      }
    };

    const finish = () => {
      if (ended) return;
      ended = true;
      if (rafId !== null) {
        window.cancelAnimationFrame(rafId);
        rafId = null;
      }
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", finish);
      window.removeEventListener("pointercancel", finish);
      window.removeEventListener("blur", finish);
      targetEl.removeEventListener("lostpointercapture", finish);
      try {
        if (targetEl.hasPointerCapture?.(e.pointerId)) {
          targetEl.releasePointerCapture(e.pointerId);
        }
      } catch {
        // ignore
      }
      if (started) {
        setBarDragging(false);
        void bridge.endSessionFloatingDrag();
      }
    };

    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", finish);
    window.addEventListener("pointercancel", finish);
    window.addEventListener("blur", finish);
    targetEl.addEventListener("lostpointercapture", finish);
  }

  function startBubblePointer(e: React.PointerEvent<HTMLButtonElement>) {
    if (e.button !== 0) return;
    e.preventDefault();
    const targetEl = e.currentTarget;
    try {
      targetEl.setPointerCapture(e.pointerId);
    } catch {
      // ignore in synthetic tests
    }

    const startScreenX = e.screenX;
    const startScreenY = e.screenY;
    let moved = false;
    let ended = false;
    let rafId: number | null = null;

    const flushMove = () => {
      rafId = null;
      if (ended || !moved) return;
      void bridge.moveSessionFloatingDrag();
    };

    const onMove = (ev: PointerEvent) => {
      if (ended) return;
      const dx = ev.screenX - startScreenX;
      const dy = ev.screenY - startScreenY;
      if (!moved && Math.hypot(dx, dy) >= 4) {
        moved = true;
        setBubbleDragging(true);
        void bridge.startSessionFloatingDrag();
      }
      if (!moved) return;
      if (rafId === null) {
        rafId = window.requestAnimationFrame(flushMove);
      }
    };

    const finish = () => {
      if (ended) return;
      ended = true;
      if (rafId !== null) {
        window.cancelAnimationFrame(rafId);
        rafId = null;
      }
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", finish);
      window.removeEventListener("pointercancel", finish);
      window.removeEventListener("blur", finish);
      targetEl.removeEventListener("lostpointercapture", finish);
      try {
        if (targetEl.hasPointerCapture?.(e.pointerId)) {
          targetEl.releasePointerCapture(e.pointerId);
        }
      } catch {
        // ignore
      }
      if (moved) {
        setBubbleDragging(false);
        void bridge.endSessionFloatingDrag();
      } else {
        toggleExpanded();
      }
    };

    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", finish);
    window.addEventListener("pointercancel", finish);
    window.addEventListener("blur", finish);
    targetEl.addEventListener("lostpointercapture", finish);
  }

  // --- OS Drag-and-Drop File Upload ---

  function handleDragEnter(e: React.DragEvent) {
    if (!isFileDrag(e.dataTransfer)) return;
    e.preventDefault();
    dragDepthRef.current += 1;
    setDragActive(true);
  }

  function handleDragOver(e: React.DragEvent) {
    if (!isFileDrag(e.dataTransfer)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = "copy";
  }

  function handleDragLeave(e: React.DragEvent) {
    if (!isFileDrag(e.dataTransfer)) return;
    dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
    if (dragDepthRef.current === 0) setDragActive(false);
  }

  async function handleDrop(e: React.DragEvent) {
    e.preventDefault();
    dragDepthRef.current = 0;
    setDragActive(false);
    const paths = collectDroppedPaths(bridge, e.dataTransfer);
    if (paths.length === 0) {
      showBanner(false, "未能解析拖入文件的本地路径");
      return;
    }
    try {
      const tasks = await bridge.uploadSessionFiles(paths);
      const failed = tasks.filter((task) => task.status === "error");
      if (failed.length > 0) {
        showBanner(false, `${failed.length} 个文件上传失败：${failed[0].message || failed[0].filename}`);
      } else {
        showBanner(true, `已上传 ${tasks.length} 个文件到主机 SilkWarpRecv`);
      }
    } catch (err) {
      showBanner(false, err instanceof Error ? err.message : String(err));
    }
  }

  async function handleClipboardToggle(next: boolean) {
    if (clipboardBusy) return;
    setClipboardBusy(true);
    try {
      applySession(await bridge.setSessionClipboardSync(next));
    } catch (err) {
      showBanner(false, err instanceof Error ? err.message : String(err));
    } finally {
      setClipboardBusy(false);
    }
  }

  async function handleClipboardSyncNow() {
    if (clipboardBusy) return;
    setClipboardBusy(true);
    try {
      applySession(await bridge.syncSessionClipboardNow());
    } catch (err) {
      showBanner(false, err instanceof Error ? err.message : String(err));
    } finally {
      setClipboardBusy(false);
    }
  }

  function clipboardStatusBadge(s: ActiveSessionState): { text: string; className: string } {
    if (!s.clipboardSyncEnabled) {
      return { text: "已暂停", className: "border-slate-600 bg-slate-800 text-slate-300" };
    }
    if (s.clipboardError) {
      return {
        text: s.clipboardError.slice(0, 22),
        className: "border-rose-400/40 bg-rose-500/15 text-rose-200",
      };
    }
    if (s.clipboardLastSyncAt) {
      return {
        text: `已同步 ${CLIPBOARD_KIND_LABELS[s.clipboardLastKind] ?? s.clipboardLastKind}`,
        className: "border-emerald-400/40 bg-emerald-500/15 text-emerald-200",
      };
    }
    return { text: "实时待命", className: "border-sky-400/40 bg-sky-500/15 text-sky-200" };
  }

  const dragProps = {
    onDragEnter: handleDragEnter,
    onDragOver: handleDragOver,
    onDragLeave: handleDragLeave,
    onDrop: (e: React.DragEvent) => void handleDrop(e),
  };

  if (!state) {
    return (
      <div className="session-hud flex h-full w-full items-center justify-center bg-transparent">
        <div className="rounded-full border border-slate-500/85 bg-[#0f172a] px-4 py-1.5 text-[12px] font-semibold text-white shadow-[0_6px_20px_rgba(0,0,0,0.85)]">
          正在连接远程桌面…
        </div>
      </div>
    );
  }

  const preset = state.preset;
  const floatingMode = state.floatingMode ?? "bar";
  const lowLatencyRelay =
    state.routeType.toLowerCase().startsWith("relay") &&
    state.latencyMs != null &&
    state.latencyMs < 15 &&
    (state.lossPercent ?? 0) < 0.5;
  const route = routeLabel(state.routeType, lowLatencyRelay);
  const latency = state.latencyMs != null ? `${Math.round(state.latencyMs)}ms` : "--";
  const protoUpper = (state.tunnelProto || "").toLowerCase();
  const protoTag = protoUpper && protoUpper !== "-" ? (protoUpper.includes("udp") ? "UDP" : "TCP") : "";
  const lossTag =
    state.lossPercent != null && state.lossPercent >= 1 ? ` · 丢包 ${state.lossPercent.toFixed(0)}%` : "";
  const isFullscreen =
    typeof state.isFullscreen === "boolean" ? state.isFullscreen : preset.displayMode !== "windowed";
  const hotkeyLabel = FULLSCREEN_HOTKEY_LABELS[preset.fullscreenHotkey ?? "ctrl_alt_f"];
  const cappedByRelay =
    state.effectivePreset.bitrateMbps < preset.bitrateMbps || state.effectivePreset.fps < preset.fps;
  const netWarn = state.networkStatus && state.networkStatus.level !== "good" ? state.networkStatus : null;
  const activeProfileId = detectQualityProfile(preset);
  const recommendedFps = state.clientDisplayRefreshHz
    ? pickOptimalFpsForDisplay(state.clientDisplayRefreshHz, 120)
    : null;

  function applySessionQualityProfile(profileId: QualityProfileId) {
    const next = applyQualityProfile(preset, profileId, state?.clientDisplayRefreshHz);
    patchOptions({
      resolutionMode: next.resolutionMode,
      resolution: next.resolution,
      fps: next.fps,
      bitrateMbps: next.bitrateMbps,
      codec: next.codec,
      yuv444: next.yuv444,
      lowLatency: next.lowLatency,
      adaptiveRelayCap: next.adaptiveRelayCap,
    });
  }

  const statusDot = state.reconnecting ? (
    <span className={`h-2.5 w-2.5 shrink-0 rounded-full ${pulse ? "bg-amber-300" : "bg-amber-500/60"} transition-colors`} />
  ) : netWarn ? (
    <span className="h-2.5 w-2.5 shrink-0 rounded-full bg-amber-400 shadow-[0_0_8px_rgba(251,191,36,0.9)]" />
  ) : (
    <span className="h-2.5 w-2.5 shrink-0 rounded-full bg-emerald-400 shadow-[0_0_8px_rgba(52,211,153,0.95)]" />
  );

  // --- 1. Floating Bubble Orb Mode (100% opaque, 2D draggable & edge-snapping) ---
  if (!expanded && floatingMode === "bubble") {
    return (
      <div className="session-hud flex h-screen w-screen items-center justify-center bg-transparent select-none" {...dragProps}>
        <button
          type="button"
          aria-label="展开远程控制气泡"
          title={`${state.device.name} · ${route} ${latency}${netWarn ? ` · ${netWarn.label}` : ""} · 单击展开 / 按住任意拖动贴边 / ${hotkeyLabel} 全屏 / Ctrl+Alt+B 呼出`}
          onPointerDown={startBubblePointer}
          className={`relative flex h-[56px] w-[56px] touch-none flex-col items-center justify-center rounded-full border-2 transition-transform duration-150 ${
            dragActive
              ? "scale-105 border-sky-300 bg-[#0f2544] ring-2 ring-sky-400/70"
              : bubbleDragging
                ? "scale-105 cursor-grabbing border-sky-300 bg-[#0f1f3d] ring-2 ring-sky-400/60 shadow-[0_8px_24px_rgba(0,0,0,0.9)]"
                : state.reconnecting || netWarn
                  ? "cursor-grab border-amber-400 bg-[#171c2e] shadow-[0_6px_18px_rgba(0,0,0,0.88),inset_0_1px_0_rgba(255,255,255,0.22)] hover:border-amber-300"
                  : "cursor-grab border-sky-400 bg-[#0f172a] shadow-[0_6px_18px_rgba(0,0,0,0.88),inset_0_1px_0_rgba(255,255,255,0.22)] hover:border-sky-300 hover:bg-[#13203b]"
          }`}
        >
          <span
            className={`absolute top-0.5 right-0.5 h-2.5 w-2.5 rounded-full ring-2 ring-[#0f172a] ${
              state.reconnecting
                ? pulse
                  ? "bg-amber-300"
                  : "bg-amber-500/60"
                : netWarn
                  ? "bg-amber-400"
                  : "bg-emerald-400"
            }`}
          />
          {dragActive ? (
            <Upload className="h-5 w-5 text-sky-200" />
          ) : (
            <>
              <svg viewBox="0 0 32 18" className="h-3.5 w-6" aria-hidden="true">
                <path d="M2 3C9 3 14 10 30 10V13.5C14 13.5 9 6.5 2 6.5Z" fill="#38bdf8" />
                <path d="M2 8.5C9 12 14 17 30 13.5V16.5C14 20 9 15 2 11.5Z" fill="#60a5fa" />
              </svg>
              <span className="mt-0.5 font-mono text-[11px] font-bold leading-none tabular-nums text-white">
                {state.reconnecting ? "重连" : latency}
              </span>
            </>
          )}
        </button>
      </div>
    );
  }

  // --- 2. Collapsed Top Floating Bar (High-contrast solid dark capsule, 2D draggable) ---
  if (!expanded) {
    return (
      <div className="session-hud flex h-screen w-screen items-center bg-transparent px-1.5 py-1 select-none" {...dragProps}>
        <div
          onPointerDown={startSurfaceDrag}
          title="按住悬浮条空白处或左侧手柄即可自由拖动位置"
          className={`relative flex h-[44px] w-full touch-none items-center gap-1.5 rounded-full border px-3 transition-colors ${
            dragActive
              ? "border-sky-300 bg-[#0e2240] ring-2 ring-sky-400/70 shadow-[0_6px_22px_rgba(0,0,0,0.88)]"
              : barDragging
                ? "cursor-grabbing border-sky-400 bg-[#111c33] ring-2 ring-sky-400/50 shadow-[0_8px_24px_rgba(0,0,0,0.92)]"
                : "cursor-grab border-slate-400/80 bg-[#0f172a] shadow-[0_6px_20px_rgba(0,0,0,0.88),0_0_0_1px_rgba(2,6,23,0.9),inset_0_1px_0_rgba(255,255,255,0.22)] hover:border-slate-300/90"
          }`}
        >
          {dragActive && (
            <div className="pointer-events-none absolute inset-0 z-10 flex items-center justify-center gap-1.5 rounded-full bg-[#0c1b33] text-[12px] font-bold text-sky-100">
              <Upload className="h-4 w-4 text-sky-300" /> 拖放文件即发送到对方电脑
            </div>
          )}

          <div
            data-drag-handle="true"
            aria-label="拖动悬浮条"
            title="按住此处自由拖动悬浮条"
            className="flex shrink-0 items-center text-slate-300"
          >
            <GripVertical className="h-4 w-4" />
          </div>

          {statusDot}

          <div className="flex min-w-0 flex-1 items-center gap-1.5 overflow-hidden">
            <span className="truncate text-[13px] font-bold tracking-tight text-white">
              {state.device.name}
            </span>
            <span
              className={`shrink-0 rounded-full border px-2 py-0.5 text-[11px] font-semibold tabular-nums ${
                state.reconnecting || netWarn
                  ? "border-amber-400/70 bg-amber-500/20 text-amber-100"
                  : "border-slate-600 bg-slate-800 text-slate-100"
              }`}
            >
              {state.reconnecting ? "重连中" : `${route} ${latency}${lossTag}`}
            </span>
          </div>

          {state.canUpgradeRoute ? (
            <button
              type="button"
              disabled={upgradingRoute}
              onClick={() => void handleUpgradeRoute()}
              title={state.linkHint || "P2P 直连已打通，点击一键升档至满帧高码率"}
              className="inline-flex shrink-0 items-center gap-1 rounded-full border border-emerald-400/80 bg-emerald-500/25 px-2.5 py-1 text-[11px] font-bold text-emerald-100 hover:bg-emerald-500/35 disabled:opacity-50"
            >
              {upgradingRoute ? <Loader2 className="h-3 w-3 animate-spin" /> : <Zap className="h-3 w-3 text-emerald-300" />}
              <span>升满帧</span>
            </button>
          ) : netWarn ? (
            <button
              type="button"
              onClick={() => openHubTo("quality")}
              title={`${netWarn.label}：${netWarn.detail || "点击快速切换流畅档位"}`}
              className="inline-flex shrink-0 items-center gap-1 rounded-full border border-amber-400/75 bg-amber-500/25 px-2 py-1 text-[11px] font-bold text-amber-100 hover:bg-amber-500/35"
            >
              <span>{netWarn.label}</span>
            </button>
          ) : (
            <button
              type="button"
              onClick={() => openHubTo("quality")}
              title={`当前画质：${state.effectivePreset.resolution} · ${state.effectivePreset.fps}FPS · ${state.effectivePreset.bitrateMbps}Mbps（点击快速切档）`}
              className={`shrink-0 rounded-full border px-2 py-1 font-mono text-[11px] font-bold tabular-nums transition-colors ${
                cappedByRelay
                  ? "border-amber-400/60 bg-amber-500/20 text-amber-100"
                  : "border-slate-600 bg-slate-800 text-sky-200 hover:border-sky-400 hover:text-white"
              }`}
            >
              {shortResBadge(state.effectivePreset.resolution)}·{state.effectivePreset.fps}
            </button>
          )}

          <button
            type="button"
            aria-label={isFullscreen ? "退出全屏" : "进入全屏"}
            title={isFullscreen ? `退出全屏 (${hotkeyLabel})` : `切换全屏 (${hotkeyLabel})`}
            onClick={() => void bridge.toggleSessionFullscreen().then(applySession).catch(reportSessionError)}
            className={`inline-flex shrink-0 items-center gap-1 rounded-full border px-2.5 py-1 text-[11px] font-bold transition-colors ${
              isFullscreen
                ? "border-sky-400 bg-sky-500/30 text-white hover:bg-sky-500/40"
                : "border-sky-400/70 bg-sky-500/20 text-sky-100 hover:bg-sky-500/35 hover:text-white"
            }`}
          >
            {isFullscreen ? <Minimize2 className="h-3.5 w-3.5 text-sky-200" /> : <Maximize2 className="h-3.5 w-3.5 text-sky-200" />}
            <span>{isFullscreen ? "窗口" : "全屏"}</span>
          </button>

          <button
            type="button"
            aria-label="展开控制面板"
            title="展开 UU 风格工具舱：画质 / 显示 / 键鼠 / 快捷键 / 文件 (Ctrl+Alt+B)"
            onClick={() => openHubTo()}
            className="inline-flex shrink-0 items-center gap-1 rounded-full border border-slate-500 bg-slate-800 px-2.5 py-1 text-[11px] font-bold text-white hover:border-sky-400 hover:bg-slate-700 transition-colors"
          >
            <SlidersHorizontal className="h-3 w-3 text-sky-300" />
            <span>工具箱</span>
          </button>

          <span className="h-4 w-px shrink-0 bg-slate-600/80" aria-hidden="true" />

          <button
            type="button"
            aria-label="收起为悬浮球气泡"
            title="收起为贴边悬浮球"
            onClick={() => void bridge.setSessionFloatingMode("bubble").then(applySession).catch(reportSessionError)}
            className="flex h-7 w-7 shrink-0 items-center justify-center rounded-full text-slate-200 hover:bg-slate-700 hover:text-sky-200"
          >
            <CircleDot className="h-4 w-4" />
          </button>

          <button
            type="button"
            aria-label="零覆盖隐藏悬浮条"
            title="隐藏悬浮条（按 Ctrl+Alt+B 随时呼出）"
            onClick={() => void bridge.setSessionFloatingMode("hidden").then(applySession).catch(reportSessionError)}
            className="flex h-7 w-7 shrink-0 items-center justify-center rounded-full text-slate-200 hover:bg-slate-700 hover:text-emerald-200"
          >
            <EyeOff className="h-4 w-4" />
          </button>

          <button
            type="button"
            aria-label="断开连接"
            title="断开远程连接"
            onClick={() => void bridge.disconnectSession()}
            className="flex h-7 w-7 shrink-0 items-center justify-center rounded-full text-rose-300 hover:bg-rose-500/30 hover:text-white"
          >
            <Unplug className="h-4 w-4" />
          </button>
        </div>
      </div>
    );
  }

  // --- 3. Expanded UU-Remote 5-Tab Control Hub (Compact, Zero Scrolling Wall!) ---
  const tabs: Array<{ id: HubTabId; label: string; icon: typeof Sparkles }> = [
    { id: "quality", label: "画质", icon: Sparkles },
    { id: "display", label: "显示", icon: Monitor },
    { id: "input", label: "键鼠", icon: MousePointer2 },
    { id: "actions", label: "快捷键", icon: Keyboard },
    { id: "files", label: "文件", icon: FolderOpen },
  ];

  return (
    <div className="session-hud flex h-screen w-full justify-center bg-transparent p-1.5 select-none" {...dragProps}>
      <div
        className={`relative flex h-full w-full max-w-[644px] flex-col overflow-hidden rounded-2xl border transition-colors ${
          dragActive
            ? "border-sky-300 bg-[#0f1c33] ring-2 ring-sky-400/60 shadow-[0_14px_40px_rgba(0,0,0,0.9)]"
            : barDragging
              ? "border-sky-400 bg-[#0f172a] ring-2 ring-sky-400/50 shadow-[0_16px_44px_rgba(0,0,0,0.92)]"
              : "border-slate-400/80 bg-[#0f172a] shadow-[0_14px_40px_rgba(0,0,0,0.9),0_0_0_1px_rgba(2,6,23,0.95)]"
        }`}
      >
        {dragActive && (
          <div className="pointer-events-none absolute inset-0 z-20 flex flex-col items-center justify-center gap-2 rounded-2xl border-2 border-dashed border-sky-400 bg-[#0c1a30]/96 text-center">
            <Upload className="h-8 w-8 text-sky-300" />
            <div className="text-sm font-bold text-white">拖放文件即发送到对方电脑</div>
            <div className="text-[11px] text-slate-200">松开鼠标后立即高速直连上传</div>
          </div>
        )}

        {/* Draggable Top Header */}
        <div
          onPointerDown={floatingMode === "bar" ? startSurfaceDrag : undefined}
          title={floatingMode === "bar" ? "按住标题栏空白处即可自由拖动窗口" : undefined}
          className={`flex touch-none items-center gap-2 border-b border-slate-700/90 bg-[#131e33] px-3 py-2 ${
            floatingMode === "bar" ? (barDragging ? "cursor-grabbing" : "cursor-grab") : ""
          }`}
        >
          {floatingMode === "bar" && (
            <div data-drag-handle="true" className="flex shrink-0 items-center text-slate-300">
              <GripVertical className="h-4 w-4" />
            </div>
          )}
          {statusDot}
          <span className="truncate text-[13px] font-bold text-white">{state.device.name}</span>
          <span className="shrink-0 rounded-full border border-slate-600 bg-slate-800 px-2 py-0.5 text-[11px] font-semibold tabular-nums text-slate-100">
            {route}
            {protoTag ? ` · ${protoTag}` : ""} {latency}
            {lossTag}
          </span>
          {state.reconnecting && (
            <span className="flex shrink-0 items-center gap-1 rounded-full border border-amber-400/60 bg-amber-500/20 px-2 py-0.5 text-[10px] font-semibold text-amber-100">
              <RefreshCw className="h-3 w-3 animate-spin" /> 重连中
            </span>
          )}

          <div className="ml-auto flex shrink-0 items-center gap-1.5">
            <div className="inline-flex items-center rounded-lg border border-slate-600 bg-slate-900 p-0.5 text-[11px] font-semibold">
              <button
                type="button"
                onClick={() => void bridge.setSessionFloatingMode("bar").then(applySession).catch(reportSessionError)}
                title="顶部悬浮条"
                className={`inline-flex items-center gap-1 rounded-md px-2 py-0.5 transition-colors ${
                  floatingMode === "bar" ? "bg-sky-400 text-slate-950 font-bold" : "text-slate-200 hover:text-white"
                }`}
              >
                <PanelTop className="h-3 w-3" /> 条
              </button>
              <button
                type="button"
                onClick={() => void bridge.setSessionFloatingMode("bubble").then(applySession).catch(reportSessionError)}
                title="贴边悬浮球"
                className={`inline-flex items-center gap-1 rounded-md px-2 py-0.5 transition-colors ${
                  floatingMode === "bubble" ? "bg-sky-400 text-slate-950 font-bold" : "text-slate-200 hover:text-white"
                }`}
              >
                <CircleDot className="h-3 w-3" /> 球
              </button>
              <button
                type="button"
                onClick={() => {
                  void bridge
                    .setSessionFloatingMode("hidden")
                    .then((next) => {
                      applySession(next);
                      setExpanded(false);
                      return bridge.setSessionBarExpanded(false);
                    })
                    .catch(reportSessionError);
                }}
                title="零覆盖隐藏（按 Ctrl+Alt+B 随时呼出）"
                className={`inline-flex items-center gap-1 rounded-md px-2 py-0.5 transition-colors ${
                  floatingMode === "hidden" ? "bg-emerald-400 text-slate-950 font-bold" : "text-slate-200 hover:text-emerald-200"
                }`}
              >
                <EyeOff className="h-3 w-3" /> 隐藏
              </button>
            </div>
            <button
              type="button"
              onClick={() => void bridge.focusSessionRemote()}
              className="rounded-lg border border-slate-600 bg-slate-800 px-2 py-1 text-[11px] font-semibold text-slate-100 hover:bg-slate-700 hover:text-white"
            >
              回远程
            </button>
            <button
              type="button"
              aria-label="断开连接"
              title="断开当前远程连接"
              onClick={() => void bridge.disconnectSession()}
              className="rounded-lg border border-rose-400/50 bg-rose-500/20 p-1 text-rose-200 hover:bg-rose-500/35 hover:text-white"
            >
              <Unplug className="h-3.5 w-3.5" />
            </button>
            <button
              type="button"
              aria-label="收起设置"
              title="收起面板 (Esc)"
              onClick={toggleExpanded}
              className="rounded-lg border border-slate-600 bg-slate-800 p-1 text-slate-200 hover:bg-slate-700 hover:text-white"
            >
              <ChevronUp className="h-4 w-4" />
            </button>
          </div>
        </div>

        {/* 5-Tab UU-Remote Navigation Strip */}
        <div className="flex items-center gap-1.5 border-b border-slate-700/80 bg-[#0d1526] px-3 py-2">
          {tabs.map((tab) => {
            const Icon = tab.icon;
            const active = activeTab === tab.id;
            return (
              <button
                key={tab.id}
                type="button"
                role="tab"
                aria-selected={active}
                onClick={() => setActiveTab(tab.id)}
                className={`flex flex-1 items-center justify-center gap-1.5 rounded-xl border py-1.5 text-[12px] font-bold transition-colors ${
                  active
                    ? "border-sky-400/75 bg-sky-500/20 text-sky-100 shadow-sm"
                    : "border-transparent bg-slate-800/60 text-slate-300 hover:bg-slate-800 hover:text-white"
                }`}
              >
                <Icon className={`h-3.5 w-3.5 ${active ? "text-sky-300" : "text-slate-400"}`} />
                <span>{tab.label}</span>
              </button>
            );
          })}
        </div>

        {/* Contextual Banners (Action Feedback / Network Fluctuation / Route Upgrade) */}
        {(actionBanner || (netWarn && !state.canUpgradeRoute) || state.canUpgradeRoute) && (
          <div className="space-y-1.5 px-3 pt-2">
            {actionBanner && (
              <div
                className={`rounded-lg border px-2.5 py-1.5 text-[11px] font-medium ${
                  actionBanner.ok
                    ? "border-emerald-400/45 bg-emerald-500/15 text-emerald-100"
                    : "border-rose-400/45 bg-rose-500/15 text-rose-100"
                }`}
              >
                {actionBanner.text}
              </div>
            )}
            {state.canUpgradeRoute && (
              <div className="flex items-center justify-between gap-2 rounded-lg border border-emerald-400/50 bg-emerald-500/15 px-2.5 py-1.5 text-[11px] text-emerald-100">
                <span className="inline-flex min-w-0 items-center gap-1.5 font-medium">
                  <Zap className="h-3.5 w-3.5 shrink-0 text-emerald-300" />
                  <span className="truncate">{state.linkHint || "已打通直连路径，可立即升档至满帧画质"}</span>
                </span>
                <button
                  type="button"
                  disabled={upgradingRoute}
                  onClick={() => void handleUpgradeRoute()}
                  className="shrink-0 rounded-md bg-emerald-400 px-2.5 py-0.5 text-[11px] font-bold text-slate-950 hover:bg-emerald-300 disabled:opacity-50"
                >
                  {upgradingRoute ? "切换中…" : "一键满帧"}
                </button>
              </div>
            )}
            {netWarn && !state.canUpgradeRoute && (
              <div className="flex items-center justify-between gap-2 rounded-lg border border-amber-400/45 bg-amber-500/15 px-2.5 py-1.5 text-[11px] text-amber-100">
                <span className="inline-flex min-w-0 items-center gap-1.5">
                  <Wifi className="h-3.5 w-3.5 shrink-0 text-amber-300" />
                  <span className="truncate" title={netWarn.detail}>
                    <strong className="font-bold">{netWarn.label}</strong>
                    {netWarn.detail ? ` · ${netWarn.detail}` : ""}
                  </span>
                </span>
                {preset.bitrateMbps > 12 && (
                  <button
                    type="button"
                    onClick={() => patchOptions({ bitrateMbps: 12 })}
                    className="shrink-0 rounded-md border border-amber-400/60 bg-amber-400/20 px-2 py-0.5 text-[10px] font-bold text-amber-100 hover:bg-amber-400/30"
                  >
                    稳流 12M
                  </button>
                )}
              </div>
            )}
          </div>
        )}

        {/* Active Tab Body */}
        <div className="flex-1 overflow-y-auto px-3 py-3 text-slate-100">
          {/* TAB 1: 画质 (Quality & Bitrate) */}
          {activeTab === "quality" && (
            <div className="space-y-3">
              {/* 4 UU 1-Click Quality Profile Cards */}
              <div className="grid grid-cols-4 gap-2">
                {QUALITY_PROFILES.map((profile) => {
                  const active = activeProfileId === profile.id;
                  return (
                    <button
                      key={profile.id}
                      type="button"
                      onClick={() => applySessionQualityProfile(profile.id)}
                      title={profile.summary}
                      className={`rounded-xl border px-2.5 py-2 text-left transition-colors ${
                        active
                          ? "border-sky-400 bg-sky-500/25 text-white"
                          : "border-slate-600/80 bg-[#152033] text-slate-200 hover:border-slate-400 hover:text-white"
                      }`}
                    >
                      <div className="flex items-center justify-between gap-1">
                        <span className="text-[12px] font-bold">{profile.label}</span>
                      </div>
                      <div className={`mt-0.5 text-[10px] ${active ? "text-sky-200" : "text-slate-400"}`}>
                        {profile.badge}
                      </div>
                    </button>
                  );
                })}
              </div>

              {/* Resolution Strategy + Fixed Quick Picks */}
              <div className="space-y-2 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
                <div className="flex items-center justify-between text-[11px] font-medium text-slate-300">
                  <span>分辨率策略</span>
                  <span className="font-mono text-sky-200">
                    当前 {preset.resolution.replace("x", "×")}
                    {preset.resolutionMode === "follow_client" && state.clientDisplayResolution
                      ? ` · 本机 ${state.clientDisplayResolution.replace("x", "×")}`
                      : preset.resolutionMode === "follow_host" && state.hostDisplayResolution
                        ? ` · 对方 ${state.hostDisplayResolution.replace("x", "×")}`
                        : ""}
                  </span>
                </div>
                <Segmented<ResolutionMode>
                  value={preset.resolutionMode}
                  options={[
                    { value: "follow_client", label: "跟随主控端" },
                    { value: "follow_host", label: "跟随被控端" },
                    { value: "fit_window", label: "适应窗口" },
                    { value: "fixed", label: "固定" },
                  ]}
                  onChange={(mode) => void bridge.setSessionResolutionMode(mode).then(applySession).catch(reportSessionError)}
                />
                <div className="flex items-center gap-1.5 pt-0.5">
                  {RESOLUTION_PRESETS.map((r) => (
                    <button
                      key={r.value}
                      type="button"
                      onClick={() =>
                        void bridge.setSessionResolutionMode("fixed", r.value).then(applySession).catch(reportSessionError)
                      }
                      className={`flex-1 rounded-md border px-2 py-1 text-[11px] font-semibold ${
                        preset.resolutionMode === "fixed" && preset.resolution === r.value
                          ? "border-sky-400 bg-sky-400 text-slate-950 font-bold"
                          : "border-slate-600/80 bg-slate-800/90 text-slate-200 hover:border-slate-400 hover:text-white"
                      }`}
                    >
                      {r.label}
                    </button>
                  ))}
                  <button
                    type="button"
                    onClick={() => void bridge.fitSessionWindow().then(applySession).catch(reportSessionError)}
                    className="rounded-md border border-sky-400/60 bg-sky-500/20 px-2.5 py-1 text-[11px] font-semibold text-sky-100 hover:bg-sky-500/30"
                  >
                    匹配窗口
                  </button>
                </div>
              </div>

              {/* FPS + Codec + Bitrate Slider */}
              <div className="space-y-2.5 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
                <div className="grid grid-cols-[1fr_auto] gap-2.5">
                  <div>
                    <div className="mb-1 flex items-center justify-between text-[11px] font-medium text-slate-300">
                      <span>帧率上限</span>
                      {state.clientDisplayRefreshHz && recommendedFps && (
                        <span className="font-mono text-sky-300">
                          本机 {state.clientDisplayRefreshHz}Hz · 推荐 {recommendedFps}
                        </span>
                      )}
                    </div>
                    <div className="flex gap-1.5">
                      {FPS_PRESETS.map((fps) => {
                        const isMatched = recommendedFps === fps;
                        return (
                          <button
                            key={fps}
                            type="button"
                            title={isMatched ? "与当前显示器刷新率 1:1 匹配，鼠标最丝滑" : undefined}
                            onClick={() => patchOptions({ fps })}
                            className={`flex-1 rounded-md border px-1.5 py-1 font-mono text-[11px] font-semibold ${
                              preset.fps === fps
                                ? "border-sky-400 bg-sky-400 text-slate-950 font-bold"
                                : isMatched
                                  ? "border-sky-400/65 bg-slate-800 text-sky-200 hover:text-white"
                                  : "border-slate-600/80 bg-slate-800 text-slate-200 hover:text-white"
                            }`}
                          >
                            {fps}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                  <div>
                    <div className="mb-1 text-[11px] font-medium text-slate-300">编码器</div>
                    <select
                      aria-label="编码器"
                      value={preset.codec}
                      onChange={(e) => patchOptions({ codec: e.target.value as StreamPreset["codec"] })}
                      className="h-[30px] rounded-md border border-slate-600 bg-slate-800 px-2.5 text-[11px] font-semibold text-white"
                    >
                      <option value="hevc">H.265</option>
                      <option value="av1">AV1</option>
                      <option value="h264">H.264</option>
                    </select>
                  </div>
                </div>

                <div>
                  <div className="mb-1 flex items-center justify-between text-[11px] font-medium text-slate-300">
                    <span>视频码率</span>
                    <span className="font-mono font-bold text-white tabular-nums">
                      {draftBitrate ?? preset.bitrateMbps} Mbps
                    </span>
                  </div>
                  <input
                    type="range"
                    min={4}
                    max={80}
                    step={1}
                    aria-label="视频码率"
                    value={Math.min(80, Math.max(4, draftBitrate ?? preset.bitrateMbps))}
                    onChange={(e) => setDraftBitrate(Number(e.target.value))}
                    onPointerUp={() => {
                      if (draftBitrate != null && draftBitrate !== preset.bitrateMbps) {
                        patchOptions({ bitrateMbps: draftBitrate });
                      }
                    }}
                    onKeyUp={() => {
                      if (draftBitrate != null && draftBitrate !== preset.bitrateMbps) {
                        patchOptions({ bitrateMbps: draftBitrate });
                      }
                    }}
                    className="w-full accent-sky-400"
                  />
                </div>
              </div>

              {/* Crisp 2-col Quality Switches */}
              <div className="grid grid-cols-2 gap-2">
                <Toggle
                  checked={Boolean(preset.yuv444)}
                  onChange={(yuv444) => patchOptions({ yuv444 })}
                  label="真彩文字 4:4:4"
                  hint="无色度压缩，代码/设计更锐利"
                />
                <Toggle
                  checked={preset.adaptiveRelayCap}
                  onChange={(adaptiveRelayCap) => patchOptions({ adaptiveRelayCap })}
                  label="原画稳流保护"
                  hint="不降分辨率，中继自动稳码率"
                />
              </div>
            </div>
          )}

          {/* TAB 2: 显示 (Display Mode, Multi-Monitor, Privacy, Audio) */}
          {activeTab === "display" && (
            <div className="space-y-3">
              <div className="grid grid-cols-2 gap-2.5 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
                <div>
                  <div className="mb-1 flex items-center justify-between text-[11px] font-medium text-slate-300">
                    <span>窗口与全屏</span>
                    <kbd className="rounded border border-slate-600 bg-slate-900 px-1.5 font-mono text-[10px] text-sky-200">
                      {hotkeyLabel}
                    </kbd>
                  </div>
                  <Segmented<DisplayMode>
                    value={preset.displayMode}
                    options={[
                      { value: "windowed", label: "窗口" },
                      { value: "borderless", label: "无边框全屏" },
                      { value: "fullscreen", label: "独占全屏" },
                    ]}
                    onChange={(displayMode) => {
                      if (displayMode === preset.displayMode) return;
                      if (
                        (displayMode === "borderless" && preset.displayMode === "windowed") ||
                        (displayMode === "windowed" && preset.displayMode !== "windowed")
                      ) {
                        void bridge.toggleSessionFullscreen().then(applySession).catch(reportSessionError);
                      } else {
                        patchOptions({ displayMode });
                      }
                    }}
                  />
                </div>
                <div>
                  <div className="mb-1 text-[11px] font-medium text-slate-300">远端画面源</div>
                  <Segmented<StreamAppTarget>
                    value={preset.streamApp}
                    options={[
                      { value: "Virtual Display", label: "隐私扩展屏" },
                      { value: "Desktop", label: "物理桌面" },
                    ]}
                    onChange={(streamApp) => patchOptions({ streamApp })}
                  />
                </div>
              </div>

              {/* Multi-monitor switcher */}
              <div className="space-y-2 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
                <div className="flex items-center justify-between">
                  <div className="flex items-center gap-1.5 text-[11px] font-bold text-slate-200">
                    <Layers className="h-3.5 w-3.5 text-sky-400" />
                    多显示器一键切换
                  </div>
                  <button
                    type="button"
                    disabled={busy || !state.agentConnected}
                    onClick={() => void handleRefreshDisplays()}
                    className="inline-flex items-center gap-1 rounded-md border border-slate-600 bg-slate-800 px-2 py-0.5 text-[11px] font-medium text-slate-200 hover:bg-slate-700 hover:text-white disabled:opacity-45"
                  >
                    <RefreshCw className={`h-3 w-3 ${busy ? "animate-spin" : ""}`} /> 刷新屏幕
                  </button>
                </div>

                {!state.agentConnected ? (
                  <div className="rounded-lg border border-dashed border-slate-600 bg-slate-900/70 px-3 py-2 text-[11px] text-slate-300">
                    远控增强服务未就绪，暂不支持切换被控端显示器
                  </div>
                ) : state.displays.length === 0 ? (
                  <div className="rounded-lg border border-dashed border-slate-600 bg-slate-900/70 px-3 py-2 text-[11px] text-slate-300">
                    未检测到显示器列表，请点击右上角「刷新屏幕」
                  </div>
                ) : (
                  <div className="grid grid-cols-2 gap-2">
                    {state.displays.map((display) => {
                      const selected = display.id === state.selectedDisplayId;
                      return (
                        <button
                          key={display.id}
                          type="button"
                          disabled={busy}
                          title={display.friendlyName || display.deviceName}
                          onClick={() => void handleSelectDisplay(display.id)}
                          className={`flex items-center justify-between gap-2 rounded-xl border px-3 py-2 text-left transition-colors disabled:opacity-50 ${
                            selected
                              ? "border-sky-400 bg-sky-400 text-slate-950 font-bold"
                              : "border-slate-600 bg-slate-800/90 text-slate-100 hover:border-slate-400 hover:text-white"
                          }`}
                        >
                          <span className="flex min-w-0 items-center gap-2">
                            <Monitor className="h-4 w-4 shrink-0" />
                            <span className="min-w-0">
                              <span className="block truncate text-[12px] leading-tight">
                                {display.isPrimary ? "主屏" : display.isVirtual ? "虚拟屏" : `屏幕 ${display.index + 1}`}
                              </span>
                              {display.friendlyName && (
                                <span
                                  className={`block truncate text-[10px] leading-tight ${
                                    selected ? "text-slate-900/80" : "text-slate-400"
                                  }`}
                                >
                                  {display.friendlyName}
                                </span>
                              )}
                            </span>
                          </span>
                          <span className={`shrink-0 font-mono text-[11px] ${selected ? "text-slate-900" : "text-slate-300"}`}>
                            {display.width}×{display.height}
                          </span>
                        </button>
                      );
                    })}
                  </div>
                )}
              </div>

              {/* Fullscreen hotkey preset */}
              <div className="rounded-xl border border-slate-700/90 bg-[#152033] p-2.5 space-y-1.5">
                <div className="flex items-center justify-between text-[11px] font-medium text-slate-300">
                  <span>全屏切换快捷键</span>
                  <span className="text-[10px] text-slate-400">Ctrl+Alt+B 开关悬浮栏 · Esc 收起</span>
                </div>
                <Segmented<FullscreenHotkeyPreset>
                  value={preset.fullscreenHotkey ?? "ctrl_alt_f"}
                  options={[
                    { value: "ctrl_alt_f", label: "Ctrl+Alt+F" },
                    { value: "alt_enter", label: "Alt+Enter" },
                    { value: "ctrl_shift_f11", label: "Ctrl+Shift+F11" },
                  ]}
                  onChange={(fullscreenHotkey) => patchOptions({ fullscreenHotkey })}
                />
              </div>

              {/* Privacy Screen & Host Audio Mute */}
              <div className="grid grid-cols-2 gap-2">
                <Toggle
                  checked={state.privacyActive}
                  onChange={(next) => void handlePrivacy(next)}
                  disabled={!state.agentConnected || !state.privacySupported}
                  title="被控端物理屏全黑，仅远程可见；被控端按 Ctrl+Alt+Shift+P 可随时恢复"
                  label="防窥隐私屏"
                  hint={
                    !state.agentConnected
                      ? "需要增强服务就绪"
                      : state.privacySupported
                        ? "对方黑屏防偷窥"
                        : "仅 Windows 被控端支持"
                  }
                />
                <Toggle
                  checked={state.hostMuted}
                  onChange={(next) => void handleHostMute(next)}
                  label="被控端静音"
                  hint="仅本机出声，对方扬声器静音"
                />
              </div>
            </div>
          )}

          {/* TAB 3: 键鼠 (Mouse Feel, Low-Latency, System Keys, IME) */}
          {activeTab === "input" && (
            <div className="space-y-3">
              <div className="space-y-2 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
                <div className="flex items-center justify-between gap-2 text-[11px] font-medium text-slate-300">
                  <span>鼠标模式（零断流秒切）</span>
                  <span className="truncate text-[10px] text-sky-200">
                    {preset.absoluteMouse ? "单光标无拖影，自由移出窗口" : "Raw Input 极速原生 · Ctrl+Alt+Shift+Z 释放"}
                  </span>
                </div>
                <Segmented<"absolute" | "relative">
                  value={preset.absoluteMouse ? "absolute" : "relative"}
                  options={[
                    { value: "absolute", label: "桌面绝对（日常办公）" },
                    { value: "relative", label: "极速原生（3D/高刷）" },
                  ]}
                  onChange={(m) =>
                    void bridge.toggleSessionMouseMode(m === "absolute").then(applySession).catch(reportSessionError)
                  }
                />
              </div>

              <div className="space-y-2 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
                <div className="flex items-center gap-1.5 text-[11px] font-medium text-slate-300">
                  <Keyboard className="h-3.5 w-3.5 text-sky-400" /> 系统快捷键捕获（Alt+Tab / Win 键）
                </div>
                <Segmented<SystemKeyCaptureMode>
                  value={preset.captureSystemKeys}
                  options={[
                    { value: "fullscreen", label: "仅全屏捕获" },
                    { value: "always", label: "始终捕获" },
                    { value: "never", label: "不捕获" },
                  ]}
                  onChange={(captureSystemKeys) => patchOptions({ captureSystemKeys })}
                />
              </div>

              <div className="grid grid-cols-2 gap-2">
                <Toggle
                  checked={preset.lowLatency}
                  onChange={(lowLatency) => patchOptions({ lowLatency })}
                  label="极速低延迟直出"
                  hint="直连零缓冲，跟手度拉满"
                />
                <Toggle
                  checked={preset.showPerfOverlay}
                  onChange={(showPerfOverlay) => patchOptions({ showPerfOverlay })}
                  label="实时性能浮层"
                  hint="画面左上角显示帧率/解码/丢包"
                />
              </div>

              <Toggle
                checked={preset.localCursor === true}
                disabled={!preset.absoluteMouse}
                onChange={(localCursor) =>
                  void bridge.toggleSessionLocalCursor(localCursor).then(applySession).catch(reportSessionError)
                }
                label="弱网双光标兜底（可能产生拖影）"
                hint={
                  preset.absoluteMouse
                    ? "默认关闭以彻底杜绝拖影；仅极端弱网画面卡住时临时应急开启"
                    : "仅在「桌面绝对」鼠标模式下可用"
                }
              />

              <div className="grid grid-cols-3 gap-2">
                <button
                  type="button"
                  onClick={() => void bridge.sendSessionHotkey("mouse")}
                  className="inline-flex items-center justify-center gap-1.5 rounded-xl border border-slate-600 bg-slate-800 px-2.5 py-2 text-[11px] font-semibold text-slate-100 hover:bg-slate-700 hover:text-white"
                >
                  <Crosshair className="h-3.5 w-3.5 text-sky-300" /> 鼠标锁定
                </button>
                <button
                  type="button"
                  onClick={() => void bridge.sendSessionHotkey("perf")}
                  className="inline-flex items-center justify-center gap-1.5 rounded-xl border border-slate-600 bg-slate-800 px-2.5 py-2 text-[11px] font-semibold text-slate-100 hover:bg-slate-700 hover:text-white"
                >
                  <AudioLines className="h-3.5 w-3.5 text-amber-300" /> 性能监控
                </button>
                <button
                  type="button"
                  onClick={() => void bridge.switchSessionOfficeMode().catch(reportSessionError)}
                  className="inline-flex items-center justify-center gap-1.5 rounded-xl border border-emerald-400/55 bg-emerald-500/20 px-2.5 py-2 text-[11px] font-bold text-emerald-100 hover:bg-emerald-500/30"
                >
                  <MousePointer2 className="h-3.5 w-3.5" /> 轻办公模式
                </button>
              </div>
            </div>
          )}

          {/* TAB 4: 快捷键 & 系统操作 (UU-Remote Signature Shortcut Grid) */}
          {activeTab === "actions" && (
            <div className="space-y-3">
              <div className="grid grid-cols-3 gap-2">
                {(
                  [
                    { action: "sas" as SystemActionType, label: "Ctrl+Alt+Del", desc: "安全选项 / 解锁", icon: Terminal, tone: "text-sky-300" },
                    { action: "lock" as SystemActionType, label: "锁定电脑", desc: "Win+L 立即锁屏", icon: Lock, tone: "text-amber-300" },
                    { action: "show_desktop" as SystemActionType, label: "显示桌面", desc: "Win+D 最小化窗口", icon: Monitor, tone: "text-emerald-300" },
                    { action: "taskmgr" as SystemActionType, label: "任务管理器", desc: "查看进程与资源", icon: Cpu, tone: "text-indigo-300" },
                    { action: "repair_ime" as SystemActionType, label: "修复输入法", desc: "解决远端打字异常", icon: Keyboard, tone: "text-teal-300" },
                  ] as const
                ).map((item) => {
                  const Icon = item.icon;
                  return (
                    <button
                      key={item.action}
                      type="button"
                      disabled={busy || !state.agentConnected}
                      onClick={() => void handleSystemAction(item.action)}
                      className="flex flex-col items-start gap-1 rounded-xl border border-slate-600/85 bg-[#152033] px-3 py-2.5 text-left transition-colors hover:border-sky-400/70 hover:bg-slate-800 disabled:opacity-45"
                    >
                      <div className="flex items-center gap-1.5 text-[12px] font-bold text-white">
                        <Icon className={`h-4 w-4 ${item.tone}`} />
                        <span>{item.label}</span>
                      </div>
                      <span className="text-[10px] text-slate-400">{item.desc}</span>
                    </button>
                  );
                })}

                <button
                  type="button"
                  onClick={() => void bridge.toggleSessionFullscreen().then(applySession).catch(reportSessionError)}
                  className="flex flex-col items-start gap-1 rounded-xl border border-sky-400/60 bg-sky-500/15 px-3 py-2.5 text-left transition-colors hover:bg-sky-500/25"
                >
                  <div className="flex items-center gap-1.5 text-[12px] font-bold text-sky-100">
                    {isFullscreen ? <Minimize2 className="h-4 w-4 text-sky-300" /> : <Maximize2 className="h-4 w-4 text-sky-300" />}
                    <span>{isFullscreen ? "退出全屏" : "切换全屏"}</span>
                  </div>
                  <span className="font-mono text-[10px] text-sky-200/80">{hotkeyLabel}</span>
                </button>
              </div>

              <Toggle
                checked={state.autoLockOnDisconnect}
                onChange={(next) => void handleAutoLock(next)}
                label="断开远程后自动锁定被控端"
                hint="离开工位或退出远程时自动保护桌面隐私"
              />

              {/* Guarded Power Actions + Disconnect */}
              <div className="grid grid-cols-3 gap-2 pt-1">
                {(["reboot", "shutdown"] as const).map((action) => {
                  const armed = pendingConfirm === action;
                  const label = action === "reboot" ? "重启主机" : "关闭主机";
                  return (
                    <button
                      key={action}
                      type="button"
                      disabled={busy || !state.agentConnected}
                      onClick={() => void handleSystemAction(action)}
                      className={`inline-flex items-center justify-center gap-1.5 rounded-xl border px-3 py-2 text-[11px] font-bold transition-colors disabled:opacity-45 ${
                        armed
                          ? "border-rose-400 bg-rose-500/40 text-white"
                          : "border-rose-400/50 bg-rose-500/15 text-rose-100 hover:bg-rose-500/25"
                      }`}
                    >
                      <Power className="h-3.5 w-3.5" />
                      {armed ? `再次点击确认${label}` : label}
                    </button>
                  );
                })}

                <button
                  type="button"
                  onClick={() => void bridge.disconnectSession()}
                  className="inline-flex items-center justify-center gap-1.5 rounded-xl border border-rose-400/75 bg-rose-500/30 px-3 py-2 text-[11px] font-bold text-white hover:bg-rose-500/45"
                >
                  <Unplug className="h-3.5 w-3.5" />
                  断开当前远程
                </button>
              </div>
            </div>
          )}

          {/* TAB 5: 文件 & 剪贴板 (Files & Bidirectional Clipboard) */}
          {activeTab === "files" && (
            <div className="space-y-2.5">
              {!state.agentConnected ? (
                <div className="rounded-xl border border-dashed border-slate-600 bg-slate-900/70 px-4 py-8 text-center text-[12px] text-slate-300">
                  远控增强服务未就绪，暂不支持双向剪贴板与文件快传
                </div>
              ) : (
                <>
                  {/* Bidirectional Clipboard Bar */}
                  <div className="flex items-center gap-2 rounded-xl border border-slate-700/90 bg-[#152033] p-2">
                    <button
                      type="button"
                      disabled={clipboardBusy}
                      onClick={() => void handleClipboardToggle(!state.clipboardSyncEnabled)}
                      className={`inline-flex flex-1 items-center justify-center gap-1.5 rounded-lg border px-2.5 py-1.5 text-[11px] font-bold transition-colors disabled:opacity-50 ${
                        state.clipboardSyncEnabled
                          ? "border-sky-400/75 bg-sky-500/20 text-sky-100"
                          : "border-slate-600 bg-slate-800 text-slate-200 hover:text-white"
                      }`}
                    >
                      <ClipboardCheck className="h-3.5 w-3.5" />
                      双向剪贴板同步 (Ctrl+C/V)
                    </button>
                    <button
                      type="button"
                      disabled={clipboardBusy || !state.clipboardSyncEnabled}
                      onClick={() => void handleClipboardSyncNow()}
                      className="inline-flex items-center gap-1 rounded-lg border border-slate-600 bg-slate-800 px-2.5 py-1.5 text-[11px] font-semibold text-slate-100 hover:bg-slate-700 disabled:opacity-45"
                    >
                      {clipboardBusy ? <Loader2 className="h-3 w-3 animate-spin" /> : <ClipboardCopy className="h-3 w-3" />}
                      立即同步
                    </button>
                    <span
                      className={`shrink-0 rounded-full border px-2 py-0.5 text-[10px] font-semibold ${clipboardStatusBadge(state).className}`}
                      title={state.clipboardError || undefined}
                    >
                      {clipboardStatusBadge(state).text}
                    </span>
                  </div>

                  {/* Direct Embedded Remote File Browser */}
                  <div className="rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
                    <FileBrowser bridge={bridge} notifyError={(msg) => showBanner(false, msg)} />
                  </div>

                  {state.transfers.length > 0 && (
                    <div className="max-h-24 space-y-1.5 overflow-y-auto">
                      {state.transfers.map((task) => (
                        <TransferRow key={task.id} task={task} />
                      ))}
                    </div>
                  )}

                  <div className="rounded-lg border border-dashed border-slate-600/80 bg-slate-900/70 px-2.5 py-1.5 text-[10px] text-slate-300">
                    提示：直接将本机文件拖放到悬浮栏任意位置即可高速秒传到被控端 SilkWarpRecv 目录。
                  </div>
                </>
              )}
            </div>
          )}
        </div>

        {/* Compact Bottom Live Telemetry Footer */}
        <div className="flex flex-wrap items-center justify-between gap-2 border-t border-slate-700/90 bg-[#0c1322] px-3 py-1.5 text-[10px] text-slate-300">
          <div className="flex flex-wrap items-center gap-1.5">
            {state.liveMetrics ? (
              <>
                <span
                  className={`inline-flex items-center gap-1 rounded-full border px-2 py-0.5 font-semibold ${
                    state.liveMetrics.softwareDecoder
                      ? "border-rose-400/60 bg-rose-500/20 text-rose-100"
                      : "border-emerald-400/50 bg-emerald-500/20 text-emerald-100"
                  }`}
                >
                  <Cpu className="h-3 w-3" />
                  {state.liveMetrics.decoderName || (state.liveMetrics.softwareDecoder ? "软解" : "硬解")}
                </span>
                {state.liveMetrics.packetSize ? (
                  <span className="rounded border border-slate-700 bg-slate-800/90 px-1.5 py-0.5 font-mono text-slate-200">
                    MTU {state.liveMetrics.packetSize}B
                  </span>
                ) : null}
                <span className="rounded border border-slate-700 bg-slate-800/90 px-1.5 py-0.5 text-slate-200">
                  {state.liveMetrics.vsyncPacing ? "VSync平滑" : "零排队直出"}
                </span>
                {state.liveMetrics.networkWarnings > 0 && (
                  <span className="inline-flex items-center gap-0.5 rounded-full border border-amber-400/60 bg-amber-500/20 px-1.5 py-0.5 font-semibold text-amber-100">
                    <AlertTriangle className="h-2.5 w-2.5" /> ×{state.liveMetrics.networkWarnings}
                  </span>
                )}
              </>
            ) : (
              <span className="inline-flex items-center gap-1 font-semibold text-slate-300">
                {preset.lowLatency ? <Zap className="h-3 w-3 text-amber-300" /> : <MonitorOff className="h-3 w-3" />}
                {preset.lowLatency ? "低延迟直出" : "平滑缓冲"}
              </span>
            )}
          </div>
          <span className="inline-flex items-center gap-1 font-mono text-slate-200 tabular-nums">
            <Radio className="h-3 w-3 text-sky-400" />
            {state.resolvedApp === "Virtual Display" ? "虚拟屏" : "物理屏"} ·{" "}
            {state.effectivePreset.resolution.replace("x", "×")} · {state.effectivePreset.fps}FPS ·{" "}
            {state.effectivePreset.bitrateMbps}M · {state.effectivePreset.codec.toUpperCase()}
            {state.effectivePreset.yuv444 ? " 4:4:4" : ""}
          </span>
        </div>
      </div>
    </div>
  );
}
