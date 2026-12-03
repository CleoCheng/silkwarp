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
  Gauge,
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
  Unplug,
  Upload,
  Wifi,
  Zap,
} from "lucide-react";
import { getBridge } from "../bridge";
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
            value === opt.value ? "bg-sky-400 text-slate-950 font-bold" : "text-slate-200 hover:bg-slate-800 hover:text-white"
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
      className="flex w-full items-center justify-between gap-2 rounded-lg border border-slate-600/80 bg-slate-800/90 px-2.5 py-2 text-left transition-colors hover:border-slate-500 disabled:cursor-not-allowed disabled:opacity-50"
    >
      <span className="min-w-0">
        <span className="block text-[12px] font-semibold text-white">{label}</span>
        {hint && <span className="mt-0.5 block text-[11px] leading-snug text-slate-300">{hint}</span>}
      </span>
      <span
        className={`relative h-4.5 w-8 shrink-0 rounded-full transition-colors ${
          checked ? "bg-sky-400" : "bg-slate-600"
        }`}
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

function SectionTitle({ icon, children }: { icon: React.ReactNode; children: React.ReactNode }) {
  return (
    <div className="flex items-center gap-1.5 text-[11px] font-bold tracking-wide text-slate-200">
      {icon}
      {children}
    </div>
  );
}

const SYSTEM_ACTION_LABELS: Record<SystemActionType, string> = {
  lock: "锁屏",
  show_desktop: "显示桌面",
  taskmgr: "任务管理器",
  sas: "Ctrl+Alt+Del",
  repair_ime: "修复输入法",
  reboot: "重启",
  shutdown: "关机",
};

const SYSTEM_ACTION_ORDER: SystemActionType[] = [
  "lock",
  "show_desktop",
  "taskmgr",
  "sas",
  "reboot",
  "shutdown",
];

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

/** Resolves an OS path for a dropped `File`, falling back to the legacy `.path`. */
function resolveDroppedPath(bridge: ReturnType<typeof getBridge>, file: File): string {
  try {
    const resolved = bridge.getPathForFile(file);
    if (resolved) return resolved;
  } catch {
    // webUtils is unavailable outside Electron; fall through to `.path`.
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

/**
 * `dragenter`/`dragover` expose the payload only through `types`; `files` is
 * empty until `drop`, and some sources omit the `Files` entry entirely, so both
 * are accepted.
 */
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
      ? "border-emerald-400/30 bg-emerald-500/10 text-emerald-200"
      : task.status === "error"
        ? "border-red-400/30 bg-red-500/10 text-red-200"
        : "border-sky-400/30 bg-sky-500/10 text-sky-200";
  const statusLabel = task.status === "done" ? "完成" : task.status === "error" ? "失败" : `${percent}%`;

  return (
    <div className="rounded-lg border border-white/10 bg-black/25 px-2 py-1.5">
      <div className="flex items-center gap-1.5">
        {task.direction === "upload" ? (
          <ArrowUpFromLine className="h-3 w-3 shrink-0 text-sky-300" />
        ) : (
          <ArrowDownToLine className="h-3 w-3 shrink-0 text-emerald-300" />
        )}
        <span className="min-w-0 flex-1 truncate text-[10px] font-semibold text-slate-200" title={task.filename}>
          {task.filename}
        </span>
        <span className={`shrink-0 rounded-full border px-1.5 py-0.5 text-[9px] font-bold ${statusClass}`}>
          {task.status === "running" && <Loader2 className="mr-0.5 inline h-2 w-2 animate-spin" />}
          {statusLabel}
        </span>
      </div>
      <div className="mt-1 h-1 overflow-hidden rounded-full bg-white/10">
        <div
          className={`h-full rounded-full transition-all ${
            task.status === "error" ? "bg-red-400" : task.status === "done" ? "bg-emerald-400" : "bg-sky-400"
          }`}
          style={{ width: `${task.status === "error" ? 100 : percent}%` }}
        />
      </div>
      <div className="mt-0.5 flex items-center justify-between text-[9px] text-slate-500">
        <span>
          {formatBytes(task.transferred)} / {task.total > 0 ? formatBytes(task.total) : "未知大小"}
        </span>
        {task.message && <span className="max-w-[60%] truncate text-red-300">{task.message}</span>}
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
    <div className="space-y-1.5">
      <div className="flex flex-wrap gap-1">
        {listing?.roots.map((root) => (
          <button
            key={root.path}
            type="button"
            onClick={() => void load(root.path)}
            className={`rounded-md border px-1.5 py-0.5 text-[9px] font-semibold ${
              listing.currentPath === root.path
                ? "border-sky-400/60 bg-sky-400/15 text-sky-100"
                : "border-white/10 bg-black/20 text-slate-300 hover:text-white"
            }`}
          >
            {root.label}
          </button>
        ))}
        <button
          type="button"
          disabled={uploading}
          onClick={() => void handleUpload()}
          className="ml-auto inline-flex items-center gap-1 rounded-md border border-sky-400/40 bg-sky-400/10 px-1.5 py-0.5 text-[9px] font-semibold text-sky-200 hover:bg-sky-400/20 disabled:opacity-40"
        >
          {uploading ? <Loader2 className="h-2.5 w-2.5 animate-spin" /> : <Upload className="h-2.5 w-2.5" />}
          选择文件上传
        </button>
      </div>

      <div className="flex items-center gap-1 text-[9px] text-slate-500">
        <button
          type="button"
          disabled={loading || !listing?.parentPath}
          onClick={() => listing?.parentPath && void load(listing.parentPath)}
          className="inline-flex items-center gap-0.5 rounded border border-white/10 bg-black/20 px-1.5 py-0.5 text-slate-300 hover:text-white disabled:opacity-30"
        >
          <ChevronLeft className="h-2.5 w-2.5" /> 上级目录
        </button>
        <span className="min-w-0 flex-1 truncate font-mono" title={listing?.currentPath}>
          {listing?.currentPath || "加载中…"}
        </span>
        <button
          type="button"
          disabled={loading}
          onClick={() => void load(listing?.currentPath)}
          className="rounded border border-white/10 bg-black/20 p-0.5 text-slate-300 hover:text-white disabled:opacity-40"
        >
          <RefreshCw className={`h-2.5 w-2.5 ${loading ? "animate-spin" : ""}`} />
        </button>
      </div>

      <div className="max-h-40 space-y-0.5 overflow-y-auto rounded-lg border border-white/10 bg-black/20 p-1">
        {!listing || listing.entries.length === 0 ? (
          <div className="px-2 py-2 text-center text-[9px] text-slate-500">
            {loading ? "正在读取远端目录…" : "此目录为空"}
          </div>
        ) : (
          listing.entries.map((entry) => (
            <div
              key={entry.path}
              className="flex items-center gap-1.5 rounded px-1.5 py-1 hover:bg-white/5"
            >
              {entry.isDirectory ? (
                <Folder className="h-3 w-3 shrink-0 text-amber-300" />
              ) : (
                <FileIcon className="h-3 w-3 shrink-0 text-slate-400" />
              )}
              {entry.isDirectory ? (
                <button
                  type="button"
                  onClick={() => void load(entry.path)}
                  className="min-w-0 flex-1 truncate text-left text-[10px] text-slate-200 hover:text-sky-200"
                  title={entry.path}
                >
                  {entry.name}
                </button>
              ) : (
                <span className="min-w-0 flex-1 truncate text-[10px] text-slate-300" title={entry.path}>
                  {entry.name}
                </span>
              )}
              {!entry.isDirectory && (
                <>
                  <span className="shrink-0 text-[9px] text-slate-500">{formatBytes(entry.size)}</span>
                  <button
                    type="button"
                    onClick={() =>
                      void bridge
                        .downloadSessionFile(entry.path, entry.name)
                        .catch((err) => notifyError(err instanceof Error ? err.message : String(err)))
                    }
                    className="shrink-0 rounded border border-emerald-400/30 bg-emerald-500/10 px-1 py-0.5 text-[9px] font-semibold text-emerald-200 hover:bg-emerald-500/20"
                  >
                    下载到本地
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
  const [pulse, setPulse] = useState(false);
  const [draftBitrate, setDraftBitrate] = useState<number | null>(null);
  const [busy, setBusy] = useState(false);
  const [pendingConfirm, setPendingConfirm] = useState<SystemActionType | null>(null);
  const [actionBanner, setActionBanner] = useState<{ ok: boolean; text: string } | null>(null);
  const [dragActive, setDragActive] = useState(false);
  const [fileDrawerOpen, setFileDrawerOpen] = useState(false);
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
      // ignore when pointer capture is unavailable in synthetic tests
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
      // ignore if synthetic event lacks pointer capture support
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

  // --- Stage 3: OS drag-and-drop file transfer ---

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

  // --- Stage 3: clipboard sync controls ---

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

  function clipboardStatusBadge(state: ActiveSessionState): { text: string; className: string } {
    if (!state.clipboardSyncEnabled) {
      return { text: "已暂停", className: "border-white/10 bg-black/20 text-slate-400" };
    }
    if (state.clipboardError) {
      return {
        text: state.clipboardError.slice(0, 24),
        className: "border-red-400/30 bg-red-500/10 text-red-200",
      };
    }
    if (state.clipboardLastSyncAt) {
      return {
        text: `已同步 ${CLIPBOARD_KIND_LABELS[state.clipboardLastKind] ?? state.clipboardLastKind}`,
        className: "border-emerald-400/30 bg-emerald-500/10 text-emerald-200",
      };
    }
    return { text: "待同步", className: "border-white/10 bg-black/20 text-slate-400" };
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
    state.effectivePreset.bitrateMbps < preset.bitrateMbps ||
    state.effectivePreset.fps < preset.fps;
  const netWarn = state.networkStatus && state.networkStatus.level !== "good" ? state.networkStatus : null;

  const statusDot = state.reconnecting ? (
    <span className={`h-2.5 w-2.5 shrink-0 rounded-full ${pulse ? "bg-amber-300" : "bg-amber-500/60"} transition-colors`} />
  ) : netWarn ? (
    <span className="h-2.5 w-2.5 shrink-0 rounded-full bg-amber-400 shadow-[0_0_8px_rgba(251,191,36,0.9)]" />
  ) : (
    <span className="h-2.5 w-2.5 shrink-0 rounded-full bg-emerald-400 shadow-[0_0_8px_rgba(52,211,153,0.95)]" />
  );

  if (!expanded && floatingMode === "bubble") {
    return (
      <div className="session-hud flex h-screen w-screen items-center justify-center bg-transparent select-none" {...dragProps}>
        <button
          type="button"
          aria-label="展开远程控制气泡"
          title={`${state.device.name} · ${route} ${latency}${netWarn ? ` · ${netWarn.label}` : ""} · 单击展开工具箱 / 按住任意拖动贴边 / ${hotkeyLabel} 全屏 / Ctrl+Alt+B 开关`}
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

  if (!expanded) {
    return (
      <div className="session-hud flex h-screen w-screen items-center bg-transparent px-1.5 py-1 select-none" {...dragProps}>
        <div
          onPointerDown={startSurfaceDrag}
          title="按住工具条空白处或左侧手柄即可自由拖动位置"
          className={`relative flex h-[44px] w-full touch-none items-center gap-2 rounded-full border px-3 transition-colors ${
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

          <div className="flex min-w-0 flex-1 items-center gap-2 overflow-hidden">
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
              {state.reconnecting ? "重连中" : `${route}${protoTag ? ` · ${protoTag}` : ""} ${latency}${lossTag}`}
            </span>
          </div>

          {netWarn && !state.canUpgradeRoute && (
            <button
              type="button"
              onClick={toggleExpanded}
              title={`${netWarn.label}：${netWarn.detail || "点击可调整码率或稳流"}`}
              className="inline-flex shrink-0 items-center gap-1 rounded-full border border-amber-400/75 bg-amber-500/25 px-2.5 py-1 text-[11px] font-bold text-amber-100 hover:bg-amber-500/35 transition-colors"
            >
              <span>{netWarn.label}</span>
            </button>
          )}

          {state.canUpgradeRoute ? (
            <button
              type="button"
              disabled={upgradingRoute}
              onClick={() => void handleUpgradeRoute()}
              title={state.linkHint || "P2P 直连已打通，点击一键升档至满帧高码率"}
              className="inline-flex shrink-0 items-center gap-1 rounded-full border border-emerald-400/80 bg-emerald-500/25 px-2.5 py-1 text-[11px] font-bold text-emerald-100 hover:bg-emerald-500/35 disabled:opacity-50"
            >
              {upgradingRoute ? <Loader2 className="h-3 w-3 animate-spin" /> : <Zap className="h-3 w-3 text-emerald-300" />}
              <span>升至满帧</span>
            </button>
          ) : (
            cappedByRelay && (
              <span
                className="shrink-0 rounded-full border border-amber-400/60 bg-amber-500/20 px-2 py-0.5 text-[11px] font-bold text-amber-100"
                title={`保持 ${state.effectivePreset.resolution} 原分辨率，自动稳流 ${state.effectivePreset.bitrateMbps}Mbps · ${state.effectivePreset.fps}FPS`}
              >
                稳流
              </span>
            )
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
            title="展开画质、鼠标、多屏与文件传输工具箱 (Ctrl+Alt+B)"
            onClick={toggleExpanded}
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
            onClick={() =>
              void bridge.setSessionFloatingMode("bubble").then(applySession).catch(reportSessionError)
            }
            className="flex h-7 w-7 shrink-0 items-center justify-center rounded-full text-slate-200 hover:bg-slate-700 hover:text-sky-200"
          >
            <CircleDot className="h-4 w-4" />
          </button>

          <button
            type="button"
            aria-label="零覆盖隐藏悬浮条"
            title="隐藏悬浮条（按 Ctrl+Alt+B 随时呼出）"
            onClick={() =>
              void bridge.setSessionFloatingMode("hidden").then(applySession).catch(reportSessionError)
            }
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

  return (
    <div className="session-hud flex h-screen w-full justify-center bg-transparent p-1.5" {...dragProps}>
      <div
        className={`relative flex h-full w-full max-w-[632px] flex-col overflow-hidden rounded-2xl border transition-colors ${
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
        {/* Title bar (draggable in bar mode) */}
        <div
          onPointerDown={floatingMode === "bar" ? startSurfaceDrag : undefined}
          title={floatingMode === "bar" ? "按住标题栏空白处即可自由拖动窗口" : undefined}
          className={`flex touch-none items-center gap-2 border-b border-slate-700/90 bg-[#131e33] px-3 py-2.5 ${
            floatingMode === "bar" ? (barDragging ? "cursor-grabbing" : "cursor-grab") : ""
          }`}
        >
          {floatingMode === "bar" && (
            <div data-drag-handle="true" className="flex shrink-0 items-center text-slate-300">
              <GripVertical className="h-4 w-4" />
            </div>
          )}
          {statusDot}
          <span className="text-[13px] font-bold text-white">{state.device.name}</span>
          <span className="rounded-full border border-slate-600 bg-slate-800 px-2 py-0.5 text-[11px] font-semibold tabular-nums text-slate-100">
            {route}
            {protoTag ? ` · ${protoTag}` : ""} {latency}
            {lossTag}
          </span>
          {state.reconnecting && (
            <span className="flex items-center gap-1 rounded-full border border-amber-400/60 bg-amber-500/20 px-2 py-0.5 text-[11px] font-semibold text-amber-100">
              <RefreshCw className="h-3 w-3 animate-spin" /> {state.reconnectStatus || "正在切换画面设置…"}
            </span>
          )}
          <div className="ml-auto flex items-center gap-1.5">
            <div className="inline-flex items-center rounded-lg border border-slate-600 bg-slate-900 p-0.5 text-[11px] font-semibold">
              <button
                type="button"
                onClick={() =>
                  void bridge.setSessionFloatingMode("bar").then(applySession).catch(reportSessionError)
                }
                title="顶部悬浮条"
                className={`inline-flex items-center gap-1 rounded-md px-2 py-0.5 transition-colors ${
                  floatingMode === "bar" ? "bg-sky-400 text-slate-950 font-bold" : "text-slate-200 hover:text-white"
                }`}
              >
                <PanelTop className="h-3 w-3" /> 条
              </button>
              <button
                type="button"
                onClick={() =>
                  void bridge.setSessionFloatingMode("bubble").then(applySession).catch(reportSessionError)
                }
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
              aria-label="收起设置"
              title="收起设置 (Esc)"
              onClick={toggleExpanded}
              className="rounded-lg border border-slate-600 bg-slate-800 p-1 text-slate-200 hover:bg-slate-700 hover:text-white"
            >
              <ChevronUp className="h-4 w-4" />
            </button>
          </div>
        </div>

        {actionBanner && (
          <div className="px-3 pt-2">
            <div
              className={`rounded-lg border px-2.5 py-1.5 text-[10px] font-medium ${
                actionBanner.ok
                  ? "border-emerald-400/35 bg-emerald-500/15 text-emerald-100"
                  : "border-red-400/35 bg-red-500/15 text-red-100"
              }`}
            >
              {actionBanner.text}
            </div>
          </div>
        )}

        {netWarn && !state.canUpgradeRoute && (
          <div className="px-3 pt-2">
            <div className="flex items-center justify-between gap-2 rounded-lg border border-amber-400/35 bg-amber-500/10 px-2.5 py-1.5 text-[10px] text-amber-100">
              <span className="inline-flex min-w-0 items-center gap-1.5">
                <Wifi className="h-3 w-3 shrink-0 text-amber-300" />
                <span className="truncate" title={netWarn.detail}>
                  <strong className="font-semibold">{netWarn.label}</strong>
                  {netWarn.detail ? ` · ${netWarn.detail}` : ""}
                </span>
              </span>
              {preset.bitrateMbps > 12 && (
                <button
                  type="button"
                  onClick={() => patchOptions({ bitrateMbps: 12 })}
                  className="shrink-0 rounded-md border border-amber-400/45 bg-amber-400/20 px-2 py-0.5 text-[10px] font-semibold text-amber-100 hover:bg-amber-400/30"
                >
                  一键稳流 12M
                </button>
              )}
            </div>
          </div>
        )}

        {(state.canUpgradeRoute || state.linkHint) && (
          <div className="px-3 pt-2">
            <div
              className={`flex items-center justify-between gap-2 rounded-lg border px-2.5 py-1.5 text-[10px] ${
                state.canUpgradeRoute
                  ? "border-emerald-400/45 bg-emerald-500/12 text-emerald-100"
                  : "border-amber-400/40 bg-amber-500/12 text-amber-100"
              }`}
            >
              <span className="inline-flex min-w-0 items-center gap-1.5 font-medium">
                {state.canUpgradeRoute ? (
                  <Zap className="h-3 w-3 shrink-0 text-emerald-300" />
                ) : (
                  <AlertTriangle className="h-3 w-3 shrink-0 text-amber-300" />
                )}
                <span className="truncate" title={state.linkHint}>
                  {state.linkHint || "已打通更优直连路径，可立即切换至满帧画质"}
                </span>
              </span>
              {state.canUpgradeRoute && (
                <button
                  type="button"
                  disabled={upgradingRoute}
                  onClick={() => void handleUpgradeRoute()}
                  className="inline-flex shrink-0 items-center gap-1 rounded-md bg-emerald-400 px-2 py-0.5 text-[10px] font-bold text-slate-950 hover:bg-emerald-300 disabled:opacity-50"
                >
                  {upgradingRoute ? <Loader2 className="h-2.5 w-2.5 animate-spin" /> : null}
                  {upgradingRoute ? "切换中…" : "切回满帧"}
                </button>
              )}
            </div>
          </div>
        )}

        <div className="flex-1 space-y-3 overflow-y-auto px-3 py-3 text-slate-100">
          {/* Quick hero controls (1-click frequent actions) */}
          <div className="grid grid-cols-4 gap-2">
            <button
              type="button"
              onClick={() => void bridge.toggleSessionFullscreen().then(applySession).catch(reportSessionError)}
              title={`快捷切换全屏/窗口（${hotkeyLabel}）`}
              className={`flex flex-col items-center justify-center gap-0.5 rounded-xl border px-2 py-2 text-[11px] font-bold transition-colors ${
                isFullscreen
                  ? "border-sky-400 bg-sky-500/25 text-white"
                  : "border-slate-600/80 bg-slate-800/90 text-white hover:border-sky-400/70 hover:bg-slate-700/90"
              }`}
            >
              {isFullscreen ? <Minimize2 className="h-4 w-4 text-sky-300" /> : <Maximize2 className="h-4 w-4 text-sky-300" />}
              <span>{isFullscreen ? "退出全屏" : "进入全屏"}</span>
              <span className="font-mono text-[10px] font-medium text-slate-300">{hotkeyLabel}</span>
            </button>

            <button
              type="button"
              onClick={() => void bridge.toggleSessionMouseMode().then(applySession).catch(reportSessionError)}
              title="零断流秒切鼠标模式：桌面绝对 / 极速原生"
              className={`flex flex-col items-center justify-center gap-0.5 rounded-xl border px-2 py-2 text-[11px] font-bold transition-colors ${
                !preset.absoluteMouse
                  ? "border-emerald-400 bg-emerald-500/25 text-white"
                  : "border-slate-600/80 bg-slate-800/90 text-white hover:border-sky-400/70 hover:bg-slate-700/90"
              }`}
            >
              <MousePointer2 className="h-4 w-4 text-emerald-300" />
              <span>{preset.absoluteMouse ? "桌面绝对" : "极速原生"}</span>
              <span className="text-[10px] font-medium text-slate-300">点击秒切</span>
            </button>

            <button
              type="button"
              disabled={clipboardBusy || !state.agentConnected}
              onClick={() => void handleClipboardToggle(!state.clipboardSyncEnabled)}
              className={`flex flex-col items-center justify-center gap-0.5 rounded-xl border px-2 py-2 text-[11px] font-bold transition-colors disabled:opacity-45 ${
                state.clipboardSyncEnabled
                  ? "border-sky-400/80 bg-sky-500/20 text-white"
                  : "border-slate-600/80 bg-slate-800/90 text-slate-200 hover:text-white"
              }`}
            >
              <ClipboardCopy className="h-4 w-4 text-fuchsia-300" />
              <span>剪贴板同步</span>
              <span className="text-[10px] font-medium text-slate-300">{state.clipboardSyncEnabled ? "已开启" : "已暂停"}</span>
            </button>

            <button
              type="button"
              onClick={() => void bridge.disconnectSession()}
              className="flex flex-col items-center justify-center gap-0.5 rounded-xl border border-rose-400/60 bg-rose-500/20 px-2 py-2 text-[11px] font-bold text-rose-100 hover:bg-rose-500/30 hover:text-white"
            >
              <Unplug className="h-4 w-4" />
              <span>断开连接</span>
              <span className="text-[10px] font-medium text-rose-200">结束会话</span>
            </button>
          </div>

          {/* Section 1: display */}
          <div className="space-y-2 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
            <SectionTitle icon={<Monitor className="h-3.5 w-3.5 text-sky-400" />}>画面与窗口</SectionTitle>

            <div className="grid grid-cols-2 gap-2">
              <div>
                <div className="mb-1 flex items-center justify-between text-[11px] font-medium text-slate-300">
                  <span>显示模式</span>
                  <kbd
                    title={`当前全屏切换快捷键：${hotkeyLabel}`}
                    className="rounded border border-slate-600 bg-slate-900 px-1.5 font-mono text-[10px] text-slate-200"
                  >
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
                <div className="mb-1 text-[11px] font-medium text-slate-300">屏幕模式</div>
                <Segmented<StreamAppTarget>
                  value={preset.streamApp}
                  options={[
                    { value: "Virtual Display", label: "扩展虚拟屏" },
                    { value: "Desktop", label: "物理桌面" },
                  ]}
                  onChange={(streamApp) => patchOptions({ streamApp })}
                />
              </div>
            </div>

            <div>
              <div className="mb-1 flex items-center justify-between text-[11px] font-medium text-slate-300">
                <span>全屏切换快捷键</span>
                <span className="text-slate-300">Ctrl+Alt+B 开关工具箱 · Esc 收起</span>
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

            <div>
              <div className="mb-1 flex items-center justify-between text-[11px] font-medium text-slate-300">
                <span>分辨率策略</span>
                <span className="font-mono text-slate-200">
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
            </div>

            <div>
              <div className="mb-1 flex items-center justify-between text-[11px] font-medium text-slate-300">
                <span>固定分辨率快速选择</span>
                <button
                  type="button"
                  onClick={() => void bridge.fitSessionWindow().then(applySession).catch(reportSessionError)}
                  className="rounded border border-sky-400/60 bg-sky-500/20 px-2 py-0.5 text-[11px] font-semibold text-sky-100 hover:bg-sky-500/30"
                >
                  自适应当前窗口
                </button>
              </div>
              <div className="flex gap-1.5">
                {RESOLUTION_PRESETS.map((r) => (
                  <button
                    key={r.value}
                    type="button"
                    onClick={() => void bridge.setSessionResolutionMode("fixed", r.value).then(applySession).catch(reportSessionError)}
                    className={`flex-1 rounded-md border px-1.5 py-1 text-[11px] font-semibold ${
                      preset.resolutionMode === "fixed" && preset.resolution === r.value
                        ? "border-sky-400 bg-sky-400 text-slate-950 font-bold"
                        : "border-slate-600/80 bg-slate-800/90 text-slate-200 hover:border-slate-400 hover:text-white"
                    }`}
                  >
                    {r.label}
                  </button>
                ))}
              </div>
            </div>

            <div className="grid grid-cols-[1fr_auto] gap-2">
              <div>
                <div className="mb-1 flex items-center justify-between text-[11px] font-medium text-slate-300">
                  <span>刷新率</span>
                  {state.clientDisplayRefreshHz && (
                    <span className="font-mono text-sky-300">
                      本机 {state.clientDisplayRefreshHz}Hz · 推荐{" "}
                      {state.clientDisplayRefreshHz <= 65
                        ? 60
                        : state.clientDisplayRefreshHz >= 138 && state.clientDisplayRefreshHz <= 155
                          ? 144
                          : state.clientDisplayRefreshHz >= 115
                            ? 120
                            : 60}
                    </span>
                  )}
                </div>
                <div className="flex gap-1.5">
                  {FPS_PRESETS.map((fps) => {
                    const matchedFps = !state.clientDisplayRefreshHz
                      ? null
                      : state.clientDisplayRefreshHz <= 65
                        ? 60
                        : state.clientDisplayRefreshHz >= 138 && state.clientDisplayRefreshHz <= 155
                          ? 144
                          : state.clientDisplayRefreshHz >= 115
                            ? 120
                            : 60;
                    const isMatched = matchedFps === fps;
                    return (
                      <button
                        key={fps}
                        type="button"
                        title={isMatched ? "与当前显示器刷新率 1:1 同步，鼠标滑动最顺滑" : undefined}
                        onClick={() => patchOptions({ fps })}
                        className={`flex-1 rounded-md border px-1.5 py-1 text-[11px] font-semibold ${
                          preset.fps === fps
                            ? "border-sky-400 bg-sky-400 text-slate-950 font-bold"
                            : isMatched
                              ? "border-sky-400/60 bg-slate-800/90 text-sky-200 hover:text-white"
                              : "border-slate-600/80 bg-slate-800/90 text-slate-200 hover:text-white"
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
                  value={preset.codec}
                  onChange={(e) => patchOptions({ codec: e.target.value as StreamPreset["codec"] })}
                  className="h-[30px] rounded-md border border-slate-600 bg-slate-800 px-2 text-[11px] font-semibold text-white"
                >
                  <option value="hevc">H.265</option>
                  <option value="h264">H.264</option>
                  <option value="av1">AV1</option>
                </select>
              </div>
            </div>

            <div>
              <div className="mb-1 flex items-center justify-between text-[11px] font-medium text-slate-300">
                <span>码率</span>
                <span className="font-mono font-bold text-white">{draftBitrate ?? preset.bitrateMbps} Mbps</span>
              </div>
              <input
                type="range"
                min={4}
                max={80}
                step={1}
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

          {/* Section 2: feel & audio */}
          <div className="space-y-2 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
            <SectionTitle icon={<Zap className="h-3.5 w-3.5 text-amber-300" />}>手感与音频</SectionTitle>

            <div className="grid grid-cols-2 gap-2">
              <Toggle
                checked={preset.lowLatency}
                onChange={(lowLatency) => patchOptions({ lowLatency })}
                label="极速低延迟"
                hint="直连零排队渲染"
                title="25ms 内直连或 15ms 内局域网中继启用 --no-vsync --no-frame-pacing 零缓冲；跨网波动或关闭时自动开启 VSync+帧平滑"
              />
              <Toggle
                checked={preset.muteHostAudio}
                onChange={(muteHostAudio) => patchOptions({ muteHostAudio })}
                label="被控端静音"
                hint="仅本地出声"
              />
              <Toggle
                checked={preset.showPerfOverlay}
                onChange={(showPerfOverlay) => patchOptions({ showPerfOverlay })}
                label="性能浮层"
                hint="实时延迟/码率"
              />
              <Toggle
                checked={preset.adaptiveRelayCap}
                onChange={(adaptiveRelayCap) => patchOptions({ adaptiveRelayCap })}
                label="原画稳流"
                hint="不降分辨率，自动稳码率"
              />
            </div>

            <Toggle
              checked={Boolean(preset.yuv444)}
              onChange={(yuv444) => patchOptions({ yuv444 })}
              label="原彩文本 4:4:4"
              hint="代码/文字锐利原彩（需双方硬件支持，中继/丢包自动切回 4:2:0）"
            />

            <Toggle
              checked={preset.localCursor === true}
              disabled={!preset.absoluteMouse}
              onChange={(localCursor) =>
                void bridge.toggleSessionLocalCursor(localCursor).then(applySession).catch(reportSessionError)
              }
              label="弱网双光标兜底（可能产生拖影）"
              hint={
                preset.absoluteMouse
                  ? "默认关闭以消除鼠标拖影/重影；仅在极端断流画面卡死时开启辅助定位"
                  : "仅在「桌面绝对」鼠标模式下生效"
              }
            />

            <div>
              <div className="mb-1 flex items-center justify-between gap-2 text-[11px] font-medium text-slate-300">
                <span>鼠标模式（零断流秒切）</span>
                <span className="truncate text-slate-300">
                  {preset.absoluteMouse
                    ? "桌面绝对（单光标无拖影，自由移出窗口）"
                    : "极速原生（Raw Input · Ctrl+Alt+Shift+Z 释放指针）"}
                </span>
              </div>
              <Segmented<"absolute" | "relative">
                value={preset.absoluteMouse ? "absolute" : "relative"}
                options={[
                  { value: "absolute", label: "桌面绝对" },
                  { value: "relative", label: "极速原生 (高刷/零漂移)" },
                ]}
                onChange={(m) =>
                  void bridge.toggleSessionMouseMode(m === "absolute").then(applySession).catch(reportSessionError)
                }
              />
            </div>

            <div>
              <div className="mb-1 flex items-center gap-1 text-[11px] font-medium text-slate-300">
                <Keyboard className="h-3 w-3" /> 系统键捕获
              </div>
              <Segmented<SystemKeyCaptureMode>
                value={preset.captureSystemKeys}
                options={[
                  { value: "fullscreen", label: "仅全屏" },
                  { value: "always", label: "始终" },
                  { value: "never", label: "关闭" },
                ]}
                onChange={(captureSystemKeys) => patchOptions({ captureSystemKeys })}
              />
            </div>

            <button
              type="button"
              onClick={() => void bridge.switchSessionOfficeMode().catch(reportSessionError)}
              className="flex w-full items-center justify-center gap-1.5 rounded-lg border border-emerald-400/60 bg-emerald-500/20 px-2.5 py-2 text-[12px] font-bold text-emerald-100 hover:bg-emerald-500/30"
            >
              <MousePointer2 className="h-3.5 w-3.5" />
              切换轻办公模式
            </button>
          </div>

          {/* Section 3: quick actions + Stage 2 live controls */}
          <div className="space-y-2 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
            <SectionTitle icon={<Gauge className="h-3.5 w-3.5 text-slate-300" />}>快捷操作</SectionTitle>
            <div className="flex flex-wrap gap-1.5">
              <button
                type="button"
                onClick={() => void bridge.toggleSessionFullscreen().then(applySession).catch(reportSessionError)}
                className="inline-flex items-center gap-1 rounded-md border border-sky-400/60 bg-sky-500/20 px-2.5 py-1 text-[11px] font-semibold text-sky-100 hover:bg-sky-500/30"
                title={`快捷切换全屏/窗口（${hotkeyLabel}）`}
              >
                {isFullscreen ? <Minimize2 className="h-3.5 w-3.5" /> : <Maximize2 className="h-3.5 w-3.5" />}
                {isFullscreen ? "退出全屏" : "切换全屏"} ({hotkeyLabel})
              </button>
              <button
                type="button"
                disabled={busy || !state.agentConnected}
                onClick={() => void handleSystemAction("repair_ime")}
                title="已自动禁止本机输入法弹窗左上角漂移；如对方电脑中文输入法卡死，可点此一键重置远端输入法服务"
                className="inline-flex items-center gap-1 rounded-md border border-slate-600 bg-slate-800 px-2.5 py-1 text-[11px] font-medium text-slate-100 hover:bg-slate-700 hover:text-white disabled:opacity-45"
              >
                <Keyboard className="h-3.5 w-3.5 text-emerald-300" /> 修复输入法
              </button>
              <button
                type="button"
                onClick={() => void bridge.sendSessionHotkey("mouse")}
                className="inline-flex items-center gap-1 rounded-md border border-slate-600 bg-slate-800 px-2.5 py-1 text-[11px] font-medium text-slate-100 hover:bg-slate-700 hover:text-white"
              >
                <Crosshair className="h-3.5 w-3.5" /> 切换鼠标锁定
              </button>
              <button
                type="button"
                onClick={() => void bridge.sendSessionHotkey("perf")}
                className="inline-flex items-center gap-1 rounded-md border border-slate-600 bg-slate-800 px-2.5 py-1 text-[11px] font-medium text-slate-100 hover:bg-slate-700 hover:text-white"
              >
                <AudioLines className="h-3.5 w-3.5" /> 性能监控
              </button>
              <button
                type="button"
                onClick={() => void bridge.focusSessionRemote()}
                className="inline-flex items-center gap-1 rounded-md border border-slate-600 bg-slate-800 px-2.5 py-1 text-[11px] font-medium text-slate-100 hover:bg-slate-700 hover:text-white"
              >
                <Wifi className="h-3.5 w-3.5" /> 回到远程窗口
              </button>
              <button
                type="button"
                onClick={() => void bridge.disconnectSession()}
                className="inline-flex items-center gap-1 rounded-md border border-rose-400/60 bg-rose-500/20 px-2.5 py-1 text-[11px] font-semibold text-rose-100 hover:bg-rose-500/30"
              >
                <Unplug className="h-3.5 w-3.5" /> 断开
              </button>
            </div>
          </div>

          {/* Section 4: multi-monitor switching */}
          <div className="space-y-2 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
            <div className="flex items-center justify-between">
              <SectionTitle icon={<Layers className="h-3.5 w-3.5 text-sky-400" />}>屏幕切换</SectionTitle>
              <button
                type="button"
                disabled={busy || !state.agentConnected}
                onClick={() => void handleRefreshDisplays()}
                className="inline-flex items-center gap-1 rounded-md border border-slate-600 bg-slate-800 px-2 py-0.5 text-[11px] font-medium text-slate-200 hover:bg-slate-700 hover:text-white disabled:opacity-45"
              >
                <RefreshCw className={`h-3 w-3 ${busy ? "animate-spin" : ""}`} /> 刷新
              </button>
            </div>

            {!state.agentConnected ? (
              <div className="rounded-lg border border-dashed border-slate-600 bg-slate-900/70 px-2.5 py-2 text-[11px] text-slate-300">
                远控增强服务未就绪，暂不支持切换被控端显示器
              </div>
            ) : state.displays.length === 0 ? (
              <div className="rounded-lg border border-dashed border-slate-600 bg-slate-900/70 px-2.5 py-2 text-[11px] text-slate-300">
                未读取到被控端显示器，请点击刷新
              </div>
            ) : (
              <div className="flex flex-wrap gap-1.5">
                {state.displays.map((display) => {
                  const selected = display.id === state.selectedDisplayId;
                  return (
                    <button
                      key={display.id}
                      type="button"
                      disabled={busy}
                      onClick={() => void handleSelectDisplay(display.id)}
                      className={`inline-flex items-center gap-1.5 rounded-md border px-2.5 py-1 text-[11px] transition-colors disabled:opacity-50 ${
                        selected
                          ? "border-sky-400 bg-sky-400 text-slate-950 font-bold"
                          : "border-slate-600 bg-slate-800 text-slate-100 hover:border-slate-400 hover:text-white"
                      }`}
                    >
                      <Monitor className="h-3.5 w-3.5" />
                      <span className="font-semibold">
                        {display.isPrimary ? "主屏" : display.isVirtual ? "虚拟屏" : `屏 ${display.index + 1}`}
                      </span>
                      <span className={selected ? "text-slate-900" : "text-slate-300"}>
                        {display.width}x{display.height}
                      </span>
                    </button>
                  );
                })}
              </div>
            )}
          </div>

          {/* Section 5: hardware privacy & audio */}
          <div className="space-y-2 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
            <SectionTitle icon={<Lock className="h-3.5 w-3.5 text-emerald-300" />}>硬件隐私与声音</SectionTitle>
            <div className="grid grid-cols-2 gap-2">
              <Toggle
                checked={state.hostMuted}
                onChange={(next) => void handleHostMute(next)}
                label="被控静音"
                hint={state.agentConnected ? "被控端扬声器主静音" : "本机静音（增强服务未就绪）"}
              />
              <Toggle
                checked={state.privacyActive}
                onChange={(next) => void handlePrivacy(next)}
                disabled={!state.agentConnected || !state.privacySupported}
                title="被控端物理屏全黑，仅远程可见真实桌面；在被控端按 Ctrl+Alt+Shift+P 可立即恢复显示"
                label="防窥隐私屏"
                hint={
                  !state.agentConnected
                    ? "需要被控端增强服务就绪"
                    : state.privacySupported
                      ? "对方物理屏黑屏，本机 Ctrl+Alt+Shift+P 可救援"
                      : "仅支持 Windows 被控端"
                }
              />
              <Toggle
                checked={state.autoLockOnDisconnect}
                onChange={(next) => void handleAutoLock(next)}
                label="断开后自动锁屏"
                hint="会话结束时锁定被控端"
              />
            </div>
          </div>

          {/* Section 6: remote system actions */}
          <div className="space-y-2 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
            <SectionTitle icon={<Power className="h-3.5 w-3.5 text-amber-300" />}>远程系统操作</SectionTitle>
            <div className="flex flex-wrap gap-1.5">
              {SYSTEM_ACTION_ORDER.map((action) => {
                const guarded = action === "reboot" || action === "shutdown";
                const armed = pendingConfirm === action;
                const disabled = busy || !state.agentConnected;
                return (
                  <button
                    key={action}
                    type="button"
                    disabled={disabled}
                    onClick={() => void handleSystemAction(action)}
                    className={`inline-flex items-center gap-1 rounded-md border px-2.5 py-1 text-[11px] font-semibold transition-colors disabled:opacity-45 ${
                      armed
                        ? "border-rose-400 bg-rose-500/35 text-white"
                        : guarded
                          ? "border-rose-400/60 bg-rose-500/20 text-rose-100 hover:bg-rose-500/30"
                          : "border-slate-600 bg-slate-800 text-slate-100 hover:bg-slate-700 hover:text-white"
                    }`}
                  >
                    {guarded ? <Power className="h-3.5 w-3.5" /> : action === "lock" ? <Lock className="h-3.5 w-3.5" /> : <Monitor className="h-3.5 w-3.5" />}
                    {armed ? `确认${SYSTEM_ACTION_LABELS[action]}?` : SYSTEM_ACTION_LABELS[action]}
                  </button>
                );
              })}
            </div>
          </div>

          {/* Stage 3: clipboard sync + file transfer */}
          <div className="space-y-2 rounded-xl border border-slate-700/90 bg-[#152033] p-2.5">
            <div className="flex items-center justify-between">
              <SectionTitle icon={<ClipboardCopy className="h-3.5 w-3.5 text-fuchsia-300" />}>
                剪贴板与文件快传
              </SectionTitle>
              <span
                className={`rounded-full border px-2 py-0.5 text-[11px] font-semibold ${clipboardStatusBadge(state).className}`}
                title={state.clipboardError || undefined}
              >
                {clipboardStatusBadge(state).text}
              </span>
            </div>

            {!state.agentConnected ? (
              <div className="rounded-lg border border-dashed border-slate-600 bg-slate-900/70 px-2.5 py-2 text-[11px] text-slate-300">
                远控增强服务未就绪，暂不支持文件与剪贴板通道
              </div>
            ) : (
              <>
                <div className="flex items-center gap-1.5">
                  <button
                    type="button"
                    disabled={clipboardBusy}
                    onClick={() => void handleClipboardToggle(!state.clipboardSyncEnabled)}
                    className={`inline-flex flex-1 items-center justify-center gap-1.5 rounded-md border px-2.5 py-1.5 text-[11px] font-semibold transition-colors disabled:opacity-50 ${
                      state.clipboardSyncEnabled
                        ? "border-sky-400/70 bg-sky-500/20 text-sky-100"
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
                    className="inline-flex items-center gap-1 rounded-md border border-slate-600 bg-slate-800 px-2.5 py-1.5 text-[11px] font-semibold text-slate-100 hover:bg-slate-700 hover:text-white disabled:opacity-45"
                  >
                    {clipboardBusy ? (
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    ) : (
                      <RefreshCw className="h-3.5 w-3.5" />
                    )}
                    立即同步
                  </button>
                </div>

                {state.clipboardError && (
                  <div className="rounded-lg border border-amber-400/50 bg-amber-500/15 px-2.5 py-1.5 text-[11px] text-amber-100">
                    {state.clipboardError}
                  </div>
                )}

                {state.transfers.length > 0 && (
                  <div className="max-h-32 space-y-1.5 overflow-y-auto">
                    {state.transfers.map((task) => (
                      <TransferRow key={task.id} task={task} />
                    ))}
                  </div>
                )}

                <div className="flex flex-wrap gap-1.5">
                  <button
                    type="button"
                    onClick={() =>
                      void bridge
                        .pickAndUploadSessionFiles()
                        .then((tasks) => {
                          if (tasks.length > 0) showBanner(true, `已上传 ${tasks.length} 个文件`);
                        })
                        .catch((err) => showBanner(false, err instanceof Error ? err.message : String(err)))
                    }
                    className="inline-flex items-center gap-1 rounded-md border border-slate-600 bg-slate-800 px-2.5 py-1 text-[11px] font-semibold text-slate-100 hover:bg-slate-700 hover:text-white"
                  >
                    <Upload className="h-3.5 w-3.5" /> 选择文件上传
                  </button>
                  <button
                    type="button"
                    onClick={() => setFileDrawerOpen((open) => !open)}
                    className={`inline-flex items-center gap-1 rounded-md border px-2.5 py-1 text-[11px] font-semibold ${
                      fileDrawerOpen
                        ? "border-sky-400/70 bg-sky-500/20 text-sky-100"
                        : "border-slate-600 bg-slate-800 text-slate-100 hover:bg-slate-700 hover:text-white"
                    }`}
                  >
                    <FolderOpen className="h-3.5 w-3.5" />
                    {fileDrawerOpen ? "收起文件管理" : "展开文件管理"}
                  </button>
                </div>

                {fileDrawerOpen && <FileBrowser bridge={bridge} notifyError={(msg) => showBanner(false, msg)} />}

                <div className="rounded-lg border border-dashed border-slate-600 bg-slate-900/70 px-2.5 py-1.5 text-[11px] text-slate-300">
                  直接拖放文件到悬浮条即可上传；超过 50 MiB 的剪贴板文件请使用上方文件管理。
                </div>
              </>
            )}
          </div>
        </div>

        {state.liveMetrics && (
          <div className="flex flex-wrap items-center justify-between gap-1.5 border-t border-slate-700/90 bg-[#131e33] px-3 py-1.5 text-[11px]">
            <div className="flex flex-wrap items-center gap-1.5">
              <span
                className={`inline-flex items-center gap-1 rounded-full border px-2 py-0.5 font-semibold ${
                  state.liveMetrics.softwareDecoder
                    ? "border-rose-400/60 bg-rose-500/20 text-rose-100"
                    : "border-emerald-400/50 bg-emerald-500/20 text-emerald-100"
                }`}
                title={
                  state.liveMetrics.softwareDecoder
                    ? "当前解码回退到了 CPU 软解，建议在上方切换为 H.265 或 H.264 编码器以恢复 GPU 硬件解码"
                    : "已启用 GPU 硬件加速解码"
                }
              >
                <Cpu className="h-3 w-3" />
                {state.liveMetrics.decoderName || (state.liveMetrics.softwareDecoder ? "软件解码" : "硬件解码")}
              </span>
              {state.liveMetrics.activeCodec && (
                <span className="rounded border border-slate-600 bg-slate-800 px-1.5 py-0.5 font-mono text-slate-100">
                  {state.liveMetrics.activeCodec}
                </span>
              )}
              {state.liveMetrics.packetSize ? (
                <span className="rounded border border-slate-600 bg-slate-800 px-1.5 py-0.5 font-mono text-slate-200">
                  MTU {state.liveMetrics.packetSize}B
                </span>
              ) : null}
              <span className="rounded border border-slate-600 bg-slate-800 px-1.5 py-0.5 text-slate-200">
                {state.liveMetrics.vsyncPacing ? "VSync 平滑" : "低延迟直出"}
              </span>
            </div>
            {state.liveMetrics.networkWarnings > 0 && (
              <span className="inline-flex items-center gap-1 rounded-full border border-amber-400/60 bg-amber-500/20 px-2 py-0.5 font-semibold text-amber-100">
                <AlertTriangle className="h-3 w-3" />
                链路抖动 ×{state.liveMetrics.networkWarnings}
              </span>
            )}
          </div>
        )}

        <div className="flex items-center justify-between border-t border-slate-700/90 bg-[#0d1525] px-3 py-1.5 text-[11px] text-slate-300">
          <span className="inline-flex items-center gap-1 font-mono text-slate-200">
            <Radio className="h-3 w-3 text-sky-400" />
            {state.resolvedApp === "Virtual Display" ? "扩展虚拟屏" : "物理桌面"} ·{" "}
            {state.effectivePreset.resolution.replace("x", "×")} · {state.effectivePreset.fps}FPS ·{" "}
            {state.effectivePreset.bitrateMbps}M · {state.effectivePreset.codec.toUpperCase()}
            {state.effectivePreset.yuv444 ? " 4:4:4" : ""}
          </span>
          <span className="inline-flex items-center gap-1 font-semibold text-slate-200">
            {preset.lowLatency ? <Zap className="h-3 w-3 text-amber-300" /> : <MonitorOff className="h-3 w-3" />}
            {preset.lowLatency ? "低延迟开" : "低延迟关"}
          </span>
        </div>
      </div>
    </div>
  );
}
