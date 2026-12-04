import { useEffect, useMemo, useRef, useState } from "react";
import {
  ArrowDownToLine,
  ChevronDown,
  ChevronLeft,
  ChevronUp,
  Cpu,
  Edit3,
  EyeOff,
  File as FileIcon,
  Folder,
  FolderOpen,
  Info,
  KeyRound,
  Loader2,
  Lock,
  Monitor,
  MonitorPlay,
  MousePointer2,
  Power,
  RefreshCw,
  Search,
  SlidersHorizontal,
  Sparkles,
  Star,
  Trash2,
  Upload,
  Wifi,
  WifiOff,
  X,
} from "lucide-react";
import { getBridge } from "../bridge";
import {
  QUALITY_PROFILES,
  applyQualityProfile,
  detectQualityProfile,
  type QualityProfileId,
} from "../../electron/services/streamOptions";
import type {
  ConnectDeviceResult,
  ConnectProgressEvent,
  DeviceInfo,
  RemoteFileListing,
  ResolutionMode,
  StreamPreset,
  StreamQualitySummary,
  TransferTaskItem,
} from "../../electron/types";
import type { ConnectOptions } from "../../electron/preload";

type ConnectMode = "connect" | "stream" | "rustdesk" | "transfer";

interface PasswordPrompt {
  device: DeviceInfo;
  mode: ConnectMode;
  message: string;
  retryAfterSec?: number;
}

const MODE_LABELS: Record<ConnectMode, string> = {
  connect: "高清远控",
  stream: "高清远控",
  rustdesk: "轻办公模式",
  transfer: "极速文件传输",
};

function formatConnectRoute(routeType?: string, latencyMs?: number | null): string {
  const r = (routeType || "").toLowerCase();
  const base =
    r === "lan_direct"
      ? "局域网直连"
      : r === "ipv6_direct"
        ? "IPv6 直连"
        : r.startsWith("relay")
          ? "私有中继"
          : r === "p2p"
            ? "极速直连"
            : r === "local"
              ? "局域网"
              : "";
  if (!base) return "";
  return latencyMs != null ? `${base} · ${Math.round(latencyMs)}ms` : base;
}

interface ThumbnailState {
  status: "loading" | "ready" | "error";
  dataUrl?: string;
  capturedAt?: number;
  error?: string;
}

const QUALITY_BADGES: Record<StreamQualitySummary["level"], { label: string; className: string }> = {
  good: { label: "流畅", className: "text-emerald-300" },
  fair: { label: "一般", className: "text-amber-300" },
  poor: { label: "卡顿", className: "text-rose-300" },
};

/** Measured numbers for the device card: frame drops, network/host RTT, decode time. */
function formatQualityDetail(q: StreamQualitySummary): string {
  const drop = (q.networkDropPercent ?? 0) + (q.jitterDropPercent ?? 0);
  const parts = [`丢帧 ${drop.toFixed(1)}%`];
  if (q.networkLatencyMs != null) parts.push(`网络 ${Math.round(q.networkLatencyMs)} ms`);
  if (q.hostLatencyAvgMs != null && q.hostLatencyAvgMs >= 10) {
    parts.push(`主机 ${Math.round(q.hostLatencyAvgMs)} ms`);
  }
  if (q.decodeMs != null) parts.push(`解码 ${q.decodeMs.toFixed(1)} ms`);
  return parts.join(" · ");
}

interface DevicesViewProps {
  devices: DeviceInfo[];
  selfDeviceId: string;
  preset: StreamPreset;
  /** Last measured stream quality per device id. */
  streamQuality?: Record<string, StreamQualitySummary>;
  onUpdatePreset: (preset: StreamPreset) => Promise<void>;
  onConnect: (device: DeviceInfo, opts?: ConnectOptions) => Promise<ConnectDeviceResult>;
  onStream: (device: DeviceInfo, opts?: ConnectOptions) => Promise<ConnectDeviceResult>;
  onRustDesk: (device: DeviceInfo, opts?: ConnectOptions) => Promise<ConnectDeviceResult>;
  onWake: (device: DeviceInfo) => Promise<void>;
  onUpdateDevice: (
    deviceId: string,
    patch: Partial<Pick<DeviceInfo, "name" | "mac_address" | "broadcast_ip" | "visibility">>,
  ) => Promise<void>;
  onDeleteDevice: (deviceId: string) => Promise<void>;
  onRefresh: () => Promise<void>;
  notify: (msg: string) => void;
}

const PINNED_STORAGE_KEY = "silkwarp.pinnedDevices.v1";

function loadPinnedIds(): string[] {
  try {
    const raw = window.localStorage.getItem(PINNED_STORAGE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed.filter((x): x is string => typeof x === "string") : [];
  } catch {
    return [];
  }
}

function savePinnedIds(ids: string[]): void {
  try {
    window.localStorage.setItem(PINNED_STORAGE_KEY, JSON.stringify(ids));
  } catch {
    // ignore storage quota errors
  }
}

/**
 * `dragenter`/`dragover` expose the payload only through `types`; `files` is
 * empty until `drop`, and some sources omit the `Files` entry entirely.
 */
function isFileDrag(data: DataTransfer | null): boolean {
  if (!data) return false;
  if (data.files.length > 0) return true;
  return Array.from(data.types).includes("Files");
}

export function DevicesView({
  devices,
  selfDeviceId,
  preset,
  streamQuality,
  onUpdatePreset,
  onConnect,
  onStream,
  onRustDesk,
  onWake,
  onUpdateDevice,
  onDeleteDevice,
  onRefresh,
  notify,
}: DevicesViewProps) {
  const [connectingId, setConnectingId] = useState<string>("");
  const [showPresetDrawer, setShowPresetDrawer] = useState(false);
  const [detailTarget, setDetailTarget] = useState<DeviceInfo | null>(null);
  const [editTarget, setEditTarget] = useState<DeviceInfo | null>(null);
  const [editName, setEditName] = useState("");
  const [editMac, setEditMac] = useState("");
  const [editVis, setEditVis] = useState<"team" | "private">("team");
  const [passwordPrompt, setPasswordPrompt] = useState<PasswordPrompt | null>(null);
  const [passwordDraft, setPasswordDraft] = useState("");
  const [rememberPassword, setRememberPassword] = useState(true);
  const [passwordError, setPasswordError] = useState("");
  const [retryCountdown, setRetryCountdown] = useState(0);
  const [submittingPassword, setSubmittingPassword] = useState(false);

  const bridge = useMemo(() => getBridge(), []);
  const [localDisplayRes, setLocalDisplayRes] = useState("");
  const [localDisplayRefreshHz, setLocalDisplayRefreshHz] = useState<number | null>(null);
  const [searchQuery, setSearchQuery] = useState("");
  const [pinnedIds, setPinnedIds] = useState<string[]>(() => loadPinnedIds());
  const [connectProgress, setConnectProgress] = useState<ConnectProgressEvent | null>(null);
  const [connectStartedAt, setConnectStartedAt] = useState<number>(0);
  const [connectElapsedMs, setConnectElapsedMs] = useState<number>(0);
  const [connectOverlayHidden, setConnectOverlayHidden] = useState(false);
  const [transferDevice, setTransferDevice] = useState<DeviceInfo | null>(null);
  const [transferToken, setTransferToken] = useState("");
  const [transferPort, setTransferPort] = useState(19580);
  const [transferListing, setTransferListing] = useState<RemoteFileListing | null>(null);
  const [transferBusy, setTransferBusy] = useState(false);
  const [transferError, setTransferError] = useState("");
  const [transferTasks, setTransferTasks] = useState<TransferTaskItem[]>([]);
  const [transferDragActive, setTransferDragActive] = useState(false);
  const [confirmDeleteDeviceId, setConfirmDeleteDeviceId] = useState<string>("");
  const [thumbnails, setThumbnails] = useState<Record<string, ThumbnailState>>({});
  const thumbnailFetchedAtRef = useRef<Record<string, number>>({});
  const transferDragDepth = useRef(0);
  const confirmDeleteTimerRef = useRef<number | null>(null);

  async function refreshThumbnail(device: DeviceInfo, force = false): Promise<void> {
    if (!device.online || device.id === selfDeviceId) return;
    const now = Date.now();
    const lastFetched = thumbnailFetchedAtRef.current[device.id] ?? 0;
    if (!force && now - lastFetched < 20_000) return;
    thumbnailFetchedAtRef.current[device.id] = now;
    setThumbnails((prev) => ({
      ...prev,
      [device.id]: { ...prev[device.id], status: "loading" },
    }));
    try {
      const res = await bridge.fetchDeviceThumbnail(device);
      if (res.ok && res.dataUrl) {
        setThumbnails((prev) => ({
          ...prev,
          [device.id]: {
            status: "ready",
            dataUrl: res.dataUrl,
            capturedAt: res.capturedAt ?? Date.now(),
          },
        }));
      } else {
        setThumbnails((prev) => ({
          ...prev,
          [device.id]: {
            status: "error",
            error: res.error || "capture_failed",
          },
        }));
      }
    } catch {
      setThumbnails((prev) => ({
        ...prev,
        [device.id]: { status: "error", error: "capture_failed" },
      }));
    }
  }

  const onlineRemoteKey = useMemo(
    () =>
      devices
        .filter((d) => d.online && d.id !== selfDeviceId)
        .map((d) => `${d.id}:${d.mesh_ip}:${d.apollo_ready ? 1 : 0}`)
        .join("|"),
    [devices, selfDeviceId],
  );

  useEffect(() => {
    if (connectingId) return;
    const targets = devices
      .filter((d) => d.online && d.id !== selfDeviceId && d.apollo_ready)
      .slice(0, 4);
    if (targets.length === 0) return;
    let cancelled = false;
    const queue = [...targets];
    const workerCount = Math.min(2, queue.length);
    void Promise.all(
      Array.from({ length: workerCount }, async () => {
        while (!cancelled && queue.length > 0) {
          const next = queue.shift();
          if (!next) return;
          await refreshThumbnail(next, false);
        }
      }),
    );
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [onlineRemoteKey]);

  useEffect(() => {
    void bridge.getLocalDisplayResolution().then(setLocalDisplayRes).catch(() => {});
    void bridge.getLocalDisplayRefreshHz().then(setLocalDisplayRefreshHz).catch(() => {});
    return bridge.onConnectProgress((ev) => {
      if (ev && ev.step <= 1) {
        setConnectOverlayHidden(false);
        setConnectStartedAt(Date.now());
        setConnectElapsedMs(0);
      } else if (!ev) {
        setConnectStartedAt(0);
        setConnectElapsedMs(0);
      }
      setConnectProgress(ev);
    });
  }, [bridge]);

  useEffect(() => {
    if (!connectProgress || !connectStartedAt) return;
    const timer = window.setInterval(() => {
      setConnectElapsedMs(Math.max(0, Date.now() - connectStartedAt));
    }, 100);
    return () => window.clearInterval(timer);
  }, [connectProgress, connectStartedAt]);

  function togglePinDevice(deviceId: string) {
    setPinnedIds((prev) => {
      const next = prev.includes(deviceId)
        ? prev.filter((id) => id !== deviceId)
        : [deviceId, ...prev];
      savePinnedIds(next);
      return next;
    });
  }

  useEffect(() => {
    return () => {
      if (confirmDeleteTimerRef.current !== null) window.clearTimeout(confirmDeleteTimerRef.current);
    };
  }, []);

  useEffect(() => {
    if (!detailTarget && !editTarget && !transferDevice && !passwordPrompt) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (passwordPrompt && !submittingPassword) {
        closePasswordPrompt();
      } else if (editTarget) {
        setEditTarget(null);
      } else if (detailTarget) {
        setDetailTarget(null);
      } else if (transferDevice) {
        closeTransferModal();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [detailTarget, editTarget, transferDevice, passwordPrompt, submittingPassword]);

  function updatePresetSafe(next: StreamPreset) {
    void onUpdatePreset(next).catch((err) => notify(err instanceof Error ? err.message : String(err)));
  }

  function handleDeleteDeviceClick(device: DeviceInfo) {
    if (confirmDeleteTimerRef.current !== null) window.clearTimeout(confirmDeleteTimerRef.current);
    if (confirmDeleteDeviceId === device.id) {
      setConfirmDeleteDeviceId("");
      void onDeleteDevice(device.id)
        .then(() => notify(`已移除设备「${device.name}」`))
        .catch((err) => notify(err instanceof Error ? err.message : String(err)));
      return;
    }
    setConfirmDeleteDeviceId(device.id);
    confirmDeleteTimerRef.current = window.setTimeout(() => {
      setConfirmDeleteDeviceId("");
    }, 4000);
  }

  useEffect(() => {
    if (retryCountdown <= 0) return;
    const timer = setInterval(() => {
      setRetryCountdown((cur) => Math.max(0, cur - 1));
    }, 1000);
    return () => clearInterval(timer);
  }, [retryCountdown]);

  function openEdit(d: DeviceInfo) {
    setEditTarget(d);
    setEditName(d.name);
    setEditMac(d.mac_address);
    setEditVis(d.visibility);
  }

  function closePasswordPrompt() {
    setPasswordPrompt(null);
    setPasswordDraft("");
    setPasswordError("");
    setRetryCountdown(0);
  }

  /**
   * Runs a connect action, funnelling `needsPassword` results into the modal
   * and re-submitting the exact same action once a password is entered.
   */
  async function runConnectAction(mode: ConnectMode, d: DeviceInfo, opts?: ConnectOptions): Promise<void> {
    const invoke =
      mode === "rustdesk" ? onRustDesk : mode === "stream" ? onStream : onConnect;
    setConnectingId(d.id);
    if (mode === "connect" || mode === "stream") {
      setConnectOverlayHidden(false);
      setConnectStartedAt(Date.now());
      setConnectElapsedMs(0);
      setConnectProgress({
        deviceId: d.id,
        deviceName: d.name,
        stage: "connecting",
        step: 1,
        totalSteps: 3,
        title: `正在连接 ${d.name}`,
        detail: "正在并行建立高速加密通道…",
        routeType: d.route_type,
        latencyMs: d.latency_ms,
      });
    }
    try {
      const res = await invoke(d, opts);
      if (res?.needsPassword) {
        setConnectProgress(null);
        setPasswordPrompt({
          device: d,
          mode,
          message: res.message || "此电脑需要访问密码",
          retryAfterSec: res.retryAfterSec,
        });
        setPasswordDraft(opts?.password ?? "");
        // A first-time prompt is expected, not an error; only surface the
        // server message when a password was actually rejected.
        setPasswordError(opts?.password ? res.message || "访问密码错误" : "");
        setRetryCountdown(res.retryAfterSec ?? 0);
        return;
      }
      if (res?.message) notify(res.message);
      if (res?.ok) {
        closePasswordPrompt();
        if (mode !== "connect" && mode !== "stream") {
          setConnectProgress(null);
        } else {
          window.setTimeout(() => {
            setConnectProgress((cur) => (cur?.deviceId === d.id ? null : cur));
          }, 2600);
        }
      } else {
        setConnectProgress(null);
      }
    } catch (err) {
      setConnectProgress(null);
      notify(err instanceof Error ? err.message : String(err));
    } finally {
      setConnectingId("");
    }
  }

  async function handleConnect(d: DeviceInfo) {
    await runConnectAction("connect", d);
  }

  async function submitPassword(e: React.FormEvent) {
    e.preventDefault();
    if (!passwordPrompt || submittingPassword || retryCountdown > 0) return;
    const password = passwordDraft.trim();
    if (!password) {
      setPasswordError("请输入访问密码或临时密码");
      return;
    }
    setSubmittingPassword(true);
    setPasswordError("");
    try {
      const { device, mode } = passwordPrompt;
      if (mode === "transfer") {
        await openTransferModal(device, { password, rememberPassword });
        return;
      }
      const invoke = mode === "rustdesk" ? onRustDesk : mode === "stream" ? onStream : onConnect;
      setConnectingId(device.id);
      const res = await invoke(device, { password, rememberPassword });
      if (res?.needsPassword) {
        setPasswordError(res.message || "访问密码错误");
        setRetryCountdown(res.retryAfterSec ?? 0);
        return;
      }
      // Password was accepted (or not needed): any failure from here on is a
      // connection problem, not a credential problem, so close the prompt.
      closePasswordPrompt();
      if (res?.message) notify(res.message);
    } catch (err) {
      closePasswordPrompt();
      notify(err instanceof Error ? err.message : String(err));
    } finally {
      setSubmittingPassword(false);
      setConnectingId("");
    }
  }

  async function submitEdit(e: React.FormEvent) {
    e.preventDefault();
    if (!editTarget) return;
    try {
      await onUpdateDevice(editTarget.id, {
        name: editName.trim(),
        mac_address: editMac.trim(),
        visibility: editVis,
      });
      setEditTarget(null);
      notify("设备信息已更新");
    } catch (err) {
      notify(err instanceof Error ? err.message : "更新失败");
    }
  }

  // --- Stage 3: Mesh file quick-transfer modal ----------------------------

  function closeTransferModal() {
    setTransferDevice(null);
    setTransferToken("");
    setTransferListing(null);
    setTransferError("");
    setTransferTasks([]);
    setTransferDragActive(false);
    transferDragDepth.current = 0;
  }

  async function loadDeviceFiles(dirPath?: string, tokenOverride?: string) {
    const device = transferDevice;
    if (!device) return;
    const token = tokenOverride ?? transferToken;
    if (!token) return;
    setTransferBusy(true);
    setTransferError("");
    try {
      const listing = await bridge.listDeviceFiles({
        meshIp: device.mesh_ip,
        port: transferPort,
        token,
        dirPath,
      });
      setTransferListing(listing);
    } catch (err) {
      setTransferError(err instanceof Error ? err.message : String(err));
    } finally {
      setTransferBusy(false);
    }
  }

  /**
   * Opens the transfer modal and authenticates the file channel. A host with a
   * password surfaces the existing Access Password prompt; the modal is only
   * opened once a token is issued.
   */
  async function openTransferModal(d: DeviceInfo, opts?: ConnectOptions) {
    setConnectingId(d.id);
    try {
      const res = await bridge.prepareDeviceAgent(d, opts);
      if (!res.ok) {
        if (res.needsPassword) {
          setPasswordPrompt({
            device: d,
            mode: "transfer",
            message: res.message || "此主机需要访问密码",
            retryAfterSec: res.retryAfterSec,
          });
          setPasswordDraft(opts?.password ?? "");
          setPasswordError(opts?.password ? res.message || "访问密码错误" : "");
          setRetryCountdown(res.retryAfterSec ?? 0);
          return;
        }
        notify(res.message || "无法建立文件通道");
        return;
      }
      closePasswordPrompt();
      setTransferDevice(d);
      setTransferPort(res.agentPort);
      setTransferToken(res.agentToken);
      setTransferTasks([]);
      setTransferError("");
      setTransferBusy(true);
      try {
        const listing = await bridge.listDeviceFiles({
          meshIp: d.mesh_ip,
          port: res.agentPort,
          token: res.agentToken,
        });
        setTransferListing(listing);
      } catch (err) {
        setTransferError(err instanceof Error ? err.message : String(err));
      } finally {
        setTransferBusy(false);
      }
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err));
    } finally {
      setConnectingId("");
    }
  }

  async function uploadPathsToDevice(paths: string[]) {
    const device = transferDevice;
    if (!device || !transferToken || paths.length === 0) return;
    setTransferBusy(true);
    try {
      const tasks = await bridge.uploadDeviceFiles({
        meshIp: device.mesh_ip,
        port: transferPort,
        token: transferToken,
        localPaths: paths,
        targetDir: transferListing?.currentPath,
      });
      setTransferTasks((prev) => [...tasks, ...prev].slice(0, 12));
      const failed = tasks.filter((task) => task.status === "error");
      if (failed.length > 0) {
        notify(`${failed.length} 个文件上传失败：${failed[0].message || failed[0].filename}`);
      } else {
        notify(`已上传 ${tasks.length} 个文件到「${device.name}」`);
      }
      await loadDeviceFiles(transferListing?.currentPath);
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err));
    } finally {
      setTransferBusy(false);
    }
  }

  async function handlePickAndUpload() {
    const device = transferDevice;
    if (!device || !transferToken) return;
    setTransferBusy(true);
    try {
      const tasks = await bridge.pickAndUploadDeviceFiles({
        meshIp: device.mesh_ip,
        port: transferPort,
        token: transferToken,
        targetDir: transferListing?.currentPath,
      });
      if (tasks.length === 0) return;
      setTransferTasks((prev) => [...tasks, ...prev].slice(0, 12));
      notify(`已上传 ${tasks.length} 个文件到「${device.name}」`);
      await loadDeviceFiles(transferListing?.currentPath);
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err));
    } finally {
      setTransferBusy(false);
    }
  }

  async function handleDownloadEntry(entry: { path: string; name: string }) {
    const device = transferDevice;
    if (!device || !transferToken) return;
    setTransferBusy(true);
    try {
      const task = await bridge.downloadDeviceFile({
        meshIp: device.mesh_ip,
        port: transferPort,
        token: transferToken,
        remotePath: entry.path,
        suggestedName: entry.name,
      });
      if (task) {
        setTransferTasks((prev) => [task, ...prev].slice(0, 12));
        if (task.status === "done") notify(`已下载「${task.filename}」到本机`);
        else notify(task.message || "下载失败");
      }
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err));
    } finally {
      setTransferBusy(false);
    }
  }

  function collectDroppedPaths(data: DataTransfer | null): string[] {
    if (!data) return [];
    const paths: string[] = [];
    for (const file of Array.from(data.files)) {
      let resolved = "";
      try {
        resolved = bridge.getPathForFile(file);
      } catch {
        resolved = "";
      }
      if (!resolved) resolved = (file as { path?: string }).path || "";
      if (resolved) paths.push(resolved);
    }
    return paths;
  }

  function handleTransferDrop(e: React.DragEvent) {
    e.preventDefault();
    transferDragDepth.current = 0;
    setTransferDragActive(false);
    const paths = collectDroppedPaths(e.dataTransfer);
    if (paths.length === 0) {
      notify("未能解析拖入文件的本地路径");
      return;
    }
    void uploadPathsToDevice(paths);
  }

  const onlineCount = useMemo(() => devices.filter((d) => d.online).length, [devices]);
  const activeQualityProfile = useMemo(() => detectQualityProfile(preset), [preset]);
  const activeQualityMeta = useMemo(
    () => QUALITY_PROFILES.find((p) => p.id === activeQualityProfile) ?? null,
    [activeQualityProfile],
  );

  const visibleDevices = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    const filtered = q
      ? devices.filter((d) =>
          [d.name, d.owner_username, d.mesh_ip, d.gpu]
            .filter(Boolean)
            .some((field) => field.toLowerCase().includes(q)),
        )
      : devices;

    const pinnedSet = new Set(pinnedIds);
    return [...filtered].sort((a, b) => {
      const aSelf = a.id === selfDeviceId ? 1 : 0;
      const bSelf = b.id === selfDeviceId ? 1 : 0;
      if (aSelf !== bSelf) return aSelf - bSelf;
      const aPin = pinnedSet.has(a.id) ? 0 : 1;
      const bPin = pinnedSet.has(b.id) ? 0 : 1;
      if (aPin !== bPin) return aPin - bPin;
      if (a.online !== b.online) return a.online ? -1 : 1;
      return a.name.localeCompare(b.name, "zh-CN");
    });
  }, [devices, searchQuery, pinnedIds, selfDeviceId]);

  const presetSummaryLabel = useMemo(() => {
    const profileName = activeQualityMeta ? activeQualityMeta.label : "自定义画质";
    const modeLabel =
      preset.displayMode === "windowed"
        ? "窗口"
        : preset.displayMode === "borderless"
          ? "无边框全屏"
          : "独占全屏";
    return `${profileName} · ${preset.fps}Hz · ${modeLabel}`;
  }, [activeQualityMeta, preset.fps, preset.displayMode]);

  function applyProfile(profileId: QualityProfileId) {
    updatePresetSafe(applyQualityProfile(preset, profileId, localDisplayRefreshHz));
  }

  function shortRouteTag(d: DeviceInfo): { text: string; tone: string } {
    if (!d.online) return { text: "离线", tone: "bg-slate-900/85 text-slate-400 border-white/10" };
    const r = (d.route_type || "").toLowerCase();
    const lat = d.latency_ms != null ? ` ${Math.round(d.latency_ms)}ms` : "";
    if (r === "lan_direct") return { text: `局域网直连${lat}`, tone: "bg-emerald-500/20 text-emerald-200 border-emerald-400/45" };
    if (r === "ipv6_direct") return { text: `IPv6 直连${lat}`, tone: "bg-sky-500/20 text-sky-200 border-sky-400/45" };
    if (r === "p2p") return { text: `极速直连${lat}`, tone: "bg-emerald-500/20 text-emerald-200 border-emerald-400/45" };
    if (r.startsWith("relay")) return { text: `私有中继${lat}`, tone: "bg-amber-500/20 text-amber-200 border-amber-400/45" };
    return { text: d.apollo_ready ? `在线${lat}` : "准备中", tone: "bg-sky-500/15 text-sky-200 border-sky-400/35" };
  }

  return (
    <div className="space-y-4">
      {/* UU-Remote-Style Clean Header + 1-Click Quality Profile Drawer */}
      <div className="rounded-2xl border border-edge/90 bg-panel px-4 py-3.5 space-y-3.5 shadow-sm">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex items-center gap-2.5">
            <h2 className="text-base font-bold text-slate-50 tracking-tight">我的设备</h2>
            <span className="inline-flex items-center gap-1.5 rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2.5 py-0.5 text-[11px] font-semibold text-emerald-300 tabular-nums">
              <span className="h-1.5 w-1.5 rounded-full bg-emerald-400" />
              {onlineCount} / {devices.length} 台在线
            </span>
          </div>

          <div className="flex flex-wrap items-center gap-2">
            {devices.length >= 3 && (
              <div className="relative">
                <Search className="w-3.5 h-3.5 text-slate-500 absolute left-2.5 top-1/2 -translate-y-1/2 pointer-events-none" />
                <input
                  type="text"
                  value={searchQuery}
                  onChange={(e) => setSearchQuery(e.target.value)}
                  placeholder="搜索设备名 / IP..."
                  className="w-44 rounded-xl border border-edge bg-obsidian/80 pl-8 pr-7 py-1.5 text-xs text-slate-100 placeholder:text-slate-500 focus:border-sky-500/60"
                />
                {searchQuery && (
                  <button
                    type="button"
                    aria-label="清空搜索"
                    onClick={() => setSearchQuery("")}
                    className="absolute right-2 top-1/2 -translate-y-1/2 text-slate-400 hover:text-white"
                  >
                    <X className="w-3 h-3" />
                  </button>
                )}
              </div>
            )}

            <button
              type="button"
              aria-expanded={showPresetDrawer}
              onClick={() => setShowPresetDrawer((v) => !v)}
              className={`inline-flex items-center gap-1.5 rounded-xl border px-3 py-1.5 text-xs font-semibold transition-colors ${
                showPresetDrawer
                  ? "border-sky-400/60 bg-sky-500/15 text-sky-200"
                  : "border-edge bg-panelHover text-slate-200 hover:border-sky-500/45"
              }`}
              title="展开/收起画质档位、分辨率、帧率、显示模式与键鼠偏好"
            >
              <SlidersHorizontal className="w-3.5 h-3.5 text-sky-400" />
              <span>{presetSummaryLabel}</span>
              {showPresetDrawer ? <ChevronUp className="w-3.5 h-3.5" /> : <ChevronDown className="w-3.5 h-3.5" />}
            </button>
            <button
              type="button"
              onClick={() => void onRefresh().catch((err) => notify(err instanceof Error ? err.message : String(err)))}
              className="inline-flex items-center gap-1.5 rounded-xl border border-edge bg-panelHover px-3 py-1.5 text-xs font-medium text-slate-200 hover:border-sky-500/50 transition-colors shrink-0 whitespace-nowrap"
            >
              <RefreshCw className="w-3.5 h-3.5" />
              刷新
            </button>
          </div>
        </div>

        {showPresetDrawer && (
          <div className="space-y-3.5 pt-3.5 border-t border-edge/70">
            {/* 4 UU-Style 1-Click Quality Profile Cards */}
            <div className="space-y-1.5">
              <div className="flex items-center justify-between text-[11px]">
                <span className="inline-flex items-center gap-1 font-semibold text-slate-300">
                  <Sparkles className="w-3.5 h-3.5 text-sky-400" />
                  一键画质档位
                </span>
                <span className="text-slate-500">
                  {localDisplayRes ? `本机屏幕 ${localDisplayRes.replace("x", "×")}` : "自动匹配本机屏幕"}
                  {localDisplayRefreshHz ? ` · ${localDisplayRefreshHz}Hz` : ""}
                </span>
              </div>
              <div className="grid grid-cols-2 lg:grid-cols-4 gap-2">
                {QUALITY_PROFILES.map((profile) => {
                  const active = activeQualityProfile === profile.id;
                  return (
                    <button
                      key={profile.id}
                      type="button"
                      onClick={() => applyProfile(profile.id)}
                      className={`text-left rounded-xl border px-3 py-2.5 transition-all duration-150 ${
                        active
                          ? "border-sky-400/70 bg-sky-500/15 shadow-sm shadow-sky-500/10"
                          : "border-edge bg-obsidian/65 hover:border-slate-500 hover:bg-panelHover/80"
                      }`}
                    >
                      <div className="flex items-center justify-between gap-1.5">
                        <span className={`text-xs font-bold ${active ? "text-sky-200" : "text-slate-100"}`}>
                          {profile.label}
                        </span>
                        <span
                          className={`rounded-full px-1.5 py-px text-[9px] font-semibold ${
                            active
                              ? "bg-sky-400/25 text-sky-200"
                              : "bg-slate-800 text-slate-400"
                          }`}
                        >
                          {profile.badge}
                        </span>
                      </div>
                      <div className="mt-1 text-[10px] font-mono text-slate-400 truncate">{profile.subtitle}</div>
                    </button>
                  );
                })}
              </div>
            </div>

            {/* Fine-Tuning Controls */}
            <div className="flex flex-wrap items-center gap-x-4 gap-y-2.5 text-[11px] pt-1">
              <div className="flex items-center gap-1.5">
                <span className="text-slate-500">分辨率策略</span>
                <div className="flex rounded-lg border border-edge bg-obsidian/75 p-0.5">
                  {([
                    {
                      value: "follow_client" as ResolutionMode,
                      label: localDisplayRes ? `跟随主控 (${localDisplayRes.replace("x", "×")})` : "跟随主控",
                    },
                    { value: "follow_host" as ResolutionMode, label: "跟随被控" },
                    { value: "fixed" as ResolutionMode, label: "固定" },
                  ]).map((m) => {
                    const selected =
                      m.value === "fixed"
                        ? preset.resolutionMode === "fixed" || preset.resolutionMode === "fit_window"
                        : preset.resolutionMode === m.value;
                    return (
                      <button
                        key={m.value}
                        type="button"
                        onClick={() => {
                          if (m.value === "follow_client") {
                            updatePresetSafe({
                              ...preset,
                              resolutionMode: "follow_client",
                              resolution: localDisplayRes || preset.resolution,
                            });
                          } else if (m.value === "follow_host") {
                            updatePresetSafe({
                              ...preset,
                              resolutionMode: "follow_host",
                              streamApp: "Desktop",
                            });
                          } else {
                            updatePresetSafe({ ...preset, resolutionMode: "fixed" });
                          }
                        }}
                        className={`rounded-md px-2 py-0.5 font-semibold transition-colors ${
                          selected
                            ? "bg-sky-500/20 text-sky-200"
                            : "text-slate-400 hover:text-slate-100"
                        }`}
                      >
                        {m.label}
                      </button>
                    );
                  })}
                </div>
              </div>

              <div className="flex items-center gap-1.5">
                <span className="text-slate-500">帧率</span>
                <div className="flex rounded-lg border border-edge bg-obsidian/75 p-0.5">
                  {([60, 120, 144] as const).map((fpsVal) => (
                    <button
                      key={fpsVal}
                      type="button"
                      onClick={() => updatePresetSafe({ ...preset, fps: fpsVal })}
                      className={`rounded-md px-2 py-0.5 font-mono font-semibold transition-colors ${
                        preset.fps === fpsVal
                          ? "bg-sky-500/20 text-sky-200"
                          : "text-slate-400 hover:text-slate-100"
                      }`}
                    >
                      {fpsVal}Hz
                    </button>
                  ))}
                </div>
              </div>

              <div className="flex items-center gap-1.5">
                <span className="text-slate-500">码率</span>
                <input
                  type="range"
                  min={4}
                  max={80}
                  step={1}
                  aria-label="目标码率"
                  value={preset.bitrateMbps}
                  onChange={(e) => updatePresetSafe({ ...preset, bitrateMbps: Number(e.target.value) })}
                  className="w-24 accent-sky-400 cursor-pointer"
                />
                <span className="font-mono font-semibold text-sky-200 w-10 tabular-nums">{preset.bitrateMbps}M</span>
              </div>

              <div className="flex items-center gap-1.5">
                <span className="text-slate-500">显示模式</span>
                <div className="flex rounded-lg border border-edge bg-obsidian/75 p-0.5">
                  {([
                    { value: "windowed", label: "窗口" },
                    { value: "borderless", label: "无边框全屏" },
                    { value: "fullscreen", label: "独占全屏" },
                  ] as const).map((m) => (
                    <button
                      key={m.value}
                      type="button"
                      onClick={() => updatePresetSafe({ ...preset, displayMode: m.value })}
                      className={`rounded-md px-2 py-0.5 font-semibold transition-colors ${
                        preset.displayMode === m.value
                          ? "bg-sky-500/20 text-sky-200"
                          : "text-slate-400 hover:text-slate-100"
                      }`}
                    >
                      {m.label}
                    </button>
                  ))}
                </div>
              </div>

              <div className="flex items-center gap-1.5">
                <span className="text-slate-500">屏幕</span>
                <div className="flex rounded-lg border border-edge bg-obsidian/75 p-0.5">
                  {([
                    { value: "Virtual Display", label: "隐私扩展屏" },
                    { value: "Desktop", label: "同步物理屏" },
                  ] as const).map((m) => (
                    <button
                      key={m.value}
                      type="button"
                      onClick={() => updatePresetSafe({ ...preset, streamApp: m.value })}
                      className={`rounded-md px-2 py-0.5 font-semibold transition-colors ${
                        preset.streamApp === m.value
                          ? "bg-sky-500/20 text-sky-200"
                          : "text-slate-400 hover:text-slate-100"
                      }`}
                    >
                      {m.label}
                    </button>
                  ))}
                </div>
              </div>

              <div className="flex items-center gap-1.5">
                <span className="text-slate-500">鼠标</span>
                <div className="flex rounded-lg border border-edge bg-obsidian/75 p-0.5">
                  {([
                    { value: true, label: "桌面绝对" },
                    { value: false, label: "极速原生" },
                  ] as const).map((m) => (
                    <button
                      key={String(m.value)}
                      type="button"
                      onClick={() => updatePresetSafe({ ...preset, absoluteMouse: m.value })}
                      className={`rounded-md px-2 py-0.5 font-semibold transition-colors ${
                        preset.absoluteMouse === m.value
                          ? "bg-sky-500/20 text-sky-200"
                          : "text-slate-400 hover:text-slate-100"
                      }`}
                    >
                      {m.label}
                    </button>
                  ))}
                </div>
              </div>

              <select
                aria-label="视频编码器"
                value={preset.codec}
                onChange={(e) => updatePresetSafe({ ...preset, codec: e.target.value as StreamPreset["codec"] })}
                className="rounded-lg border border-edge bg-obsidian/75 px-2 py-1 text-[11px] font-medium text-slate-200"
              >
                <option value="hevc">H.265 (推荐)</option>
                <option value="av1">AV1 (新显卡)</option>
                <option value="h264">H.264 (兼容)</option>
              </select>
            </div>

            <div className="flex flex-wrap items-center gap-x-4 gap-y-1.5 pt-2 border-t border-edge/50 text-[11px] text-slate-300">
              <label className="inline-flex items-center gap-1.5 cursor-pointer whitespace-nowrap">
                <input
                  type="checkbox"
                  checked={preset.muteHostAudio}
                  onChange={(e) => updatePresetSafe({ ...preset, muteHostAudio: e.target.checked })}
                  className="rounded border-edge bg-panelHover text-sky-400"
                />
                被控端静音
              </label>

              <label className="inline-flex items-center gap-1.5 cursor-pointer whitespace-nowrap">
                <input
                  type="checkbox"
                  checked={preset.lowLatency}
                  onChange={(e) => updatePresetSafe({ ...preset, lowLatency: e.target.checked })}
                  className="rounded border-edge bg-panelHover text-sky-400"
                />
                极速低延迟直出
              </label>

              <label
                className="inline-flex items-center gap-1.5 cursor-pointer whitespace-nowrap"
                title="关闭色度压缩，代码、文档与设计稿文字更锐利（需被控端显卡支持）"
              >
                <input
                  type="checkbox"
                  checked={preset.yuv444 === true}
                  onChange={(e) => updatePresetSafe({ ...preset, yuv444: e.target.checked })}
                  className="rounded border-edge bg-panelHover text-sky-400"
                />
                真彩 4:4:4
              </label>

              <label
                className="inline-flex items-center gap-1.5 cursor-pointer whitespace-nowrap text-slate-400"
                title="默认关闭以彻底消除鼠标双光标拖影；仅在极差弱网环境下临时应急开启"
              >
                <input
                  type="checkbox"
                  checked={preset.localCursor === true}
                  onChange={(e) => updatePresetSafe({ ...preset, localCursor: e.target.checked })}
                  className="rounded border-edge bg-panelHover text-sky-400"
                />
                弱网双光标兜底（可能产生拖影）
              </label>
            </div>
          </div>
        )}
      </div>

      {/* Refined UU-Remote Device Grid */}
      {visibleDevices.length === 0 ? (
        <div className="rounded-2xl border border-dashed border-edge bg-panel/60 p-12 text-center text-sm text-slate-400">
          {searchQuery
            ? `未找到匹配「${searchQuery}」的设备。`
            : "暂无可见设备。在另一台电脑安装 SilkWarp 并登录同一个账号，即可自动出现在此处。"}
        </div>
      ) : (
        <div className="grid grid-cols-1 md:grid-cols-2 2xl:grid-cols-3 gap-4">
          {visibleDevices.map((d) => {
            const isSelf = d.id === selfDeviceId;
            const isPinned = pinnedIds.includes(d.id);
            const isBusy = connectingId === d.id;
            const routeTag = shortRouteTag(d);
            const thumb = thumbnails[d.id];
            const lastQuality = streamQuality?.[d.id];

            return (
              <article
                key={d.id}
                onMouseEnter={() => {
                  if (!isSelf && d.online && d.apollo_ready) {
                    void bridge.prewarmDevice(d).catch(() => {});
                  }
                }}
                className={`min-w-0 rounded-2xl border bg-panel overflow-hidden flex flex-col justify-between transition-all duration-150 ${
                  isPinned && !isSelf
                    ? "border-sky-500/40 shadow-sm shadow-sky-500/10 hover:border-sky-400/60"
                    : "border-edge/90 hover:border-slate-500/80"
                }`}
              >
                {/* Crisp 16:9 Desktop Preview Hero */}
                {isSelf ? (
                  <div className="relative h-36 w-full bg-gradient-to-br from-[#0e1729] via-obsidian to-[#0b1220] border-b border-edge/60 flex flex-col items-center justify-center gap-1.5 px-3">
                    <div className="h-9 w-9 rounded-xl border border-sky-500/25 bg-sky-500/10 flex items-center justify-center">
                      <Monitor className="w-5 h-5 text-sky-400" />
                    </div>
                    <span className="text-xs font-semibold text-slate-200">当前本机</span>
                    <span className="text-[10px] text-slate-500">
                      {d.apollo_ready ? "受控高清通道已就绪" : "可在「本机受控」查看状态"}
                    </span>
                  </div>
                ) : !d.online ? (
                  <div className="relative h-36 w-full bg-obsidian/80 border-b border-edge/50 flex flex-col items-center justify-center gap-1.5 px-3">
                    <button
                      type="button"
                      aria-label={isPinned ? "取消置顶" : "置顶设备"}
                      title={isPinned ? "取消置顶" : "置顶常用设备"}
                      onClick={(e) => {
                        e.stopPropagation();
                        togglePinDevice(d.id);
                      }}
                      className={`absolute top-2.5 left-2.5 rounded-lg border p-1 transition-colors ${
                        isPinned
                          ? "border-amber-400/45 bg-amber-500/15 text-amber-300"
                          : "border-white/10 bg-black/40 text-slate-500 hover:text-slate-200"
                      }`}
                    >
                      <Star className={`w-3 h-3 ${isPinned ? "fill-amber-300" : ""}`} />
                    </button>
                    <WifiOff className="w-5 h-5 text-slate-600" />
                    <span className="text-xs font-medium text-slate-400">主机离线</span>
                    <span className="text-[10px] text-slate-500">
                      {d.mac_address ? "支持局域网远程开机唤醒" : "等待设备上线"}
                    </span>
                  </div>
                ) : (
                  <div
                    className="group relative h-36 w-full bg-obsidian/90 border-b border-edge/60 cursor-pointer overflow-hidden"
                    onDoubleClick={() => void handleConnect(d)}
                    title="双击预览图立即远程连接"
                  >
                    {thumb?.status === "ready" && thumb.dataUrl ? (
                      <>
                        <img
                          src={thumb.dataUrl}
                          alt={`${d.name} 桌面预览`}
                          className="h-full w-full object-cover transition-transform duration-200 group-hover:scale-[1.03] motion-reduce:transition-none"
                        />
                        <div className="pointer-events-none absolute inset-x-0 bottom-0 h-14 bg-gradient-to-t from-black/80 via-black/35 to-transparent" />
                      </>
                    ) : thumb?.status === "loading" ? (
                      <div className="flex h-full w-full items-center justify-center gap-1.5 text-[11px] text-slate-400">
                        <Loader2 className="w-3.5 h-3.5 animate-spin text-sky-400" />
                        <span>加载桌面快照…</span>
                      </div>
                    ) : thumb?.error === "privacy_active" ? (
                      <div className="flex h-full w-full flex-col items-center justify-center gap-1 px-3 text-center">
                        <EyeOff className="w-4 h-4 text-amber-300" />
                        <span className="text-[11px] font-medium text-amber-200">防窥隐私屏已开启</span>
                      </div>
                    ) : thumb?.error === "password_required" ? (
                      <div className="flex h-full w-full flex-col items-center justify-center gap-1 px-3 text-center">
                        <Lock className="w-4 h-4 text-amber-300/90" />
                        <span className="text-[11px] font-medium text-slate-300">已启用访问密码保护</span>
                      </div>
                    ) : (
                      <button
                        type="button"
                        onClick={(e) => {
                          e.stopPropagation();
                          void refreshThumbnail(d, true);
                        }}
                        className="flex h-full w-full flex-col items-center justify-center gap-1.5 text-slate-400 hover:text-sky-200 transition-colors"
                      >
                        <MonitorPlay className="w-5 h-5 text-sky-400/80" />
                        <span className="text-[11px]">双击连接 · 点击加载预览</span>
                      </button>
                    )}

                    {/* Hover quick-connect hint */}
                    <div className="pointer-events-none absolute inset-0 flex items-center justify-center opacity-0 group-hover:opacity-100 transition-opacity duration-150 bg-slate-950/35">
                      <span className="inline-flex items-center gap-1.5 rounded-full border border-sky-400/50 bg-slate-950/85 px-3 py-1 text-[11px] font-semibold text-sky-200 shadow-lg">
                        <MonitorPlay className="w-3.5 h-3.5 text-sky-400" />
                        双击极速远程
                      </span>
                    </div>

                    {/* Top-left Pin toggle */}
                    <button
                      type="button"
                      aria-label={isPinned ? `取消置顶 ${d.name}` : `置顶 ${d.name}`}
                      title={isPinned ? "取消置顶" : "置顶常用设备"}
                      onClick={(e) => {
                        e.stopPropagation();
                        togglePinDevice(d.id);
                      }}
                      className={`absolute top-2.5 left-2.5 rounded-lg border p-1 transition-all ${
                        isPinned
                          ? "border-amber-400/55 bg-slate-950/80 text-amber-300"
                          : "border-white/15 bg-black/55 text-slate-300 opacity-0 group-hover:opacity-100 hover:text-amber-300"
                      }`}
                    >
                      <Star className={`w-3 h-3 ${isPinned ? "fill-amber-300" : ""}`} />
                    </button>

                    {/* Bottom-left live route pill */}
                    <span
                      className={`pointer-events-none absolute bottom-2.5 left-2.5 inline-flex items-center gap-1 rounded-full border px-2.5 py-0.5 text-[10px] font-semibold tabular-nums backdrop-blur-sm ${routeTag.tone}`}
                    >
                      <Wifi className="w-2.5 h-2.5" />
                      {routeTag.text}
                    </span>

                    {/* Top-right snapshot refresh */}
                    <button
                      type="button"
                      aria-label={`刷新 ${d.name} 桌面预览`}
                      title="刷新桌面快照"
                      disabled={thumb?.status === "loading"}
                      onClick={(e) => {
                        e.stopPropagation();
                        void refreshThumbnail(d, true);
                      }}
                      className="absolute top-2.5 right-2.5 rounded-lg border border-white/15 bg-black/60 p-1 text-slate-200 hover:bg-black/85 hover:text-white transition-colors disabled:opacity-40"
                    >
                      <RefreshCw className={`w-3 h-3 ${thumb?.status === "loading" ? "animate-spin" : ""}`} />
                    </button>
                  </div>
                )}

                {/* Crisp Card Footer */}
                <div className="p-4 space-y-3">
                  <div className="space-y-1">
                    <div className="flex items-center justify-between gap-2">
                      <div className="flex items-center gap-1.5 min-w-0">
                        <span
                          className={`h-2 w-2 rounded-full shrink-0 ${
                            !d.online ? "bg-slate-600" : d.apollo_ready ? "bg-emerald-400" : "bg-amber-400"
                          }`}
                        />
                        <h3 className="font-bold text-sm text-slate-50 truncate">{d.name}</h3>
                        {isSelf && (
                          <span className="text-[10px] px-1.5 py-0.5 rounded bg-slate-800 text-slate-300 border border-edge shrink-0">
                            本机
                          </span>
                        )}
                        {d.has_access_password && (
                          <span title="需要访问密码" className="text-amber-300/90 shrink-0">
                            <Lock className="w-3 h-3" />
                          </span>
                        )}
                      </div>

                      {(!d.online || isSelf) && (
                        <span className={`text-[10px] px-2 py-0.5 rounded-full border shrink-0 ${routeTag.tone}`}>
                          {routeTag.text}
                        </span>
                      )}
                    </div>

                    <div className="flex items-center justify-between gap-2 text-[11px] text-slate-500 min-h-[16px]">
                      <span className="truncate font-mono">
                        {d.gpu ? d.gpu.replace(/^NVIDIA GeForce\s+/i, "").replace(/^AMD Radeon\s+/i, "") : d.mesh_ip}
                      </span>
                      {lastQuality && !isSelf && (
                        <span
                          className={`shrink-0 font-semibold ${QUALITY_BADGES[lastQuality.level].className}`}
                          title={formatQualityDetail(lastQuality)}
                        >
                          上次{QUALITY_BADGES[lastQuality.level].label}
                        </span>
                      )}
                    </div>
                  </div>

                  <div className="flex items-center gap-2">
                    {isSelf ? (
                      <button
                        type="button"
                        disabled
                        className="flex-1 inline-flex items-center justify-center gap-1.5 rounded-xl border border-edge bg-panelHover/60 px-3 py-2 text-xs font-semibold text-slate-400"
                      >
                        当前本机
                      </button>
                    ) : d.online ? (
                      <button
                        type="button"
                        disabled={isBusy}
                        onClick={() => void handleConnect(d)}
                        className="flex-1 inline-flex items-center justify-center gap-1.5 rounded-xl bg-gradient-to-r from-sky-400 to-blue-500 px-3 py-2 text-xs font-bold text-slate-950 shadow-md shadow-sky-500/20 hover:brightness-105 transition-all disabled:opacity-40"
                      >
                        {isBusy ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <MonitorPlay className="w-3.5 h-3.5" />}
                        {isBusy ? "连接中..." : "立即远程"}
                      </button>
                    ) : d.mac_address ? (
                      <button
                        type="button"
                        onClick={() =>
                          void onWake(d)
                            .then(() => notify(`已向 ${d.name} 发送远程开机指令`))
                            .catch((e) => notify(e.message))
                        }
                        className="flex-1 inline-flex items-center justify-center gap-1.5 rounded-xl border border-emerald-500/40 bg-emerald-500/15 px-3 py-2 text-xs font-bold text-emerald-200 hover:bg-emerald-500/25 transition-colors"
                      >
                        <Power className="w-3.5 h-3.5" />
                        远程开机
                      </button>
                    ) : (
                      <button
                        type="button"
                        disabled
                        className="flex-1 inline-flex items-center justify-center gap-1.5 rounded-xl border border-edge bg-panelHover/50 px-3 py-2 text-xs font-semibold text-slate-500"
                      >
                        设备离线
                      </button>
                    )}

                    {d.online && !isSelf && (
                      <button
                        type="button"
                        disabled={isBusy}
                        onClick={() => void openTransferModal(d)}
                        title="极速文件传输"
                        className="inline-flex items-center gap-1 rounded-xl border border-edge bg-panelHover px-2.5 py-2 text-xs font-medium text-slate-200 hover:border-sky-500/45 hover:text-white transition-colors disabled:opacity-40"
                      >
                        <Upload className="w-3.5 h-3.5 text-sky-400" />
                        <span>传文件</span>
                      </button>
                    )}

                    <button
                      type="button"
                      aria-label={`查看 ${d.name} 详情`}
                      title="设备详情、硬件参数与更多操作"
                      onClick={() => setDetailTarget(d)}
                      className="inline-flex items-center gap-1 rounded-xl border border-edge bg-panelHover px-2.5 py-2 text-xs font-medium text-slate-300 hover:border-slate-500 hover:text-white transition-colors"
                    >
                      <Info className="w-3.5 h-3.5" />
                      <span>详情</span>
                    </button>
                  </div>
                </div>
              </article>
            );
          })}
        </div>
      )}

      {/* Sleek Connecting Progress Overlay with Live Elapsed Timer */}
      {connectProgress && !connectOverlayHidden && (
        <div className="fixed inset-0 z-50 bg-black/65 backdrop-blur-sm flex items-center justify-center p-4">
          <div className="w-full max-w-md rounded-2xl border border-edge bg-panel/95 p-6 shadow-2xl space-y-5">
            <div className="flex items-start justify-between gap-3">
              <div className="flex items-center gap-3 min-w-0">
                <div className="h-10 w-10 rounded-xl bg-sky-500/15 border border-sky-500/35 flex items-center justify-center shrink-0">
                  <Loader2 className="w-5 h-5 text-sky-300 animate-spin motion-reduce:animate-none" />
                </div>
                <div className="min-w-0">
                  <div className="flex items-center gap-2 flex-wrap">
                    <span className="font-bold text-sm text-slate-100 truncate">
                      {connectProgress.deviceName}
                    </span>
                    {formatConnectRoute(connectProgress.routeType, connectProgress.latencyMs) && (
                      <span className="rounded-full border border-emerald-500/35 bg-emerald-500/10 px-2 py-0.5 text-[10px] font-semibold text-emerald-200 tabular-nums">
                        {formatConnectRoute(connectProgress.routeType, connectProgress.latencyMs)}
                      </span>
                    )}
                  </div>
                  <div className="flex items-center gap-2 text-[11px] text-slate-400 mt-0.5">
                    <span>SilkWarp 极速远控通道</span>
                    {connectElapsedMs > 0 && (
                      <span className="font-mono text-sky-300 tabular-nums">
                        {(connectElapsedMs / 1000).toFixed(1)}s
                      </span>
                    )}
                  </div>
                </div>
              </div>
              <button
                type="button"
                onClick={() => setConnectOverlayHidden(true)}
                className="rounded-lg border border-edge bg-panelHover px-2.5 py-1 text-[11px] text-slate-300 hover:text-white transition-colors"
              >
                隐藏
              </button>
            </div>

            <div className="grid grid-cols-3 gap-2">
              {[
                { step: 1, label: "建立通道" },
                { step: 2, label: "安全校验" },
                { step: 3, label: "进入桌面" },
              ].map((s) => {
                const done = connectProgress.step > s.step;
                const active = connectProgress.step === s.step;
                return (
                  <div key={s.step} className="space-y-1.5">
                    <div
                      className={`h-1.5 rounded-full transition-colors duration-200 motion-reduce:transition-none ${
                        done ? "bg-emerald-400" : active ? "bg-sky-400" : "bg-slate-700"
                      }`}
                    />
                    <div
                      className={`text-[11px] font-medium text-center ${
                        done ? "text-emerald-300" : active ? "text-sky-200" : "text-slate-500"
                      }`}
                    >
                      {s.label}
                    </div>
                  </div>
                );
              })}
            </div>

            <div className="rounded-xl border border-edge/80 bg-obsidian/70 px-4 py-3 space-y-1">
              <div className="text-sm font-semibold text-slate-100">{connectProgress.title}</div>
              <div className="text-xs text-slate-400 leading-relaxed">{connectProgress.detail}</div>
            </div>
          </div>
        </div>
      )}

      {/* Quick File Transfer Modal */}
      {transferDevice && (
        <div className="fixed inset-0 z-50 bg-black/70 backdrop-blur-sm flex items-center justify-center p-4">
          <div className="w-full max-w-2xl rounded-2xl border border-edge bg-panel p-5 space-y-4">
            <div className="flex items-start justify-between gap-3">
              <div className="space-y-1">
                <div className="flex items-center gap-2">
                  <FolderOpen className="w-4 h-4 text-sky-300" />
                  <h3 className="font-bold text-slate-100">极速文件传输 · {transferDevice.name}</h3>
                </div>
                <p className="text-[11px] text-slate-400">
                  无需打开远程桌面，直接与「{transferDevice.name}」高速互传文件。
                </p>
              </div>
              <button
                type="button"
                onClick={closeTransferModal}
                className="text-slate-400 hover:text-slate-100"
                aria-label="关闭文件快传"
              >
                <X className="w-4 h-4" />
              </button>
            </div>

            <div
              onDragEnter={(e) => {
                if (!isFileDrag(e.dataTransfer)) return;
                e.preventDefault();
                transferDragDepth.current += 1;
                setTransferDragActive(true);
              }}
              onDragOver={(e) => {
                if (!isFileDrag(e.dataTransfer)) return;
                e.preventDefault();
                e.dataTransfer.dropEffect = "copy";
              }}
              onDragLeave={(e) => {
                if (!isFileDrag(e.dataTransfer)) return;
                transferDragDepth.current = Math.max(0, transferDragDepth.current - 1);
                if (transferDragDepth.current === 0) setTransferDragActive(false);
              }}
              onDrop={handleTransferDrop}
              className={`rounded-xl border-2 border-dashed px-4 py-3 text-center text-xs transition-colors ${
                transferDragActive
                  ? "border-sky-400/80 bg-sky-500/15 text-sky-100"
                  : "border-edge bg-obsidian/60 text-slate-400"
              }`}
            >
              <Upload className="mx-auto mb-1 h-4 w-4" />
              将文件拖到这里上传，或
              <button
                type="button"
                disabled={transferBusy}
                onClick={() => void handlePickAndUpload()}
                className="mx-1 rounded border border-sky-500/40 bg-sky-500/10 px-1.5 py-0.5 text-[11px] font-semibold text-sky-200 hover:bg-sky-500/20 disabled:opacity-40"
              >
                选择文件上传
              </button>
              到当前目录
            </div>

            {transferError && (
              <div className="rounded-xl border border-red-500/35 bg-red-500/10 px-3 py-2 text-[11px] text-red-200">
                {transferError}
              </div>
            )}

            <div className="space-y-1.5">
              <div className="flex flex-wrap items-center gap-1">
                {transferListing?.roots.map((root) => (
                  <button
                    key={root.path}
                    type="button"
                    onClick={() => void loadDeviceFiles(root.path)}
                    className={`rounded-lg border px-2 py-0.5 text-[10px] font-semibold ${
                      transferListing.currentPath === root.path
                        ? "border-sky-500/50 bg-sky-500/15 text-sky-200"
                        : "border-edge bg-panelHover text-slate-300 hover:text-white"
                    }`}
                  >
                    {root.label}
                  </button>
                ))}
                <button
                  type="button"
                  disabled={transferBusy || !transferListing?.parentPath}
                  onClick={() => transferListing?.parentPath && void loadDeviceFiles(transferListing.parentPath)}
                  className="ml-auto inline-flex items-center gap-0.5 rounded-lg border border-edge bg-panelHover px-2 py-0.5 text-[10px] text-slate-300 hover:text-white disabled:opacity-30"
                >
                  <ChevronLeft className="w-3 h-3" /> 上级目录
                </button>
                <button
                  type="button"
                  disabled={transferBusy}
                  onClick={() => void loadDeviceFiles(transferListing?.currentPath)}
                  className="rounded-lg border border-edge bg-panelHover p-1 text-slate-300 hover:text-white disabled:opacity-40"
                  aria-label="刷新远端目录"
                >
                  <RefreshCw className={`w-3 h-3 ${transferBusy ? "animate-spin" : ""}`} />
                </button>
              </div>

              <div className="max-h-64 space-y-0.5 overflow-y-auto rounded-xl border border-edge bg-obsidian/60 p-1.5">
                {!transferListing || transferListing.entries.length === 0 ? (
                  <div className="px-3 py-6 text-center text-[11px] text-slate-500">
                    {transferBusy ? "正在读取远端目录…" : "此目录为空，可拖入文件上传"}
                  </div>
                ) : (
                  transferListing.entries.map((entry) => (
                    <div key={entry.path} className="flex items-center gap-2 rounded-lg px-2 py-1.5 hover:bg-panelHover">
                      {entry.isDirectory ? (
                        <Folder className="w-3.5 h-3.5 shrink-0 text-amber-300" />
                      ) : (
                        <FileIcon className="w-3.5 h-3.5 shrink-0 text-slate-400" />
                      )}
                      {entry.isDirectory ? (
                        <button
                          type="button"
                          onClick={() => void loadDeviceFiles(entry.path)}
                          className="min-w-0 flex-1 truncate text-left text-[11px] text-slate-200 hover:text-sky-200"
                          title={entry.path}
                        >
                          {entry.name}
                        </button>
                      ) : (
                        <span className="min-w-0 flex-1 truncate text-[11px] text-slate-300" title={entry.path}>
                          {entry.name}
                        </span>
                      )}
                      {!entry.isDirectory && (
                        <>
                          <span className="shrink-0 text-[10px] text-slate-500">
                            {entry.size >= 1024 * 1024
                              ? `${(entry.size / (1024 * 1024)).toFixed(1)} MB`
                              : `${Math.max(1, Math.round(entry.size / 1024))} KB`}
                          </span>
                          <button
                            type="button"
                            disabled={transferBusy}
                            onClick={() => void handleDownloadEntry(entry)}
                            className="inline-flex shrink-0 items-center gap-0.5 rounded border border-emerald-500/35 bg-emerald-500/10 px-1.5 py-0.5 text-[10px] font-semibold text-emerald-200 hover:bg-emerald-500/20 disabled:opacity-40"
                          >
                            <ArrowDownToLine className="w-2.5 h-2.5" /> 另存为
                          </button>
                        </>
                      )}
                    </div>
                  ))
                )}
              </div>
            </div>

            {transferTasks.length > 0 && (
              <div className="max-h-32 space-y-1 overflow-y-auto">
                {transferTasks.map((task) => {
                  const percent =
                    task.total > 0
                      ? Math.min(100, Math.round((task.transferred / task.total) * 100))
                      : task.status === "done"
                        ? 100
                        : 0;
                  return (
                    <div key={task.id} className="rounded-lg border border-edge bg-obsidian/60 px-2 py-1">
                      <div className="flex items-center gap-1.5 text-[10px]">
                        <span className="min-w-0 flex-1 truncate text-slate-200">{task.filename}</span>
                        <span
                          className={`shrink-0 rounded-full border px-1.5 text-[9px] font-bold ${
                            task.status === "done"
                              ? "border-emerald-500/35 bg-emerald-500/10 text-emerald-200"
                              : task.status === "error"
                                ? "border-red-500/35 bg-red-500/10 text-red-200"
                                : "border-sky-500/35 bg-sky-500/10 text-sky-200"
                          }`}
                        >
                          {task.status === "done" ? "完成" : task.status === "error" ? "失败" : `${percent}%`}
                        </span>
                      </div>
                      {task.status === "error" && task.message && (
                        <div className="mt-0.5 truncate text-[9px] text-red-300">{task.message}</div>
                      )}
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        </div>
      )}

      {/* Access Password Modal */}
      {passwordPrompt && (
        <div className="fixed inset-0 z-50 bg-black/70 backdrop-blur-sm flex items-center justify-center p-4">
          <div className="w-full max-w-md rounded-2xl border border-edge bg-panel p-6 space-y-4">
            <div className="flex items-start justify-between gap-3">
              <div className="space-y-1">
                <div className="flex items-center gap-2">
                  <KeyRound className="w-4 h-4 text-amber-300" />
                  <h3 className="font-bold text-slate-100">需要访问密码</h3>
                </div>
                <p className="text-xs text-slate-400">
                  目标主机「{passwordPrompt.device.name}」已启用访问密码保护。
                </p>
              </div>
              <button
                type="button"
                onClick={closePasswordPrompt}
                disabled={submittingPassword}
                className="text-slate-400 hover:text-slate-100 disabled:opacity-40"
              >
                <X className="w-4 h-4" />
              </button>
            </div>

            <div className="flex items-center gap-2 text-[11px]">
              <span className="rounded-full border border-edge bg-obsidian/70 px-2 py-0.5 text-slate-300">
                {MODE_LABELS[passwordPrompt.mode]}
              </span>
              <span className="text-slate-500">加密直连通道</span>
            </div>

            <form onSubmit={submitPassword} className="space-y-3 text-xs">
              <div>
                <label className="mb-1 block text-slate-400">访问密码 / 6 位临时密码</label>
                <input
                  type="password"
                  autoFocus
                  autoComplete="off"
                  value={passwordDraft}
                  onChange={(e) => {
                    setPasswordDraft(e.target.value);
                    setPasswordError("");
                  }}
                  placeholder="请输入对方提供的密码"
                  className="w-full rounded-xl border border-edge bg-panelHover px-3 py-2 text-sm font-mono tracking-widest text-slate-100"
                />
              </div>

              <label className="inline-flex items-center gap-2 text-slate-300 cursor-pointer">
                <input
                  type="checkbox"
                  checked={rememberPassword}
                  onChange={(e) => setRememberPassword(e.target.checked)}
                  className="rounded border-edge bg-panelHover text-sky-400"
                />
                记住此设备密码
              </label>

              {passwordError && (
                <div className="rounded-xl border border-red-500/35 bg-red-500/10 px-3 py-2 text-[11px] text-red-200">
                  {passwordError}
                </div>
              )}

              {retryCountdown > 0 && (
                <div className="rounded-xl border border-amber-500/35 bg-amber-500/10 px-3 py-2 text-[11px] text-amber-200">
                  密码错误次数过多，请在 {retryCountdown} 秒后重试。
                </div>
              )}

              <div className="flex items-center gap-2 pt-1">
                <button
                  type="submit"
                  disabled={submittingPassword || retryCountdown > 0}
                  className="inline-flex flex-1 items-center justify-center gap-1.5 rounded-xl bg-gradient-to-r from-sky-400 to-blue-500 px-4 py-2.5 text-sm font-bold text-slate-950 disabled:opacity-50"
                >
                  {submittingPassword ? <Loader2 className="w-4 h-4 animate-spin" /> : <KeyRound className="w-4 h-4" />}
                  验证并连接
                </button>
                <button
                  type="button"
                  onClick={closePasswordPrompt}
                  disabled={submittingPassword}
                  className="rounded-xl border border-edge bg-panelHover px-4 py-2.5 text-sm text-slate-300 disabled:opacity-40"
                >
                  取消
                </button>
              </div>
            </form>
          </div>
        </div>
      )}

      {/* Device Detail Modal */}
      {detailTarget && (() => {
        const d = devices.find((item) => item.id === detailTarget.id) || detailTarget;
        const isSelf = d.id === selfDeviceId;
        const isBusy = connectingId === d.id;
        const lastQuality = streamQuality?.[d.id];
        const qualityBadge = lastQuality ? QUALITY_BADGES[lastQuality.level] : undefined;
        return (
          <div
            className="fixed inset-0 z-50 bg-black/70 backdrop-blur-sm flex items-center justify-center p-4"
            onClick={() => setDetailTarget(null)}
          >
            <div
              className="w-full max-w-lg rounded-2xl border border-edge bg-panel p-5 space-y-4 shadow-2xl"
              onClick={(e) => e.stopPropagation()}
            >
              <div className="flex items-start justify-between gap-3">
                <div className="min-w-0">
                  <div className="flex items-center gap-2">
                    <h3 className="font-bold text-base text-slate-50 truncate">{d.name}</h3>
                    {isSelf && (
                      <span className="text-[10px] px-1.5 py-0.5 rounded bg-slate-800 text-slate-300 border border-edge">
                        本机
                      </span>
                    )}
                    {d.has_access_password && (
                      <span className="inline-flex items-center gap-0.5 text-[10px] px-1.5 py-0.5 rounded bg-amber-500/15 text-amber-200 border border-amber-500/35">
                        <Lock className="w-2.5 h-2.5" /> 需密码
                      </span>
                    )}
                  </div>
                  <div className="text-xs text-slate-400 mt-0.5">
                    {d.owner_username} · {d.mesh_ip}
                  </div>
                </div>
                <button
                  type="button"
                  aria-label="关闭设备详情"
                  onClick={() => setDetailTarget(null)}
                  className="rounded-lg p-1 text-slate-400 hover:bg-panelHover hover:text-slate-100"
                >
                  <X className="w-4 h-4" />
                </button>
              </div>

              <div className="rounded-xl border border-edge/80 bg-obsidian/70 p-3.5 space-y-2 text-xs">
                <div className="flex items-center justify-between gap-3">
                  <span className="text-slate-400 shrink-0">网络链路</span>
                  <span className="font-medium text-right">
                    {d.route_type === "lan_direct" ? (
                      <span className="text-emerald-300">局域网直连</span>
                    ) : d.route_type === "ipv6_direct" ? (
                      <span className="text-sky-300">IPv6 直连</span>
                    ) : d.route_type === "p2p" ? (
                      <span className="text-emerald-300">极速直连</span>
                    ) : d.route_type?.startsWith("relay") ? (
                      <span className="text-amber-300">私有中继</span>
                    ) : (
                      d.route_type || "-"
                    )}
                    {d.latency_ms != null ? ` · ${d.latency_ms.toFixed(1)} ms` : ""}
                  </span>
                </div>
                <div className="flex items-center justify-between gap-3">
                  <span className="text-slate-400 flex items-center gap-1 shrink-0">
                    <Cpu className="w-3.5 h-3.5 text-sky-400" /> 显卡
                  </span>
                  <span className="text-slate-200 truncate text-right font-medium" title={d.gpu || ""}>
                    {(() => {
                      const parts = (d.gpu || "")
                        .split(/\s*\/\s*/)
                        .map((s) => s.trim())
                        .filter(Boolean);
                      if (parts.length === 0) return "检测中";
                      const physical = parts.filter(
                        (n) =>
                          !/orayidd|gameviewer|sudomaker|apollo|iddsample|parsec|virtual\s*display|indirect\s*display|microsoft\s+(?:basic|remote)\s+display|luminoncore|spacedesk|todesk|sunlogin|citrix/i.test(
                            n,
                          ),
                      );
                      return Array.from(new Set(physical.length > 0 ? physical : parts)).join(" / ");
                    })()}
                  </span>
                </div>
                <div className="flex items-center justify-between gap-3">
                  <span className="text-slate-400 shrink-0">处理器</span>
                  <span className="text-slate-200 truncate text-right">{d.cpu || "-"}</span>
                </div>
                <div className="flex items-center justify-between gap-3">
                  <span className="text-slate-400 shrink-0">唤醒网卡 MAC</span>
                  <span className="font-mono text-slate-200">{d.mac_address || "未登记"}</span>
                </div>
                <div className="flex items-center justify-between gap-3">
                  <span className="text-slate-400 shrink-0">可见范围</span>
                  <span className="text-slate-200">{d.visibility === "private" ? "仅自己可见" : "团队可见"}</span>
                </div>
                {lastQuality && qualityBadge && (
                  <div className="pt-2 border-t border-edge/60 space-y-1">
                    <div className="flex items-center justify-between gap-2">
                      <span className="text-slate-400 shrink-0">上次远控</span>
                      <span className="text-right">
                        <span className={`font-semibold ${qualityBadge.className}`}>{qualityBadge.label}</span>
                        <span className="text-slate-400"> · {formatQualityDetail(lastQuality)}</span>
                      </span>
                    </div>
                    {lastQuality.level !== "good" && lastQuality.hint && (
                      <p className="text-[11px] leading-relaxed text-amber-200/90">{lastQuality.hint}</p>
                    )}
                  </div>
                )}
              </div>

              <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
                <div className="flex flex-wrap items-center gap-2">
                  {d.mac_address && (
                    <button
                      type="button"
                      onClick={() =>
                        void onWake(d)
                          .then(() => notify(`已向 ${d.name} 发送远程开机指令`))
                          .catch((e) => notify(e.message))
                      }
                      className="inline-flex items-center gap-1 rounded-xl border border-edge bg-panelHover px-3 py-1.5 text-xs text-slate-200 hover:border-emerald-500/40"
                    >
                      <Power className="w-3.5 h-3.5 text-emerald-400" />
                      远程开机
                    </button>
                  )}
                  {d.rustdesk_id && !isSelf && (
                    <button
                      type="button"
                      disabled={isBusy}
                      onClick={() => {
                        setDetailTarget(null);
                        void runConnectAction("rustdesk", d);
                      }}
                      className="inline-flex items-center gap-1 rounded-xl border border-emerald-500/35 bg-emerald-500/10 px-3 py-1.5 text-xs font-semibold text-emerald-200 hover:bg-emerald-500/20 disabled:opacity-40"
                    >
                      <MousePointer2 className="w-3.5 h-3.5" />
                      轻办公模式
                    </button>
                  )}
                  <button
                    type="button"
                    onClick={() => {
                      setDetailTarget(null);
                      openEdit(d);
                    }}
                    className="inline-flex items-center gap-1 rounded-xl border border-edge bg-panelHover px-3 py-1.5 text-xs text-slate-200 hover:text-white"
                  >
                    <Edit3 className="w-3.5 h-3.5" />
                    编辑
                  </button>
                </div>

                <button
                  type="button"
                  onClick={() => {
                    if (confirmDeleteDeviceId === d.id) {
                      setDetailTarget(null);
                    }
                    handleDeleteDeviceClick(d);
                  }}
                  className={`inline-flex items-center gap-1 rounded-xl border px-3 py-1.5 text-xs font-semibold transition-colors ${
                    confirmDeleteDeviceId === d.id
                      ? "border-red-400/70 bg-red-500/25 text-red-100"
                      : "border-red-500/30 bg-red-500/10 text-red-200 hover:bg-red-500/20"
                  }`}
                >
                  <Trash2 className="w-3.5 h-3.5" />
                  {confirmDeleteDeviceId === d.id ? "确认删除?" : "移除设备"}
                </button>
              </div>
            </div>
          </div>
        );
      })()}

      {/* Edit Device Modal */}
      {editTarget && (
        <div className="fixed inset-0 z-50 bg-black/70 backdrop-blur-sm flex items-center justify-center p-4">
          <div className="w-full max-w-md rounded-2xl border border-edge bg-panel p-6 space-y-4">
            <div className="flex items-center justify-between">
              <h3 className="font-bold text-slate-100">编辑设备信息</h3>
              <button type="button" onClick={() => setEditTarget(null)} className="text-slate-400 hover:text-slate-100">
                <X className="w-4 h-4" />
              </button>
            </div>
            <form onSubmit={submitEdit} className="space-y-3 text-xs">
              <div>
                <label className="block text-slate-400 mb-1">设备名称</label>
                <input
                  value={editName}
                  onChange={(e) => setEditName(e.target.value)}
                  required
                  className="w-full rounded-xl border border-edge bg-panelHover px-3 py-2 text-sm text-slate-100"
                />
              </div>
              <div>
                <label className="block text-slate-400 mb-1">唤醒网卡 MAC（用于 WOL 远程开机）</label>
                <input
                  value={editMac}
                  onChange={(e) => setEditMac(e.target.value)}
                  placeholder="aa:bb:cc:dd:ee:ff"
                  className="w-full rounded-xl border border-edge bg-panelHover px-3 py-2 text-sm text-slate-100 font-mono"
                />
              </div>
              <div>
                <label className="block text-slate-400 mb-1">可见范围</label>
                <select
                  value={editVis}
                  onChange={(e) => setEditVis(e.target.value as "team" | "private")}
                  className="w-full rounded-xl border border-edge bg-panelHover px-3 py-2 text-sm text-slate-100"
                >
                  <option value="team">团队可见（所有同事可连）</option>
                  <option value="private">仅自己可见</option>
                </select>
              </div>
              <button type="submit" className="w-full rounded-xl bg-sky-400 py-2.5 text-sm font-bold text-slate-950">
                保存修改
              </button>
            </form>
          </div>
        </div>
      )}
    </div>
  );
}
