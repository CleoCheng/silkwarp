import { app, BrowserWindow, clipboard, dialog, globalShortcut, ipcMain, Menu, nativeImage, nativeTheme, powerMonitor, shell, Tray } from "electron";
import { execFile } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { promisify } from "node:util";
import { checkForUpdates, downloadUpdate, launchDownloadedInstaller } from "./services/appUpdater";
import { createElectronClipboardAdapter } from "./services/clipboardSyncManager";
import { ConnectPrewarmCache, HOVER_PREWARM_COOLDOWN_MS, selectPrewarmCandidates } from "./services/connectPrewarm";
import { ControlClient, type LoginResult, type PairRequestItem, type ServerInvite } from "./services/controlClient";
import { encodeInviteCode, formatInviteMessage, parseInviteCode } from "./services/inviteCode";
import { EasyTierManager } from "./services/easytierManager";
import { buildNetworkDiagnostics, inspectLocalIpv6Interfaces } from "./services/networkDiagnostics";
import {
  checkApolloAuthStatus,
  collectHostInfo,
  collectLocalGlobalIpv6Addresses,
  collectLocalPhysicalLanInterfaces,
  configureAutoStartTask,
  configureBootTunnelTask,
  configureRustDeskClient,
  configureWindowsFirewall,
  downloadAndRunApolloInstaller,
  downloadAndRunRustDeskInstaller,
  ensureApolloCredentials,
  ensureApolloServiceRunning,
  ensureApolloStreamingTuning,
  ensureAutoStartTaskTuned,
  ensureEasyTierDataPlanePriority,
  ensureEnhancedFirewallRules,
  ensureMoonlightConfigWritable,
  getApolloOutputName,
  grantAllApolloClientPermissions,
  invalidateFirewallCache,
  restartBootTunnelTask,
  setApolloOutputName,
  silentInstallApollo,
  submitApolloPin,
} from "./services/hostManager";
import { computePairPollDelayMs, enrichDevicesWithEasyTierPeers } from "./services/hostMaintenance";
import {
  AgentAuthManager,
  DEFAULT_AGENT_PORT,
  generateTempAccessPassword,
  hashAccessPassword,
} from "./services/hostAgentAuth";
import { AgentClientError, HostAgentClient } from "./services/hostAgentClient";
import { HostAgentServer } from "./services/hostAgentServer";
import { createHostTransferExtraRoute } from "./services/hostTransferService";
import {
  captureHostThumbnail,
  getHostMasterMute,
  listHostDisplays,
  runHostSystemAction,
  setHostMasterMute,
} from "./services/hostSystemControl";
import { PrivacyScreenManager } from "./services/privacyScreenManager";
import { ensureSelfPriorityAtLeastNormal } from "./services/processPriority";
import { StateStore } from "./services/store";
import { StreamSessionManager } from "./services/streamSessionManager";
import {
  normalizeStreamPreset,
  parseLossPercent,
  pickDirectIpv6Candidates,
  pickSameSubnetLanCandidates,
  type StreamLinkQuality,
} from "./services/streamOptions";
import {
  type ApolloAppEntry,
  ensureOptimizedMoonlightIni,
  fetchAvailableApolloAppEntries,
  isMoonlightHostPaired,
  launchMoonlightGui,
  launchRustDeskConnect,
  probeRemoteApolloPermission,
  probeTcpPort,
  spawnSilentMoonlightPair,
  wakeDeviceViaGateway,
} from "./services/streamLauncher";
import type {
  ActiveSessionState,
  AppRuntimeState,
  BootstrapConfig,
  ConnectDeviceResult,
  ConnectProgressEvent,
  DeviceAgentSessionResult,
  DeviceInfo,
  DisplayMonitorInfo,
  FloatingBarMode,
  FullscreenHotkeyPreset,
  HostHardwareInfo,
  PeerStatus,
  ProvisionStage,
  RemoteFileListing,
  ResolutionMode,
  SessionHotkeyAction,
  StreamPreset,
  SystemActionType,
  TransferTaskItem,
  UpdateReleaseInfo,
} from "./types";

const execFileAsync = promisify(execFile);

// Logon tasks from older builds start SilkWarp in BELOW_NORMAL, and Chromium,
// Moonlight and EasyTier children inherit it. Lift the app back to NORMAL before
// any child process is spawned.
ensureSelfPriorityAtLeastNormal();

process.on("uncaughtException", (err: NodeJS.ErrnoException) => {
  if (err && (err.code === "EPIPE" || err.code === "ERR_STREAM_DESTROYED")) {
    return;
  }
  console.error("Uncaught exception in SilkWarp main process:", err);
});

let mainWindow: BrowserWindow | null = null;
let tray: Tray | null = null;
let isQuitting = false;
let heartbeatTimer: NodeJS.Timeout | null = null;
let pairPollTimer: NodeJS.Timeout | null = null;
let sessionTelemetryTimer: NodeJS.Timeout | null = null;
let mainWindowReclaimTimer: NodeJS.Timeout | null = null;
const MAIN_WINDOW_RECLAIM_DELAY_MS = 15_000;

const store = new StateStore();
const client = new ControlClient(
  () => store.get().apiUrl,
  () => store.get().token,
);
const easyTier = new EasyTierManager();
easyTier.setAntiUdpQosPreference(store.get().antiUdpQos);

const SESSION_FULLSCREEN_SHORTCUTS_BY_PRESET: Record<FullscreenHotkeyPreset, readonly string[]> = {
  ctrl_alt_f: ["CommandOrControl+Alt+F", "CommandOrControl+Alt+Return"],
  alt_enter: ["Alt+Return", "CommandOrControl+Alt+F"],
  ctrl_shift_f11: ["CommandOrControl+Shift+F11", "CommandOrControl+Alt+F"],
};
let registeredSessionShortcuts: string[] = [];

let lastTelemetryPollAt = 0;
let lastHeartbeatSyncAt = 0;

function syncSessionTelemetryLoop(active: boolean): void {
  if (!active || isQuitting) {
    if (sessionTelemetryTimer) {
      clearInterval(sessionTelemetryTimer);
      sessionTelemetryTimer = null;
    }
    return;
  }
  if (!sessionTelemetryTimer) {
    lastTelemetryPollAt = Date.now();
    sessionTelemetryTimer = setInterval(() => {
      const current = sessionManager.getState();
      if (!current) return;
      const highFreq = Boolean(current.bubbleExpanded || current.reconnecting);
      // Direct LAN / IPv6 bypasses EasyTier; only poll peers when the user opens
      // the drawer or the session is reconnecting.
      if ((current.routeType === "lan_direct" || current.routeType === "ipv6_direct") && !highFreq) return;
      const minIntervalMs = highFreq ? 5_000 : 15_000;
      const now = Date.now();
      if (now - lastTelemetryPollAt < minIntervalMs) return;
      lastTelemetryPollAt = now;
      void easyTier
        .refreshPeers()
        .then((peers) => {
          sessionManager.updateTelemetry(peers);
        })
        .catch(() => {});
    }, 5_000);
    sessionTelemetryTimer.unref?.();
  }
}

function resolveLivePeerLink(device: DeviceInfo): {
  routeType: string;
  latencyMs: number | null;
  linkQuality: StreamLinkQuality;
} {
  const peer = easyTier.getStatus().peers.find((p) => p.ipv4 === device.mesh_ip);
  const routeType = peer?.cost || device.route_type || "p2p";
  const latencyMs = peer?.latencyMs ?? device.latency_ms ?? null;
  const tunnel = peer?.tunnel && peer.tunnel !== "-" ? peer.tunnel : undefined;
  const lossPercent = peer ? parseLossPercent(peer.loss) : null;
  return {
    routeType,
    latencyMs,
    linkQuality: {
      tunnel,
      latencyMs,
      lossPercent,
    },
  };
}

const prewarmCache = new ConnectPrewarmCache();
let lastActiveSessionDevice: DeviceInfo | null = null;
let postDisconnectPrewarmTimer: NodeJS.Timeout | null = null;
let resumeRecoverTimer: NodeJS.Timeout | null = null;
let prewarmRunning = false;
const hoverPrewarmInFlight = new Set<string>();
let lastTraySignature = "";

const sessionManager = new StreamSessionManager(
  store,
  (sessionState: ActiveSessionState | null) => {
    if (sessionState?.device?.id) {
      lastActiveSessionDevice = sessionState.device;
      if (postDisconnectPrewarmTimer) {
        clearTimeout(postDisconnectPrewarmTimer);
        postDisconnectPrewarmTimer = null;
      }
    } else if (lastActiveSessionDevice) {
      const endedDevice = lastActiveSessionDevice;
      lastActiveSessionDevice = null;
      prewarmCache.invalidatePermission(endedDevice.id);
      // Quietly re-warm the just-ended host 1.8s later so rapid reconnects
      // hit a hot permission/direct-route cache with 0-RTT startup.
      if (!isQuitting && endedDevice.online && endedDevice.apollo_ready) {
        if (postDisconnectPrewarmTimer) clearTimeout(postDisconnectPrewarmTimer);
        postDisconnectPrewarmTimer = setTimeout(() => {
          postDisconnectPrewarmTimer = null;
          if (!isQuitting && sessionManager.getState() === null && easyTier.getStatus().running) {
            void prewarmSingleDevice(endedDevice).catch(() => {});
          }
        }, 1800);
        postDisconnectPrewarmTimer.unref?.();
      }
    }
    syncSessionGlobalShortcuts(Boolean(sessionState));
    syncSessionTelemetryLoop(Boolean(sessionState));
    refreshTrayMenu();
    if (sessionState) {
      scheduleMainWindowMemoryReclaim();
    } else {
      cancelMainWindowReclaim();
    }
    if (mainWindow && !mainWindow.isDestroyed()) {
      mainWindow.webContents.send("session:stateChanged", sessionState);
    }
  },
  undefined,
  {
    refreshPeers: () => easyTier.refreshPeers(),
    sessionLogDir: app.getPath("userData"),
    // A finished stream updates the device card's last-session quality.
    onSessionRecorded: () => emitState(),
    onFullscreenHotkeyChanged: () => syncSessionGlobalShortcuts(Boolean(sessionManager.getState())),
  },
);

function syncSessionGlobalShortcuts(active: boolean): void {
  if (!app.isReady()) return;
  const shouldRegister = active && !sessionManager.usesNativeHotkeys();
  const presetKey: FullscreenHotkeyPreset =
    sessionManager.getState()?.preset.fullscreenHotkey ??
    store.get().preset.fullscreenHotkey ??
    "ctrl_alt_f";
  const desired = shouldRegister ? [...SESSION_FULLSCREEN_SHORTCUTS_BY_PRESET[presetKey]] : [];

  const unchanged =
    desired.length === registeredSessionShortcuts.length &&
    desired.every((accel, idx) => registeredSessionShortcuts[idx] === accel);
  if (unchanged) return;

  for (const accel of registeredSessionShortcuts) {
    try {
      globalShortcut.unregister(accel);
    } catch {
      // ignore
    }
  }
  registeredSessionShortcuts = [];

  for (const accel of desired) {
    try {
      if (
        globalShortcut.register(accel, () => {
          if (sessionManager.isSessionFocused()) {
            void sessionManager.toggleFullscreen({ fromHotkey: true });
          }
        })
      ) {
        registeredSessionShortcuts.push(accel);
      }
    } catch {
      // ignore if shortcut is temporarily claimed elsewhere
    }
  }
}

function emitConnectProgress(progress: ConnectProgressEvent | null): void {
  if (mainWindow && !mainWindow.isDestroyed()) {
    mainWindow.webContents.send("connect:progress", progress);
  }
}

const ME_SYNC_TTL_MS = 5 * 60_000;
const BOOTSTRAP_SYNC_TTL_MS = 5 * 60_000;
const APOLLO_PERM_SYNC_INTERVAL_MS = 10 * 60_000;

let bootstrapCache: BootstrapConfig | null = null;
let devicesCache: DeviceInfo[] = [];
let lastRustDeskConfigSig = "";
let lastMeSyncAt = 0;
let lastBootstrapSyncAt = 0;
let lastApolloPermSyncAt = 0;
let lastPairCheckAt = 0;
let lastPairActivityAt = 0;
let pairPollStopped = false;
let provisionStage: ProvisionStage = "idle";
let provisionMessage = "";
let apolloAuthReady = false;
let apolloTuningSynced = false;
let schedulerTasksTuned = false;
let autoHealExhausted = false;
let provisionInFlight: Promise<void> | null = null;
const activePairReqIds = new Set<string>();

let hostInfoCache: HostHardwareInfo = {
  hostname: os.hostname(),
  cpu: "",
  gpu: "",
  macAddress: "",
  broadcastIp: "255.255.255.255",
  isElevated: false,
  apolloInstalled: false,
  apolloRunning: false,
  apolloPort: 47984,
  rustdeskInstalled: false,
  rustdeskId: "",
  firewallConfigured: false,
  bootTunnelConfigured: false,
  uuRemoteDetected: false,
  provisionStage: "idle",
  provisionMessage: "",
  apolloAuthReady: false,
  agentRunning: false,
  agentPort: DEFAULT_AGENT_PORT,
};
const pairLogs: string[] = [];

const TEMP_PASSWORD_TTL_MS = 30 * 60 * 1000;
let tempAccessPassword = "";
let tempAccessPasswordExpiresAt = 0;
let hostSessionOrigMuted: boolean | null = null;
let hostSelectedDisplayId = "";
let apolloOutputSeeded = false;
let agentServerRunning = false;

const privacyScreen = new PrivacyScreenManager();
const agentClient = new HostAgentClient();
let cachedHostDisplays: { value: DisplayMonitorInfo[]; updatedAt: number } | null = null;

async function getCachedHostDisplays(): Promise<DisplayMonitorInfo[]> {
  if (cachedHostDisplays && Date.now() - cachedHostDisplays.updatedAt < 10_000) {
    return cachedHostDisplays.value;
  }
  const value = await listHostDisplays();
  cachedHostDisplays = { value, updatedAt: Date.now() };
  return value;
}

function ensureValidTempPassword(): void {
  const s = store.get();
  if (!s.requireAccessPassword) return;
  if (!tempAccessPassword || Date.now() >= tempAccessPasswordExpiresAt) {
    tempAccessPassword = generateTempAccessPassword();
    tempAccessPasswordExpiresAt = Date.now() + TEMP_PASSWORD_TTL_MS;
  }
}

const authManager = new AgentAuthManager(() => {
  const s = store.get();
  if (s.requireAccessPassword) ensureValidTempPassword();
  return {
    requireAccessPassword: s.requireAccessPassword,
    permanentPasswordHash: s.accessPasswordHash,
    tempPassword: tempAccessPassword,
    tempPasswordExpiresAt: tempAccessPasswordExpiresAt,
    allowSameAccountBypass: s.allowSameAccountBypass,
    hostOwnerUserId: s.user?.id || "",
  };
});

const hostAgentServer = new HostAgentServer({
  authManager,
  getMeshCidr: getDefaultMeshCidr,
  allowLoopback: true,
  handlers: {
    onExtraRoute: createHostTransferExtraRoute({
      clipboard: createElectronClipboardAdapter({ clipboard, nativeImage }),
      onFileReceived: (info) => {
        pushPairLog(`收到传输文件 [${info.filename}] (${Math.round(info.size / 1024)} KB)`);
        emitState();
      },
    }),
    getLanIps: () => collectLocalPhysicalLanInterfaces(getDefaultMeshCidr()).map((n) => n.address),
    getIpv6Ips: () => collectLocalGlobalIpv6Addresses(),
    getThumbnail: async () => {
      if (privacyScreen.isActive()) {
        return { ok: false, error: "privacy_active" };
      }
      return captureHostThumbnail(320);
    },
    submitPairPin: async (pin, clientName) => {
      let s = store.get();
      if (!s.isHost || !s.autoApprovePair) {
        return { ok: false, error: "auto_pair_disabled", message: "被控端未开启自动安全配对" };
      }
      if (!apolloAuthReady || !s.apolloUser || !s.apolloPass) {
        const cred = await ensureApolloCredentials(s.apolloUser, s.apolloPass, hostInfoCache.isElevated);
        if (cred.ok) {
          store.update({ apolloUser: cred.user, apolloPass: cred.pass });
          apolloAuthReady = true;
          s = store.get();
        }
      }
      let res = await submitApolloPin(pin, s.apolloUser, s.apolloPass, clientName);
      if (!res.ok && res.message.includes("status=false")) {
        await new Promise((r) => setTimeout(r, 350));
        res = await submitApolloPin(pin, s.apolloUser, s.apolloPass, clientName);
      }
      if (!res.ok && (res.message.includes("307") || res.message.includes("401")) && hostInfoCache.isElevated) {
        const healed = await ensureApolloCredentials("", "", true);
        if (healed.ok) {
          store.update({ apolloUser: healed.user, apolloPass: healed.pass });
          apolloAuthReady = true;
          res = await submitApolloPin(pin, healed.user, healed.pass, clientName);
        }
      }
      pushPairLog(`直连极速握手 [${clientName}] PIN=${pin}: ${res.message}`);
      lastPairActivityAt = Date.now();
      if (res.ok) {
        scheduleGrantApolloPermissions();
      }
      emitState();
      return { ok: res.ok, message: res.message };
    },
    getHostInfo: async () => {
      const s = store.get();
      const muted = await getHostMasterMute().catch(() => false);
      if (!apolloOutputSeeded && s.apolloUser && s.apolloPass) {
        apolloOutputSeeded = true;
        const output = await getApolloOutputName(s.apolloUser, s.apolloPass).catch(() => "");
        // Only seed when Apollo reports a Win32 device path, which is what
        // listHostDisplays() uses as a stable display id.
        if (output.startsWith("\\\\.\\DISPLAY")) hostSelectedDisplayId = output;
      }
      const lanIps = collectLocalPhysicalLanInterfaces(getDefaultMeshCidr()).map((n) => n.address);
      const ipv6Ips = collectLocalGlobalIpv6Addresses();
      return {
        hostDeviceId: s.deviceId,
        hostname: os.hostname(),
        requirePassword: s.requireAccessPassword,
        privacyActive: privacyScreen.isActive(),
        muted,
        autoLockOnDisconnect: s.autoLockOnDisconnect,
        apolloPort: hostInfoCache.apolloPort,
        apolloReady: hostInfoCache.apolloRunning && apolloAuthReady,
        lanIps,
        ipv6Ips,
        capabilities: [
          "displays",
          "audio_mute",
          "privacy_screen",
          "system_actions",
          "temp_password",
          "files",
          "clipboard",
          "thumbnail",
          "direct_pair",
        ],
      };
    },
    listDisplays: async () => getCachedHostDisplays(),
    selectDisplay: async (displayId) => {
      hostSelectedDisplayId = displayId;
      cachedHostDisplays = null;
      const s = store.get();
      let message: string | undefined;
      if (s.apolloUser && s.apolloPass) {
        const switchResult = await setApolloOutputName(displayId, s.apolloUser, s.apolloPass).catch(
          (err: unknown) => ({
            ok: false,
            message: err instanceof Error ? err.message : "屏幕输出切换失败",
          }),
        );
        if (!switchResult.ok) {
          message = switchResult.message || "屏幕输出切换失败";
        }
      }
      return {
        ok: !message,
        selectedDisplayId: displayId,
        restartRecommended: !message,
        displays: await getCachedHostDisplays(),
        message,
      };
    },
    getMuteState: async () => ({ muted: await getHostMasterMute() }),
    setMuteState: async (muted) => {
      if (muted && hostSessionOrigMuted === null) {
        hostSessionOrigMuted = await getHostMasterMute().catch(() => false);
      }
      const next = await setHostMasterMute(muted);
      return { muted: next };
    },
    getPrivacyState: async () => ({
      active: privacyScreen.isActive(),
      supported: privacyScreen.isSupported(),
    }),
    setPrivacyState: async (active) => {
      const result = active ? privacyScreen.enable(() => emitState()) : privacyScreen.disable();
      emitState();
      return result;
    },
    runSystemAction: async (action) => runHostSystemAction(action),
    onSessionEnded: async (opts) => {
      let muteRestored = false;
      if (hostSessionOrigMuted !== null) {
        const restoreTarget = hostSessionOrigMuted;
        hostSessionOrigMuted = null;
        muteRestored = await setHostMasterMute(restoreTarget)
          .then((muted) => muted === restoreTarget)
          .catch(() => false);
      }

      let privacyRestored = false;
      if (privacyScreen.isActive()) {
        privacyScreen.disable();
        privacyRestored = true;
        emitState();
      }

      const autoLock = Boolean(opts?.autoLock) || store.get().autoLockOnDisconnect;
      let locked = false;
      if (autoLock) {
        const result = await runHostSystemAction("lock").catch(() => ({ ok: false, message: "" }));
        locked = result.ok;
      }
      return { locked, muteRestored, privacyRestored };
    },
  },
});

async function syncHostAgentServer(): Promise<void> {
  const shouldRun = store.get().isHost;
  if (shouldRun && !agentServerRunning) {
    try {
      await hostAgentServer.start("0.0.0.0", DEFAULT_AGENT_PORT);
      agentServerRunning = true;
    } catch {
      agentServerRunning = false;
    }
    return;
  }
  if (!shouldRun && agentServerRunning) {
    await hostAgentServer.stop().catch(() => {});
    agentServerRunning = false;
  }
}

async function prewarmSingleDevice(device: DeviceInfo): Promise<void> {
  if (!device || !device.mesh_ip || isQuitting || sessionManager.getState() !== null) return;
  prewarmCache.markPrewarmAttempt(device.id);
  const apolloPort = device.apollo_port || 47984;
  const s = store.get();

  const [permInfo, appEntries] = await Promise.all([
    probeRemoteApolloPermission(device.mesh_ip, apolloPort, 1200).catch(() => null),
    fetchAvailableApolloAppEntries(device.mesh_ip, apolloPort, 1200).catch(() => []),
  ]);

  if (permInfo) {
    prewarmCache.setPermission(device.id, device.mesh_ip, apolloPort, permInfo);
  }
  if (appEntries.length > 0) {
    prewarmCache.setAppEntries(device.id, device.mesh_ip, apolloPort, appEntries);
  }

  const agentPort = device.agent_port || DEFAULT_AGENT_PORT;
  const userId = s.user?.id || "";
  const savedPassword = store.getSavedDevicePassword(device.id);
  const canPreAuthAgent =
    !device.has_access_password ||
    Boolean(savedPassword) ||
    Boolean(userId && device.owner_user_id === userId);

  if (canPreAuthAgent && !prewarmCache.getValidAgentToken(device.id, device.mesh_ip, agentPort, userId)) {
    try {
      const auth = await agentClient.authenticate(
        device.mesh_ip,
        agentPort,
        {
          password: savedPassword || undefined,
          clientUserId: userId || undefined,
          deviceId: s.deviceId,
        },
        1000,
      );
      if (auth?.token) {
        prewarmCache.setAgentToken(
          device.id,
          device.mesh_ip,
          agentPort,
          userId,
          auth.token,
          auth.expiresAt,
          auth.lanIps,
          auth.ipv6Ips,
        );
      }
    } catch {
      // ignore passive pre-warm agent auth misses
    }
  }

  // Pre-probe direct LAN & IPv6 bypass routes in background so clicking Connect
  // spends 0ms waiting on route discovery.
  if (permInfo?.paired && permInfo.hasInput && !prewarmCache.getFreshDirectTarget(device.id, device.mesh_ip, apolloPort)) {
    const lanIps = prewarmCache.getCachedLanIps(device.id, device.mesh_ip, agentPort);
    const ipv6Ips = prewarmCache.getCachedIpv6Ips(device.id, device.mesh_ip, agentPort);
    const meshCidr = getDefaultMeshCidr();
    const lanCandidates = lanIps.length > 0
      ? pickSameSubnetLanCandidates(collectLocalPhysicalLanInterfaces(meshCidr), lanIps, meshCidr).slice(0, 2)
      : [];
    const ipv6Candidates = !s.antiUdpQos && ipv6Ips.length > 0
      ? pickDirectIpv6Candidates(collectLocalGlobalIpv6Addresses(), ipv6Ips).slice(0, 2)
      : [];

    if (lanCandidates.length > 0 || ipv6Candidates.length > 0) {
      const probeCandidate = async (ip: string, routeType: "lan_direct" | "ipv6_direct") => {
        const started = Date.now();
        const res = await probeRemoteApolloPermission(ip, apolloPort, 220).catch(() => null);
        if (res && res.paired && res.hasInput) {
          return { ip, routeType, latencyMs: Math.max(1, Date.now() - started) };
        }
        return null;
      };
      const results = await Promise.all([
        ...lanCandidates.map((ip) => probeCandidate(ip, "lan_direct")),
        ...ipv6Candidates.map((ip) => probeCandidate(ip, "ipv6_direct")),
      ]);
      const valid = results.filter(
        (r): r is { ip: string; routeType: "lan_direct" | "ipv6_direct"; latencyMs: number } => r !== null,
      );
      if (valid.length > 0) {
        valid.sort((a, b) => {
          if (a.routeType !== b.routeType) return a.routeType === "lan_direct" ? -1 : 1;
          return a.latencyMs - b.latencyMs;
        });
        prewarmCache.setDirectTarget(device.id, device.mesh_ip, apolloPort, valid[0]);
      }
    }
  }
}

async function scheduleBackgroundPrewarm(devices: DeviceInfo[], peers: PeerStatus[]): Promise<void> {
  if (prewarmRunning || isQuitting) return;
  if (!easyTier.getStatus().running) return;
  if (sessionManager.getState() !== null) return;
  if (!mainWindow || mainWindow.isDestroyed() || !mainWindow.isVisible() || mainWindow.isMinimized()) {
    return;
  }

  const s = store.get();
  if (!s.token) return;

  const candidates = selectPrewarmCandidates(devices, s.deviceId, s.pairedHosts, peers, 4).filter((d) =>
    prewarmCache.shouldPrewarm(d.id),
  );
  if (candidates.length === 0) return;

  prewarmRunning = true;
  try {
    const queue = [...candidates];
    const workerCount = Math.min(2, queue.length);
    await Promise.all(
      Array.from({ length: workerCount }, async () => {
        while (queue.length > 0) {
          const next = queue.shift();
          if (!next || isQuitting || sessionManager.getState() !== null) return;
          await prewarmSingleDevice(next);
        }
      }),
    );
  } finally {
    prewarmRunning = false;
  }
}

function pushPairLog(line: string): void {
  pairLogs.unshift(`${new Date().toLocaleTimeString()} ${line}`);
  if (pairLogs.length > 20) pairLogs.pop();
}

function getDefaultMeshCidr(): string {
  return bootstrapCache?.mesh_cidr || store.getExternalConfig().meshCidr || "10.144.0.0/24";
}

function buildRuntimeState(): AppRuntimeState {
  const s = store.get();
  const settings = store.getPublicSettings();
  if (s.requireAccessPassword) {
    ensureValidTempPassword();
    settings.tempAccessPassword = tempAccessPassword;
    settings.tempAccessPasswordExpiresAt = tempAccessPasswordExpiresAt;
  } else {
    settings.tempAccessPassword = "";
    settings.tempAccessPasswordExpiresAt = 0;
  }
  return {
    appVersion: app.getVersion(),
    authenticated: Boolean(s.token && s.user),
    user: s.user,
    bootstrap: bootstrapCache,
    settings,
    easytier: easyTier.getStatus(),
    host: {
      ...hostInfoCache,
      provisionStage,
      provisionMessage,
      apolloAuthReady,
      agentRunning: agentServerRunning,
      agentPort: hostAgentServer.getPort() || DEFAULT_AGENT_PORT,
    },
    devices: devicesCache,
    lastPairLogs: [...pairLogs],
    streamQuality: s.streamQualityByDevice,
  };
}

function emitState(force = false): void {
  refreshTrayMenu();
  if (!mainWindow || mainWindow.isDestroyed()) return;
  // Avoid redundant React/Chromium repaints in the hidden background main window
  // while streaming on the same GPU; restoring/showing the window flushes immediately.
  if (!force && sessionManager.getState() !== null && (!mainWindow.isVisible() || mainWindow.isMinimized())) {
    return;
  }
  mainWindow.webContents.send("app:stateChanged", buildRuntimeState());
}

async function autoProvisionHostIfNeeded(forceManualRetry = false): Promise<void> {
  if (forceManualRetry) {
    autoHealExhausted = false;
  }
  if (provisionInFlight) return provisionInFlight;
  provisionInFlight = (async () => {
    const s = store.get();
    if (!s.token || !s.isHost) {
      provisionStage = "idle";
      provisionMessage = "";
      emitState();
      return;
    }

    try {
      hostInfoCache = await collectHostInfo();
      if (!hostInfoCache.isElevated) {
        provisionStage = "needs_admin";
        provisionMessage = "请点击顶部【一键授权启用】，系统将自动完成全部配置";
        emitState();
        return;
      }

      if (!hostInfoCache.firewallConfigured) {
        provisionStage = "configuring_firewall";
        provisionMessage = "正在自动配置虚拟内网防火墙白名单...";
        emitState();
        await configureWindowsFirewall(getDefaultMeshCidr(), true);
        hostInfoCache = await collectHostInfo({ forceFirewallCheck: true });
      }

      if (!hostInfoCache.apolloInstalled) {
        provisionStage = "installing_apollo";
        provisionMessage = "正在后台静默部署高清串流引擎（约 15 秒）...";
        emitState();
        await silentInstallApollo();
        hostInfoCache = await collectHostInfo();
      }

      if (!hostInfoCache.apolloRunning) {
        provisionStage = "starting_apollo";
        provisionMessage = "正在拉起高清串流引擎...";
        emitState();
        await ensureApolloServiceRunning();
        hostInfoCache = await collectHostInfo();
      }

      if (!hostInfoCache.apolloRunning) {
        provisionStage = "error";
        provisionMessage = "高清串流引擎安装完成但服务未响应，请点击重试";
        autoHealExhausted = true;
        emitState();
        return;
      }

      provisionStage = "initializing_apollo";
      provisionMessage = "正在自动同步零配置握手凭据...";
      emitState();
      const latest = store.get();
      const cred = await ensureApolloCredentials(latest.apolloUser, latest.apolloPass, true, 47990, {
        allowSilentReinstall: true,
        onStage: (stage, msg) => {
          provisionStage = stage;
          provisionMessage = msg;
          emitState();
        },
      });
      if (cred.ok) {
        if (cred.user !== latest.apolloUser || cred.pass !== latest.apolloPass) {
          store.update({ apolloUser: cred.user, apolloPass: cred.pass });
        }
        hostInfoCache = await collectHostInfo({ forceFirewallCheck: true });
        if (!hostInfoCache.firewallConfigured) {
          await configureWindowsFirewall(getDefaultMeshCidr(), true);
          hostInfoCache = await collectHostInfo({ forceFirewallCheck: true });
        }
        if (
          app.isPackaged &&
          latest.autoStart &&
          hostInfoCache.isElevated &&
          !hostInfoCache.bootTunnelConfigured &&
          bootstrapCache
        ) {
          const bootOk = await configureBootTunnelTask(true, true, bootstrapCache).catch(() => false);
          if (bootOk) {
            hostInfoCache.bootTunnelConfigured = true;
          }
        }
        lastApolloPermSyncAt = 0;
        const tuningRes = await ensureApolloStreamingTuning(cred.user, cred.pass).catch(() => null);
        if (tuningRes?.ok) {
          apolloTuningSynced = true;
        }
        apolloAuthReady = true;
        autoHealExhausted = false;
        provisionStage = "ready";
        provisionMessage = "一切就绪，可随时接受其他设备一键远程";
      } else {
        apolloAuthReady = false;
        autoHealExhausted = true;
        provisionStage = "error";
        provisionMessage = cred.message;
      }
    } catch (err) {
      autoHealExhausted = true;
      provisionStage = "error";
      provisionMessage = err instanceof Error ? err.message : String(err);
    }
    emitState();
  })().finally(() => {
    provisionInFlight = null;
  });
  return provisionInFlight;
}

/**
 * Apollo only persists a client certificate after the PIN handshake completes,
 * so grant permissions a few times after pairing to cover the window in which
 * Moonlight finishes writing its certificate to disk.
 */
function scheduleGrantApolloPermissions(): void {
  for (const delayMs of [350, 1200, 3000, 6000]) {
    const timer = setTimeout(() => {
      const latest = store.get();
      if (!latest.token || !latest.isHost || !latest.apolloUser || !latest.apolloPass) return;
      void grantAllApolloClientPermissions(latest.apolloUser, latest.apolloPass)
        .then((res) => {
          if (res.updated > 0) {
            pushPairLog(`已自动补全 ${res.updated} 个客户端的键鼠与启动权限`);
            emitState();
          }
        })
        .catch(() => {});
    }, delayMs);
    timer.unref?.();
  }
}

async function processPendingPairs(pending: PairRequestItem[]): Promise<void> {
  for (const req of pending) {
    if (activePairReqIds.has(req.id)) continue;
    activePairReqIds.add(req.id);
    try {
      let s = store.get();
      if (!apolloAuthReady || !s.apolloUser || !s.apolloPass) {
        const cred = await ensureApolloCredentials(s.apolloUser, s.apolloPass, hostInfoCache.isElevated);
        if (cred.ok) {
          store.update({ apolloUser: cred.user, apolloPass: cred.pass });
          apolloAuthReady = true;
          s = store.get();
        }
      }

      let res = await submitApolloPin(req.pin, s.apolloUser, s.apolloPass, req.client_name);
      if (!res.ok && res.message.includes("status=false")) {
        await new Promise((r) => setTimeout(r, 700));
        res = await submitApolloPin(req.pin, s.apolloUser, s.apolloPass, req.client_name);
      }
      if (!res.ok && (res.message.includes("307") || res.message.includes("401")) && hostInfoCache.isElevated) {
        const healed = await ensureApolloCredentials("", "", true);
        if (healed.ok) {
          store.update({ apolloUser: healed.user, apolloPass: healed.pass });
          apolloAuthReady = true;
          res = await submitApolloPin(req.pin, healed.user, healed.pass, req.client_name);
        }
      }

      await client.resolvePairRequest(req.id, res.ok ? "approved" : "failed", res.message);
      pushPairLog(`静默握手 [${req.client_name}] PIN=${req.pin}: ${res.message}`);
      lastPairActivityAt = Date.now();
      if (res.ok) {
        scheduleGrantApolloPermissions();
      }
    } catch {
      // ignore transient resolution errors so loop keeps running
    } finally {
      activePairReqIds.delete(req.id);
    }
  }
}

export interface SyncAllOptions {
  force?: boolean;
  forceFirewallCheck?: boolean;
}

let syncInFlight: Promise<void> | null = null;
let pendingSyncOpts: SyncAllOptions | null = null;

async function runSyncAllPass(opts: SyncAllOptions = {}): Promise<void> {
  const force = Boolean(opts.force);
  hostInfoCache = await collectHostInfo({
    forceFirewallCheck: Boolean(opts.forceFirewallCheck || force),
    forceUuCheck: force,
    forceBootTunnelCheck: force,
  });
  if (hostInfoCache.isElevated) {
    void ensureMoonlightConfigWritable(true).catch(() => {});
  }
  await syncHostAgentServer();
  const s = store.get();
  if (!s.token) {
    emitState();
    return;
  }

  try {
    const now = Date.now();
    if (force || !s.user || now - lastMeSyncAt >= ME_SYNC_TTL_MS) {
      const me = await client.me();
      store.update({ user: me.user });
      lastMeSyncAt = Date.now();
    }

    if (force || !bootstrapCache || now - lastBootstrapSyncAt >= BOOTSTRAP_SYNC_TTL_MS) {
      bootstrapCache = await client.bootstrap(s.deviceId, os.hostname(), process.platform);
      lastBootstrapSyncAt = Date.now();
    }

    const streamActive = sessionManager.getState() !== null;
    if (!streamActive || !easyTier.getStatus().running || Date.now() - lastTelemetryPollAt >= 15_000) {
      await easyTier.ensureStarted(bootstrapCache, hostInfoCache.isElevated);
      lastTelemetryPollAt = Date.now();
    }
    if (!streamActive && hostInfoCache.isElevated) {
      void easyTier.maybeRecoverUdpFromTcp(bootstrapCache, hostInfoCache.isElevated).catch(() => false);
    }
    if (
      easyTier.consumeMachineConfigChanged() &&
      easyTier.getStatus().externalService &&
      hostInfoCache.isElevated
    ) {
      await restartBootTunnelTask(true);
    }

    // One-shot per run: lift EasyTier + Apollo data plane to ABOVE_NORMAL,
    // repair older logon/boot tasks, and add LAN + EasyTier UDP firewall rules.
    if (hostInfoCache.isElevated && easyTier.getStatus().running && !schedulerTasksTuned) {
      schedulerTasksTuned = true;
      void ensureEasyTierDataPlanePriority(true).catch(() => null);
      void ensureEnhancedFirewallRules(true).catch(() => false);
      if (s.autoStart) {
        void ensureAutoStartTaskTuned(true).catch(() => false);
      }
    }

    if (hostInfoCache.rustdeskInstalled) {
      const sig = [
        bootstrapCache.rustdesk.id_server,
        bootstrapCache.rustdesk.relay_server,
        bootstrapCache.rustdesk.api_server,
        bootstrapCache.rustdesk.public_key,
      ].join("|");
      if (sig !== lastRustDeskConfigSig) {
        configureRustDeskClient(bootstrapCache);
        lastRustDeskConfigSig = sig;
      }
    }

    if (s.isHost) {
      if (hostInfoCache.apolloRunning && !apolloAuthReady && s.apolloUser && s.apolloPass) {
        apolloAuthReady = (await checkApolloAuthStatus(s.apolloUser, s.apolloPass)) === "ok";
      }
      const hostNeedsProvision =
        !hostInfoCache.apolloInstalled ||
        !hostInfoCache.apolloRunning ||
        !hostInfoCache.firewallConfigured ||
        !apolloAuthReady;

      if (!hostNeedsProvision && easyTier.getStatus().running) {
        autoHealExhausted = false;
        provisionStage = "ready";
        provisionMessage = "一切就绪，可随时接受其他设备一键远程";
      } else if (!hostInfoCache.isElevated) {
        provisionStage = "needs_admin";
        provisionMessage = "请点击顶部【一键授权启用】，系统将自动完成全部配置";
      } else if (hostNeedsProvision) {
        if (!autoHealExhausted && !provisionInFlight) {
          void autoProvisionHostIfNeeded(false);
        }
      }
    } else {
      provisionStage = "idle";
      provisionMessage = "";
    }

    if (
      s.isHost &&
      hostInfoCache.apolloRunning &&
      apolloAuthReady &&
      !apolloTuningSynced &&
      s.apolloUser &&
      s.apolloPass
    ) {
      const tuningRes = await ensureApolloStreamingTuning(s.apolloUser, s.apolloPass).catch(() => null);
      if (tuningRes?.ok) {
        apolloTuningSynced = true;
      }
    }

    // Throttled self-heal: refresh Apollo client permissions once per 10 minutes
    // (initial pairing still triggers immediate burst grants via scheduleGrantApolloPermissions).
    if (
      s.isHost &&
      hostInfoCache.isElevated &&
      hostInfoCache.apolloRunning &&
      apolloAuthReady &&
      s.apolloUser &&
      s.apolloPass &&
      (force || Date.now() - lastApolloPermSyncAt >= APOLLO_PERM_SYNC_INTERVAL_MS)
    ) {
      lastApolloPermSyncAt = Date.now();
      void grantAllApolloClientPermissions(s.apolloUser, s.apolloPass).catch(() => {});
    }

    const peers = easyTier.getStatus().peers;
    sessionManager.updateTelemetry(peers);
    const activeRelay = peers.find((p) => p.cost === "p2p" || p.cost.startsWith("relay"));
    const routeType = activeRelay ? activeRelay.cost : easyTier.getStatus().running ? "local" : "offline";
    const latencyMs = activeRelay ? activeRelay.latencyMs : null;

    const latestSettings = store.get();
    const hb = await client.heartbeat({
      device_id: latestSettings.deviceId,
      name: os.hostname(),
      os: process.platform,
      mac_address: hostInfoCache.macAddress,
      broadcast_ip: hostInfoCache.broadcastIp,
      cpu: hostInfoCache.cpu,
      gpu: hostInfoCache.gpu,
      rustdesk_id: hostInfoCache.rustdeskId,
      apollo_ready: hostInfoCache.apolloRunning && (apolloAuthReady || !latestSettings.isHost),
      apollo_port: hostInfoCache.apolloPort,
      route_type: routeType,
      latency_ms: latencyMs,
      is_host: latestSettings.isHost,
      has_access_password: latestSettings.requireAccessPassword,
      agent_port: hostAgentServer.getPort() || DEFAULT_AGENT_PORT,
    });
    lastPairCheckAt = Date.now();

    if (latestSettings.isHost && latestSettings.autoApprovePair && hb.pending_pairs.length > 0) {
      lastPairActivityAt = Date.now();
      await processPendingPairs(hb.pending_pairs);
    }

    const listResp = await client.listDevices();
    devicesCache = enrichDevicesWithEasyTierPeers(listResp.devices, peers);
    void scheduleBackgroundPrewarm(devicesCache, peers);
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    if (msg.includes("unauthorized") || msg.includes("401")) {
      prewarmCache.clear();
      store.update({ token: "", user: null });
      bootstrapCache = null;
      devicesCache = [];
      lastMeSyncAt = 0;
      lastBootstrapSyncAt = 0;
      lastApolloPermSyncAt = 0;
      lastPairCheckAt = 0;
      lastPairActivityAt = 0;
      apolloAuthReady = false;
      apolloTuningSynced = false;
      easyTier.stop();
    }
  }
  emitState();
}

async function syncAll(opts: SyncAllOptions = {}): Promise<void> {
  if (syncInFlight) {
    pendingSyncOpts = {
      force: Boolean(pendingSyncOpts?.force || opts.force),
      forceFirewallCheck: Boolean(pendingSyncOpts?.forceFirewallCheck || opts.forceFirewallCheck),
    };
    return syncInFlight;
  }

  let nextOpts: SyncAllOptions | null = opts;
  syncInFlight = (async () => {
    while (nextOpts) {
      const current = nextOpts;
      pendingSyncOpts = null;
      await runSyncAllPass(current);
      nextOpts = pendingSyncOpts;
    }
  })().finally(() => {
    syncInFlight = null;
    pendingSyncOpts = null;
  });

  return syncInFlight;
}

function startHeartbeatLoop(): void {
  if (heartbeatTimer) clearInterval(heartbeatTimer);
  heartbeatTimer = setInterval(() => {
    const now = Date.now();
    // Back off background heartbeat/device sync to 45s while actively streaming
    // so process spawning & control-plane traffic do not contend with video frames.
    if (sessionManager.getState() !== null && now - lastHeartbeatSyncAt < 45_000) {
      return;
    }
    lastHeartbeatSyncAt = now;
    void syncAll();
  }, 15_000);
}

function stopPairPoll(): void {
  if (pairPollTimer) {
    clearTimeout(pairPollTimer);
    pairPollTimer = null;
  }
}

function schedulePairPoll(): void {
  stopPairPoll();
  if (pairPollStopped || isQuitting) return;
  const s = store.get();
  if (!s.token) return;

  const windowVisible = Boolean(
    mainWindow && !mainWindow.isDestroyed() && mainWindow.isVisible() && !mainWindow.isMinimized(),
  );
  const baseDelayMs = computePairPollDelayMs({
    windowVisible,
    now: Date.now(),
    lastPairActivityAt,
  });
  const delayMs = sessionManager.getState() !== null ? Math.max(baseDelayMs, 20_000) : baseDelayMs;

  pairPollTimer = setTimeout(async () => {
    pairPollTimer = null;
    const cur = store.get();
    if (
      !pairPollStopped &&
      !isQuitting &&
      cur.token &&
      cur.isHost &&
      cur.autoApprovePair &&
      hostInfoCache.apolloRunning &&
      apolloAuthReady &&
      Date.now() - lastPairCheckAt >= 2_000
    ) {
      lastPairCheckAt = Date.now();
      try {
        const { pending_pairs } = await client.getPendingPairs(cur.deviceId);
        if (pending_pairs.length > 0) {
          lastPairActivityAt = Date.now();
          await processPendingPairs(pending_pairs);
          emitState();
        }
      } catch {
        // ignore transient network glitches during fast poll
      }
    }
    schedulePairPoll();
  }, delayMs);
  pairPollTimer.unref?.();
}

function startPairFastPoll(): void {
  pairPollStopped = false;
  schedulePairPoll();
}

function getIconPath(): string {
  const candidates = [
    path.join(process.resourcesPath || "", "icon.png"),
    path.join(process.resourcesPath || "", "..", "build", "icon.png"),
    path.resolve(__dirname, "../build/icon.png"),
    path.resolve(__dirname, "../../build/icon.png"),
  ];
  return candidates.find((p) => fs.existsSync(p)) || candidates[3];
}

function cancelMainWindowReclaim(): void {
  if (mainWindowReclaimTimer) {
    clearTimeout(mainWindowReclaimTimer);
    mainWindowReclaimTimer = null;
  }
}

/**
 * While a remote stream is active and the main window is tucked away in the
 * system tray, release its Chromium renderer after 15s to reclaim ~150-280 MB
 * of RAM and GPU compositor overhead. Clicking the tray or relaunching
 * recreates it seamlessly via `ensureMainWindow(true)`.
 */
function scheduleMainWindowMemoryReclaim(): void {
  cancelMainWindowReclaim();
  if (isQuitting || !sessionManager.getState()) return;
  if (!mainWindow || mainWindow.isDestroyed() || mainWindow.isVisible()) return;
  mainWindowReclaimTimer = setTimeout(() => {
    mainWindowReclaimTimer = null;
    if (isQuitting || !sessionManager.getState()) return;
    if (!mainWindow || mainWindow.isDestroyed() || mainWindow.isVisible()) return;
    const win = mainWindow;
    mainWindow = null;
    try {
      win.destroy();
    } catch {
      // ignore if already destroyed
    }
  }, MAIN_WINDOW_RECLAIM_DELAY_MS);
  mainWindowReclaimTimer.unref?.();
}

function ensureMainWindow(showAndFocus = false): BrowserWindow {
  cancelMainWindowReclaim();
  if (!mainWindow || mainWindow.isDestroyed()) {
    createWindow();
  }
  const win = mainWindow!;
  if (showAndFocus) {
    if (!win.isVisible()) win.show();
    if (win.isMinimized()) win.restore();
    win.focus();
  }
  return win;
}

function createWindow(): void {
  nativeTheme.themeSource = "dark";
  const icon = nativeImage.createFromPath(getIconPath());
  const win = new BrowserWindow({
    width: 1180,
    height: 760,
    minWidth: 960,
    minHeight: 640,
    backgroundColor: "#0b0d13",
    title: "SilkWarp",
    icon,
    autoHideMenuBar: true,
    webPreferences: {
      preload: path.join(__dirname, "preload.js"),
      contextIsolation: true,
      nodeIntegration: false,
    },
  });
  mainWindow = win;

  if (process.env.VITE_DEV_SERVER_URL) {
    void win.loadURL(process.env.VITE_DEV_SERVER_URL);
  } else {
    void win.loadFile(path.resolve(__dirname, "../dist/index.html"));
  }

  win.on("close", (e) => {
    if (!isQuitting) {
      e.preventDefault();
      win.hide();
      scheduleMainWindowMemoryReclaim();
    }
  });

  win.on("closed", () => {
    if (mainWindow === win) {
      mainWindow = null;
    }
  });

  const onVisibilityChange = () => {
    if (win.isDestroyed()) return;
    if (win.isVisible()) {
      cancelMainWindowReclaim();
    } else {
      scheduleMainWindowMemoryReclaim();
    }
    if (!pairPollStopped && !isQuitting && store.get().token) {
      schedulePairPoll();
      if (win.isVisible() && !win.isMinimized()) {
        emitState(true);
        void scheduleBackgroundPrewarm(devicesCache, easyTier.getStatus().peers);
      }
    }
  };
  win.on("show", onVisibilityChange);
  win.on("restore", onVisibilityChange);
  win.on("hide", onVisibilityChange);
  win.on("minimize", onVisibilityChange);
}

function refreshTrayMenu(force = false): void {
  if (!tray || tray.isDestroyed()) return;
  const s = store.get();
  const active = sessionManager.getState();
  const quickHosts = devicesCache
    .filter((d) => d.online && d.apollo_ready && d.id !== s.deviceId)
    .sort((a, b) => {
      const aLat = typeof a.latency_ms === "number" ? a.latency_ms : 9999;
      const bLat = typeof b.latency_ms === "number" ? b.latency_ms : 9999;
      return aLat - bLat;
    })
    .slice(0, 6);

  const signature = [
    active ? `${active.sessionId}:${active.device.name}:${active.floatingMode}` : "idle",
    ...quickHosts.map((d) => `${d.id}:${d.name}:${Math.round(d.latency_ms ?? -1)}`),
  ].join("|");
  if (!force && signature === lastTraySignature) return;
  lastTraySignature = signature;

  const template: Electron.MenuItemConstructorOptions[] = [
    { label: "打开 SilkWarp 主界面", click: () => { ensureMainWindow(true); } },
  ];

  if (active) {
    template.push(
      { type: "separator" },
      { label: `● 远程中：${active.device.name}`, enabled: false },
      {
        label: "呼出悬浮工具栏",
        click: () => {
          sessionManager.recallFloatingBar();
        },
      },
      {
        label: "断开当前远程",
        click: () => {
          void sessionManager.disconnect().catch(() => {});
        },
      },
    );
  } else if (quickHosts.length > 0 && easyTier.getStatus().running) {
    template.push(
      { type: "separator" },
      { label: "快捷远程连接", enabled: false },
      ...quickHosts.map((d) => ({
        label: `⚡ ${d.name}${typeof d.latency_ms === "number" ? ` (${Math.round(d.latency_ms)}ms)` : ""}`,
        click: () => {
          void connectDeviceFlow(d)
            .then((res) => {
              if (!res.ok) {
                ensureMainWindow(true);
              }
            })
            .catch(() => {
              ensureMainWindow(true);
            });
        },
      })),
    );
  }

  template.push(
    { type: "separator" },
    {
      label: "立即刷新设备",
      click: () => {
        void syncAll({ force: true }).catch(() => {});
      },
    },
    {
      label: "彻底退出",
      click: () => {
        isQuitting = true;
        easyTier.stop();
        app.quit();
      },
    },
  );

  tray.setToolTip(
    active
      ? `SilkWarp · 正在远程 ${active.device.name}`
      : `SilkWarp · ${quickHosts.length > 0 ? `${quickHosts.length} 台设备可一键远程` : "极速远程桌面"}`,
  );
  tray.setContextMenu(Menu.buildFromTemplate(template));
}

function setupTray(): void {
  const icon = nativeImage.createFromPath(getIconPath()).resize({ width: 16, height: 16 });
  tray = new Tray(icon);
  refreshTrayMenu(true);
  tray.on("double-click", () => {
    ensureMainWindow(true);
  });
}

function setupPowerMonitor(): void {
  const scheduleResumeRecovery = () => {
    if (isQuitting) return;
    // Immediately drop stale direct-route & Apollo permission caches after sleep/lock.
    prewarmCache.invalidateOnNetworkChange();
    if (resumeRecoverTimer) clearTimeout(resumeRecoverTimer);
    resumeRecoverTimer = setTimeout(() => {
      resumeRecoverTimer = null;
      if (isQuitting) return;
      const curSession = sessionManager.getState();
      if (curSession) {
        void easyTier
          .refreshPeers()
          .then((peers) => {
            sessionManager.updateTelemetry(peers);
          })
          .catch(() => {});
      }
      if (store.get().token) {
        void syncAll({ force: true }).catch(() => {});
      }
    }, 1500);
    resumeRecoverTimer.unref?.();
  };

  powerMonitor.on("resume", scheduleResumeRecovery);
  powerMonitor.on("unlock-screen", scheduleResumeRecovery);
}

async function acquireSingleInstanceLockWithRetry(): Promise<boolean> {
  const isRelaunch = process.argv.includes("--relaunch-elevated");
  const attempts = isRelaunch ? 16 : 3;
  const delayMs = isRelaunch ? 250 : 200;
  for (let i = 0; i < attempts; i++) {
    if (app.requestSingleInstanceLock()) return true;
    await new Promise((r) => setTimeout(r, delayMs));
  }
  return false;
}

app.whenReady().then(async () => {
  const gotLock = await acquireSingleInstanceLockWithRetry();
  if (!gotLock) {
    app.quit();
    return;
  }
  app.on("second-instance", () => {
    ensureMainWindow(true);
  });

  // Restore backed-up Moonlight pairing certificates (survives upgrades / dir moves)
  // and ensure `connwarnings=false` is written before any stream starts.
  ensureOptimizedMoonlightIni();

  createWindow();
  setupTray();
  setupPowerMonitor();
  await syncAll({ force: true, forceFirewallCheck: true });
  startHeartbeatLoop();
  startPairFastPoll();
});

let quitCleanupDone = false;

app.on("before-quit", (e) => {
  isQuitting = true;
  cancelMainWindowReclaim();
  if (heartbeatTimer) clearInterval(heartbeatTimer);
  if (postDisconnectPrewarmTimer) {
    clearTimeout(postDisconnectPrewarmTimer);
    postDisconnectPrewarmTimer = null;
  }
  if (resumeRecoverTimer) {
    clearTimeout(resumeRecoverTimer);
    resumeRecoverTimer = null;
  }
  pairPollStopped = true;
  stopPairPoll();
  syncSessionTelemetryLoop(false);
  syncSessionGlobalShortcuts(false);
  easyTier.stop();
  privacyScreen.dispose();
  authManager.revokeAllTokens();

  if (!quitCleanupDone && (sessionManager.getState() || agentServerRunning)) {
    e.preventDefault();
    quitCleanupDone = true;
    agentServerRunning = false;
    void Promise.race([
      Promise.allSettled([sessionManager.disconnect(), hostAgentServer.stop()]),
      new Promise<void>((resolve) => {
        const t = setTimeout(resolve, 2000);
        t.unref?.();
      }),
    ]).finally(() => {
      app.quit();
    });
    return;
  }

  void sessionManager.disconnect().catch(() => {});
  void hostAgentServer.stop().catch(() => {});
  agentServerRunning = false;
});

app.on("will-quit", () => {
  globalShortcut.unregisterAll();
});

// --- IPC Handlers ---
ipcMain.handle("app:getState", async () => buildRuntimeState());

ipcMain.handle("app:refresh", async () => {
  await syncAll({ force: true, forceFirewallCheck: true });
  return buildRuntimeState();
});

ipcMain.handle("auth:login", async (_evt, args: { apiUrl: string; username: string; password: string }) => {
  const cleanUrl = args.apiUrl.trim().replace(/\/+$/, "");
  if (!cleanUrl || !/^https?:\/\//i.test(cleanUrl)) {
    throw new Error("请先在下方填写有效的控制中心地址（以 http:// 或 https:// 开头），或在目录中放置 silkwarp.config.json。");
  }
  store.update({ apiUrl: cleanUrl });
  const s = store.get();
  const res = await client.login(args.username.trim(), args.password, s.deviceId);
  return finishSignIn(res);
});

async function finishSignIn(res: LoginResult) {
  store.update({ token: res.token, user: res.user });
  await syncAll({ force: true, forceFirewallCheck: true });
  startPairFastPoll();
  return buildRuntimeState();
}

const INVITE_UNSUPPORTED_MEMBER = "该控制中心还不支持邀请码，请联系管理员更新服务端。";
const INVITE_UNSUPPORTED_ADMIN = "控制中心还不支持邀请码，请先更新服务端，或填写初始密码创建账号。";

/** Old control planes answer the invite routes with "not_found" and reject an invite signup's empty password. */
async function withInviteErrors<T>(request: Promise<T>, unsupported: string): Promise<T> {
  try {
    return await request;
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    if (message === "not_found" || /at least 6 characters/i.test(message)) throw new Error(unsupported);
    throw err;
  }
}

/** Invite lookups run before sign-in, against the address inside the code and without a session token. */
function anonymousControlClient(apiUrl: string): ControlClient {
  return new ControlClient(() => apiUrl, () => "");
}

ipcMain.handle("auth:inspectInvite", async (_evt, text: string) => {
  const invite = parseInviteCode(String(text ?? ""));
  if (!invite) return null;
  const res = await withInviteErrors(
    anonymousControlClient(invite.apiUrl).inspectInvite(invite.token),
    INVITE_UNSUPPORTED_MEMBER,
  );
  return {
    apiUrl: invite.apiUrl,
    username: String(res.invite?.username ?? ""),
    display_name: String(res.invite?.display_name ?? ""),
    expires_at: String(res.invite?.expires_at ?? ""),
  };
});

ipcMain.handle("auth:redeemInvite", async (_evt, args: { text: string; password: string }) => {
  const invite = parseInviteCode(String(args?.text ?? ""));
  if (!invite) throw new Error("未识别到邀请码，请粘贴管理员发来的完整邀请消息。");
  const res = await withInviteErrors(
    anonymousControlClient(invite.apiUrl).redeemInvite(invite.token, String(args.password ?? ""), store.get().deviceId),
    INVITE_UNSUPPORTED_MEMBER,
  );
  store.update({ apiUrl: invite.apiUrl });
  return finishSignIn(res);
});

ipcMain.handle("auth:logout", async () => {
  try {
    await client.logout();
  } catch {
    // ignore
  }
  pairPollStopped = true;
  stopPairPoll();
  prewarmCache.clear();
  store.update({ token: "", user: null });
  bootstrapCache = null;
  devicesCache = [];
  lastMeSyncAt = 0;
  lastBootstrapSyncAt = 0;
  lastApolloPermSyncAt = 0;
  lastPairCheckAt = 0;
  lastPairActivityAt = 0;
  apolloAuthReady = false;
  apolloTuningSynced = false;
  provisionStage = "idle";
  provisionMessage = "";
  easyTier.stop();
  return buildRuntimeState();
});

ipcMain.handle("settings:updatePreset", async (_evt, preset: StreamPreset) => {
  const next = await sessionManager.updateOptions(preset);
  if (!next) {
    store.update({ preset: normalizeStreamPreset(preset) });
  }
  return buildRuntimeState();
});

// --- Session IPC ---
ipcMain.handle("app:getLocalDisplayResolution", async () => sessionManager.getLocalDisplayResolution());
ipcMain.handle("app:getLocalDisplayRefreshHz", async () => sessionManager.getLocalDisplayRefreshHz());
ipcMain.handle("device:prewarm", async (_evt, device: DeviceInfo) => {
  if (!device?.id || !device.online || !device.apollo_ready || !device.mesh_ip) return;
  if (isQuitting || sessionManager.getState() !== null || !easyTier.getStatus().running) return;
  if (hoverPrewarmInFlight.has(device.id)) return;
  if (!prewarmCache.shouldPrewarm(device.id, HOVER_PREWARM_COOLDOWN_MS)) return;
  hoverPrewarmInFlight.add(device.id);
  void prewarmSingleDevice(device)
    .catch(() => {})
    .finally(() => {
      hoverPrewarmInFlight.delete(device.id);
    });
});
ipcMain.handle("session:getState", async () => sessionManager.getState());
ipcMain.handle("session:updateOptions", async (_evt, patch: Partial<StreamPreset>) =>
  sessionManager.updateOptions(patch),
);
ipcMain.handle(
  "session:setResolutionMode",
  async (_evt, args: { mode: ResolutionMode; fixedResolution?: string }) =>
    sessionManager.setResolutionMode(args.mode, args.fixedResolution),
);
ipcMain.handle("session:fitWindow", async () => sessionManager.fitToWindow());
ipcMain.handle("session:toggleFullscreen", async () => sessionManager.toggleFullscreen());
ipcMain.handle("session:toggleMouseMode", async (_evt, absolute?: boolean) =>
  sessionManager.toggleMouseMode(typeof absolute === "boolean" ? absolute : undefined),
);
ipcMain.handle("session:toggleLocalCursor", async (_evt, enabled?: boolean) =>
  sessionManager.toggleLocalCursor(typeof enabled === "boolean" ? enabled : undefined),
);
ipcMain.handle("session:sendHotkey", async (_evt, action: SessionHotkeyAction) => {
  sessionManager.sendHotkey(action);
});
ipcMain.handle("session:focusRemote", async () => {
  sessionManager.focusRemoteWindow();
});
ipcMain.handle("session:upgradeRoute", async () => sessionManager.upgradeRouteNow());
ipcMain.handle("session:switchOfficeMode", async () => {
  if (!bootstrapCache) throw new Error("请先登录账号");
  await sessionManager.switchToOfficeMode(bootstrapCache);
});
ipcMain.handle("session:disconnect", async () => {
  await sessionManager.disconnect();
});
ipcMain.handle("session:setBarExpanded", async (_evt, expanded: boolean) => {
  sessionManager.setBarExpanded(Boolean(expanded));
});
ipcMain.handle("session:setFloatingMode", async (_evt, mode: FloatingBarMode) =>
  sessionManager.setFloatingMode(mode),
);
ipcMain.handle("session:startDrag", async () => {
  sessionManager.startFloatingDrag();
});
ipcMain.handle("session:dragMove", async () => {
  sessionManager.moveFloatingDrag();
});
ipcMain.handle("session:endDrag", async () => {
  sessionManager.endFloatingDrag();
});
ipcMain.handle("session:moveBubble", async (_evt, pos: { x?: number; y?: number } = {}) => {
  sessionManager.moveBubbleTo(Number(pos.x) || 0, Number(pos.y) || 0);
});
ipcMain.handle("session:finishBubbleDrag", async () => {
  sessionManager.finishBubbleDrag();
});
ipcMain.handle("session:setBarOffset", async (_evt, deltaX: number) => {
  sessionManager.nudgeBarOffset(Number(deltaX) || 0);
});

// --- Stage 2 host agent IPC ---
ipcMain.handle("session:refreshDisplays", async () => sessionManager.refreshDisplays());
ipcMain.handle("session:selectDisplay", async (_evt, displayId: string) =>
  sessionManager.selectDisplay(String(displayId || "")),
);
ipcMain.handle("session:setHostMute", async (_evt, muted: boolean) =>
  sessionManager.setHostMute(Boolean(muted)),
);
ipcMain.handle("session:setPrivacy", async (_evt, active: boolean) =>
  sessionManager.setPrivacy(Boolean(active)),
);
ipcMain.handle("session:runSystemAction", async (_evt, action: SystemActionType) =>
  sessionManager.runSystemAction(action),
);
ipcMain.handle("session:setAutoLock", async (_evt, enabled: boolean) =>
  sessionManager.setAutoLockOnDisconnect(Boolean(enabled)),
);

// --- Stage 3 session file / clipboard IPC ---
ipcMain.handle("session:listRemoteFiles", async (_evt, dirPath?: string) =>
  sessionManager.listRemoteFiles(typeof dirPath === "string" && dirPath.trim() ? dirPath : undefined),
);

ipcMain.handle(
  "session:uploadFiles",
  async (_evt, args: { localPaths?: string[]; targetDir?: string } = {}) =>
    sessionManager.uploadFiles(
      Array.isArray(args.localPaths) ? args.localPaths : [],
      typeof args.targetDir === "string" && args.targetDir.trim() ? args.targetDir : undefined,
    ),
);

ipcMain.handle("session:pickAndUploadFiles", async (_evt, targetDir?: string) => {
  const picked = await dialog.showOpenDialog({
    title: "选择要上传到被控端的文件",
    properties: ["openFile", "multiSelections"],
  });
  if (picked.canceled || picked.filePaths.length === 0) return [] as TransferTaskItem[];
  return sessionManager.uploadFiles(
    picked.filePaths,
    typeof targetDir === "string" && targetDir.trim() ? targetDir : undefined,
  );
});

ipcMain.handle(
  "session:downloadRemoteFile",
  async (_evt, args: { remotePath?: string; suggestedName?: string } = {}) => {
    const remotePath = typeof args.remotePath === "string" ? args.remotePath.trim() : "";
    if (!remotePath) throw new Error("缺少远端文件路径");
    const suggestedName =
      typeof args.suggestedName === "string" && args.suggestedName.trim()
        ? args.suggestedName.trim()
        : path.win32.basename(remotePath);
    const saved = await dialog.showSaveDialog({
      title: "另存远端文件",
      defaultPath: path.join(app.getPath("downloads"), suggestedName),
    });
    if (saved.canceled || !saved.filePath) return null as TransferTaskItem | null;
    return sessionManager.downloadRemoteFile(remotePath, saved.filePath);
  },
);

ipcMain.handle("session:setClipboardSync", async (_evt, enabled: boolean) =>
  sessionManager.setClipboardSync(Boolean(enabled)),
);

ipcMain.handle("session:syncClipboardNow", async () => sessionManager.syncClipboardNow());

// --- Stage 3 device-level transfer IPC (works without a video session) ---

/**
 * Authenticates a Host Companion Agent session for a device without launching
 * Apollo/Moonlight, so the DevicesView file transfer modal can browse and
 * exchange files on its own.
 */
ipcMain.handle(
  "device:prepareAgent",
  async (
    _evt,
    device: DeviceInfo,
    opts?: { password?: string; rememberPassword?: boolean },
  ): Promise<DeviceAgentSessionResult> => {
    if (!device || !device.mesh_ip) {
      return { ok: false, message: "设备信息不完整", agentPort: DEFAULT_AGENT_PORT, agentToken: "" };
    }
    const session = await ensureRemoteAgentSession(device, opts);
    if (!session.ok) {
      return {
        ok: false,
        needsPassword: session.needsPassword,
        retryAfterSec: session.retryAfterSec,
        message: session.message,
        agentPort: device.agent_port || DEFAULT_AGENT_PORT,
        agentToken: "",
      };
    }
    if (!session.agentConnected || !session.token) {
      return {
        ok: false,
        message: "目标电脑未开启文件传输服务，请确认对方 SilkWarp 已开启受控并升级到最新版本。",
        agentPort: session.port,
        agentToken: "",
      };
    }
    return {
      ok: true,
      message: "已连接文件通道",
      agentPort: session.port,
      agentToken: session.token,
    };
  },
);

interface TransferTargetArgs {
  meshIp?: string;
  port?: number;
  token?: string;
  dirPath?: string;
  localPaths?: string[];
  targetDir?: string;
  remotePath?: string;
  suggestedName?: string;
}

function resolveTransferTarget(args: TransferTargetArgs): { host: string; port: number; token: string } {
  const host = typeof args.meshIp === "string" ? args.meshIp.trim() : "";
  const token = typeof args.token === "string" ? args.token.trim() : "";
  const port = Number(args.port) || DEFAULT_AGENT_PORT;
  if (!host) throw new Error("缺少目标主机 Mesh IP");
  if (!token) throw new Error("文件通道未授权，请重新验证访问密码");
  return { host, port, token };
}

ipcMain.handle("transfer:listFiles", async (_evt, args: TransferTargetArgs = {}): Promise<RemoteFileListing> => {
  const target = resolveTransferTarget(args);
  try {
    return await agentClient.listRemoteFiles(
      target.host,
      target.port,
      target.token,
      typeof args.dirPath === "string" && args.dirPath.trim() ? args.dirPath : undefined,
    );
  } catch (err) {
    if (err instanceof AgentClientError && err.statusCode === 401) {
      prewarmCache.invalidateAgentByEndpoint(target.host, target.port);
    }
    throw err;
  }
});

ipcMain.handle(
  "transfer:uploadFiles",
  async (_evt, args: TransferTargetArgs = {}): Promise<TransferTaskItem[]> => {
    const target = resolveTransferTarget(args);
    const paths = (Array.isArray(args.localPaths) ? args.localPaths : [])
      .map((entry) => (typeof entry === "string" ? entry.trim() : ""))
      .filter(Boolean);
    if (paths.length === 0) return [];
    const targetDir =
      typeof args.targetDir === "string" && args.targetDir.trim() ? args.targetDir : undefined;

    const results: TransferTaskItem[] = [];
    for (const localPath of paths) {
      const filename = path.basename(localPath) || localPath;
      const task: TransferTaskItem = {
        id: crypto.randomUUID(),
        direction: "upload",
        filename,
        transferred: 0,
        total: 0,
        status: "running",
        localPath,
      };
      try {
        task.total = fs.statSync(localPath).size;
        const result = await agentClient.uploadFileStream(
          target.host,
          target.port,
          target.token,
          localPath,
          { targetDir },
        );
        task.status = "done";
        task.transferred = result.size;
        task.total = result.size;
        task.filename = result.filename;
        task.remotePath = result.path;
      } catch (err) {
        if (err instanceof AgentClientError && err.statusCode === 401) {
          prewarmCache.invalidateAgentByEndpoint(target.host, target.port);
        }
        task.status = "error";
        task.message = err instanceof Error ? err.message : String(err);
      }
      results.push(task);
    }
    return results;
  },
);

ipcMain.handle(
  "transfer:pickAndUploadFiles",
  async (_evt, args: TransferTargetArgs = {}): Promise<TransferTaskItem[]> => {
    const target = resolveTransferTarget(args);
    const picked = await dialog.showOpenDialog({
      title: "选择要上传到被控端的文件",
      properties: ["openFile", "multiSelections"],
    });
    if (picked.canceled || picked.filePaths.length === 0) return [];
    const targetDir =
      typeof args.targetDir === "string" && args.targetDir.trim() ? args.targetDir : undefined;

    const results: TransferTaskItem[] = [];
    for (const localPath of picked.filePaths) {
      const filename = path.basename(localPath) || localPath;
      const task: TransferTaskItem = {
        id: crypto.randomUUID(),
        direction: "upload",
        filename,
        transferred: 0,
        total: 0,
        status: "running",
        localPath,
      };
      try {
        task.total = fs.statSync(localPath).size;
        const result = await agentClient.uploadFileStream(
          target.host,
          target.port,
          target.token,
          localPath,
          { targetDir },
        );
        task.status = "done";
        task.transferred = result.size;
        task.total = result.size;
        task.filename = result.filename;
        task.remotePath = result.path;
      } catch (err) {
        if (err instanceof AgentClientError && err.statusCode === 401) {
          prewarmCache.invalidateAgentByEndpoint(target.host, target.port);
        }
        task.status = "error";
        task.message = err instanceof Error ? err.message : String(err);
      }
      results.push(task);
    }
    return results;
  },
);

ipcMain.handle(
  "transfer:downloadFile",
  async (_evt, args: TransferTargetArgs = {}): Promise<TransferTaskItem | null> => {
    const target = resolveTransferTarget(args);
    const remotePath = typeof args.remotePath === "string" ? args.remotePath.trim() : "";
    if (!remotePath) throw new Error("缺少远端文件路径");
    const suggestedName =
      typeof args.suggestedName === "string" && args.suggestedName.trim()
        ? args.suggestedName.trim()
        : path.win32.basename(remotePath);
    const saved = await dialog.showSaveDialog({
      title: "另存远端文件",
      defaultPath: path.join(app.getPath("downloads"), suggestedName),
    });
    if (saved.canceled || !saved.filePath) return null;

    const task: TransferTaskItem = {
      id: crypto.randomUUID(),
      direction: "download",
      filename: path.basename(saved.filePath),
      transferred: 0,
      total: 0,
      status: "running",
      remotePath,
      localPath: saved.filePath,
    };
    try {
      const result = await agentClient.downloadFileStream(
        target.host,
        target.port,
        target.token,
        remotePath,
        saved.filePath,
      );
      task.status = "done";
      task.transferred = result.size;
      task.total = result.size;
      task.localPath = result.path;
    } catch (err) {
      if (err instanceof AgentClientError && err.statusCode === 401) {
        prewarmCache.invalidateAgentByEndpoint(target.host, target.port);
      }
      task.status = "error";
      task.message = err instanceof Error ? err.message : String(err);
    }
    return task;
  },
);

ipcMain.handle(
  "host:setAccessPassword",
  async (
    _evt,
    payload: {
      requireAccessPassword?: boolean;
      permanentPassword?: string;
      clearPermanentPassword?: boolean;
      allowSameAccountBypass?: boolean;
      autoLockOnDisconnect?: boolean;
    } = {},
  ) => {
    const patch: Record<string, unknown> = {};
    const newPassword = typeof payload.permanentPassword === "string" ? payload.permanentPassword.trim() : "";
    if (newPassword && newPassword.length < 4) {
      throw new Error("固定访问密码至少需要 4 个字符");
    }
    if (newPassword) {
      patch.accessPasswordHash = hashAccessPassword(newPassword);
      authManager.revokeAllTokens();
    }
    if (payload.clearPermanentPassword) {
      patch.accessPasswordHash = "";
      authManager.revokeAllTokens();
    }
    if (typeof payload.requireAccessPassword === "boolean") {
      patch.requireAccessPassword = payload.requireAccessPassword;
      if (!payload.requireAccessPassword) {
        tempAccessPassword = "";
        tempAccessPasswordExpiresAt = 0;
        authManager.revokeAllTokens();
      }
    }
    if (typeof payload.allowSameAccountBypass === "boolean") {
      patch.allowSameAccountBypass = payload.allowSameAccountBypass;
    }
    if (typeof payload.autoLockOnDisconnect === "boolean") {
      patch.autoLockOnDisconnect = payload.autoLockOnDisconnect;
    }
    if (Object.keys(patch).length > 0) {
      store.update(patch);
    }
    if (store.get().requireAccessPassword) {
      ensureValidTempPassword();
    }
    await syncHostAgentServer();
    await syncAll();
    return buildRuntimeState();
  },
);

ipcMain.handle("host:rotateTempPassword", async () => {
  tempAccessPassword = generateTempAccessPassword();
  tempAccessPasswordExpiresAt = Date.now() + TEMP_PASSWORD_TTL_MS;
  emitState();
  return buildRuntimeState();
});

ipcMain.handle("host:updateSettings", async (_evt, patch: Record<string, unknown>) => {
  store.update(patch);
  if ("apolloUser" in patch || "apolloPass" in patch || patch.isHost === true) {
    apolloAuthReady = false;
    apolloTuningSynced = false;
    autoHealExhausted = false;
  }
  if (typeof patch.autoStart === "boolean") {
    await configureAutoStartTask(patch.autoStart, hostInfoCache.isElevated, bootstrapCache);
  }
  if (patch.isHost === true && hostInfoCache.isElevated && !hostInfoCache.firewallConfigured) {
    try {
      await configureWindowsFirewall(getDefaultMeshCidr(), true);
    } catch {
      // firewall errors remain visible in host hardware status
    }
  }
  if (store.get().isHost && hostInfoCache.isElevated && ("apolloUser" in patch || "apolloPass" in patch || patch.isHost === true)) {
    void autoProvisionHostIfNeeded(true);
  }
  await syncHostAgentServer();
  await syncAll({ force: true, forceFirewallCheck: true });
  return buildRuntimeState();
});

ipcMain.handle("easytier:start", async () => {
  if (bootstrapCache) {
    hostInfoCache = await collectHostInfo({ forceFirewallCheck: true, forceBootTunnelCheck: true });
    await easyTier.ensureStarted(bootstrapCache, hostInfoCache.isElevated);
  }
  return buildRuntimeState();
});

ipcMain.handle("easytier:reconnectUdp", async () => {
  store.update({ antiUdpQos: false });
  if (bootstrapCache) {
    hostInfoCache = await collectHostInfo({ forceFirewallCheck: true, forceBootTunnelCheck: true });
    if (easyTier.getStatus().externalService && hostInfoCache.isElevated) {
      easyTier.syncMachineConfig(bootstrapCache);
      await restartBootTunnelTask(true);
    }
    await easyTier.reconnectUdp(bootstrapCache, hostInfoCache.isElevated);
    await syncAll({ force: true });
  } else {
    easyTier.setAntiUdpQosPreference(false);
    emitState();
  }
  return buildRuntimeState();
});

ipcMain.handle("easytier:setAntiUdpQos", async (_evt, enabled: boolean) => {
  const next = Boolean(enabled);
  store.update({ antiUdpQos: next });
  easyTier.setAntiUdpQosPreference(next);
  if (bootstrapCache) {
    hostInfoCache = await collectHostInfo({ forceFirewallCheck: false, forceBootTunnelCheck: false });
    if (easyTier.getStatus().externalService && hostInfoCache.isElevated) {
      easyTier.syncMachineConfig(bootstrapCache);
      await restartBootTunnelTask(true);
    }
    await easyTier.applyAntiUdpQos(next, bootstrapCache, hostInfoCache.isElevated);
    await syncAll({ force: true });
  } else {
    emitState();
  }
  return buildRuntimeState();
});

ipcMain.handle("network:diagnose", async () => {
  const status = easyTier.getStatus();
  const peers = status.running
    ? await easyTier.refreshPeers().catch(() => status.peers)
    : status.peers;
  const nodeInfo = status.running
    ? await easyTier.probeNodeDiagnostics().catch(() => null)
    : null;
  const localIpv6 = inspectLocalIpv6Interfaces();
  const latestStatus = easyTier.getStatus();
  return buildNetworkDiagnostics({
    easytierRunning: latestStatus.running,
    needsElevation: latestStatus.needsElevation,
    peers,
    localIpv6,
    nodeInfo,
  });
});

ipcMain.handle("updater:check", async () => checkForUpdates(app.getVersion(), store.get().apiUrl));

ipcMain.handle("updater:download", async (_evt, release: UpdateReleaseInfo) =>
  downloadUpdate(release, (progress) => {
    if (mainWindow && !mainWindow.isDestroyed()) {
      mainWindow.webContents.send("updater:progress", progress);
    }
  }),
);

ipcMain.handle("updater:install", async (_evt, filePath: string) => {
  const res = await launchDownloadedInstaller(filePath);
  if (res.ok) {
    isQuitting = true;
    if (heartbeatTimer) clearInterval(heartbeatTimer);
    pairPollStopped = true;
    stopPairPoll();
    syncSessionTelemetryLoop(false);
    easyTier.stop();
    const quitTimer = setTimeout(() => app.quit(), 350);
    quitTimer.unref?.();
  }
  return res;
});

ipcMain.handle("app:relaunchAdmin", async () => {
  if (process.platform !== "win32") return;
  const sq = (v: string) => `'${v.replace(/'/g, "''")}'`;
  const argsList = app.isPackaged
    ? `@('--relaunch-elevated')`
    : `@(${sq(app.getAppPath())}, '--relaunch-elevated')`;
  const psCmd = `$p = Start-Process -FilePath ${sq(process.execPath)} -ArgumentList ${argsList} -Verb RunAs -PassThru; if (-not $p) { exit 1 }; $p.Id`;

  app.releaseSingleInstanceLock();
  try {
    await execFileAsync(
      "powershell",
      ["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", psCmd],
      { timeout: 60_000, windowsHide: true },
    );
  } catch {
    app.requestSingleInstanceLock();
    isQuitting = false;
    throw new Error("未获得管理员授权（已取消 UAC）。您也可以右键桌面 SilkWarp 图标选择【以管理员身份运行】。");
  }

  isQuitting = true;
  if (heartbeatTimer) clearInterval(heartbeatTimer);
  if (postDisconnectPrewarmTimer) {
    clearTimeout(postDisconnectPrewarmTimer);
    postDisconnectPrewarmTimer = null;
  }
  if (resumeRecoverTimer) {
    clearTimeout(resumeRecoverTimer);
    resumeRecoverTimer = null;
  }
  pairPollStopped = true;
  stopPairPoll();
  syncSessionTelemetryLoop(false);
  void sessionManager.disconnect();
  easyTier.stop();
  tray?.destroy();
  setTimeout(() => app.exit(0), 150);
});

ipcMain.handle("host:retryProvision", async () => {
  await autoProvisionHostIfNeeded(true);
  await syncAll({ force: true, forceFirewallCheck: true });
  return buildRuntimeState();
});

ipcMain.handle("host:configureFirewall", async () => {
  const cidr = getDefaultMeshCidr();
  await configureWindowsFirewall(cidr, hostInfoCache.isElevated);
  invalidateFirewallCache();
  hostInfoCache = await collectHostInfo({ forceFirewallCheck: true });
  return buildRuntimeState();
});

ipcMain.handle("host:configureRustDesk", async () => {
  if (!bootstrapCache) throw new Error("请先登录账号");
  return configureRustDeskClient(bootstrapCache);
});

ipcMain.handle("host:installApollo", async () => downloadAndRunApolloInstaller());
ipcMain.handle("host:installRustDesk", async () => downloadAndRunRustDeskInstaller());
ipcMain.handle("app:openExternal", async (_evt, url: string) => {
  await shell.openExternal(url);
});

function assertInputAllowed(
  device: DeviceInfo,
  permInfo: { paired: boolean; permission: number | null; hasInput: boolean } | null,
): void {
  if (permInfo && permInfo.paired && !permInfo.hasInput && permInfo.permission !== null) {
    throw new Error(
      `目标电脑「${device.name}」暂未授予本机键鼠控制权限，请在对方 SilkWarp【本机受控】页面刷新状态或重新配对后重试。`,
    );
  }
}

async function assertRemoteInputPermission(device: DeviceInfo): Promise<void> {
  const permInfo = await probeRemoteApolloPermission(device.mesh_ip, device.apollo_port || 47984);
  assertInputAllowed(device, permInfo);
}

/**
 * Right after a fast 1-RTT pairing finishes, the host grants `APOLLO_PERM_ALL`
 * asynchronously (~350-1200ms). Wait briefly for `hasInput` to flip true instead
 * of failing immediately on Apollo's initial `view|list` default permission.
 */
async function waitForRemoteInputPermission(device: DeviceInfo, maxWaitMs = 3200): Promise<void> {
  const port = device.apollo_port || 47984;
  const deadline = Date.now() + maxWaitMs;
  let lastPerm: { paired: boolean; permission: number | null; hasInput: boolean; currentGameId: number } | null = null;
  while (Date.now() < deadline) {
    lastPerm = await probeRemoteApolloPermission(device.mesh_ip, port, 900).catch(() => null);
    if (!lastPerm || !lastPerm.paired || lastPerm.hasInput || lastPerm.permission === null) {
      return;
    }
    await new Promise((r) => setTimeout(r, 300));
  }
  assertInputAllowed(device, lastPerm);
}

type AgentSessionResult =
  | { ok: true; agentConnected: boolean; port: number; token: string; lanIps?: string[]; ipv6Ips?: string[] }
  | { ok: false; needsPassword?: boolean; retryAfterSec?: number; message: string };

/**
 * Establishes a remote SilkWarp security & file-channel bearer session in one RTT.
 *
 * A host without the enhanced agent (or an unreachable optional agent when no password
 * is configured) degrades gracefully to a stream-only session; a host that advertises a
 * password returns a structured `needsPassword` result for the prompt dialog.
 */
async function ensureRemoteAgentSession(
  device: DeviceInfo,
  opts?: { password?: string; rememberPassword?: boolean },
): Promise<AgentSessionResult> {
  const port = device.agent_port || DEFAULT_AGENT_PORT;
  const s = store.get();
  const userId = s.user?.id || "";
  const explicitPassword = typeof opts?.password === "string" ? opts.password : "";
  const savedPassword = store.getSavedDevicePassword(device.id);
  const password = explicitPassword || savedPassword;

  if (!explicitPassword) {
    const cachedToken = prewarmCache.getValidAgentToken(device.id, device.mesh_ip, port, userId);
    if (cachedToken) {
      const cachedLanIps = prewarmCache.getCachedLanIps(device.id, device.mesh_ip, port);
      const cachedIpv6Ips = prewarmCache.getCachedIpv6Ips(device.id, device.mesh_ip, port);
      return {
        ok: true,
        agentConnected: true,
        port,
        token: cachedToken,
        ...(cachedLanIps.length > 0 ? { lanIps: cachedLanIps } : {}),
        ...(cachedIpv6Ips.length > 0 ? { ipv6Ips: cachedIpv6Ips } : {}),
      };
    }
  }

  try {
    const auth = await agentClient.authenticate(
      device.mesh_ip,
      port,
      {
        password: password || undefined,
        clientUserId: userId || undefined,
        deviceId: s.deviceId,
      },
      1200,
    );
    if (!auth?.token) {
      prewarmCache.invalidateAgent(device.id);
      return {
        ok: false,
        needsPassword: true,
        message: "目标电脑未返回有效安全令牌，请重新输入访问密码",
      };
    }
    if (explicitPassword && opts?.rememberPassword) {
      store.setSavedDevicePassword(device.id, explicitPassword);
    }
    prewarmCache.setAgentToken(
      device.id,
      device.mesh_ip,
      port,
      userId,
      auth.token,
      auth.expiresAt,
      auth.lanIps,
      auth.ipv6Ips,
    );
    return {
      ok: true,
      agentConnected: true,
      port,
      token: auth.token,
      ...(Array.isArray(auth.lanIps) && auth.lanIps.length > 0 ? { lanIps: auth.lanIps } : {}),
      ...(Array.isArray(auth.ipv6Ips) && auth.ipv6Ips.length > 0 ? { ipv6Ips: auth.ipv6Ips } : {}),
    };
  } catch (err) {
    if (err instanceof AgentClientError) {
      if (err.statusCode === 0) {
        if (!device.has_access_password) {
          return { ok: true, agentConnected: false, port, token: "" };
        }
        return {
          ok: false,
          message: "无法连接目标电脑的安全验证服务，请确认对方 SilkWarp 在线",
        };
      }
      if (err.statusCode === 401) {
        prewarmCache.invalidateAgent(device.id);
        // Drop the cached password only when the failing credential came from
        // the cache (or the user retyped that same stale value).
        if (!explicitPassword || (savedPassword && savedPassword === explicitPassword)) {
          store.clearSavedDevicePassword(device.id);
        }
        return { ok: false, needsPassword: true, message: err.message };
      }
      if (err.statusCode === 429) {
        return {
          ok: false,
          needsPassword: true,
          retryAfterSec: err.retryAfterSec,
          message: err.message,
        };
      }
    }
    const message = err instanceof Error ? err.message : String(err);
    return { ok: false, message: `安全验证失败：${message}` };
  }
}

function deniedResult(result: Extract<AgentSessionResult, { ok: false }>): ConnectDeviceResult {
  return {
    ok: false,
    stage: result.needsPassword ? "needs_password" : "agent_error",
    message: result.message,
    needsPassword: Boolean(result.needsPassword),
    retryAfterSec: result.retryAfterSec,
  };
}

function clearConnectProgressSoon(): void {
  const timer = setTimeout(() => emitConnectProgress(null), 4500);
  timer.unref?.();
}

async function prepareConnectPreflight(
  device: DeviceInfo,
  opts?: { password?: string; rememberPassword?: boolean },
): Promise<{
  permInfo: { paired: boolean; permission: number | null; hasInput: boolean; currentGameId: number } | null;
  appEntries: ApolloAppEntry[];
  settledAgent: AgentSessionResult | null;
  agentPromise: Promise<AgentSessionResult>;
}> {
  const primaryPort = device.apollo_port || 47984;
  let settledAgent: AgentSessionResult | null = null;
  const agentPromise = ensureRemoteAgentSession(device, opts).then((res) => {
    settledAgent = res;
    return res;
  });

  const cachedApps = prewarmCache.getFreshAppEntries(device.id, device.mesh_ip, primaryPort);
  const cachedPerm = prewarmCache.getFreshPermission(device.id, device.mesh_ip, primaryPort);
  const canReusePerm = Boolean(
    cachedPerm && cachedPerm.paired && cachedPerm.hasInput && cachedPerm.currentGameId === 0,
  );

  const [permInfo, appEntries] = await Promise.all([
    canReusePerm
      ? Promise.resolve(cachedPerm)
      : probeRemoteApolloPermission(device.mesh_ip, primaryPort, 1800),
    cachedApps
      ? Promise.resolve(cachedApps)
      : fetchAvailableApolloAppEntries(device.mesh_ip, primaryPort, 1800),
  ]);

  if (permInfo && !canReusePerm) {
    prewarmCache.setPermission(device.id, device.mesh_ip, primaryPort, permInfo);
  }
  if (appEntries.length > 0 && !cachedApps) {
    prewarmCache.setAppEntries(device.id, device.mesh_ip, primaryPort, appEntries);
  }

  if (!settledAgent) {
    if (device.has_access_password) {
      settledAgent = await agentPromise;
    } else {
      // Give fast passwordless agents a 60ms micro-window without blocking stream start.
      await Promise.race([
        agentPromise,
        new Promise<void>((resolve) => {
          const timer = setTimeout(resolve, 60);
          timer.unref?.();
        }),
      ]);
    }
  }

  return { permInfo, appEntries, settledAgent, agentPromise };
}

function wireDeferredAgentAttachment(
  session: ActiveSessionState,
  settledAgent: AgentSessionResult | null,
  agentPromise: Promise<AgentSessionResult>,
): void {
  if (settledAgent) return;
  void agentPromise.then((late) => {
    if (late.ok && late.agentConnected && late.token) {
      sessionManager.attachAgentContext(session.sessionId, {
        agentConnected: true,
        agentPort: late.port,
        agentToken: late.token,
        lanIps: late.lanIps,
        ipv6Ips: late.ipv6Ips,
      });
    }
  });
}

ipcMain.handle(
  "device:thumbnail",
  async (
    _evt,
    device: DeviceInfo,
  ): Promise<{ ok: boolean; dataUrl?: string; width?: number; height?: number; capturedAt?: number; error?: string }> => {
    if (!device || !device.mesh_ip || !device.online) {
      return { ok: false, error: "offline" };
    }
    if (sessionManager.getState() !== null) {
      return { ok: false, error: "streaming_active" };
    }
    const port = device.agent_port || DEFAULT_AGENT_PORT;
    const s = store.get();
    const userId = s.user?.id || "";
    let token = prewarmCache.getValidAgentToken(device.id, device.mesh_ip, port, userId);
    if (!token) {
      const savedPassword = store.getSavedDevicePassword(device.id);
      const canSilentAuth =
        !device.has_access_password ||
        Boolean(savedPassword) ||
        Boolean(userId && device.owner_user_id === userId);
      if (!canSilentAuth) {
        return { ok: false, error: "password_required" };
      }
      const session = await ensureRemoteAgentSession(device);
      if (!session.ok || !session.agentConnected || !session.token) {
        return {
          ok: false,
          error: session.ok
            ? "agent_unavailable"
            : session.needsPassword
              ? "password_required"
              : "auth_failed",
        };
      }
      token = session.token;
    }
    try {
      const res = await agentClient.getThumbnail(device.mesh_ip, port, token, 3000);
      if (!res.ok || !res.jpegBase64) {
        return { ok: false, error: res.error || "capture_failed" };
      }
      return {
        ok: true,
        dataUrl: `data:image/jpeg;base64,${res.jpegBase64}`,
        width: res.width,
        height: res.height,
        capturedAt: res.capturedAt,
      };
    } catch (err) {
      if (err instanceof AgentClientError) {
        if (err.statusCode === 401) {
          prewarmCache.invalidateAgent(device.id);
        }
        if (err.statusCode === 403 && err.code === "privacy_active") {
          return { ok: false, error: "privacy_active" };
        }
        if (err.statusCode === 404) {
          return { ok: false, error: "thumbnail_unsupported" };
        }
      }
      return { ok: false, error: "capture_failed" };
    }
  },
);

async function connectDeviceFlow(
  device: DeviceInfo,
  opts?: { password?: string; rememberPassword?: boolean },
): Promise<ConnectDeviceResult> {
  if (!easyTier.getStatus().running) {
    throw new Error("本机高速传输通道尚未就绪，请先点击顶部【一键授权启用】。");
  }

  const liveLink = resolveLivePeerLink(device);
  emitConnectProgress({
    deviceId: device.id,
    deviceName: device.name,
    stage: "connecting",
    step: 1,
    totalSteps: 3,
    title: `正在连接 ${device.name}`,
    detail: "正在并行建立高速加密通道与安全验证…",
    routeType: liveLink.routeType,
    latencyMs: liveLink.latencyMs,
  });

  try {
      const primaryPort = device.apollo_port || 47984;
      const { permInfo, appEntries, settledAgent, agentPromise } = await prepareConnectPreflight(device, opts);

      if (settledAgent && !settledAgent.ok) {
        emitConnectProgress(null);
        return deniedResult(settledAgent);
      }

      const agentContext: {
        agentConnected: boolean;
        agentPort: number;
        agentToken: string;
        lanIps?: string[];
        ipv6Ips?: string[];
      } =
        settledAgent && settledAgent.ok
          ? {
              agentConnected: settledAgent.agentConnected,
              agentPort: settledAgent.port,
              agentToken: settledAgent.token,
              lanIps: settledAgent.lanIps,
              ipv6Ips: settledAgent.ipv6Ips,
            }
          : {
              agentConnected: false,
              agentPort: device.agent_port || DEFAULT_AGENT_PORT,
              agentToken: "",
            };

      // Fast-path: already paired with local client certificate — start stream right away.
      if (permInfo?.paired) {
        assertInputAllowed(device, permInfo);
        const s = store.get();
        if (s.pairedHosts[device.id] !== device.mesh_ip) {
          store.update({ pairedHosts: { ...s.pairedHosts, [device.id]: device.mesh_ip } });
        }
        emitConnectProgress({
          deviceId: device.id,
          deviceName: device.name,
          stage: "launching",
          step: 3,
          totalSteps: 3,
          title: `正在进入「${device.name}」桌面`,
          detail: "画面引擎准备就绪，即将显示远程桌面…",
          routeType: liveLink.routeType,
          latencyMs: liveLink.latencyMs,
        });
        const session = await sessionManager.startSession(
          device,
          liveLink.routeType,
          liveLink.latencyMs,
          agentContext,
          {
            prefetchedAppEntries: appEntries,
            currentGameId: permInfo.currentGameId,
            onFirstWindow: () => emitConnectProgress(null),
            linkQuality: liveLink.linkQuality,
            meshCidr: getDefaultMeshCidr(),
            antiUdpQos: store.get().antiUdpQos,
            prefetchedDirectTarget: prewarmCache.getFreshDirectTarget(device.id, device.mesh_ip, primaryPort),
          },
        );
        wireDeferredAgentAttachment(session, settledAgent, agentPromise);
        clearConnectProgressSoon();
        return { ok: true, stage: "streaming", message: `已连接「${device.name}」` };
      }

      // Fallback: check TCP reachability & silent pair when unpaired or certificate missing.
      emitConnectProgress({
        deviceId: device.id,
        deviceName: device.name,
        stage: "verifying",
        step: 2,
        totalSteps: 3,
        title: `正在检测「${device.name}」连通性`,
        detail: "正在核验远程画面服务端口…",
        routeType: liveLink.routeType,
        latencyMs: liveLink.latencyMs,
      });

      const [okPrimary, okHttp] = await Promise.all([
        probeTcpPort(device.mesh_ip, primaryPort, 1500),
        probeTcpPort(device.mesh_ip, 47989, 1500),
      ]);
      if (!okPrimary && !okHttp) {
        if (!device.apollo_ready) {
          throw new Error(
            `目标电脑「${device.name}」的高清画面服务正在后台初始化中（约需 10 秒），请稍候再试，或确认对方已开启【允许本机被远程】。`,
          );
        }
        throw new Error(`无法连接到「${device.name}」，请确认对方保持在线并已开启受控服务。`);
      }

      if (permInfo === null && (await isMoonlightHostPaired(device.mesh_ip))) {
        const s = store.get();
        if (s.pairedHosts[device.id] !== device.mesh_ip) {
          store.update({ pairedHosts: { ...s.pairedHosts, [device.id]: device.mesh_ip } });
        }
        await assertRemoteInputPermission(device);
        emitConnectProgress({
          deviceId: device.id,
          deviceName: device.name,
          stage: "launching",
          step: 3,
          totalSteps: 3,
          title: `正在进入「${device.name}」桌面`,
          detail: "正在打开远程画面窗口…",
          routeType: liveLink.routeType,
          latencyMs: liveLink.latencyMs,
        });
        const session = await sessionManager.startSession(
          device,
          liveLink.routeType,
          liveLink.latencyMs,
          agentContext,
          {
            prefetchedAppEntries: appEntries,
            onFirstWindow: () => emitConnectProgress(null),
            linkQuality: liveLink.linkQuality,
            meshCidr: getDefaultMeshCidr(),
            antiUdpQos: store.get().antiUdpQos,
            prefetchedDirectTarget: prewarmCache.getFreshDirectTarget(device.id, device.mesh_ip, primaryPort),
          },
        );
        wireDeferredAgentAttachment(session, settledAgent, agentPromise);
        clearConnectProgressSoon();
        return { ok: true, stage: "streaming", message: `已连接「${device.name}」` };
      }

      emitConnectProgress({
        deviceId: device.id,
        deviceName: device.name,
        stage: "pairing",
        step: 2,
        totalSteps: 3,
        title: "正在完成首次安全配对",
        detail: "全自动静默交换加密凭据，无需手动输入 PIN 码…",
        routeType: liveLink.routeType,
        latencyMs: liveLink.latencyMs,
      });

      // Ensure the in-flight Mesh Agent authentication (for passwordless hosts)
      // has settled so 1-RTT direct pairing works even when agent auth takes >60ms.
      if (!agentContext.agentConnected) {
        const lateAgent = await Promise.race([
          agentPromise,
          new Promise<null>((resolve) => {
            const t = setTimeout(() => resolve(null), 1200);
            t.unref?.();
          }),
        ]);
        if (lateAgent && !lateAgent.ok) {
          emitConnectProgress(null);
          return deniedResult(lateAgent);
        }
        if (lateAgent && lateAgent.ok && lateAgent.agentConnected && lateAgent.token) {
          agentContext.agentConnected = true;
          agentContext.agentPort = lateAgent.port;
          agentContext.agentToken = lateAgent.token;
          agentContext.lanIps = lateAgent.lanIps;
          agentContext.ipv6Ips = lateAgent.ipv6Ips;
        }
      }

      let lastReason = "安全配对未响应";
      for (let attempt = 0; attempt < 2; attempt++) {
        const s = store.get();
        const pin = String(1000 + Math.floor(Math.random() * 9000));
        const pairProc = spawnSilentMoonlightPair(device.mesh_ip, pin);
        try {
          await new Promise((r) => setTimeout(r, 250));
          let remoteFailure = "";
          let handledDirect = false;
          let autoPairDisabled = false;

          // Fast-path: submit PIN directly over the 1ms Mesh/LAN agent (~0.6s total
          // instead of waiting 15-30s for a tray host to poll the cloud control plane).
          if (agentContext.agentConnected && agentContext.agentToken) {
            try {
              const directRes = await agentClient.submitPairPin(
                device.mesh_ip,
                agentContext.agentPort,
                agentContext.agentToken,
                pin,
                os.hostname(),
                3500,
              );
              if (directRes.ok) {
                handledDirect = true;
              } else if (directRes.message) {
                remoteFailure = directRes.message;
              }
            } catch (err) {
              // Fail fast if the host explicitly disabled auto-pairing; otherwise fall
              // back cleanly to cloud control-plane pairing for older hosts (404).
              if (err instanceof AgentClientError && err.statusCode === 403) {
                remoteFailure = "被控端未开启自动安全配对，请在对方【本机受控】开启后重试";
                autoPairDisabled = true;
              }
            }
          }

          if (autoPairDisabled) {
            pairProc.cancel();
            lastReason = remoteFailure;
            break;
          }

          let pairOutcome: { ok: boolean; output: string };
          if (handledDirect) {
            pairOutcome = await pairProc.promise;
          } else {
            const created = await client.createPairRequest(device.id, pin, s.deviceId, os.hostname());
            const reqId = created.pair_request.id;

            const pollPromise = (async () => {
              for (let i = 0; i < 36; i++) {
                await new Promise((r) => setTimeout(r, 350));
                const poll = await client.getPairRequest(reqId).catch(() => null);
                if (poll && (poll.pair_request.status === "failed" || poll.pair_request.status === "rejected")) {
                  remoteFailure = poll.pair_request.message || "被控端自动确认配对失败";
                  pairProc.cancel();
                  return;
                }
                if (poll && poll.pair_request.status === "approved") {
                  return;
                }
              }
            })();

            [pairOutcome] = await Promise.all([pairProc.promise, pollPromise]);
          }

          if (pairOutcome.ok || (await isMoonlightHostPaired(device.mesh_ip))) {
            ensureOptimizedMoonlightIni();
            const cur = store.get();
            store.update({ pairedHosts: { ...cur.pairedHosts, [device.id]: device.mesh_ip } });
            await waitForRemoteInputPermission(device);
            emitConnectProgress({
              deviceId: device.id,
              deviceName: device.name,
              stage: "launching",
              step: 3,
              totalSteps: 3,
              title: `首次配对成功，正在进入「${device.name}」`,
              detail: "即将开启远程桌面画面…",
              routeType: liveLink.routeType,
              latencyMs: liveLink.latencyMs,
            });
            const session = await sessionManager.startSession(
              device,
              liveLink.routeType,
              liveLink.latencyMs,
              agentContext,
              {
                onFirstWindow: () => emitConnectProgress(null),
                linkQuality: liveLink.linkQuality,
                meshCidr: getDefaultMeshCidr(),
                antiUdpQos: store.get().antiUdpQos,
              },
            );
            if (!agentContext.agentConnected) {
              wireDeferredAgentAttachment(session, settledAgent, agentPromise);
            }
            clearConnectProgressSoon();
            return { ok: true, stage: "connected", message: `已成功连接「${device.name}」桌面` };
          }
          lastReason = remoteFailure || pairOutcome.output || lastReason;
        } finally {
          pairProc.cancel();
        }
      }
      throw new Error(`自动安全配对失败：${lastReason}。请确认对方「本机受控」显示已就绪后重试。`);
    } catch (err) {
      prewarmCache.invalidateDevice(device.id);
      emitConnectProgress(null);
      throw err;
    }
}

ipcMain.handle(
  "device:connect",
  async (_evt, device: DeviceInfo, opts?: { password?: string; rememberPassword?: boolean }) =>
    connectDeviceFlow(device, opts),
);

ipcMain.handle(
  "device:stream",
  async (_evt, device: DeviceInfo, opts?: { password?: string; rememberPassword?: boolean }) => {
    if (!easyTier.getStatus().running) {
      throw new Error("本机高速传输通道尚未就绪，请先点击顶部【一键授权启用】。");
    }

    const liveLink = resolveLivePeerLink(device);
    emitConnectProgress({
      deviceId: device.id,
      deviceName: device.name,
      stage: "connecting",
      step: 1,
      totalSteps: 3,
      title: `正在连接 ${device.name}`,
      detail: "正在校验直连画面通道…",
      routeType: liveLink.routeType,
      latencyMs: liveLink.latencyMs,
    });

    try {
      const primaryPort = device.apollo_port || 47984;
      const { permInfo, appEntries, settledAgent, agentPromise } = await prepareConnectPreflight(device, opts);

      if (settledAgent && !settledAgent.ok) {
        emitConnectProgress(null);
        return deniedResult(settledAgent);
      }

      if (!permInfo?.paired) {
        const [okPrimary, okHttp] = await Promise.all([
          probeTcpPort(device.mesh_ip, primaryPort, 1500),
          probeTcpPort(device.mesh_ip, 47989, 1500),
        ]);
        if (!okPrimary && !okHttp) {
          if (!device.apollo_ready) {
            throw new Error(
              `目标电脑「${device.name}」的高清画面引擎尚未就绪，请对方在【本机受控】等待自动部署完成后重试。`,
            );
          }
          throw new Error(
            `无法连接到目标电脑「${device.name}」，请确认对方防火墙与高速通道在线。`,
          );
        }
      }

      assertInputAllowed(device, permInfo);
      emitConnectProgress({
        deviceId: device.id,
        deviceName: device.name,
        stage: "launching",
        step: 3,
        totalSteps: 3,
        title: `正在打开「${device.name}」桌面`,
        detail: "画面引擎准备就绪…",
        routeType: liveLink.routeType,
        latencyMs: liveLink.latencyMs,
      });

      const agentContext: {
        agentConnected: boolean;
        agentPort: number;
        agentToken: string;
        lanIps?: string[];
        ipv6Ips?: string[];
      } =
        settledAgent && settledAgent.ok
          ? {
              agentConnected: settledAgent.agentConnected,
              agentPort: settledAgent.port,
              agentToken: settledAgent.token,
              lanIps: settledAgent.lanIps,
              ipv6Ips: settledAgent.ipv6Ips,
            }
          : {
              agentConnected: false,
              agentPort: device.agent_port || DEFAULT_AGENT_PORT,
              agentToken: "",
            };

      const session = await sessionManager.startSession(
        device,
        liveLink.routeType,
        liveLink.latencyMs,
        agentContext,
        {
          prefetchedAppEntries: appEntries,
          currentGameId: permInfo?.currentGameId,
          onFirstWindow: () => emitConnectProgress(null),
          linkQuality: liveLink.linkQuality,
          meshCidr: getDefaultMeshCidr(),
          antiUdpQos: store.get().antiUdpQos,
          prefetchedDirectTarget: prewarmCache.getFreshDirectTarget(device.id, device.mesh_ip, primaryPort),
        },
      );
      wireDeferredAgentAttachment(session, settledAgent, agentPromise);
      clearConnectProgressSoon();
      return {
        ok: true,
        stage: "streaming",
        message: `正在连接「${device.name}」…`,
      } satisfies ConnectDeviceResult;
    } catch (err) {
      prewarmCache.invalidateDevice(device.id);
      emitConnectProgress(null);
      throw err;
    }
  },
);

ipcMain.handle("device:moonlightGui", async () => {
  launchMoonlightGui();
});

ipcMain.handle(
  "device:rustdesk",
  async (_evt, device: DeviceInfo, opts?: { password?: string; rememberPassword?: boolean }) => {
    if (!bootstrapCache) throw new Error("请先登录账号");

    const agentSession = await ensureRemoteAgentSession(device, opts);
    if (!agentSession.ok) return deniedResult(agentSession);

    launchRustDeskConnect(device, bootstrapCache);
    return { ok: true, stage: "rustdesk", message: `正在启动轻办公模式连接「${device.name}」...` };
  },
);

ipcMain.handle("device:wake", async (_evt, device: DeviceInfo) => {
  if (!bootstrapCache) throw new Error("请先登录账号");
  return wakeDeviceViaGateway(device, bootstrapCache);
});

ipcMain.handle("device:pairRequest", async (_evt, args: { hostDeviceId: string; pin: string }) => {
  const s = store.get();
  const created = await client.createPairRequest(args.hostDeviceId, args.pin, s.deviceId, os.hostname());
  const reqId = created.pair_request.id;
  for (let i = 0; i < 15; i++) {
    await new Promise((r) => setTimeout(r, 1500));
    const poll = await client.getPairRequest(reqId);
    if (poll.pair_request.status !== "pending") {
      return { status: poll.pair_request.status, message: poll.pair_request.message || "" };
    }
  }
  return { status: "pending", message: "等待被控端响应超时，请确认被控端已开启“被控模式”和“自动配对”。" };
});

ipcMain.handle("device:update", async (_evt, args: { deviceId: string; patch: Partial<DeviceInfo> }) => {
  await client.updateDevice(args.deviceId, args.patch);
  await syncAll();
  return buildRuntimeState();
});

ipcMain.handle("device:delete", async (_evt, deviceId: string) => {
  await client.deleteDevice(deviceId);
  await syncAll();
  return buildRuntimeState();
});

ipcMain.handle("admin:listUsers", async () => (await client.listUsers()).users);
ipcMain.handle("admin:createUser", async (_evt, payload: { username: string; display_name: string; password: string; role: "admin" | "member" }) =>
  (await client.createUser(payload)).user,
);
ipcMain.handle("admin:updateUser", async (_evt, args: { userId: string; patch: { display_name?: string; role?: "admin" | "member"; enabled?: boolean; password?: string } }) =>
  (await client.updateUser(args.userId, args.patch)).user,
);
ipcMain.handle("admin:deleteUser", async (_evt, userId: string) => (await client.deleteUser(userId)).ok);

function toInviteTicket(invite: ServerInvite) {
  // Embed the address this admin signed in with: bootstrap.api_url can still be the example
  // default when the control plane leaves SILKWARP_API_URL unset.
  const apiUrl = store.get().apiUrl;
  const code = encodeInviteCode(apiUrl, invite.token);
  const message = formatInviteMessage({
    code,
    username: invite.username,
    displayName: invite.display_name,
    expiresAt: invite.expires_at,
  });
  return { code, message, apiUrl, username: invite.username, display_name: invite.display_name, expires_at: invite.expires_at };
}

ipcMain.handle(
  "admin:createUserInvite",
  async (_evt, payload: { username: string; display_name: string; role: "admin" | "member" }) => {
    const res = await withInviteErrors(client.createUser({ ...payload, password: "", invite: true }), INVITE_UNSUPPORTED_ADMIN);
    if (!res.invite) throw new Error(INVITE_UNSUPPORTED_ADMIN);
    return { user: res.user, invite: toInviteTicket(res.invite) };
  },
);
ipcMain.handle("admin:createInvite", async (_evt, userId: string) =>
  toInviteTicket((await withInviteErrors(client.createInvite(userId), INVITE_UNSUPPORTED_ADMIN)).invite),
);
