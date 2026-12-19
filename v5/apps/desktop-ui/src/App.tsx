import { FormEvent, useCallback, useEffect, useRef, useState } from 'react';
import { DesktopContextMenu } from './components/DesktopContextMenu';
import { DeviceModals, useDeviceModals } from './components/DeviceModals';
import { DevicesPanel } from './components/DevicesPanel';
import { HostPanel, useHostService } from './components/HostPanel';
import { LoginView, normalizeControlPlaneUrl } from './components/LoginView';
import { PlatformsPanel } from './components/PlatformsPanel';
import { ActiveSessionTarget, SessionOverlay } from './components/SessionOverlay';
import { SidebarRail, TabKey } from './components/SidebarRail';
import { useGlobalContextMenu } from './components/useGlobalContextMenu';
import { useVirtualDisplayDeploy } from './components/VirtualDisplayCard';
import {
  AudioOutputDevice,
  checkAppUpdate,
  checkHotkeyConflicts,
  ControlPlaneDevice,
  downloadAndInstallUpdate,
  fetchControlPlaneDevices,
  formatHostPort,
  getDefaultHotkeyCombo,
  getRuntimeInfo,
  HotkeyConflictReport,
  isTauriRuntime,
  launchNativeViewer,
  listAudioOutputDevices,
  loginControlPlane,
  logoutControlPlane,
  NativeRuntimeInfo,
  normalizeTargetFps,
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
  UpdateCheckResult,
  VideoCodecOption,
} from './lib/bridge';

function toPreviewOverlayCodec(codec: VideoCodecOption): ActiveSessionTarget['codec'] {
  return codec === 'av1' ? 'hevc' : codec;
}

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

  // Root-mounted hooks: keep Windows service, SudoVDA deploy progress listener, and modals alive across tab switches
  const service = useHostService({
    runtime,
    hostBind,
    hostCodec,
    hostFps,
    hostBitrate,
    hostAudio,
    hostAutoMute,
    hostArsEnabled,
    setRuntime,
    setBannerMsg,
  });
  const vda = useVirtualDisplayDeploy(setRuntime, setBannerMsg);
  const deviceModals = useDeviceModals({
    runtime,
    setRuntime,
    setDevices,
    setBannerKind,
    setBannerMsg,
  });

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
  const { refreshVirtualDisplayStatus } = vda;
  const { refreshHostServiceStatus, handleInstallOrSyncHostService } = service;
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
          prev ? { ...prev, session: { ...prev.session, clarityLock, preferYuv444, targetFps } } : prev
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
        prev ? { ...prev, session: { ...prev.session, clarityLock, preferYuv444, targetFps } } : prev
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

  const handleCopy = useCallback((id: string, text: string) => {
    navigator.clipboard?.writeText(text).catch(() => {});
    setCopiedId(id);
    window.setTimeout(() => setCopiedId(null), 1600);
  }, []);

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

  const { ctxMenu, setCtxMenu, openDeviceContextMenu } = useGlobalContextMenu({
    runtime,
    loggedIn,
    guestMode,
    tab,
    setTab,
    updateInfo,
    updateBusy,
    connectDevice,
    openEditDeviceModal: deviceModals.openEditDeviceModal,
    openDeleteDeviceModal: deviceModals.openDeleteDeviceModal,
    handleCopy,
    setBannerKind,
    setBannerMsg,
    refreshDevices,
    handleToggleHost,
    triggerSilentInstall,
    runUpdateCheck,
  });

  // Dedicated clean Login view when not authenticated and not in guest LAN mode
  if (!loggedIn && !guestMode) {
    return (
      <LoginView
        appVersion={runtime?.appVersion || '5.0.0-beta.27'}
        suggestedApiUrl={runtime?.suggestedApiUrl}
        hostServiceRunning={Boolean(runtime?.hostServiceRunning)}
        loginApiUrl={loginApiUrl}
        setLoginApiUrl={setLoginApiUrl}
        loginUser={loginUser}
        setLoginUser={setLoginUser}
        loginPass={loginPass}
        setLoginPass={setLoginPass}
        loginLoading={loginLoading}
        loginError={loginError}
        updateInfo={updateInfo}
        updateBusy={updateBusy}
        updateStatus={updateStatus}
        onSubmit={handleLogin}
        onEnterGuestMode={() => setGuestMode(true)}
        onCheckUpdate={() => runUpdateCheck(loginApiUrl || runtime?.suggestedApiUrl || undefined, false)}
        onInstallUpdate={handleInstallUpdate}
        ctxMenu={ctxMenu}
        onCloseCtxMenu={() => setCtxMenu(null)}
      />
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
  const effectiveHotkeys = {
    pullFilesCombo: resolveEffectiveHotkey('pull_clipboard_files'),
    switchMonitorCombo: resolveEffectiveHotkey('switch_next_monitor'),
    cycleResCombo: resolveEffectiveHotkey('cycle_resolution'),
    passthroughCombo: resolveEffectiveHotkey('toggle_passthrough'),
    relativeMouseCombo: resolveEffectiveHotkey('toggle_relative_mouse'),
    privacyCurtainCombo: resolveEffectiveHotkey('toggle_privacy_curtain'),
  };

  return (
    <div className="sw-shell">
      <SidebarRail
        tab={tab}
        onSelectTab={setTab}
        loggedIn={loggedIn}
        runtime={runtime}
        hotkeyConflictCount={hotkeyReport?.conflictCount ?? 0}
        autoUpdate={autoUpdate}
        updateInfo={updateInfo}
        updateBusy={updateBusy}
        updateStatus={updateStatus}
        onToggleAutoUpdate={handleToggleAutoUpdate}
        onCheckUpdate={() => runUpdateCheck(sess?.apiUrl || undefined, false)}
        onInstallUpdate={handleInstallUpdate}
        onLogout={handleLogout}
        onReturnToLogin={() => setGuestMode(false)}
      />

      <main className="sw-main">
        {tab === 'devices' && (
          <DevicesPanel
            loggedIn={loggedIn}
            runtime={runtime}
            devices={devices}
            devicesLoading={devicesLoading}
            devicesError={devicesError}
            connectingId={connectingId}
            copiedId={copiedId}
            bannerMsg={bannerMsg}
            bannerKind={bannerKind}
            hotkeyReport={hotkeyReport}
            hotkeyBannerDismissed={hotkeyBannerDismissed}
            onDismissHotkeyBanner={() => setHotkeyBannerDismissed(true)}
            onJumpToHotkeySettings={jumpToHotkeySettings}
            updateInfo={updateInfo}
            updateBusy={updateBusy}
            onCheckUpdate={() => runUpdateCheck(sess?.apiUrl || undefined, false)}
            onInstallUpdate={handleInstallUpdate}
            directIp={directIp}
            setDirectIp={setDirectIp}
            directPort={directPort}
            setDirectPort={setDirectPort}
            directCodec={directCodec}
            setDirectCodec={setDirectCodec}
            defaultBitrate={defaultBitrate}
            setDefaultBitrate={setDefaultBitrate}
            targetFps={targetFps}
            setTargetFps={setTargetFps}
            clarityLock={clarityLock}
            setClarityLock={setClarityLock}
            preferYuv444={preferYuv444}
            setPreferYuv444={setPreferYuv444}
            forceRelayMode={forceRelayMode}
            setForceRelayMode={setForceRelayMode}
            audioDevices={audioDevices}
            audioDevicesLoading={audioDevicesLoading}
            audioDeviceId={audioDeviceId}
            audioVolume={audioVolume}
            onRefreshAudioDevices={() => refreshAudioDevices(true)}
            onAudioDeviceChange={handleAudioDeviceChange}
            onAudioVolumeChange={handleAudioVolumeChange}
            onToggleAudioMute={handleToggleAudioMute}
            onResetAudioVolume={handleResetAudioVolume}
            onRefreshDevices={refreshDevices}
            onConnectDevice={connectDevice}
            onConnectDirect={connectDirect}
            onOpenPreviewSession={() =>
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
            onCopy={handleCopy}
            onOpenDeviceContextMenu={openDeviceContextMenu}
            effectiveHotkeys={effectiveHotkeys}
          />
        )}

        {tab === 'platforms' && <PlatformsPanel />}

        {tab === 'host' && (
          <HostPanel
            runtime={runtime}
            bannerMsg={bannerMsg}
            bannerKind={bannerKind}
            hostBind={hostBind}
            setHostBind={setHostBind}
            hostCodec={hostCodec}
            setHostCodec={setHostCodec}
            hostFps={hostFps}
            setHostFps={setHostFps}
            hostBitrate={hostBitrate}
            setHostBitrate={setHostBitrate}
            hostAudio={hostAudio}
            setHostAudio={setHostAudio}
            hostAutoMute={hostAutoMute}
            setHostAutoMute={setHostAutoMute}
            hostArsEnabled={hostArsEnabled}
            setHostArsEnabled={setHostArsEnabled}
            copiedId={copiedId}
            onCopy={handleCopy}
            onStartHostWithCurrentConfig={startHostWithCurrentConfig}
            onToggleHost={handleToggleHost}
            onRestartElevated={handleRestartElevated}
            onStopLegacyApollo={handleStopLegacyApollo}
            service={service}
            vda={vda}
            hotkeyReport={hotkeyReport}
            hotkeyChecking={hotkeyChecking}
            hotkeyMutatingId={hotkeyMutatingId}
            hotkeyError={hotkeyError}
            onRecheckHotkeys={() => runHotkeyConflictCheck(true)}
            onSaveHotkeyOverride={handleSaveHotkeyOverride}
            onResetHotkeyOverrides={handleResetHotkeyOverrides}
          />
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

      <DeviceModals {...deviceModals.modalProps} />
    </div>
  );
}
