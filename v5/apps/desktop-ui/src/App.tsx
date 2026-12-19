import { FormEvent, MouseEvent as ReactMouseEvent, useCallback, useEffect, useRef, useState } from 'react';
import {
  Monitor,
  Smartphone,
  Server,
  Zap,
  Shield,
  Copy,
  Check,
  Cpu,
  Volume2,
  VolumeX,
  Headphones,
  Play,
  Square,
  Sliders,
  RefreshCw,
  LogOut,
  Globe,
  LogIn,
  Download,
  Trash2,
  Pencil,
  MoreHorizontal,
  X,
  Scissors,
  ClipboardPaste,
  CheckSquare,
  FolderUp,
  ShieldCheck,
  ExternalLink,
  Lock,
  LockOpen,
  EyeOff,
  Palette,
  Sparkles,
  Crosshair,
  Mic,
} from 'lucide-react';
import { BrandLogo } from './components/BrandLogo';
import { ContextMenuItem, DesktopContextMenu } from './components/DesktopContextMenu';
import { HotkeyConflictBanner, HotkeyConflictPanel } from './components/HotkeyConflictPanel';
import { ActiveSessionTarget, SessionOverlay } from './components/SessionOverlay';
import {
  AudioOutputDevice,
  autoDeployVirtualDisplayDriver,
  checkAppUpdate,
  checkHotkeyConflicts,
  checkVirtualDisplayDriver,
  ControlPlaneDevice,
  deleteControlPlaneDevice,
  downloadAndInstallUpdate,
  fetchControlPlaneDevices,
  formatHostPort,
  getDefaultHotkeyCombo,
  getHostServiceStatus,
  getRuntimeInfo,
  HotkeyConflictReport,
  importVirtualDisplayDriverPackage,
  installHostService,
  isTauriRuntime,
  launchNativeViewer,
  listAudioOutputDevices,
  loginControlPlane,
  logoutControlPlane,
  NativeRuntimeInfo,
  normalizeTargetFps,
  onVirtualDisplayDeployProgress,
  openVirtualDisplayGuide,
  pickVirtualDisplayDriverPackage,
  resetHotkeyOverrides,
  restartElevatedHost,
  saveAudioPrefs,
  saveHotkeyOverride,
  sendControlPlaneHeartbeat,
  setAutoUpdateEnabled,
  startNativeHost,
  stopLegacyApollo,
  stopNativeHost,
  TargetFpsOption,
  uninstallHostService,
  updateControlPlaneDevice,
  UpdateCheckResult,
  VideoCodecOption,
  VirtualDisplayActionResult,
  VirtualDisplayDeployProgress,
  VirtualDisplayDeployStage,
  VirtualDisplayDriverInfo,
} from './lib/bridge';

function toPreviewOverlayCodec(codec: VideoCodecOption): ActiveSessionTarget['codec'] {
  return codec === 'av1' ? 'hevc' : codec;
}

function normalizeControlPlaneUrl(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return '';
  try {
    const u = new URL(trimmed);
    const cleanPath = u.pathname.replace(/\/index\.html$/i, '').replace(/\/+$/, '');
    return `${u.origin}${cleanPath}`;
  } catch {
    return trimmed.replace(/\/+$/, '');
  }
}

type TabKey = 'devices' | 'platforms' | 'host';

const VDA_STAGE_LABELS: Record<VirtualDisplayDeployStage, string> = {
  probing: '探测环境',
  downloading: '下载中',
  verifying: '安全校验',
  installing: '驱动注册',
  rechecking: '复检状态',
  done: '已完成',
  fallback: '引导兜底',
};

const VDA_DEPLOY_STEPS: ReadonlyArray<{
  key: 'probing' | 'downloading' | 'verifying' | 'installing' | 'rechecking';
  label: string;
}> = [
  { key: 'probing', label: '探测' },
  { key: 'downloading', label: '下载' },
  { key: 'verifying', label: '安全校验' },
  { key: 'installing', label: '驱动注册' },
  { key: 'rechecking', label: '复检' },
];

function getVdaStageIndex(stage: VirtualDisplayDeployStage): number {
  switch (stage) {
    case 'probing':
      return 0;
    case 'downloading':
      return 1;
    case 'verifying':
      return 2;
    case 'installing':
      return 3;
    case 'rechecking':
      return 4;
    case 'done':
      return 5;
    case 'fallback':
      return -1;
  }
}

function formatVdaBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
  if (bytes < 1024) return `${Math.round(bytes)} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function formatVdaByteSummary(downloaded: number, total: number): string {
  if (total > 0) {
    return `${formatVdaBytes(downloaded)} / ${formatVdaBytes(total)}`;
  }
  if (downloaded > 0) {
    return `已下载 ${formatVdaBytes(downloaded)}`;
  }
  return '';
}

function normalizeVdaStage(raw: unknown): VirtualDisplayDeployStage {
  switch (raw) {
    case 'probing':
    case 'downloading':
    case 'verifying':
    case 'installing':
    case 'rechecking':
    case 'done':
    case 'fallback':
      return raw;
    default:
      return 'probing';
  }
}

const PLATFORM_STACKS = [
  {
    name: 'Windows x64 / ARM64',
    role: '主控 + 被控全功能原生内核',
    engine: 'Rust sw-host / sw-client + Tauri v2',
    video: 'DXGI + Media Foundation 硬件 AV1 / HEVC / H.264 零拷贝 · 4:4:4 真彩无损',
    audio: 'WASAPI 48kHz 立体声环回 + 双向 DTX 语音回传 + 防打扰静音恢复',
    cursor: '0ms 原生 Win32 HCURSOR + 3D/游戏 Raw Input 相对鼠标（全路径防锁死）',
    network: 'IPv4/IPv6 双栈竞速：局域网直连 → 公网打洞 → 加密中继（后台自动无感升直连）',
  },
  {
    name: 'macOS 13+ (Apple Silicon & Intel)',
    role: '主控 + 被控双原生 Swift 引擎',
    engine: 'SwiftPM + CSilkWarp (libsw_ffi.a)',
    video: 'VideoToolbox 硬件编解码 + Metal NV12 零拷贝渲染 + ScreenCaptureKit',
    audio: 'AVAudioEngine 48kHz 低延迟立体声输出',
    cursor: '0ms 原生 Quartz NSCursor（BGRA 热点自动映射）',
    network: '内置 sw_client_connect_public，公网免 VPN 权限秒连',
  },
  {
    name: 'Android 10+ (arm64-v8a / x86_64)',
    role: '手机 / 平板原生态低延迟主控端',
    engine: 'Kotlin + NDK CMake JNI + libsw_ffi.so',
    video: 'MediaCodec KEY_LOW_LATENCY=1 直出 GPU SurfaceView',
    audio: 'AudioTrack PERFORMANCE_MODE_LOW_LATENCY 48kHz',
    cursor: '直触多点压感手写笔 + 虚拟触控板（双指右键/滚轮）',
    network: '4G/5G 运营商级 NAT 下自动走公网高速加密中继，免 VpnService',
  },
  {
    name: '鸿蒙 HarmonyOS NEXT (API 12+)',
    role: '手机 / 平板 / 2in1 原生 ArkTS 主控端',
    engine: 'ArkTS + C++ NAPI + libsw_ffi.so (ohos-aarch64)',
    video: 'OH_VideoDecoder AVCodec 零拷贝直出 XComponent OHNativeWindow',
    audio: 'OHAudioRenderer AUDIOSTREAM_LATENCY_MODE_FAST 48kHz',
    cursor: 'ArkUI 原生触控事件直传 TouchEvent + 虚拟触控板切换',
    network: '原生支持控制中心登录与公网 P2P/中继穿透',
  },
];

export default function App() {
  const [tab, setTab] = useState<TabKey>('devices');
  const [runtime, setRuntime] = useState<NativeRuntimeInfo | null>(null);
  const [guestMode, setGuestMode] = useState(false);

  // Login form state
  const [loginApiUrl, setLoginApiUrl] = useState('');
  const [loginUser, setLoginUser] = useState('admin');
  const [loginPass, setLoginPass] = useState('');
  const [loginLoading, setLoginLoading] = useState(false);
  const [loginError, setLoginError] = useState('');

  // Devices state
  const [devices, setDevices] = useState<ControlPlaneDevice[]>([]);
  const [devicesLoading, setDevicesLoading] = useState(false);
  const [devicesError, setDevicesError] = useState('');

  // Quick direct/public connect bar
  const [directIp, setDirectIp] = useState('127.0.0.1');
  const [directPort, setDirectPort] = useState('19850');
  const [directCodec, setDirectCodec] = useState<VideoCodecOption>('hevc');
  const [defaultBitrate, setDefaultBitrate] = useState(20000);
  const [targetFps, setTargetFps] = useState<TargetFpsOption>(60);
  const [clarityLock, setClarityLock] = useState(false);
  const [preferYuv444, setPreferYuv444] = useState(false);
  const [forceRelayMode, setForceRelayMode] = useState(false);

  // Client audio playback preferences (persisted in session.json)
  const [audioDevices, setAudioDevices] = useState<AudioOutputDevice[]>([]);
  const [audioDevicesLoading, setAudioDevicesLoading] = useState(false);
  const [audioDeviceId, setAudioDeviceId] = useState('');
  const [audioVolume, setAudioVolume] = useState(100);
  const audioSaveTimerRef = useRef<number | null>(null);

  // Host daemon settings
  const [hostBind, setHostBind] = useState('0.0.0.0:19850');
  const [hostCodec, setHostCodec] = useState<VideoCodecOption>('hevc');
  const [hostFps, setHostFps] = useState(144);
  const [hostBitrate, setHostBitrate] = useState(20000);
  const [hostAudio, setHostAudio] = useState(true);
  const [hostAutoMute, setHostAutoMute] = useState(false);
  const [hostArsEnabled, setHostArsEnabled] = useState(true);

  // Windows system service mode & SudoVDA virtual display driver status
  const [serviceBusy, setServiceBusy] = useState(false);
  const [serviceRefreshing, setServiceRefreshing] = useState(false);
  const [serviceFeedback, setServiceFeedback] = useState<{
    kind: 'info' | 'ok' | 'err';
    text: string;
  } | null>(null);
  const [vdaInfo, setVdaInfo] = useState<VirtualDisplayDriverInfo | null>(null);
  const [vdaBusy, setVdaBusy] = useState(false);
  const [vdaActionMode, setVdaActionMode] = useState<'auto' | 'import' | 'guide' | null>(null);
  const [vdaRefreshing, setVdaRefreshing] = useState(false);
  const [vdaProgress, setVdaProgress] = useState<VirtualDisplayDeployProgress | null>(null);
  const [vdaFeedback, setVdaFeedback] = useState<{
    kind: 'info' | 'ok' | 'warn' | 'err';
    text: string;
  } | null>(null);
  const vdaMountedRef = useRef(true);
  const vdaUnlistenRef = useRef<(() => void) | null>(null);
  const vdaBusyRef = useRef(false);
  const vdaLastStageIdxRef = useRef(0);

  const [bannerMsg, setBannerMsg] = useState('');
  const [bannerKind, setBannerKind] = useState<'info' | 'ok' | 'err'>('info');
  const [connectingId, setConnectingId] = useState<string | null>(null);
  const [copiedId, setCopiedId] = useState<string | null>(null);
  const [activeSession, setActiveSession] = useState<ActiveSessionTarget | null>(null);
  const [updateInfo, setUpdateInfo] = useState<UpdateCheckResult | null>(null);
  const [updateBusy, setUpdateBusy] = useState(false);
  const [updateStatus, setUpdateStatus] = useState('');
  const [autoUpdate, setAutoUpdate] = useState(true);
  const autoUpdateRef = useRef(true);
  const autoInstallingRef = useRef(false);

  // Desktop right-click context menu & Edit/Delete Device modal state
  const [ctxMenu, setCtxMenu] = useState<{
    x: number;
    y: number;
    header?: string;
    subHeader?: string;
    items: ContextMenuItem[];
  } | null>(null);
  const [editingDevice, setEditingDevice] = useState<ControlPlaneDevice | null>(null);
  const [editName, setEditName] = useState('');
  const [editVisibility, setEditVisibility] = useState<'team' | 'private'>('team');
  const [editMac, setEditMac] = useState('');
  const [editBroadcast, setEditBroadcast] = useState('255.255.255.255');
  const [editBusy, setEditBusy] = useState(false);
  const [editError, setEditError] = useState('');

  const [deletingDevice, setDeletingDevice] = useState<ControlPlaneDevice | null>(null);
  const [deleteBusy, setDeleteBusy] = useState(false);
  const [deleteError, setDeleteError] = useState('');

  // Local viewer hotkey conflict detection & customization state
  const [hotkeyReport, setHotkeyReport] = useState<HotkeyConflictReport | null>(null);
  const [hotkeyChecking, setHotkeyChecking] = useState(false);
  const [hotkeyMutatingId, setHotkeyMutatingId] = useState<string | null>(null);
  const [hotkeyError, setHotkeyError] = useState('');
  const [hotkeyBannerDismissed, setHotkeyBannerDismissed] = useState(false);
  const hotkeyAutoCheckedRef = useRef(false);
  const hotkeyCheckSeqRef = useRef(0);
  const scrollToHotkeysPendingRef = useRef(false);

  const loggedIn = Boolean(runtime?.session?.token);
  const inConsole = loggedIn || guestMode;

  const runHotkeyConflictCheck = useCallback(async (isManual = false) => {
    const seq = ++hotkeyCheckSeqRef.current;
    setHotkeyChecking(true);
    setHotkeyMutatingId(null);
    setHotkeyError('');
    try {
      const report = await checkHotkeyConflicts();
      if (seq !== hotkeyCheckSeqRef.current) return;
      setHotkeyReport(report);
      if (isManual && report.conflictCount > 0) {
        setHotkeyBannerDismissed(false);
      } else if (report.conflictCount === 0) {
        setHotkeyBannerDismissed(false);
      }
    } catch (err) {
      if (seq !== hotkeyCheckSeqRef.current) return;
      setHotkeyError(err instanceof Error ? err.message : String(err));
    } finally {
      if (seq === hotkeyCheckSeqRef.current) {
        setHotkeyChecking(false);
      }
    }
  }, []);

  const handleSaveHotkeyOverride = useCallback(async (id: string, combo: string) => {
    const seq = ++hotkeyCheckSeqRef.current;
    setHotkeyChecking(false);
    setHotkeyMutatingId(id);
    setHotkeyError('');
    try {
      const nextReport = await saveHotkeyOverride(id, combo);
      if (seq !== hotkeyCheckSeqRef.current) return;
      setHotkeyReport(nextReport);
      if (nextReport.conflictCount === 0) {
        setHotkeyBannerDismissed(false);
      }
    } finally {
      if (seq === hotkeyCheckSeqRef.current) {
        setHotkeyMutatingId(null);
      }
    }
  }, []);

  const handleResetHotkeyOverrides = useCallback(async (id?: string) => {
    const seq = ++hotkeyCheckSeqRef.current;
    const normalizedId = id && id.trim().length > 0 ? id.trim() : undefined;
    setHotkeyChecking(false);
    setHotkeyMutatingId(normalizedId ?? '__all__');
    setHotkeyError('');
    try {
      const nextReport = await resetHotkeyOverrides(normalizedId);
      if (seq !== hotkeyCheckSeqRef.current) return;
      setHotkeyReport(nextReport);
      if (nextReport.conflictCount === 0) {
        setHotkeyBannerDismissed(false);
      }
    } finally {
      if (seq === hotkeyCheckSeqRef.current) {
        setHotkeyMutatingId(null);
      }
    }
  }, []);

  const jumpToHotkeySettings = useCallback(() => {
    if (tab === 'host') {
      document.getElementById('sw-hotkey-conflict-card')?.scrollIntoView({
        behavior: 'smooth',
        block: 'start',
      });
    } else {
      scrollToHotkeysPendingRef.current = true;
      setTab('host');
    }
  }, [tab]);

  const refreshDevices = useCallback(async () => {
    if (!runtime?.session?.token) return;
    setDevicesLoading(true);
    setDevicesError('');
    try {
      const list = await fetchControlPlaneDevices(runtime.session);
      list.sort((a, b) => {
        const aV5 = a.id.startsWith('sw5-') ? 1 : 0;
        const bV5 = b.id.startsWith('sw5-') ? 1 : 0;
        if (bV5 !== aV5) return bV5 - aV5;
        if (Number(b.online) !== Number(a.online)) return Number(b.online) - Number(a.online);
        if (Number(b.isHost) !== Number(a.isHost)) return Number(b.isHost) - Number(a.isHost);
        return a.name.localeCompare(b.name);
      });
      setDevices(list);
    } catch (err) {
      setDevicesError(err instanceof Error ? err.message : String(err));
    } finally {
      setDevicesLoading(false);
    }
  }, [runtime?.session]);

  const triggerSilentInstall = useCallback(async (info: UpdateCheckResult, isAuto: boolean) => {
    if (autoInstallingRef.current) return;
    autoInstallingRef.current = true;
    setUpdateBusy(true);
    setUpdateStatus(
      isAuto
        ? `检测到新版 v${info.latestVersion}，正在后台静默下载校验并自动升级...`
        : `正在从自建高带宽镜像静默下载并安装 v${info.latestVersion}...`
    );
    setBannerKind('info');
    setBannerMsg(`正在后台静默升级至 v${info.latestVersion}（免人工干预，安装完成后将自动重启）...`);
    try {
      const msg = await downloadAndInstallUpdate(info, true);
      setUpdateStatus(msg);
      setBannerKind('ok');
      setBannerMsg(msg);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setUpdateStatus(msg);
      setBannerKind('err');
      setBannerMsg(`自动升级失败：${msg}`);
      autoInstallingRef.current = false;
      setUpdateBusy(false);
    }
  }, []);

  const runUpdateCheck = useCallback(
    async (overrideUrl?: string, silent = false, autoPrefOverride?: boolean) => {
      if (autoInstallingRef.current) return;
      setUpdateBusy(true);
      if (!silent) setUpdateStatus('正在向自建国内镜像检查更新...');
      try {
        const res = await checkAppUpdate(overrideUrl);
        setUpdateInfo(res);
        const shouldAuto = autoPrefOverride ?? autoUpdateRef.current;
        if (res.hasUpdate) {
          if (shouldAuto && isTauriRuntime()) {
            await triggerSilentInstall(res, true);
            return;
          }
          setUpdateStatus(`发现新版本 v${res.latestVersion}（${res.source}）`);
        } else if (!silent) {
          setUpdateStatus(`已是最新版本 v${res.currentVersion}`);
        } else {
          setUpdateStatus('');
        }
      } catch (err) {
        if (!silent) setUpdateStatus(err instanceof Error ? err.message : String(err));
      } finally {
        if (!autoInstallingRef.current) {
          setUpdateBusy(false);
        }
      }
    },
    [triggerSilentInstall]
  );

  const handleInstallUpdate = async () => {
    if (!updateInfo) return;
    await triggerSilentInstall(updateInfo, false);
  };

  const handleToggleAutoUpdate = async () => {
    const next = !autoUpdate;
    setAutoUpdate(next);
    autoUpdateRef.current = next;
    try {
      await setAutoUpdateEnabled(next);
      setRuntime((prev) => (prev ? { ...prev, session: { ...prev.session, autoUpdate: next } } : prev));
      setUpdateStatus(next ? '已开启自动静默更新：发现新版本将免干预自动升级' : '已关闭自动静默更新（仍可随时手动检查）');
      if (next && updateInfo?.hasUpdate && isTauriRuntime()) {
        await triggerSilentInstall(updateInfo, true);
      }
    } catch (err) {
      setUpdateStatus(err instanceof Error ? err.message : String(err));
    }
  };

  const handleStopLegacyApollo = async () => {
    try {
      const msg = await stopLegacyApollo();
      setBannerMsg(msg);
      const refreshed = await getRuntimeInfo();
      setRuntime(refreshed);
    } catch (err) {
      setBannerMsg(err instanceof Error ? err.message : String(err));
    }
  };

  const handleRestartElevated = async () => {
    try {
      const msg = await restartElevatedHost();
      setBannerKind('ok');
      setBannerMsg(msg);
    } catch (err) {
      setBannerKind('err');
      setBannerMsg(err instanceof Error ? err.message : String(err));
    }
  };

  const refreshHostServiceStatus = useCallback(async (showFeedback = false) => {
    setServiceRefreshing(true);
    try {
      const status = await getHostServiceStatus();
      const refreshed = await getRuntimeInfo().catch(() => null);
      if (refreshed) {
        setRuntime({
          ...refreshed,
          hostServiceInstalled: status.installed,
          hostServiceRunning: status.running,
          hostServiceState: status.state,
          hostRunning: status.running || refreshed.hostRunning,
        });
      } else {
        setRuntime((prev) =>
          prev
            ? {
                ...prev,
                hostServiceInstalled: status.installed,
                hostServiceRunning: status.running,
                hostServiceState: status.state,
                hostRunning: status.running
                  ? true
                  : prev.hostServiceRunning
                    ? false
                    : prev.hostRunning,
              }
            : prev
        );
      }
      if (showFeedback) {
        const text = status.running
          ? '系统服务 SilkWarpV5HostSvc 正在以 SYSTEM 权限运行（支持锁屏 / UAC 穿透与真 Ctrl+Alt+Del）'
          : status.installed
            ? `系统服务已安装，当前状态：${status.state}`
            : '当前未安装 Windows 系统服务（运行于普通用户态）';
        setServiceFeedback({ kind: status.running ? 'ok' : 'info', text });
      }
    } catch (err) {
      if (showFeedback) {
        setServiceFeedback({
          kind: 'err',
          text: `查询系统服务状态失败：${err instanceof Error ? err.message : String(err)}`,
        });
      }
    } finally {
      setServiceRefreshing(false);
    }
  }, []);

  const handleInstallOrSyncHostService = useCallback(
    async (isSync = false) => {
      if (!runtime) return;
      setServiceBusy(true);
      setServiceFeedback({
        kind: 'info',
        text: isSync
          ? '正在将当前配置安全写入服务配置并同步重启系统服务（如需授权请在 UAC 弹窗点「是」）...'
          : '正在安装并启用 Windows 系统服务（请在弹出的 Windows UAC 窗口点击「是」）...',
      });
      try {
        const status = await installHostService({
          bind: hostBind,
          codec: hostCodec,
          fps: hostFps,
          bitrateKbps: hostBitrate,
          audioEnabled: hostAudio,
          muteHostOnConnect: hostAutoMute,
          arsEnabled: hostArsEnabled,
        });
        const refreshed = await getRuntimeInfo().catch(() => null);
        if (refreshed) {
          setRuntime(refreshed);
        } else {
          setRuntime((prev) =>
            prev
              ? {
                  ...prev,
                  hostRunning: status.running || prev.hostRunning,
                  hostBind,
                  hostServiceInstalled: status.installed,
                  hostServiceRunning: status.running,
                  hostServiceState: status.state,
                  session: { ...prev.session, arsEnabled: hostArsEnabled },
                }
              : prev
          );
        }
        const okText = status.running
          ? isSync
            ? '已将最新凭据、编码/ARS 配置与核心二进制同步至系统服务，SYSTEM 受控内核运行中。'
            : 'Windows 系统服务已安装并启动（SYSTEM 运行中），现已支持锁屏 / UAC 穿透与真 Ctrl+Alt+Del。'
          : `系统服务已安装（当前状态：${status.state}），请稍候点击刷新确认运行状态。`;
        setServiceFeedback({ kind: status.running ? 'ok' : 'info', text: okText });
        setBannerMsg('');
        if (status.running) {
          sendControlPlaneHeartbeat(true).catch(() => {});
        }
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        setServiceFeedback({ kind: 'err', text: msg });
        setBannerMsg('');
      } finally {
        setServiceBusy(false);
      }
    },
    [hostArsEnabled, hostAudio, hostAutoMute, hostBind, hostBitrate, hostCodec, hostFps, runtime]
  );

  const handleUninstallHostService = useCallback(async () => {
    setServiceBusy(true);
    setServiceFeedback({
      kind: 'info',
      text: '正在卸载 Windows 系统服务并切回用户态受控（请在 UAC 弹窗点击「是」）...',
    });
    try {
      const status = await uninstallHostService();
      const refreshed = await getRuntimeInfo().catch(() => null);
      if (refreshed) {
        setRuntime(refreshed);
      } else {
        setRuntime((prev) =>
          prev
            ? {
                ...prev,
                hostServiceInstalled: status.installed,
                hostServiceRunning: status.running,
                hostServiceState: status.state,
              }
            : prev
        );
      }
      const okText =
        '已卸载 Windows 系统服务并清理服务配置，已自动切换回普通用户态受控模式。';
      setServiceFeedback({ kind: 'ok', text: okText });
      setBannerMsg('');
      sendControlPlaneHeartbeat(Boolean(refreshed?.hostRunning ?? true)).catch(() => {});
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setServiceFeedback({ kind: 'err', text: msg });
      setBannerMsg('');
    } finally {
      setServiceBusy(false);
    }
  }, []);

  useEffect(() => {
    vdaMountedRef.current = true;
    return () => {
      vdaMountedRef.current = false;
      vdaUnlistenRef.current?.();
      vdaUnlistenRef.current = null;
    };
  }, []);

  const attachVdaProgressListener = useCallback(async () => {
    vdaUnlistenRef.current?.();
    vdaUnlistenRef.current = null;
    const unlisten = await onVirtualDisplayDeployProgress((progress) => {
      if (!vdaMountedRef.current) return;
      const stage = normalizeVdaStage(progress.stage);
      const stageIdx = getVdaStageIndex(stage);
      if (stageIdx >= 0 && stageIdx <= 4) {
        vdaLastStageIdxRef.current = stageIdx;
      }
      setVdaProgress({
        stage,
        percent: Math.max(0, Math.min(100, Math.round(Number(progress.percent) || 0))),
        bytesDownloaded: Math.max(0, Number(progress.bytesDownloaded) || 0),
        bytesTotal: Math.max(0, Number(progress.bytesTotal) || 0),
        message: typeof progress.message === 'string' ? progress.message : '',
      });
    });
    if (!vdaMountedRef.current) {
      unlisten();
      return () => {};
    }
    vdaUnlistenRef.current = unlisten;
    return () => {
      if (vdaUnlistenRef.current === unlisten) {
        vdaUnlistenRef.current = null;
      }
      unlisten();
    };
  }, []);

  const syncVdaActionResult = useCallback(async (res: VirtualDisplayActionResult) => {
    if (!vdaMountedRef.current) return;
    setRuntime((prev) =>
      prev
        ? {
            ...prev,
            virtualDisplayDriverInstalled: res.installed,
            virtualDisplayDriverVersion: res.version,
          }
        : prev
    );
    setVdaInfo((prev) => ({
      installed: res.installed,
      version: res.version,
      localPackageFound: prev?.localPackageFound ?? false,
      localPackagePath: prev?.localPackagePath ?? '',
      guideUrl: res.guideUrl || prev?.guideUrl || '',
    }));
    if (isTauriRuntime()) {
      try {
        const latest = await checkVirtualDisplayDriver();
        if (!vdaMountedRef.current) return;
        setVdaInfo(latest);
        setRuntime((prev) =>
          prev
            ? {
                ...prev,
                virtualDisplayDriverInstalled: latest.installed,
                virtualDisplayDriverVersion: latest.version,
              }
            : prev
        );
      } catch {
        // keep action result snapshot already applied above
      }
    }
  }, []);

  const finalizeVdaActionUi = useCallback((res: VirtualDisplayActionResult) => {
    if (!vdaMountedRef.current) return;
    const succeeded =
      res.installed ||
      res.action === 'already_installed' ||
      res.action === 'installed_local' ||
      res.action === 'installed_online' ||
      res.action === 'installed_imported';
    const isRebootRequired = res.action === 'reboot_required';
    const isFallback = res.action === 'opened_guide';

    if (succeeded || isRebootRequired) {
      setVdaProgress((prev) => ({
        stage: 'done',
        percent: 100,
        bytesDownloaded: prev?.bytesDownloaded ?? 0,
        bytesTotal: prev?.bytesTotal ?? 0,
        message: '',
      }));
    } else if (isFallback) {
      setVdaProgress((prev) => ({
        stage: 'fallback',
        percent: 100,
        bytesDownloaded: prev?.bytesDownloaded ?? 0,
        bytesTotal: prev?.bytesTotal ?? 0,
        message: '',
      }));
    } else {
      setVdaProgress(null);
    }

    const kind: 'info' | 'ok' | 'warn' = succeeded
      ? 'ok'
      : isRebootRequired
        ? 'warn'
        : isFallback && isTauriRuntime()
          ? 'warn'
          : 'info';
    setVdaFeedback({
      kind,
      text: res.message,
    });
    setBannerMsg('');
  }, []);

  const refreshVirtualDisplayStatus = useCallback(async (showFeedback = false) => {
    setVdaRefreshing(true);
    if (showFeedback && !vdaBusyRef.current) {
      setVdaProgress(null);
    }
    try {
      const info = await checkVirtualDisplayDriver();
      if (!vdaMountedRef.current) return;
      setVdaInfo(info);
      setRuntime((prev) =>
        prev
          ? {
              ...prev,
              virtualDisplayDriverInstalled: info.installed,
              virtualDisplayDriverVersion: info.version,
            }
          : prev
      );
      if (showFeedback) {
        setVdaFeedback({
          kind: info.installed ? 'ok' : 'info',
          text: info.installed
            ? `复检通过：SudoVDA IddCx 虚拟屏驱动已就绪${info.version ? `（协议 v${info.version}）` : ''}。`
            : info.localPackageFound
              ? '仍未检测到已启用的 SudoVDA 驱动，已发现本机预置驱动包，可点击「一键自动部署驱动」完成校验与注册。'
              : '未检测到 SudoVDA 虚拟屏驱动（无头/合盖主机建议点击「一键自动部署驱动」，或点击「导入本地包（.zip/.inf）」离线部署）。',
        });
      }
    } catch (err) {
      if (showFeedback && vdaMountedRef.current) {
        setVdaFeedback({
          kind: 'err',
          text: `检测虚拟屏驱动状态失败：${err instanceof Error ? err.message : String(err)}`,
        });
      }
    } finally {
      if (vdaMountedRef.current) {
        setVdaRefreshing(false);
      }
    }
  }, []);

  const handleAutoDeployVda = useCallback(async () => {
    if (vdaBusyRef.current) return;
    vdaBusyRef.current = true;
    setVdaBusy(true);
    setVdaActionMode('auto');
    setVdaFeedback(null);
    vdaLastStageIdxRef.current = 0;
    setVdaProgress({
      stage: 'probing',
      percent: 5,
      bytesDownloaded: 0,
      bytesTotal: 0,
      message: '正在探测本机驱动环境与官方签名驱动包...',
    });

    let detach = () => {};
    try {
      detach = await attachVdaProgressListener();
      const res = await autoDeployVirtualDisplayDriver();
      await syncVdaActionResult(res);
      finalizeVdaActionUi(res);
    } catch (err) {
      if (vdaMountedRef.current) {
        const msg = err instanceof Error ? err.message : String(err);
        setVdaProgress(null);
        setVdaFeedback({ kind: 'err', text: msg });
        setBannerMsg('');
      }
    } finally {
      detach();
      if (vdaMountedRef.current) {
        setVdaBusy(false);
        setVdaActionMode(null);
      }
      vdaBusyRef.current = false;
    }
  }, [attachVdaProgressListener, finalizeVdaActionUi, syncVdaActionResult]);

  const handleImportVdaPackage = useCallback(async () => {
    if (vdaBusyRef.current) return;
    vdaBusyRef.current = true;
    setVdaBusy(true);
    setVdaActionMode('import');

    let detach = () => {};
    try {
      const pickedPath = await pickVirtualDisplayDriverPackage();
      if (!vdaMountedRef.current) return;
      if (!pickedPath) {
        setVdaProgress(null);
        setVdaFeedback({
          kind: 'info',
          text: isTauriRuntime()
            ? '已取消选择本地驱动包。如需离线安装，请再次点击并选择 SudoVDA .zip 压缩包或 SudoVDA.inf 文件。'
            : '预览模式：浏览器无法调用系统文件选择框。请在 Windows 桌面客户端中选择离线下载的 SudoVDA .zip 或 SudoVDA.inf 文件进行校验与安装。',
        });
        return;
      }

      setVdaFeedback(null);
      vdaLastStageIdxRef.current = 2;
      setVdaProgress({
        stage: 'verifying',
        percent: 15,
        bytesDownloaded: 0,
        bytesTotal: 0,
        message: '正在校验所选本地驱动包的完整性与数字签名...',
      });
      detach = await attachVdaProgressListener();
      const res = await importVirtualDisplayDriverPackage(pickedPath);
      await syncVdaActionResult(res);
      finalizeVdaActionUi(res);
    } catch (err) {
      if (vdaMountedRef.current) {
        const msg = err instanceof Error ? err.message : String(err);
        setVdaProgress(null);
        setVdaFeedback({ kind: 'err', text: msg });
        setBannerMsg('');
      }
    } finally {
      detach();
      if (vdaMountedRef.current) {
        setVdaBusy(false);
        setVdaActionMode(null);
      }
      vdaBusyRef.current = false;
    }
  }, [attachVdaProgressListener, finalizeVdaActionUi, syncVdaActionResult]);

  const handleOpenVdaGuide = useCallback(async () => {
    if (vdaBusyRef.current) return;
    vdaBusyRef.current = true;
    setVdaBusy(true);
    setVdaActionMode('guide');
    setVdaProgress(null);
    try {
      const res = await openVirtualDisplayGuide();
      if (!vdaMountedRef.current) return;
      setVdaFeedback({
        kind: 'info',
        text:
          res.message ||
          '已打开官方 SudoVDA（Apollo）发布页，下载官方驱动包后可使用「导入本地包（.zip/.inf）」完成安装。',
      });
      setBannerMsg('');
    } catch (err) {
      if (vdaMountedRef.current) {
        const msg = err instanceof Error ? err.message : String(err);
        setVdaFeedback({ kind: 'err', text: msg });
        setBannerMsg('');
      }
    } finally {
      if (vdaMountedRef.current) {
        setVdaBusy(false);
        setVdaActionMode(null);
      }
      vdaBusyRef.current = false;
    }
  }, []);

  const refreshAudioDevices = useCallback(async (showFeedback = false) => {
    setAudioDevicesLoading(true);
    try {
      const list = await listAudioOutputDevices();
      setAudioDevices(list);
      if (showFeedback) {
        setBannerKind('info');
        setBannerMsg(
          list.length > 0
            ? `已刷新音频输出设备（检测到 ${list.length} 个可用播放端）`
            : '未检测到可用音频输出设备，将自动跟随系统默认输出'
        );
      }
    } catch (err) {
      if (showFeedback) {
        setBannerKind('err');
        setBannerMsg(`刷新音频设备失败：${err instanceof Error ? err.message : String(err)}`);
      }
    } finally {
      setAudioDevicesLoading(false);
    }
  }, []);

  const persistAudioPrefs = useCallback(async (next: { audioDeviceId?: string; audioVolume?: number }) => {
    try {
      const updated = await saveAudioPrefs(next);
      setRuntime((prev) =>
        prev
          ? {
              ...prev,
              session: {
                ...prev.session,
                audioDeviceId: updated.audioDeviceId,
                audioVolume: updated.audioVolume,
              },
            }
          : prev
      );
    } catch (err) {
      setBannerKind('err');
      setBannerMsg(`保存音频设置失败：${err instanceof Error ? err.message : String(err)}`);
    }
  }, []);

  const handleAudioDeviceChange = (nextDeviceId: string) => {
    setAudioDeviceId(nextDeviceId);
    persistAudioPrefs({ audioDeviceId: nextDeviceId });
  };

  const handleAudioVolumeChange = (rawVolume: number) => {
    const clamped = Math.max(0, Math.min(150, Math.round(rawVolume)));
    setAudioVolume(clamped);
    if (audioSaveTimerRef.current !== null) {
      window.clearTimeout(audioSaveTimerRef.current);
    }
    audioSaveTimerRef.current = window.setTimeout(() => {
      audioSaveTimerRef.current = null;
      persistAudioPrefs({ audioVolume: clamped });
    }, 150);
  };

  const handleToggleAudioMute = () => {
    if (audioSaveTimerRef.current !== null) {
      window.clearTimeout(audioSaveTimerRef.current);
      audioSaveTimerRef.current = null;
    }
    const nextVol = audioVolume === 0 ? 100 : 0;
    setAudioVolume(nextVol);
    persistAudioPrefs({ audioVolume: nextVol });
  };

  const handleResetAudioVolume = () => {
    if (audioSaveTimerRef.current !== null) {
      window.clearTimeout(audioSaveTimerRef.current);
      audioSaveTimerRef.current = null;
    }
    const nextVol = audioVolume === 100 ? 0 : 100;
    setAudioVolume(nextVol);
    persistAudioPrefs({ audioVolume: nextVol });
  };

  useEffect(() => {
    return () => {
      if (audioSaveTimerRef.current !== null) {
        window.clearTimeout(audioSaveTimerRef.current);
      }
    };
  }, []);

  useEffect(() => {
    getRuntimeInfo()
      .then((info) => {
        setRuntime(info);
        const prefAuto = info.session.autoUpdate !== false;
        setAutoUpdate(prefAuto);
        autoUpdateRef.current = prefAuto;
        setAudioDeviceId(info.session.audioDeviceId || '');
        setAudioVolume(
          typeof info.session.audioVolume === 'number'
            ? Math.max(0, Math.min(150, Math.round(info.session.audioVolume)))
            : 100
        );
        setHostArsEnabled(info.session.arsEnabled !== false);
        setClarityLock(Boolean(info.session.clarityLock));
        setPreferYuv444(Boolean(info.session.preferYuv444));
        setTargetFps(normalizeTargetFps(info.session.targetFps));
        if (info.suggestedApiUrl) {
          setLoginApiUrl(info.suggestedApiUrl);
        }
        if (info.session.username) {
          setLoginUser(info.session.username);
        }
        runUpdateCheck(info.suggestedApiUrl || undefined, true, prefAuto);
      })
      .catch(() => {});
    refreshAudioDevices(false);
  }, [refreshAudioDevices, runUpdateCheck]);

  // Refresh detailed virtual display driver & Windows service status on entering host tab
  useEffect(() => {
    if (tab === 'host' && runtime?.os === 'windows') {
      refreshVirtualDisplayStatus(false);
      refreshHostServiceStatus(false);
    }
  }, [tab, runtime?.os, refreshVirtualDisplayStatus, refreshHostServiceStatus]);

  // Silently check local viewer hotkey conflicts once upon entering the console
  useEffect(() => {
    if (!inConsole) {
      hotkeyAutoCheckedRef.current = false;
      setHotkeyBannerDismissed(false);
      return;
    }
    if (hotkeyAutoCheckedRef.current) return;
    hotkeyAutoCheckedRef.current = true;
    runHotkeyConflictCheck(false);
  }, [inConsole, runHotkeyConflictCheck]);

  // Smoothly scroll to the hotkey conflict card after jumping from the console warning banner
  useEffect(() => {
    if (tab !== 'host' || !scrollToHotkeysPendingRef.current) return;
    scrollToHotkeysPendingRef.current = false;
    const timer = window.setTimeout(() => {
      document.getElementById('sw-hotkey-conflict-card')?.scrollIntoView({
        behavior: 'smooth',
        block: 'start',
      });
    }, 30);
    return () => window.clearTimeout(timer);
  }, [tab]);

  // Periodically check custom domestic update mirror every 5 minutes for fast zero-intervention auto-update
  useEffect(() => {
    const timer = window.setInterval(() => {
      runUpdateCheck(runtime?.session?.apiUrl || runtime?.suggestedApiUrl || undefined, true);
    }, 5 * 60 * 1000);
    return () => window.clearInterval(timer);
  }, [runtime?.session?.apiUrl, runtime?.suggestedApiUrl, runUpdateCheck]);

  useEffect(() => {
    if (!loggedIn) return;
    refreshDevices();
    sendControlPlaneHeartbeat(Boolean(runtime?.hostRunning)).catch(() => {});
    const timer = window.setInterval(() => {
      refreshDevices();
      sendControlPlaneHeartbeat(Boolean(runtime?.hostRunning)).catch(() => {});
    }, 15000);
    return () => window.clearInterval(timer);
  }, [loggedIn, runtime?.hostRunning, refreshDevices]);

  const handleLogin = async (e: FormEvent) => {
    e.preventDefault();
    setLoginError('');
    setLoginLoading(true);
    try {
      const cleanUrl = normalizeControlPlaneUrl(loginApiUrl);
      setLoginApiUrl(cleanUrl);
      const sess = await loginControlPlane({
        apiUrl: cleanUrl,
        username: loginUser.trim(),
        password: loginPass,
      });
      const updatedInfo = await getRuntimeInfo();
      setRuntime({ ...updatedInfo, session: sess });
      setAudioDeviceId(sess.audioDeviceId || '');
      setAudioVolume(
        typeof sess.audioVolume === 'number'
          ? Math.max(0, Math.min(150, Math.round(sess.audioVolume)))
          : 100
      );
      setHostArsEnabled(sess.arsEnabled !== false);
      setClarityLock(Boolean(sess.clarityLock));
      setPreferYuv444(Boolean(sess.preferYuv444));
      setTargetFps(normalizeTargetFps(sess.targetFps));
      setLoginPass('');
      setGuestMode(false);
      setBannerKind('ok');
      setBannerMsg(
        updatedInfo.hostServiceRunning
          ? `已登录 ${sess.displayName} · 接入 ${sess.relayEndpoints.length} 个公网中继节点（系统服务运行中：修改登录账号或更新版本后，点「本机受控」页“同步当前配置到服务”即可同步最新凭据与核心二进制）`
          : `已登录 ${sess.displayName} · 本机受控已自动就绪 · 接入 ${sess.relayEndpoints.length} 个公网中继节点`
      );
      refreshAudioDevices(false);
      runUpdateCheck(sess.apiUrl, true);
    } catch (err) {
      setLoginError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoginLoading(false);
    }
  };

  const handleLogout = async () => {
    await logoutControlPlane();
    const info = await getRuntimeInfo();
    setRuntime(info);
    setClarityLock(Boolean(info.session.clarityLock));
    setPreferYuv444(Boolean(info.session.preferYuv444));
    setTargetFps(normalizeTargetFps(info.session.targetFps));
    setDevices([]);
    setGuestMode(false);
    setBannerMsg('');
  };

  const connectDevice = useCallback(
    async (dev: ControlPlaneDevice, forceRelayOverride?: boolean) => {
      const sess = runtime?.session;
      const useForceRelay = forceRelayOverride ?? forceRelayMode;
      setConnectingId(dev.id);
      setBannerKind('info');
      setBannerMsg(
        useForceRelay
          ? `正在通过高速加密中继连接 ${dev.name}...`
          : `正在通过 IPv4/IPv6 双栈直连 / 公网打洞 / 高速加密中继连接 ${dev.name}...`
      );
      try {
        const msg = await launchNativeViewer({
          host: dev.meshIp,
          port: 19850,
          hostId: dev.id,
          relayCsv: sess?.relayEndpoints.join(',') || '',
          secret: sess?.networkSecret || '',
          forceRelay: useForceRelay,
          codec: directCodec,
          fps: targetFps,
          targetFps,
          bitrateKbps: defaultBitrate,
          audioDeviceId,
          audioVolume,
          clarityLock,
          preferYuv444,
        });
        setRuntime((prev) =>
          prev
            ? { ...prev, session: { ...prev.session, clarityLock, preferYuv444, targetFps } }
            : prev
        );
        setBannerKind('ok');
        setBannerMsg(`${dev.name}：${msg}`);
        if (!isTauriRuntime()) {
          setActiveSession({
            name: dev.name,
            address: dev.meshIp || 'public-relay',
            port: 19850,
            os: dev.os,
            codec: toPreviewOverlayCodec(directCodec),
            resolution: '2560×1440',
            bitrateKbps: defaultBitrate,
            rttMs: dev.latencyMs ?? 12.0,
          });
        }
      } catch (err) {
        setBannerKind('err');
        setBannerMsg(err instanceof Error ? err.message : String(err));
      } finally {
        setConnectingId(null);
      }
    },
    [
      audioDeviceId,
      audioVolume,
      clarityLock,
      defaultBitrate,
      directCodec,
      forceRelayMode,
      preferYuv444,
      runtime?.session,
      targetFps,
    ]
  );

  const openEditDeviceModal = useCallback((dev: ControlPlaneDevice) => {
    setEditingDevice(dev);
    setEditName(dev.name);
    setEditVisibility(dev.visibility === 'private' ? 'private' : 'team');
    setEditMac(dev.macAddress || '');
    setEditBroadcast(dev.broadcastIp || '255.255.255.255');
    setEditError('');
  }, []);

  const handleSaveDeviceEdit = async (e: FormEvent) => {
    e.preventDefault();
    if (!editingDevice) return;
    const cleanName = editName.trim();
    if (!cleanName) {
      setEditError('设备名称不能为空');
      return;
    }
    setEditBusy(true);
    setEditError('');
    try {
      const updated = await updateControlPlaneDevice(
        {
          deviceId: editingDevice.id,
          name: cleanName,
          visibility: editVisibility,
          macAddress: editMac.trim(),
          broadcastIp: editBroadcast.trim() || '255.255.255.255',
        },
        runtime?.session
      );
      setDevices((prev) => prev.map((d) => (d.id === updated.id ? { ...d, ...updated } : d)));
      if (runtime?.session && runtime.session.deviceId === updated.id) {
        setRuntime((prev) =>
          prev ? { ...prev, session: { ...prev.session, deviceName: updated.name } } : prev
        );
      }
      setEditingDevice(null);
      setBannerKind('ok');
      setBannerMsg(`已更新设备「${updated.name}」的配置信息`);
    } catch (err) {
      setEditError(err instanceof Error ? err.message : String(err));
    } finally {
      setEditBusy(false);
    }
  };

  const openDeleteDeviceModal = useCallback((dev: ControlPlaneDevice) => {
    setDeletingDevice(dev);
    setDeleteError('');
  }, []);

  const handleConfirmDeleteDevice = async () => {
    if (!deletingDevice) return;
    setDeleteBusy(true);
    setDeleteError('');
    try {
      const msg = await deleteControlPlaneDevice(deletingDevice.id, runtime?.session);
      setDevices((prev) => prev.filter((d) => d.id !== deletingDevice.id));
      setBannerKind('ok');
      setBannerMsg(`已删除设备「${deletingDevice.name}」：${msg}`);
      setDeletingDevice(null);
    } catch (err) {
      setDeleteError(err instanceof Error ? err.message : String(err));
    } finally {
      setDeleteBusy(false);
    }
  };

  const connectDirect = async () => {
    const cleanIp = directIp.trim() || '127.0.0.1';
    const port = Number(directPort) || 19850;
    const formattedTarget = formatHostPort(cleanIp, port) || `${cleanIp}:${port}`;
    const sess = runtime?.session;
    setConnectingId('__direct__');
    setBannerKind('info');
    setBannerMsg(`正在连接 ${formattedTarget}...`);
    try {
      const msg = await launchNativeViewer({
        host: cleanIp,
        port,
        secret: loggedIn ? sess?.networkSecret || '' : '',
        codec: directCodec,
        fps: targetFps,
        targetFps,
        bitrateKbps: defaultBitrate,
        audioDeviceId,
        audioVolume,
        clarityLock,
        preferYuv444,
      });
      setRuntime((prev) =>
        prev
          ? { ...prev, session: { ...prev.session, clarityLock, preferYuv444, targetFps } }
          : prev
      );
      setBannerKind('ok');
      setBannerMsg(msg);
      if (!isTauriRuntime()) {
        setActiveSession({
          name: `直连主机 (${cleanIp})`,
          address: cleanIp,
          port,
          os: 'SilkWarp v5 Host',
          codec: toPreviewOverlayCodec(directCodec),
          resolution: '2560×1440',
          bitrateKbps: defaultBitrate,
          rttMs: 2.4,
        });
      }
    } catch (err) {
      setBannerKind('err');
      setBannerMsg(err instanceof Error ? err.message : String(err));
    } finally {
      setConnectingId(null);
    }
  };

  const handleCopy = (id: string, text: string) => {
    navigator.clipboard?.writeText(text).catch(() => {});
    setCopiedId(id);
    window.setTimeout(() => setCopiedId(null), 1600);
  };

  const startHostWithCurrentConfig = useCallback(async () => {
    if (!runtime) return;
    try {
      const msg = await startNativeHost({
        bind: hostBind,
        codec: hostCodec,
        fps: hostFps,
        bitrateKbps: hostBitrate,
        audioEnabled: hostAudio,
        muteHostOnConnect: hostAutoMute,
        arsEnabled: hostArsEnabled,
      });
      setRuntime((prev) =>
        prev
          ? {
              ...prev,
              hostRunning: true,
              hostBind,
              session: { ...prev.session, arsEnabled: hostArsEnabled },
            }
          : prev
      );
      setBannerKind('ok');
      setBannerMsg(msg);
      sendControlPlaneHeartbeat(true).catch(() => {});
    } catch (err) {
      setBannerKind('err');
      setBannerMsg(err instanceof Error ? err.message : String(err));
    }
  }, [hostArsEnabled, hostAudio, hostAutoMute, hostBind, hostBitrate, hostCodec, hostFps, runtime]);

  const handleToggleHost = useCallback(async () => {
    if (!runtime) return;
    if (runtime.hostServiceRunning) {
      await handleInstallOrSyncHostService(true);
      return;
    }
    if (runtime.hostRunning) {
      try {
        const msg = await stopNativeHost();
        setRuntime((prev) => (prev ? { ...prev, hostRunning: false } : prev));
        setBannerKind('info');
        setBannerMsg(msg);
        sendControlPlaneHeartbeat(false).catch(() => {});
      } catch (err) {
        setBannerKind('err');
        setBannerMsg(err instanceof Error ? err.message : String(err));
      }
    } else {
      await startHostWithCurrentConfig();
    }
  }, [handleInstallOrSyncHostService, runtime, startHostWithCurrentConfig]);

  const openDeviceContextMenu = useCallback(
    (x: number, y: number, dev: ControlPlaneDevice) => {
      const isSelf = dev.id === runtime?.session?.deviceId;
      const isV5 = dev.id.startsWith('sw5-');
      const canConnect = dev.online && isV5 && !isSelf;

      const items: ContextMenuItem[] = [
        {
          id: 'connect',
          label: isSelf
            ? '当前本机（无需远控自己）'
            : !isV5
              ? '旧版 v4 设备（不支持原生直连）'
              : dev.online
                ? '立即远控连接'
                : '设备离线（暂不可连接）',
          hint: canConnect ? '默认择优' : undefined,
          icon: <Monitor size={14} />,
          disabled: !canConnect,
          onSelect: () => connectDevice(dev, false),
        },
        ...(canConnect
          ? [
              {
                id: 'connect-relay',
                label: '强制加密中继连接',
                hint: '绕过 P2P',
                icon: <Globe size={14} />,
                onSelect: () => connectDevice(dev, true),
              },
            ]
          : []),
        { id: 'sep-1', divider: true },
        {
          id: 'edit',
          label: '编辑设备信息...',
          hint: '名称 / 权限',
          icon: <Pencil size={14} />,
          onSelect: () => openEditDeviceModal(dev),
        },
        {
          id: 'copy-id',
          label: '复制设备 ID',
          icon: <Copy size={14} />,
          onSelect: () => {
            handleCopy(dev.id, dev.id);
            setBannerKind('info');
            setBannerMsg(`已复制 ${dev.name} 的设备 ID`);
          },
        },
        ...(dev.meshIp
          ? [
              {
                id: 'copy-ip',
                label: '复制节点地址',
                hint: dev.meshIp,
                icon: <Zap size={14} />,
                onSelect: () => {
                  handleCopy(`${dev.id}-ip`, dev.meshIp);
                  setBannerKind('info');
                  setBannerMsg(`已复制节点地址：${dev.meshIp}`);
                },
              },
            ]
          : []),
        {
          id: 'refresh',
          label: '刷新设备列表',
          icon: <RefreshCw size={14} />,
          onSelect: () => refreshDevices(),
        },
        { id: 'sep-2', divider: true },
        {
          id: 'delete',
          label: isSelf ? '删除设备（当前本机不可删）' : '删除设备...',
          icon: <Trash2 size={14} />,
          danger: true,
          disabled: isSelf,
          onSelect: () => openDeleteDeviceModal(dev),
        },
      ];

      setCtxMenu({
        x,
        y,
        header: dev.name,
        subHeader: `${isV5 ? 'v5 原生' : 'v4 旧版'} · ${dev.online ? '在线' : '离线'}${dev.meshIp ? ` · ${dev.meshIp}` : ''}`,
        items,
      });
    },
    [connectDevice, openDeleteDeviceModal, openEditDeviceModal, refreshDevices, runtime?.session?.deviceId]
  );

  // Globally suppress browser default right-click menu everywhere in the desktop app
  // and display native desktop-style context menus for inputs, cards, and workspace!
  useEffect(() => {
    const handleGlobalContextMenu = (ev: MouseEvent) => {
      ev.preventDefault();
      const target = ev.target as HTMLElement | null;

      // 1. Native desktop text edit menu for inputs & textareas (no DevTools/Inspect/Save!)
      const inputEl = target?.closest('input, textarea') as HTMLInputElement | HTMLTextAreaElement | null;
      if (inputEl && inputEl.type !== 'range' && inputEl.type !== 'checkbox') {
        const start = inputEl.selectionStart ?? 0;
        const end = inputEl.selectionEnd ?? 0;
        const hasSelection = end > start;
        const isReadonly = inputEl.readOnly || inputEl.disabled;

        const replaceSelection = (replacement: string) => {
          const setter = Object.getOwnPropertyDescriptor(
            inputEl.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype,
            'value'
          )?.set;
          const nextVal = inputEl.value.slice(0, start) + replacement + inputEl.value.slice(end);
          if (setter) {
            setter.call(inputEl, nextVal);
          } else {
            inputEl.value = nextVal;
          }
          inputEl.dispatchEvent(new Event('input', { bubbles: true }));
          const caret = start + replacement.length;
          inputEl.focus();
          try {
            inputEl.setSelectionRange(caret, caret);
          } catch {
            // ignore unsupported input types
          }
        };

        setCtxMenu({
          x: ev.clientX,
          y: ev.clientY,
          items: [
            {
              id: 'cut',
              label: '剪切',
              hint: 'Ctrl+X',
              icon: <Scissors size={14} />,
              disabled: !hasSelection || isReadonly,
              onSelect: () => {
                const selected = inputEl.value.slice(start, end);
                navigator.clipboard?.writeText(selected).catch(() => {});
                replaceSelection('');
              },
            },
            {
              id: 'copy',
              label: '复制',
              hint: 'Ctrl+C',
              icon: <Copy size={14} />,
              disabled: !hasSelection,
              onSelect: () => {
                const selected = inputEl.value.slice(start, end);
                navigator.clipboard?.writeText(selected).catch(() => {});
              },
            },
            {
              id: 'paste',
              label: '粘贴',
              hint: 'Ctrl+V',
              icon: <ClipboardPaste size={14} />,
              disabled: isReadonly,
              onSelect: () => {
                navigator.clipboard
                  ?.readText()
                  .then((txt) => replaceSelection(txt))
                  .catch(() => {});
              },
            },
            { id: 'sep-edit', divider: true },
            {
              id: 'select-all',
              label: '全选',
              hint: 'Ctrl+A',
              icon: <CheckSquare size={14} />,
              disabled: inputEl.value.length === 0,
              onSelect: () => {
                inputEl.focus();
                inputEl.select();
              },
            },
          ],
        });
        return;
      }

      // 2. Desktop workspace quick actions menu (for empty area / sidebar / topbar / login)
      const items: ContextMenuItem[] = [];
      if (loggedIn) {
        items.push({
          id: 'ws-refresh',
          label: '刷新设备列表',
          icon: <RefreshCw size={14} />,
          onSelect: () => refreshDevices(),
        });
      }
      if (loggedIn || guestMode) {
        items.push(
          {
            id: 'ws-tab-devices',
            label: '切换到「我的设备」',
            icon: <Monitor size={14} />,
            disabled: tab === 'devices',
            onSelect: () => setTab('devices'),
          },
          {
            id: 'ws-tab-host',
            label: '切换到「本机受控与公网」',
            icon: <Server size={14} />,
            disabled: tab === 'host',
            onSelect: () => setTab('host'),
          },
          {
            id: 'ws-toggle-host',
            label: runtime?.hostServiceRunning
              ? '同步当前配置到系统服务'
              : runtime?.hostRunning
                ? '停止本机受控内核'
                : '启动本机受控内核',
            icon: runtime?.hostServiceRunning ? (
              <RefreshCw size={14} />
            ) : runtime?.hostRunning ? (
              <Square size={14} />
            ) : (
              <Play size={14} />
            ),
            onSelect: () => handleToggleHost(),
          },
          { id: 'ws-sep', divider: true }
        );
      }
      items.push({
        id: 'ws-update',
        label: updateInfo?.hasUpdate ? `静默升级 v${updateInfo.latestVersion}` : '检查应用更新',
        icon: <Download size={14} />,
        disabled: updateBusy,
        onSelect: () => {
          if (updateInfo?.hasUpdate) {
            triggerSilentInstall(updateInfo, false);
          } else {
            runUpdateCheck(runtime?.session?.apiUrl || runtime?.suggestedApiUrl || undefined, false);
          }
        },
      });

      setCtxMenu({
        x: ev.clientX,
        y: ev.clientY,
        header: 'SilkWarp v5 桌面工作台',
        items,
      });
    };

    document.addEventListener('contextmenu', handleGlobalContextMenu);
    return () => document.removeEventListener('contextmenu', handleGlobalContextMenu);
  }, [
    guestMode,
    handleToggleHost,
    loggedIn,
    refreshDevices,
    runUpdateCheck,
    runtime?.hostRunning,
    runtime?.hostServiceRunning,
    runtime?.session?.apiUrl,
    runtime?.suggestedApiUrl,
    tab,
    triggerSilentInstall,
    updateBusy,
    updateInfo,
  ]);

  // Close Edit/Delete dialogs cleanly on Escape
  useEffect(() => {
    if (!editingDevice && !deletingDevice) return;
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key === 'Escape') {
        if (!editBusy) setEditingDevice(null);
        if (!deleteBusy) setDeletingDevice(null);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [deleteBusy, deletingDevice, editBusy, editingDevice]);

  // Dedicated clean Login view when not authenticated and not in guest LAN mode
  if (!loggedIn && !guestMode) {
    return (
      <div className="sw-login-page">
        <div className="sw-login-card">
          <div style={{ display: 'flex', alignItems: 'center', gap: 12, marginBottom: 6 }}>
            <BrandLogo size={42} />
            <div>
              <div style={{ fontSize: 20, fontWeight: 700 }}>SilkWarp v5 Native</div>
              <div style={{ fontSize: 12, color: '#94a3b8', marginTop: 2 }}>
                公网极速远控 · 自研 Rust 硬件内核 · 四大系统协同
              </div>
            </div>
          </div>

          <form onSubmit={handleLogin} style={{ display: 'flex', flexDirection: 'column', gap: 12, marginTop: 14 }}>
            <label className="sw-field">
              <span style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                <span>控制中心地址（支持直接粘贴团队邀请链接）</span>
                {runtime?.suggestedApiUrl && loginApiUrl === runtime.suggestedApiUrl && (
                  <span style={{ color: '#6ee7b7', fontSize: 11 }}>已自动识别本机配置</span>
                )}
              </span>
              <input
                className="sw-input sw-mono"
                type="url"
                required
                placeholder="https://your-server.example.com/silkwarp"
                value={loginApiUrl}
                onChange={(e) => setLoginApiUrl(e.target.value)}
                onBlur={() => setLoginApiUrl((v) => normalizeControlPlaneUrl(v))}
              />
            </label>
            <label className="sw-field">
              <span>账号</span>
              <input
                className="sw-input"
                type="text"
                required
                placeholder="admin"
                value={loginUser}
                onChange={(e) => setLoginUser(e.target.value)}
              />
            </label>
            <label className="sw-field">
              <span>密码</span>
              <input
                className="sw-input"
                type="password"
                required
                placeholder="请输入控制中心登录密码"
                value={loginPass}
                onChange={(e) => setLoginPass(e.target.value)}
              />
            </label>

            {loginError && (
              <div style={{ fontSize: 12.5, color: '#fca5a5', background: 'rgba(239,68,68,0.12)', padding: '8px 10px', borderRadius: 8 }}>
                {loginError}
              </div>
            )}

            <button type="submit" className="sw-btn-primary" disabled={loginLoading} style={{ marginTop: 4, padding: '11px 16px' }}>
              <LogIn size={15} />
              {loginLoading ? '正在登录并同步公网中继节点...' : '登录控制中心'}
            </button>
          </form>

          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginTop: 14, paddingTop: 12, borderTop: '1px solid rgba(148,163,184,0.12)', gap: 8, flexWrap: 'wrap' }}>
            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
              <span className="sw-mono" style={{ fontSize: 11.5, color: '#64748b' }}>
                v{runtime?.appVersion || '5.0.0-beta.26'}
              </span>
              <button
                type="button"
                className="sw-btn-ghost"
                disabled={updateBusy}
                onClick={() =>
                  updateInfo?.hasUpdate
                    ? handleInstallUpdate()
                    : runUpdateCheck(loginApiUrl || runtime?.suggestedApiUrl || undefined, false)
                }
                style={{ padding: '4px 9px', fontSize: 11.5 }}
              >
                <Download size={12} />
                {updateBusy
                  ? '更新中...'
                  : updateInfo?.hasUpdate
                    ? `静默升级 v${updateInfo.latestVersion}`
                    : '检查更新'}
              </button>
            </div>
            <button
              type="button"
              style={{ background: 'transparent', border: 'none', color: '#7dd3fc', fontSize: 12, cursor: 'pointer' }}
              onClick={() => setGuestMode(true)}
            >
              跳过登录，仅局域网直连 →
            </button>
          </div>
          {updateStatus && (
            <div style={{ marginTop: 8, fontSize: 11.5, color: '#7dd3fc' }}>{updateStatus}</div>
          )}
          {runtime?.hostServiceRunning && (
            <div style={{ marginTop: 8, fontSize: 11.5, color: '#7dd3fc', lineHeight: 1.45 }}>
              系统服务（SilkWarpV5HostSvc）正在后台运行；登录或切换账号后，请在「本机受控」页点击「同步当前配置到服务」更新服务凭据。
            </div>
          )}
        </div>
        {ctxMenu && (
          <DesktopContextMenu
            x={ctxMenu.x}
            y={ctxMenu.y}
            header={ctxMenu.header}
            subHeader={ctxMenu.subHeader}
            items={ctxMenu.items}
            onClose={() => setCtxMenu(null)}
          />
        )}
      </div>
    );
  }

  const sess = runtime?.session;
  const resolveEffectiveHotkey = (id: string): string | null => {
    const matched = hotkeyReport?.items.find((item) => item.id === id);
    if (matched) {
      return matched.disabled || !matched.combo ? null : matched.combo;
    }
    const def = getDefaultHotkeyCombo(id);
    return def || null;
  };
  const pullFilesCombo = resolveEffectiveHotkey('pull_clipboard_files');
  const switchMonitorCombo = resolveEffectiveHotkey('switch_next_monitor');
  const cycleResCombo = resolveEffectiveHotkey('cycle_resolution');
  const passthroughCombo = resolveEffectiveHotkey('toggle_passthrough');
  const relativeMouseCombo = resolveEffectiveHotkey('toggle_relative_mouse');
  const privacyCurtainCombo = resolveEffectiveHotkey('toggle_privacy_curtain');

  return (
    <div className="sw-shell">
      <aside className="sw-rail">
        <div>
          <div className="sw-brand">
            <BrandLogo size={36} />
            <div>
              <div className="sw-brand-title">SilkWarp v5</div>
              <div className="sw-brand-sub">公网原生极速远控</div>
            </div>
          </div>

          <nav className="sw-nav" aria-label="主导航">
            <button
              type="button"
              className={`sw-nav-btn ${tab === 'devices' ? 'active' : ''}`}
              onClick={() => setTab('devices')}
            >
              <Monitor size={16} />
              我的设备
            </button>
            <button
              type="button"
              className={`sw-nav-btn ${tab === 'platforms' ? 'active' : ''}`}
              onClick={() => setTab('platforms')}
            >
              <Smartphone size={16} />
              多端协同（4 大系统）
            </button>
            <button
              type="button"
              className={`sw-nav-btn ${tab === 'host' ? 'active' : ''}`}
              onClick={() => setTab('host')}
            >
              <Server size={16} />
              <span>本机受控与公网</span>
              {hotkeyReport && hotkeyReport.conflictCount > 0 && (
                <span
                  className="sw-nav-badge warn"
                  title={`检测到 ${hotkeyReport.conflictCount} 个远控快捷键冲突`}
                >
                  {hotkeyReport.conflictCount}
                </span>
              )}
            </button>
          </nav>
        </div>

        <div className="sw-rail-footer">
          <div className="sw-status-card">
            <div className="sw-status-row">
              <span className="sw-status-label">当前账号</span>
              <span style={{ color: '#e0f2fe', fontWeight: 600 }}>
                {loggedIn ? sess?.displayName || sess?.username : '局域网访客'}
              </span>
            </div>
            <div className="sw-status-row">
              <span className="sw-status-label">公网中继</span>
              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, color: '#6ee7b7' }}>
                <span className={`sw-dot ${sess?.relayEndpoints.length ? 'ok' : 'warn'}`} />
                {sess?.relayEndpoints.length ? `${sess.relayEndpoints.length} 节点就绪` : '仅局域网'}
              </span>
            </div>
            <div className="sw-status-row">
              <span className="sw-status-label">本机受控</span>
              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                <span className={`sw-dot ${runtime?.hostRunning ? 'ok' : 'off'}`} />
                {runtime?.hostServiceRunning
                  ? '运行中 · 系统服务'
                  : runtime?.hostRunning
                    ? '运行中'
                    : '未启动'}
              </span>
            </div>
          </div>

          <div className="sw-status-card" style={{ gap: 8 }}>
            <div className="sw-status-row">
              <span className="sw-status-label" style={{ whiteSpace: 'nowrap' }}>版本</span>
              <span className="sw-mono" style={{ fontSize: 11.5, color: '#cbd5e1', fontWeight: 600, whiteSpace: 'nowrap' }}>
                v{runtime?.appVersion || '5.0.0-beta.26'}
              </span>
            </div>
            <div className="sw-status-row" title="检测到新版本后自动从自建国内高带宽镜像静默下载、校验并重启安装，全程免人工干预">
              <span className="sw-status-label" style={{ fontSize: 11.5, whiteSpace: 'nowrap' }}>
                自动静默更新
              </span>
              <button
                type="button"
                role="switch"
                aria-checked={autoUpdate}
                aria-label="自动静默更新开关"
                className={`sw-switch ${autoUpdate ? 'on' : ''}`}
                onClick={handleToggleAutoUpdate}
              >
                <span className="sw-switch-thumb" />
              </button>
            </div>
            <button
              type="button"
              className={updateInfo?.hasUpdate ? 'sw-btn-primary' : 'sw-btn-ghost'}
              disabled={updateBusy}
              onClick={() =>
                updateInfo?.hasUpdate
                  ? handleInstallUpdate()
                  : runUpdateCheck(sess?.apiUrl || undefined, false)
              }
              style={{ width: '100%', padding: '6px 10px', fontSize: 12, whiteSpace: 'nowrap' }}
            >
              <Download size={13} />
              {updateBusy
                ? '正在更新...'
                : updateInfo?.hasUpdate
                  ? `静默升级 v${updateInfo.latestVersion}`
                  : '检查更新'}
            </button>
            {updateStatus && (
              <div style={{ fontSize: 11, color: updateInfo?.hasUpdate ? '#7dd3fc' : '#94a3b8', lineHeight: 1.4 }}>
                {updateStatus}
              </div>
            )}
          </div>

          {loggedIn ? (
            <button type="button" className="sw-btn-ghost" onClick={handleLogout} style={{ width: '100%' }}>
              <LogOut size={14} />
              退出登录
            </button>
          ) : (
            <button type="button" className="sw-btn-primary" onClick={() => setGuestMode(false)} style={{ width: '100%' }}>
              <LogIn size={14} />
              登录控制中心
            </button>
          )}
        </div>
      </aside>

      <main className="sw-main">
        {tab === 'devices' && (
          <>
            <header className="sw-topbar">
              <div>
                <h1 className="sw-page-title">我的设备（公网 / 局域网自动择优）</h1>
                <p className="sw-page-sub">
                  IPv4/IPv6 双栈竞速：局域网直连（&lt;2ms）→ 公网 P2P 打洞 → 加密中继（会话中后台无感升直连）· AV1 / 4:4:4 真彩 · 相对鼠标 &amp; 双向语音
                </p>
              </div>
              <div className="sw-topbar-controls">
                <div className="sw-seg" aria-label="默认画质档位">
                  {[
                    { label: '超清 35M', kbps: 35000 },
                    { label: '高清 20M', kbps: 20000 },
                    { label: '流畅 10M', kbps: 10000 },
                    { label: '省流 5M', kbps: 5000 },
                  ].map((item) => (
                    <button
                      key={item.kbps}
                      type="button"
                      className={`sw-seg-btn ${defaultBitrate === item.kbps ? 'active' : ''}`}
                      onClick={() => setDefaultBitrate(item.kbps)}
                    >
                      {item.label}
                    </button>
                  ))}
                </div>
                <div
                  className="sw-seg sw-fps-seg"
                  role="group"
                  aria-label="默认目标帧率"
                  title="选择远控目标帧率（60Hz 省电均衡 / 120Hz 高刷丝滑 / 144Hz 电竞旗舰，发起连接时生效并自动记忆）"
                >
                  {([60, 120, 144] as const).map((fps) => (
                    <button
                      key={fps}
                      type="button"
                      aria-pressed={targetFps === fps}
                      className={`sw-seg-btn sw-fps-btn ${targetFps === fps ? 'active' : ''}`}
                      onClick={() => setTargetFps(fps)}
                    >
                      {fps}Hz
                    </button>
                  ))}
                </div>
                <button
                  type="button"
                  aria-pressed={clarityLock}
                  aria-label={
                    clarityLock
                      ? '原画锁定已开启：禁止远端 ARS 自动降分辨率，恒定原生清晰度'
                      : '原画锁定已关闭：允许持续弱网 ARS 平滑降分辨率保流畅'
                  }
                  title={
                    clarityLock
                      ? '原画锁定已开启：禁止远端 ARS 自动降分辨率，恒定 100% 原生清晰度；关闭后则允许持续弱网平滑降分辨率保流畅（发起连接时生效并自动记忆）'
                      : '开启原画锁定后锁定 100% 原生分辨率，不触发弱网 ARS 自动降清；关闭则允许持续弱网（<1.4 Mbps）平滑降分辨率保流畅，1ms 局域网永不降糊'
                  }
                  className={`sw-clarity-lock-btn ${clarityLock ? 'active' : ''}`}
                  onClick={() => setClarityLock((v) => !v)}
                >
                  {clarityLock ? <Lock size={13} /> : <LockOpen size={13} />}
                  <span>原画锁定</span>
                  <span className={`sw-clarity-lock-dot ${clarityLock ? 'on' : ''}`} aria-hidden="true" />
                </button>
                <button
                  type="button"
                  aria-pressed={preferYuv444}
                  aria-label={
                    preferYuv444
                      ? '4:4:4 真彩已开启：YUV 4:4:4 无损色度采样，写代码与深色界面红蓝小字零晕染'
                      : '4:4:4 真彩已关闭：默认使用高精度 BT.709 4:2:0 色度采样'
                  }
                  title={
                    preferYuv444
                      ? '4:4:4 真彩已开启：YUV 4:4:4 无损色度采样，写代码/深色界面红蓝小字零晕染；显卡不支持自动安全降级 BT.709 4:2:0（发起连接时生效并自动记忆）'
                      : 'YUV 4:4:4 无损色度采样，写代码/深色界面红蓝小字零晕染；显卡不支持自动安全降级 BT.709 4:2:0'
                  }
                  className={`sw-yuv444-btn ${preferYuv444 ? 'active' : ''}`}
                  onClick={() => setPreferYuv444((v) => !v)}
                >
                  <Palette size={13} />
                  <span>4:4:4 真彩</span>
                  <span className={`sw-yuv444-dot ${preferYuv444 ? 'on' : ''}`} aria-hidden="true" />
                </button>
                <button
                  type="button"
                  className={updateInfo?.hasUpdate ? 'sw-btn-primary' : 'sw-btn-ghost'}
                  disabled={updateBusy}
                  onClick={() =>
                    updateInfo?.hasUpdate
                      ? handleInstallUpdate()
                      : runUpdateCheck(sess?.apiUrl || undefined, false)
                  }
                >
                  <Download size={14} />
                  {updateBusy
                    ? '更新中...'
                    : updateInfo?.hasUpdate
                      ? `静默升级 v${updateInfo.latestVersion}`
                      : '检查更新'}
                </button>
                {loggedIn && (
                  <button type="button" className="sw-btn-ghost" onClick={refreshDevices} disabled={devicesLoading}>
                    <RefreshCw size={14} />
                    {devicesLoading ? '刷新中...' : '刷新'}
                  </button>
                )}
              </div>
            </header>

            <section className="sw-quick-bar" aria-label="快速直连与编码选择">
              <Zap size={16} color="#38bdf8" />
              <input
                className="sw-input sw-input-host sw-mono"
                value={directIp}
                onChange={(e) => setDirectIp(e.target.value)}
                placeholder="IPv4 / [IPv6] / 域名（双栈直连竞速）"
                title="支持 IPv4（如 192.168.1.10）、IPv6（如 [2001:db8::1] 或 2001:db8::1）及域名，自动按双栈竞速直连"
                aria-label="目标主机 IPv4、IPv6 或域名"
              />
              <input
                className="sw-input sw-input-sm sw-mono"
                value={directPort}
                onChange={(e) => setDirectPort(e.target.value)}
                placeholder="端口"
                aria-label="UDP 端口"
              />
              <div className="sw-seg" role="group" aria-label="视频编码格式">
                <button
                  type="button"
                  aria-pressed={directCodec === 'av1'}
                  className={`sw-seg-btn sw-codec-av1-btn ${directCodec === 'av1' ? 'active' : ''}`}
                  title="AV1 硬编需 RTX 40 / Intel Arc / RX 7000（同码率画质与弱网清晰度再升 30%），不支持自动优雅降级 HEVC/H.264"
                  onClick={() => setDirectCodec('av1')}
                >
                  AV1
                </button>
                <button
                  type="button"
                  aria-pressed={directCodec === 'hevc'}
                  className={`sw-seg-btn ${directCodec === 'hevc' ? 'active' : ''}`}
                  title="HEVC (H.265) 硬件编解码，兼顾高画质与广泛硬件兼容（不支持自动降级 H.264）"
                  onClick={() => setDirectCodec('hevc')}
                >
                  HEVC
                </button>
                <button
                  type="button"
                  aria-pressed={directCodec === 'h264'}
                  className={`sw-seg-btn ${directCodec === 'h264' ? 'active' : ''}`}
                  title="H.264 (AVC) 通用硬件编解码，极低解码延迟与最高设备兼容性"
                  onClick={() => setDirectCodec('h264')}
                >
                  H.264
                </button>
              </div>
              <button
                type="button"
                className={`sw-btn-ghost ${forceRelayMode ? 'active-chip' : ''}`}
                title="默认优先 IPv4/IPv6 双栈直连与公网打洞；若回落加密中继，会话中每 30–120 秒后台自动无感探测并升级直连。遇到极严苛对称 NAT 时可切换强制中继"
                onClick={() => setForceRelayMode((v) => !v)}
              >
                <Globe size={14} />
                {forceRelayMode ? '强制中继模式' : '智能穿透优先'}
              </button>
              <button type="button" className="sw-btn-primary" onClick={connectDirect}>
                <Zap size={14} />
                IP 直连
              </button>
              <button
                type="button"
                className="sw-btn-ghost"
                onClick={() =>
                  setActiveSession({
                    name: sess?.deviceName || '本机预览',
                    address: sess?.meshIp || '127.0.0.1',
                    port: 19850,
                    os: 'Windows 11',
                    codec: toPreviewOverlayCodec(directCodec),
                    resolution: '2560×1440',
                    bitrateKbps: defaultBitrate,
                    rttMs: 2.4,
                  })
                }
              >
                悬浮舱预览
              </button>
            </section>

            <section className="sw-audio-bar" aria-label="音频输出设备与本地音量设置">
              <div className="sw-audio-group device">
                <span className="sw-audio-label">
                  <Headphones size={14} color="#38bdf8" />
                  音频输出
                </span>
                <select
                  className="sw-select"
                  aria-label="音频输出设备"
                  value={audioDeviceId}
                  onChange={(e) => handleAudioDeviceChange(e.target.value)}
                >
                  <option value="">跟随系统默认输出</option>
                  {audioDevices.map((dev) => (
                    <option key={dev.id} value={dev.id}>
                      {dev.name}
                      {dev.isDefault ? '（系统默认）' : ''}
                    </option>
                  ))}
                  {audioDeviceId && !audioDevices.some((d) => d.id === audioDeviceId) && (
                    <option value={audioDeviceId}>已保存设备（未连接，将自动回退默认）</option>
                  )}
                </select>
                <button
                  type="button"
                  className="sw-icon-btn sw-icon-btn-sm"
                  title="刷新音频输出设备列表"
                  aria-label="刷新音频输出设备"
                  disabled={audioDevicesLoading}
                  onClick={() => refreshAudioDevices(true)}
                >
                  <RefreshCw size={13} className={audioDevicesLoading ? 'sw-spin' : ''} />
                </button>
              </div>

              <div className="sw-audio-group volume">
                <button
                  type="button"
                  className={`sw-btn-ghost sw-audio-mute-btn ${audioVolume === 0 ? 'muted' : ''}`}
                  title={audioVolume === 0 ? '点击恢复 100% 音量' : '点击一键静音'}
                  aria-label={audioVolume === 0 ? '恢复 100% 音量' : '一键静音'}
                  onClick={handleToggleAudioMute}
                >
                  {audioVolume === 0 ? <VolumeX size={14} /> : <Volume2 size={14} />}
                  {audioVolume === 0 ? '已静音' : '音量'}
                </button>
                <input
                  type="range"
                  className="sw-volume-slider"
                  min={0}
                  max={150}
                  step={5}
                  list="sw-vol-ticks"
                  value={audioVolume}
                  title="远控播放音量 0%–150%（100% 为原生音量，100%–150% 支持增益放大）"
                  aria-label="远控播放音量"
                  onChange={(e) => handleAudioVolumeChange(Number(e.target.value))}
                />
                <datalist id="sw-vol-ticks">
                  <option value="100" />
                </datalist>
                <button
                  type="button"
                  className="sw-audio-pct sw-mono"
                  style={{
                    color: audioVolume === 0 ? '#f87171' : audioVolume > 100 ? '#fbbf24' : '#38bdf8',
                  }}
                  title={audioVolume === 100 ? '点击一键静音' : '点击一键恢复 100%'}
                  aria-label={`当前播放音量 ${audioVolume}%`}
                  onClick={handleResetAudioVolume}
                >
                  {audioVolume}%
                </button>
              </div>
            </section>

            <div className="sw-session-tips" aria-label="远控会话操作提示">
              {directCodec === 'av1' && (
                <span className="sw-tip-item sw-tip-av1">
                  <Sparkles size={12} />
                  AV1 硬编优先：同码率画质再升 30%，任一端不支持自动优雅降级 HEVC/H.264
                </span>
              )}
              {preferYuv444 && (
                <span className="sw-tip-item sw-tip-yuv444">
                  <Palette size={12} />
                  4:4:4 真彩已开启：代码/暗色小字零色度发虚，不支持自动安全降级 BT.709 4:2:0
                </span>
              )}
              {clarityLock && (
                <span className="sw-tip-item sw-tip-clarity-lock">
                  <Lock size={12} />
                  原画锁定已开启：禁止远端 ARS 自动降分辨率，恒定原生清晰度
                </span>
              )}
              {targetFps > 60 && (
                <span className="sw-tip-item sw-tip-fps-high">
                  <Zap size={12} />
                  {targetFps}Hz 高刷模式：发起连接后自动协商高帧率（零 VSync 零拷贝渲染）
                </span>
              )}
              <span className="sw-tip-item">
                <Globe size={13} color="#38bdf8" />
                IPv4/IPv6 双栈直连竞速 · 中继会话后台自动无感升直连
              </span>
              <span className="sw-tip-item">
                <Crosshair size={13} color="#38bdf8" />
                {relativeMouseCombo ? (
                  <>
                    <kbd className="sw-kbd">{relativeMouseCombo}</kbd>
                    相对鼠标（失焦自动释放）
                  </>
                ) : (
                  '悬浮条开启相对鼠标（失焦自动释放）'
                )}
              </span>
              <span className="sw-tip-item">
                <Mic size={13} color="#10b981" />
                默认闭麦 · 悬浮条按需开麦语音回传（静音零带宽）
              </span>
              <span className="sw-tip-item">
                <FolderUp size={13} color="#38bdf8" />
                拖入文件或文件夹直传桌面（悬浮条实时进度与取消）
              </span>
              <span className="sw-tip-item">
                <Download size={13} color="#38bdf8" />
                双向图文剪贴板同步 ·{' '}
                {pullFilesCombo ? (
                  <>
                    <kbd className="sw-kbd">{pullFilesCombo}</kbd>
                    拉取远端文件
                  </>
                ) : (
                  '悬浮条拉取远端文件'
                )}
              </span>
              <span className="sw-tip-item">
                <EyeOff size={13} color="#a78bfa" />
                {privacyCurtainCombo ? (
                  <>
                    <kbd className="sw-kbd">{privacyCurtainCombo}</kbd>
                    远端防窥黑屏
                  </>
                ) : (
                  '悬浮工具条开启防窥黑屏'
                )}
              </span>
              <span className="sw-tip-item">
                <Monitor size={13} color="#38bdf8" />
                {switchMonitorCombo ? (
                  <>
                    <kbd className="sw-kbd">{switchMonitorCombo}</kbd>
                    切屏
                  </>
                ) : (
                  '悬浮工具条切屏'
                )}
                {' · '}
                {cycleResCombo ? (
                  <>
                    <kbd className="sw-kbd">{cycleResCombo}</kbd>
                    切分辨率
                  </>
                ) : (
                  '悬浮工具条切分辨率'
                )}
              </span>
              <span className="sw-tip-item">
                <Zap size={13} color="#38bdf8" />
                {passthroughCombo ? (
                  <>
                    <kbd className="sw-kbd">{passthroughCombo}</kbd>
                    全键透传
                  </>
                ) : (
                  '悬浮工具条全键透传'
                )}
                {' · 裸 '}
                <kbd className="sw-kbd">F5–F9</kbd>
                默认透传远端
              </span>
            </div>

            {hotkeyReport && hotkeyReport.conflictCount > 0 && !hotkeyBannerDismissed && (
              <HotkeyConflictBanner
                report={hotkeyReport}
                onViewDetails={jumpToHotkeySettings}
                onDismiss={() => setHotkeyBannerDismissed(true)}
              />
            )}

            {bannerMsg && (
              <div
                style={{
                  fontSize: 12.5,
                  color: bannerKind === 'err' ? '#fca5a5' : bannerKind === 'ok' ? '#6ee7b7' : '#7dd3fc',
                  padding: '9px 13px',
                  background:
                    bannerKind === 'err'
                      ? 'rgba(239,68,68,0.12)'
                      : bannerKind === 'ok'
                        ? 'rgba(16,185,129,0.1)'
                        : 'rgba(56,189,248,0.08)',
                  border: `1px solid ${
                    bannerKind === 'err'
                      ? 'rgba(239,68,68,0.34)'
                      : bannerKind === 'ok'
                        ? 'rgba(16,185,129,0.32)'
                        : 'rgba(56,189,248,0.2)'
                  }`,
                  borderRadius: 10,
                }}
              >
                {bannerMsg}
              </div>
            )}

            {devicesError && (
              <div style={{ fontSize: 12.5, color: '#fca5a5', padding: '10px 12px', background: 'rgba(239,68,68,0.1)', borderRadius: 10 }}>
                {devicesError}
              </div>
            )}

            {loggedIn ? (
              devices.length > 0 ? (
                <section className="sw-grid-2" aria-label="控制中心真实设备列表">
                  {devices.map((dev) => {
                    const isSelf = dev.id === sess?.deviceId;
                    const isV5 = dev.id.startsWith('sw5-');
                    const v5HostReady = isV5 && dev.online && dev.isHost;
                    const isConnecting = connectingId === dev.id;
                    return (
                      <article
                        key={dev.id}
                        className="sw-card"
                        style={{ opacity: dev.online && isV5 ? 1 : 0.64 }}
                        onContextMenu={(e: ReactMouseEvent<HTMLElement>) => {
                          e.preventDefault();
                          e.stopPropagation();
                          openDeviceContextMenu(e.clientX, e.clientY, dev);
                        }}
                      >
                        <div className="sw-card-head">
                          <div>
                            <div className="sw-device-name">
                              {dev.name}
                              {isSelf && <span className="sw-badge">本机</span>}
                              {isV5 ? (
                                <span className="sw-badge proto">v5 原生</span>
                              ) : (
                                <span className="sw-badge">v4 旧版</span>
                              )}
                            </div>
                            <div className="sw-mono" style={{ fontSize: 12, color: '#94a3b8', marginTop: 3 }}>
                              {dev.ownerUsername || 'team'} · {dev.os} · {dev.meshIp || '公网中继'}
                            </div>
                          </div>
                          <span className={`sw-badge ${v5HostReady ? 'online' : ''}`}>
                            <span
                              className={`sw-dot ${v5HostReady ? 'ok' : dev.online && isV5 ? 'warn' : 'off'}`}
                            />
                            {!dev.online
                              ? '离线'
                              : !isV5
                                ? '仅 v4 在线'
                                : dev.isHost
                                  ? dev.latencyMs != null
                                    ? `v5 受控在线 · ${dev.latencyMs.toFixed(1)} ms`
                                    : 'v5 公网受控在线'
                                  : '仅主控在线（未启受控）'}
                          </span>
                        </div>

                        <div className="sw-spec-box">
                          <div className="sw-spec-row">
                            <span style={{ color: '#94a3b8' }}>硬件信息</span>
                            <span>{dev.gpu || '等待上报硬件编码能力'}</span>
                          </div>
                          <div className="sw-spec-row">
                            <span style={{ color: '#94a3b8' }}>公网路由</span>
                            <span style={{ color: v5HostReady ? '#6ee7b7' : '#94a3b8' }}>
                              {!isV5
                                ? '需在对方安装并登录 SilkWarp v5 后方可原生直连'
                                : v5HostReady
                                  ? '直连 / P2P 打洞 / 高速中继自动择优'
                                  : '请在对方升级至最新 v5 并登录，将自动静默启动受控'}
                            </span>
                          </div>
                        </div>

                        <div className="sw-card-actions">
                          <button
                            type="button"
                            className="sw-btn-primary"
                            disabled={!dev.online || isSelf || !isV5 || isConnecting}
                            onClick={() => connectDevice(dev)}
                            style={{ opacity: !dev.online || isSelf || !isV5 ? 0.45 : 1 }}
                          >
                            <Monitor size={14} />
                            {isSelf
                              ? '当前本机'
                              : isConnecting
                                ? '正在建立公网通道...'
                                : !isV5
                                  ? '旧版 v4 设备'
                                  : dev.online
                                    ? '公网极速远控'
                                    : '设备离线'}
                          </button>
                          <button
                            type="button"
                            className="sw-btn-ghost"
                            onClick={() => handleCopy(dev.id, dev.id)}
                          >
                            {copiedId === dev.id ? <Check size={14} color="#10b981" /> : <Copy size={14} />}
                            {copiedId === dev.id ? '已复制' : '设备 ID'}
                          </button>
                          <button
                            type="button"
                            className="sw-icon-btn"
                            title="更多操作：编辑设备 / 删除设备（也可右键卡片）"
                            aria-label={`更多操作 ${dev.name}`}
                            onClick={(e) => {
                              const r = e.currentTarget.getBoundingClientRect();
                              openDeviceContextMenu(r.left, r.bottom + 6, dev);
                            }}
                          >
                            <MoreHorizontal size={15} />
                          </button>
                        </div>
                      </article>
                    );
                  })}
                </section>
              ) : (
                <div className="sw-card" style={{ alignItems: 'center', padding: 36, textAlign: 'center' }}>
                  <div style={{ fontSize: 15, fontWeight: 600 }}>暂无其他在线设备</div>
                  <p style={{ fontSize: 12.5, color: '#94a3b8', maxWidth: 460 }}>
                    在另一台 Windows / macOS 电脑安装 SilkWarp v5 并登录同一账号、启动「本机受控」后，设备会自动出现在这里并支持跨公网一键秒连。
                  </p>
                </div>
              )
            ) : (
              <div className="sw-card" style={{ alignItems: 'center', padding: 32, textAlign: 'center' }}>
                <div style={{ fontSize: 15, fontWeight: 600 }}>当前处于局域网访客模式</div>
                <p style={{ fontSize: 12.5, color: '#94a3b8', maxWidth: 500 }}>
                  如需跨公网免配置远程家里或公司的电脑，请点击左下角「登录控制中心」，自动获取设备列表与公网高速加密中继节点。
                </p>
              </div>
            )}
          </>
        )}

        {tab === 'platforms' && (
          <>
            <header className="sw-topbar">
              <div>
                <h1 className="sw-page-title">全平台公网原生协同中心</h1>
                <p className="sw-page-sub">
                  一套 Rust 通用传输与公网打洞/中继内核（sw-ffi C99 ABI），原生驱动 Windows、macOS、Android 与鸿蒙 HarmonyOS NEXT
                </p>
              </div>
              <span className="sw-badge proto">
                <Shield size={13} /> 4 大系统同源公网协议 · 端到端零知识加密
              </span>
            </header>

            <section className="sw-kpi-strip">
              <div className="sw-kpi">
                <div className="sw-kpi-label">1-RTT 加密握手</div>
                <div className="sw-kpi-val sw-mono">2.40 ms</div>
                <div className="sw-kpi-sub">Intel Arc 130T 实测</div>
              </div>
              <div className="sw-kpi">
                <div className="sw-kpi-label">2K HEVC 硬解耗时</div>
                <div className="sw-kpi-val sw-mono">0.61 ms</div>
                <div className="sw-kpi-sub">零丢帧 · D3D11 零拷贝</div>
              </div>
              <div className="sw-kpi">
                <div className="sw-kpi-label">公网穿透引擎</div>
                <div className="sw-kpi-val sw-mono">SWR5 UDP</div>
                <div className="sw-kpi-sub">打洞 P2P + 零知识中继</div>
              </div>
              <div className="sw-kpi">
                <div className="sw-kpi-label">音频压缩管线</div>
                <div className="sw-kpi-val sw-mono">48 kHz 4:1</div>
                <div className="sw-kpi-sub">纯 Rust 无 C 依赖</div>
              </div>
            </section>

            <section className="sw-grid-2">
              {PLATFORM_STACKS.map((plat) => (
                <article key={plat.name} className="sw-card">
                  <div className="sw-card-head">
                    <div>
                      <div className="sw-device-name">{plat.name}</div>
                      <div style={{ fontSize: 12, color: '#38bdf8', marginTop: 3 }}>{plat.role}</div>
                    </div>
                    <span className="sw-badge online">公网就绪</span>
                  </div>
                  <div className="sw-spec-box">
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>桥接层</span>
                      <span className="sw-mono">{plat.engine}</span>
                    </div>
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>视频渲染</span>
                      <span style={{ textAlign: 'right' }}>{plat.video}</span>
                    </div>
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>低延迟音频</span>
                      <span style={{ textAlign: 'right' }}>{plat.audio}</span>
                    </div>
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>输入与光标</span>
                      <span style={{ textAlign: 'right' }}>{plat.cursor}</span>
                    </div>
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>公网穿透</span>
                      <span style={{ textAlign: 'right', color: '#6ee7b7' }}>{plat.network}</span>
                    </div>
                  </div>
                </article>
              ))}
            </section>
          </>
        )}

        {tab === 'host' && (
          <>
            <header className="sw-topbar">
              <div>
                <h1 className="sw-page-title">本机受控服务与公网中继注册</h1>
                <p className="sw-page-sub">
                  静默无窗托管原生 Rust sw-host（1.93 MB），零多余托盘图标；关闭主窗口自动缩进唯一 SilkWarp 蓝标托盘
                </p>
              </div>
              <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                {runtime?.hostServiceRunning ? (
                  <span className="sw-badge online" style={{ padding: '6px 12px', fontSize: 12 }}>
                    <span className="sw-dot ok" />
                    SYSTEM 服务托管中
                  </span>
                ) : (
                  <>
                    {runtime?.hostRunning && (
                      <button
                        type="button"
                        className={`sw-btn-ghost ${hostArsEnabled !== (sess?.arsEnabled !== false) ? 'active-chip' : ''}`}
                        title="将当前编码、音频与 ARS 配置应用并平滑重启受控内核"
                        onClick={startHostWithCurrentConfig}
                      >
                        <RefreshCw size={14} />
                        应用并重启受控
                      </button>
                    )}
                    <button type="button" className="sw-btn-primary" onClick={handleToggleHost}>
                      {runtime?.hostRunning ? <Square size={14} /> : <Play size={14} />}
                      {runtime?.hostRunning ? '停止本机受控' : '启动本机受控'}
                    </button>
                  </>
                )}
              </div>
            </header>

            {bannerMsg && (
              <div
                style={{
                  fontSize: 12.5,
                  color: bannerKind === 'err' ? '#fca5a5' : bannerKind === 'ok' ? '#6ee7b7' : '#7dd3fc',
                  padding: '9px 13px',
                  background:
                    bannerKind === 'err'
                      ? 'rgba(239,68,68,0.12)'
                      : bannerKind === 'ok'
                        ? 'rgba(16,185,129,0.1)'
                        : 'rgba(56,189,248,0.08)',
                  border: `1px solid ${
                    bannerKind === 'err'
                      ? 'rgba(239,68,68,0.34)'
                      : bannerKind === 'ok'
                        ? 'rgba(16,185,129,0.32)'
                        : 'rgba(56,189,248,0.2)'
                  }`,
                  borderRadius: 10,
                }}
              >
                {bannerMsg}
              </div>
            )}

            {runtime?.os === 'windows' && (
              <section
                className={`sw-service-card ${runtime.hostServiceRunning ? 'active' : ''}`}
                aria-label="Windows 系统服务模式"
              >
                <div className="sw-service-row">
                  <div className="sw-service-meta">
                    <div className="sw-service-title">
                      <ShieldCheck
                        size={16}
                        color={runtime.hostServiceRunning ? '#10b981' : '#38bdf8'}
                      />
                      <span>Windows 系统服务模式</span>
                      <span
                        className={`sw-badge ${
                          runtime.hostServiceRunning
                            ? 'online'
                            : runtime.hostServiceInstalled
                              ? 'warn'
                              : ''
                        }`}
                      >
                        <span
                          className={`sw-dot ${
                            runtime.hostServiceRunning
                              ? 'ok'
                              : runtime.hostServiceInstalled
                                ? 'warn'
                                : 'off'
                          }`}
                        />
                        {runtime.hostServiceRunning
                          ? 'SYSTEM 运行中'
                          : runtime.hostServiceState === 'start_pending'
                            ? '正在启动'
                            : runtime.hostServiceState === 'stop_pending'
                              ? '正在停止'
                              : runtime.hostServiceInstalled
                                ? '已停止'
                                : '未安装'}
                      </span>
                    </div>
                    <div className="sw-service-desc">
                      {runtime.hostServiceRunning
                        ? 'LocalSystem 服务（SilkWarpV5HostSvc）后台托管 — 支持锁屏、UAC 穿透与真 Ctrl+Alt+Del；内核与密钥隔离于 ProgramData 受保护目录，静默更新无阻。'
                        : runtime.hostServiceInstalled
                          ? '系统服务已注册但当前未运行：可点击启用恢复锁屏与 UAC 穿透，或卸载并切换回普通用户态受控。'
                          : '无人值守推荐：以 SYSTEM 系统服务托管受控内核，支持锁屏与 UAC 弹窗穿透、真 Ctrl+Alt+Del 及开机未登录即可远控（需一次 UAC 授权）。'}
                    </div>
                    {runtime.hostServiceRunning && (
                      <div className="sw-service-sync-tip">
                        修改登录账号或更新版本后，点击「同步当前配置到服务」即可同步最新凭据与核心二进制。
                      </div>
                    )}
                  </div>

                  <div className="sw-service-actions">
                    {runtime.hostServiceRunning ? (
                      <>
                        <button
                          type="button"
                          className={`sw-btn-ghost ${hostArsEnabled !== (sess?.arsEnabled !== false) ? 'active-chip' : ''}`}
                          disabled={serviceBusy}
                          onClick={() => handleInstallOrSyncHostService(true)}
                        >
                          <RefreshCw size={13} className={serviceBusy ? 'sw-spin' : ''} />
                          同步当前配置到服务
                        </button>
                        <button
                          type="button"
                          className="sw-btn-ghost"
                          disabled={serviceBusy}
                          style={{ color: '#fca5a5', borderColor: 'rgba(239, 68, 68, 0.34)' }}
                          onClick={handleUninstallHostService}
                        >
                          <Trash2 size={13} />
                          {serviceBusy ? '处理中...' : '卸载并切回用户态'}
                        </button>
                      </>
                    ) : runtime.hostServiceInstalled ? (
                      <>
                        <button
                          type="button"
                          className="sw-btn-primary"
                          disabled={serviceBusy}
                          onClick={() => handleInstallOrSyncHostService(false)}
                        >
                          <ShieldCheck size={14} />
                          {serviceBusy ? '正在启动服务...' : '启用系统服务'}
                        </button>
                        <button
                          type="button"
                          className="sw-btn-ghost"
                          disabled={serviceBusy}
                          onClick={handleUninstallHostService}
                        >
                          <Trash2 size={13} />
                          卸载并切回用户态
                        </button>
                      </>
                    ) : (
                      <button
                        type="button"
                        className="sw-btn-primary"
                        disabled={serviceBusy}
                        onClick={() => handleInstallOrSyncHostService(false)}
                      >
                        <ShieldCheck size={14} />
                        {serviceBusy ? '正在安装启用...' : '启用系统服务模式（推荐无人值守）'}
                      </button>
                    )}
                    <button
                      type="button"
                      className="sw-icon-btn sw-icon-btn-sm"
                      title="刷新 Windows 系统服务状态"
                      aria-label="刷新系统服务状态"
                      disabled={serviceBusy || serviceRefreshing}
                      onClick={() => refreshHostServiceStatus(true)}
                    >
                      <RefreshCw size={13} className={serviceRefreshing ? 'sw-spin' : ''} />
                    </button>
                  </div>
                </div>

                {serviceFeedback && (
                  <div className={`sw-inline-note ${serviceFeedback.kind}`}>
                    {serviceFeedback.text}
                  </div>
                )}
              </section>
            )}

            {runtime?.os === 'windows' && !runtime.hostServiceRunning && (
              <div
                className="sw-quick-bar"
                style={{
                  borderColor: runtime.hostElevated
                    ? 'rgba(16, 185, 129, 0.35)'
                    : 'rgba(56, 189, 248, 0.32)',
                  background: runtime.hostElevated
                    ? 'rgba(16, 185, 129, 0.08)'
                    : 'rgba(56, 189, 248, 0.08)',
                  justifyContent: 'space-between',
                }}
              >
                <span
                  style={{
                    fontSize: 12.5,
                    color: runtime.hostElevated ? '#6ee7b7' : '#bae6fd',
                    display: 'inline-flex',
                    alignItems: 'center',
                    gap: 8,
                  }}
                >
                  <Shield size={15} />
                  {runtime.hostElevated
                    ? '当前已以管理员权限运行受控内核 — 支持远程操控任务管理器、UU 远程及所有管理员权限窗口。'
                    : '当前为标准用户权限受控：若远端打开了管理员权限窗口（如 UU 远程、任务管理器、安装程序），Windows UIPI 会拦截鼠标点击。'}
                </span>
                {!runtime.hostElevated && (
                  <button type="button" className="sw-btn-primary" onClick={handleRestartElevated}>
                    <Shield size={14} />
                    管理员权限受控
                  </button>
                )}
              </div>
            )}

            {runtime?.os === 'windows' && (() => {
              const vdaReady = Boolean(vdaInfo?.installed ?? runtime.virtualDisplayDriverInstalled);
              const vdaVer = vdaInfo?.version || runtime.virtualDisplayDriverVersion || '';
              const vdaLocalReady = !vdaReady && Boolean(vdaInfo?.localPackageFound);
              const vdaStageIdx = vdaProgress ? getVdaStageIndex(vdaProgress.stage) : -1;
              const vdaByteSummary = vdaProgress
                ? formatVdaByteSummary(vdaProgress.bytesDownloaded, vdaProgress.bytesTotal)
                : '';
              return (
                <section
                  className={`sw-vda-bar ${vdaReady ? 'ready' : vdaLocalReady ? 'local-ready' : ''} ${vdaBusy ? 'deploying' : ''}`}
                  aria-label="无头虚拟屏驱动状态"
                >
                  <div className="sw-service-row">
                    <div className="sw-service-meta">
                      <div className="sw-service-title" style={{ fontSize: 13 }}>
                        <Monitor
                          size={15}
                          color={vdaReady ? '#10b981' : vdaLocalReady ? '#38bdf8' : '#f59e0b'}
                        />
                        <span>无头虚拟屏驱动（SudoVDA IddCx）</span>
                        {vdaReady ? (
                          <span className="sw-badge online">
                            <span className="sw-dot ok" />
                            {`已就绪${vdaVer ? ` v${vdaVer}` : ''}`}
                          </span>
                        ) : vdaLocalReady ? (
                          <span className="sw-badge proto">
                            <span className="sw-dot info" />
                            本机包就绪
                          </span>
                        ) : (
                          <span className="sw-badge warn">
                            <span className="sw-dot warn" />
                            未安装（建议部署）
                          </span>
                        )}
                      </div>
                      <div className="sw-service-desc">
                        {vdaReady
                          ? '无显示器、拔掉 HDMI 或合盖息屏时，远控会话将自动按需拉起硬件加速虚拟屏，断开即卸载不留幽灵屏。'
                          : vdaLocalReady
                            ? '已检测到本机预置 SudoVDA 驱动包 — 点击「一键自动部署驱动」完成完整性与签名校验后提权注册，或导入其他离线包。'
                            : '无显示器或合盖主机建议部署签名版 SudoVDA 驱动 — 支持自动拉取官方签名包校验安装，无网/内网主机可直接导入本地 .zip / .inf 驱动包。'}
                      </div>
                    </div>

                    <div className="sw-vda-actions">
                      {!vdaReady && (
                        <>
                          <button
                            type="button"
                            className="sw-btn-primary sw-vda-action-btn"
                            disabled={vdaBusy}
                            onClick={handleAutoDeployVda}
                          >
                            {vdaActionMode === 'auto' ? (
                              <RefreshCw size={13} className="sw-spin" />
                            ) : (
                              <Download size={13} />
                            )}
                            {vdaActionMode === 'auto' ? '自动部署中...' : '一键自动部署驱动'}
                          </button>
                          <button
                            type="button"
                            className="sw-btn-ghost sw-vda-action-btn"
                            disabled={vdaBusy}
                            title="适配无网或内网无头主机，支持导入官方 SudoVDA .zip 压缩包或 SudoVDA.inf 驱动文件"
                            onClick={handleImportVdaPackage}
                          >
                            {vdaActionMode === 'import' ? (
                              <RefreshCw size={13} className="sw-spin" />
                            ) : (
                              <FolderUp size={13} />
                            )}
                            {vdaActionMode === 'import'
                              ? '正在导入...'
                              : '导入本地包 (.zip/.inf)'}
                          </button>
                        </>
                      )}
                      <button
                        type="button"
                        className="sw-btn-ghost sw-vda-action-btn"
                        disabled={vdaBusy}
                        onClick={handleOpenVdaGuide}
                      >
                        <ExternalLink size={13} />
                        {vdaActionMode === 'guide' ? '正在打开...' : '打开官方页'}
                      </button>
                      <button
                        type="button"
                        className="sw-btn-ghost sw-vda-action-btn"
                        disabled={vdaBusy || vdaRefreshing}
                        onClick={() => refreshVirtualDisplayStatus(true)}
                      >
                        <RefreshCw size={13} className={vdaRefreshing ? 'sw-spin' : ''} />
                        {vdaRefreshing ? '复检中...' : '复检状态'}
                      </button>
                    </div>
                  </div>

                  {vdaProgress && (
                    <div
                      className={`sw-vda-progress ${
                        vdaProgress.stage === 'done'
                          ? 'is-done'
                          : vdaProgress.stage === 'fallback'
                            ? 'is-fallback'
                            : ''
                      }`}
                      role="status"
                      aria-live="polite"
                    >
                      <div className="sw-vda-progress-head">
                        <span className="sw-vda-stage-pill">
                          {vdaProgress.stage === 'done' ? (
                            <Check size={12} />
                          ) : vdaProgress.stage === 'verifying' ? (
                            <ShieldCheck size={12} />
                          ) : vdaProgress.stage === 'fallback' ? (
                            <ExternalLink size={12} />
                          ) : (
                            <RefreshCw size={12} className={vdaBusy ? 'sw-spin' : ''} />
                          )}
                          <span>{VDA_STAGE_LABELS[vdaProgress.stage]}</span>
                        </span>
                        <div className="sw-vda-progress-metrics">
                          {vdaByteSummary && <span className="sw-mono">{vdaByteSummary}</span>}
                          <span className="sw-mono sw-vda-progress-pct">
                            {vdaProgress.percent}%
                          </span>
                        </div>
                      </div>
                      <div
                        className="sw-vda-progress-track"
                        role="progressbar"
                        aria-label="SudoVDA 驱动部署进度"
                        aria-valuemin={0}
                        aria-valuemax={100}
                        aria-valuenow={vdaProgress.percent}
                      >
                        <div
                          className="sw-vda-progress-fill"
                          style={{ width: `${vdaProgress.percent}%` }}
                        />
                      </div>
                      <div className="sw-vda-steps" aria-hidden="true">
                        {VDA_DEPLOY_STEPS.map((step, idx) => {
                          const stepState =
                            vdaProgress.stage === 'done'
                              ? 'completed'
                              : vdaProgress.stage === 'fallback'
                                ? idx < vdaLastStageIdxRef.current
                                  ? 'completed'
                                  : idx === vdaLastStageIdxRef.current
                                    ? 'fallback'
                                    : ''
                                : idx < vdaStageIdx
                                  ? 'completed'
                                  : idx === vdaStageIdx
                                    ? 'active'
                                    : '';
                          return (
                            <span key={step.key} className={`sw-vda-step ${stepState}`}>
                              <span className="sw-vda-step-dot" />
                              <span>{step.label}</span>
                            </span>
                          );
                        })}
                      </div>
                      {vdaProgress.message && (
                        <div className="sw-vda-progress-msg">{vdaProgress.message}</div>
                      )}
                    </div>
                  )}

                  {vdaFeedback && (
                    <div className={`sw-inline-note ${vdaFeedback.kind}`}>{vdaFeedback.text}</div>
                  )}
                </section>
              );
            })()}

            {runtime?.legacyApolloRunning && (
              <div
                className="sw-quick-bar"
                style={{
                  borderColor: 'rgba(245, 158, 11, 0.35)',
                  background: 'rgba(245, 158, 11, 0.08)',
                  justifyContent: 'space-between',
                }}
              >
                <span style={{ fontSize: 12.5, color: '#fde68a' }}>
                  检测到旧版 v4 残留的 Apollo 托盘进程正在运行 — SilkWarp v5 已内置自研受控内核，停止后托盘将仅保留唯一 SilkWarp 蓝标。
                </span>
                <button type="button" className="sw-btn-ghost" onClick={handleStopLegacyApollo}>
                  <Trash2 size={14} />
                  停止旧版 Apollo 托盘
                </button>
              </div>
            )}

            <section className="sw-grid-2">
              <div className="sw-card">
                <div className="sw-device-name">
                  <Sliders size={16} color="#38bdf8" />
                  编码与网络参数
                </div>
                <div className="sw-spec-box" style={{ gap: 11 }}>
                  <label className="sw-spec-row">
                    <span style={{ color: '#94a3b8' }}>本地监听地址</span>
                    <input
                      className="sw-input sw-mono"
                      style={{ minWidth: 160 }}
                      value={hostBind}
                      title="默认 0.0.0.0:19850，系统支持 IPv6 时将自动伴随监听 [::]:19850 双栈共存"
                      onChange={(e) => setHostBind(e.target.value)}
                    />
                  </label>
                  <div className="sw-spec-row">
                    <span style={{ color: '#94a3b8' }}>硬件视频编码器</span>
                    <div className="sw-seg" role="group" aria-label="被控端硬件视频编码器">
                      <button
                        type="button"
                        aria-pressed={hostCodec === 'av1'}
                        className={`sw-seg-btn sw-codec-av1-btn ${hostCodec === 'av1' ? 'active' : ''}`}
                        title="AV1 硬编需 RTX 40 / Intel Arc / RX 7000（同码率画质再升 30%），本机或主控端不支持时自动优雅降级 HEVC/H.264"
                        onClick={() => setHostCodec('av1')}
                      >
                        AV1
                      </button>
                      <button
                        type="button"
                        aria-pressed={hostCodec === 'hevc'}
                        className={`sw-seg-btn ${hostCodec === 'hevc' ? 'active' : ''}`}
                        title="HEVC (H.265) 硬件编码优先，不支持自动降级 H.264"
                        onClick={() => setHostCodec('hevc')}
                      >
                        HEVC (优先)
                      </button>
                      <button
                        type="button"
                        aria-pressed={hostCodec === 'h264'}
                        className={`sw-seg-btn ${hostCodec === 'h264' ? 'active' : ''}`}
                        title="H.264 (AVC) 通用硬件编码，全设备最高兼容性"
                        onClick={() => setHostCodec('h264')}
                      >
                        H.264
                      </button>
                    </div>
                  </div>
                  <div className="sw-spec-row">
                    <span style={{ color: '#94a3b8' }}>目标帧率上限</span>
                    <div className="sw-seg" role="group" aria-label="被控端目标帧率上限">
                      {[60, 120, 144].map((fps) => (
                        <button
                          key={fps}
                          type="button"
                          aria-pressed={hostFps === fps}
                          className={`sw-seg-btn ${hostFps === fps ? 'active' : ''}`}
                          onClick={() => setHostFps(fps)}
                        >
                          {fps} FPS
                        </button>
                      ))}
                    </div>
                  </div>
                  <div>
                    <div className="sw-spec-row" style={{ marginBottom: 6 }}>
                      <span style={{ color: '#94a3b8' }}>初始目标码率（会话中支持 ABR 热切）</span>
                      <span className="sw-mono" style={{ color: '#38bdf8' }}>
                        {(hostBitrate / 1000).toFixed(0)} Mbps
                      </span>
                    </div>
                    <input
                      type="range"
                      min={5000}
                      max={60000}
                      step={1000}
                      value={hostBitrate}
                      aria-label="被控端初始码率"
                      onChange={(e) => setHostBitrate(Number(e.target.value))}
                      style={{ width: '100%', accentColor: '#38bdf8' }}
                    />
                  </div>
                  <div className="sw-ars-row">
                    <div className="sw-ars-meta">
                      <span className="sw-ars-title">
                        弱网动态分辨率保流畅 (ARS)
                        <span className={`sw-badge ${hostArsEnabled ? 'online' : ''}`}>
                          {hostArsEnabled ? '已开启' : '已关闭'}
                        </span>
                      </span>
                      <span className="sw-ars-desc">
                        仅在非局域网持续弱网（&lt;1.4 Mbps 且伴随丢包/拥塞）时自动硬件降档保流畅，1ms 局域网永不降糊；网络恢复后秒级升回原生。若主控端在「我的设备」顶栏开启「原画锁定」，本次会话将始终锁定 100% 原生分辨率不降档。
                        {runtime?.hostRunning && hostArsEnabled !== (sess?.arsEnabled !== false) && (
                          <span style={{ color: '#fbbf24', marginLeft: 6 }}>
                            （已变更，点击上方「
                            {runtime.hostServiceRunning ? '同步当前配置到服务' : '应用并重启受控'}
                            」立即生效）
                          </span>
                        )}
                      </span>
                    </div>
                    <button
                      type="button"
                      role="switch"
                      aria-checked={hostArsEnabled}
                      aria-label="弱网动态分辨率保流畅 (ARS) 开关"
                      className={`sw-switch ${hostArsEnabled ? 'on' : ''}`}
                      onClick={() => setHostArsEnabled((v) => !v)}
                    >
                      <span className="sw-switch-thumb" />
                    </button>
                  </div>
                </div>
              </div>

              <div className="sw-card">
                <div className="sw-device-name">
                  <Cpu size={16} color="#10b981" />
                  本机公网身份与音频防打扰
                </div>
                <div className="sw-spec-box" style={{ gap: 11 }}>
                  <div className="sw-spec-row">
                    <span style={{ color: '#94a3b8' }}>本机公网 Host ID</span>
                    <button
                      type="button"
                      className="sw-btn-ghost sw-mono"
                      style={{ padding: '4px 8px', fontSize: 11.5 }}
                      onClick={() => handleCopy('self-id', sess?.deviceId || '')}
                    >
                      {sess?.deviceId || '未生成'}
                      {copiedId === 'self-id' ? <Check size={12} color="#10b981" /> : <Copy size={12} />}
                    </button>
                  </div>
                  <div className="sw-spec-row">
                    <span style={{ color: '#94a3b8' }}>公网中继节点</span>
                    <span className="sw-mono" style={{ color: '#6ee7b7', fontSize: 11.5 }}>
                      {sess?.relayEndpoints.length ? sess.relayEndpoints.join(' , ') : '登录控制中心后自动获取'}
                    </span>
                  </div>
                  <div className="sw-spec-row">
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                      <Volume2 size={14} color="#38bdf8" />
                      WASAPI 48kHz 立体声回环推流
                    </span>
                    <button
                      type="button"
                      className={`sw-seg-btn ${hostAudio ? 'active' : ''}`}
                      style={{ border: '1px solid rgba(148,163,184,0.2)' }}
                      onClick={() => setHostAudio((v) => !v)}
                    >
                      {hostAudio ? '已开启' : '已关闭'}
                    </button>
                  </div>
                  <div className="sw-spec-row">
                    <span>被控时自动静音本机扬声器（断开恢复）</span>
                    <button
                      type="button"
                      className={`sw-seg-btn ${hostAutoMute ? 'active' : ''}`}
                      style={{ border: '1px solid rgba(148,163,184,0.2)' }}
                      onClick={() => setHostAutoMute((v) => !v)}
                    >
                      {hostAutoMute ? '已开启' : '已关闭'}
                    </button>
                  </div>
                </div>
              </div>
            </section>

            <HotkeyConflictPanel
              report={hotkeyReport}
              checking={hotkeyChecking}
              mutatingId={hotkeyMutatingId}
              error={hotkeyError}
              isDesktopTauri={isTauriRuntime()}
              onRecheck={() => runHotkeyConflictCheck(true)}
              onSaveOverride={handleSaveHotkeyOverride}
              onResetOverrides={handleResetHotkeyOverrides}
            />
          </>
        )}
      </main>

      {activeSession && <SessionOverlay target={activeSession} onClose={() => setActiveSession(null)} />}

      {ctxMenu && (
        <DesktopContextMenu
          x={ctxMenu.x}
          y={ctxMenu.y}
          header={ctxMenu.header}
          subHeader={ctxMenu.subHeader}
          items={ctxMenu.items}
          onClose={() => setCtxMenu(null)}
        />
      )}

      {editingDevice && (
        <div
          className="sw-modal-backdrop"
          role="dialog"
          aria-modal="true"
          aria-label="编辑设备信息"
          onClick={() => {
            if (!editBusy) setEditingDevice(null);
          }}
        >
          <div className="sw-modal" onClick={(e) => e.stopPropagation()}>
            <div className="sw-modal-head">
              <div className="sw-modal-title">
                <Pencil size={16} color="#38bdf8" />
                编辑设备信息
              </div>
              <button
                type="button"
                className="sw-icon-btn"
                aria-label="关闭弹窗"
                onClick={() => {
                  if (!editBusy) setEditingDevice(null);
                }}
              >
                <X size={15} />
              </button>
            </div>
            <form onSubmit={handleSaveDeviceEdit} style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
              <label className="sw-field">
                <span>设备名称</span>
                <input
                  className="sw-input"
                  type="text"
                  maxLength={64}
                  autoFocus
                  required
                  value={editName}
                  onChange={(e) => setEditName(e.target.value)}
                  placeholder="例如：办公室主机 / DreamPC"
                />
              </label>

              <div className="sw-field">
                <span>可见范围</span>
                <div className="sw-seg" style={{ width: 'fit-content' }}>
                  <button
                    type="button"
                    className={`sw-seg-btn ${editVisibility === 'team' ? 'active' : ''}`}
                    onClick={() => setEditVisibility('team')}
                  >
                    团队共享
                  </button>
                  <button
                    type="button"
                    className={`sw-seg-btn ${editVisibility === 'private' ? 'active' : ''}`}
                    onClick={() => setEditVisibility('private')}
                  >
                    仅自己可见
                  </button>
                </div>
              </div>

              <label className="sw-field">
                <span>远程唤醒 MAC 地址（可选）</span>
                <input
                  className="sw-input sw-mono"
                  type="text"
                  maxLength={32}
                  value={editMac}
                  onChange={(e) => setEditMac(e.target.value)}
                  placeholder="AA:BB:CC:DD:EE:FF"
                />
              </label>

              <label className="sw-field">
                <span>广播地址（可选）</span>
                <input
                  className="sw-input sw-mono"
                  type="text"
                  maxLength={45}
                  value={editBroadcast}
                  onChange={(e) => setEditBroadcast(e.target.value)}
                  placeholder="255.255.255.255"
                />
              </label>

              {editError && (
                <div style={{ fontSize: 12.5, color: '#fca5a5', background: 'rgba(239,68,68,0.12)', padding: '8px 10px', borderRadius: 8 }}>
                  {editError}
                </div>
              )}

              <div className="sw-modal-actions">
                <button
                  type="button"
                  className="sw-btn-ghost"
                  disabled={editBusy}
                  onClick={() => setEditingDevice(null)}
                >
                  取消
                </button>
                <button type="submit" className="sw-btn-primary" disabled={editBusy}>
                  <Check size={14} />
                  {editBusy ? '保存中...' : '保存修改'}
                </button>
              </div>
            </form>
          </div>
        </div>
      )}

      {deletingDevice && (
        <div
          className="sw-modal-backdrop"
          role="dialog"
          aria-modal="true"
          aria-label="确认删除设备"
          onClick={() => {
            if (!deleteBusy) setDeletingDevice(null);
          }}
        >
          <div className="sw-modal" onClick={(e) => e.stopPropagation()}>
            <div className="sw-modal-head">
              <div className="sw-modal-title" style={{ color: '#fca5a5' }}>
                <Trash2 size={16} color="#f87171" />
                删除设备
              </div>
              <button
                type="button"
                className="sw-icon-btn"
                aria-label="关闭弹窗"
                onClick={() => {
                  if (!deleteBusy) setDeletingDevice(null);
                }}
              >
                <X size={15} />
              </button>
            </div>
            <div style={{ fontSize: 13, color: '#cbd5e1', lineHeight: 1.6 }}>
              确定要从控制中心删除设备 <strong style={{ color: '#f8fafc' }}>{deletingDevice.name}</strong> 吗？
              <div className="sw-mono" style={{ fontSize: 11.5, color: '#94a3b8', marginTop: 6 }}>
                设备 ID：{deletingDevice.id}
              </div>
              <div style={{ fontSize: 12, color: '#94a3b8', marginTop: 6 }}>
                适用于清理离线旧机或重复的旧版 v4 记录；若该设备仍在运行，下次上线心跳时会自动重新登记。
              </div>
            </div>

            {deleteError && (
              <div style={{ fontSize: 12.5, color: '#fca5a5', background: 'rgba(239,68,68,0.12)', padding: '8px 10px', borderRadius: 8 }}>
                {deleteError}
              </div>
            )}

            <div className="sw-modal-actions">
              <button
                type="button"
                className="sw-btn-ghost"
                disabled={deleteBusy}
                onClick={() => setDeletingDevice(null)}
              >
                取消
              </button>
              <button
                type="button"
                className="sw-btn-danger"
                disabled={deleteBusy}
                onClick={handleConfirmDeleteDevice}
              >
                <Trash2 size={14} />
                {deleteBusy ? '删除中...' : '确认删除'}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
