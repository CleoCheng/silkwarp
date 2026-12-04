import type { SilkWarpBridge } from "../electron/preload";
import type {
  ActiveSessionState,
  AppRuntimeState,
  ConnectProgressEvent,
  DeviceAgentSessionResult,
  DeviceInfo,
  DisplayMonitorInfo,
  FloatingBarMode,
  InvitePreview,
  InviteTicket,
  NetworkDiagnosticsReport,
  RemoteFileEntry,
  RemoteFileListing,
  RemoteRootDir,
  ResolutionMode,
  StreamPreset,
  TransferTaskItem,
  UpdateCheckResult,
  UpdateDownloadProgress,
  UserInfo,
} from "../electron/types";

declare global {
  interface Window {
    silkwarp?: SilkWarpBridge;
  }
}

const PREVIEW_DISPLAYS: DisplayMonitorInfo[] = [
  {
    index: 0,
    id: "\\\\.\\DISPLAY1",
    deviceName: "\\\\.\\DISPLAY1",
    friendlyName: "DELL U2720Q",
    width: 3840,
    height: 2160,
    x: 0,
    y: 0,
    isPrimary: true,
    isVirtual: false,
    active: true,
  },
  {
    index: 1,
    id: "\\\\.\\DISPLAY2",
    deviceName: "\\\\.\\DISPLAY2",
    friendlyName: "Apollo Virtual Display",
    width: 2560,
    height: 1440,
    x: 3840,
    y: 0,
    isPrimary: false,
    isVirtual: true,
    active: true,
  },
];

const PREVIEW_DEVICES: DeviceInfo[] = [
  {
    id: "preview-host-1",
    owner_user_id: "u1",
    owner_username: "admin",
    name: "Workstation-4070TiS",
    os: "win32",
    mesh_ip: "10.144.0.10",
    mac_address: "a8:a1:59:11:22:33",
    broadcast_ip: "255.255.255.255",
    cpu: "AMD Ryzen 7 9800X3D",
    gpu: "NVIDIA GeForce RTX 4070 Ti SUPER",
    rustdesk_id: "418902114",
    apollo_ready: true,
    apollo_port: 47984,
    route_type: "p2p",
    latency_ms: 11.4,
    is_host: true,
    visibility: "team",
    online: true,
    last_seen: new Date().toISOString(),
    created_at: new Date().toISOString(),
    has_access_password: true,
    agent_port: 19580,
  },
  {
    id: "preview-host-2",
    owner_user_id: "u1",
    owner_username: "admin",
    name: "Studio-7900XTX",
    os: "win32",
    mesh_ip: "10.144.0.11",
    mac_address: "74:56:3c:44:55:66",
    broadcast_ip: "255.255.255.255",
    cpu: "Intel Core i9-14900K",
    gpu: "AMD Radeon RX 7900 XTX",
    rustdesk_id: "592018331",
    apollo_ready: true,
    apollo_port: 47984,
    route_type: "relay",
    latency_ms: 18.2,
    is_host: true,
    visibility: "team",
    online: false,
    last_seen: new Date(Date.now() - 3600_000).toISOString(),
    created_at: new Date().toISOString(),
    has_access_password: false,
    agent_port: 19580,
  },
  {
    id: "preview-local",
    owner_user_id: "u1",
    owner_username: "admin",
    name: "SILKWARP-PC",
    os: "win32",
    mesh_ip: "10.144.0.12",
    mac_address: "00:11:22:33:44:55",
    broadcast_ip: "255.255.255.255",
    cpu: "Intel Core Ultra 5 225H",
    gpu: "Intel Arc 130T GPU (16GB)",
    rustdesk_id: "391820411",
    apollo_ready: true,
    apollo_port: 47984,
    route_type: "local",
    latency_ms: 0.4,
    is_host: true,
    visibility: "team",
    online: true,
    last_seen: new Date().toISOString(),
    created_at: new Date().toISOString(),
    has_access_password: true,
    agent_port: 19580,
  },
];

let previewAuthed = false;
let previewSessionState: ActiveSessionState | null = null;
const previewProgressListeners = new Set<(event: ConnectProgressEvent | null) => void>();

function emitPreviewProgress(event: ConnectProgressEvent | null): void {
  for (const cb of previewProgressListeners) {
    cb(event);
  }
}

function buildPreviewSession(device: DeviceInfo): ActiveSessionState {
  return {
    sessionId: "preview-session",
    device,
    preset: previewState.settings.preset,
    effectivePreset: previewState.settings.preset,
    routeType: device.route_type || "p2p",
    latencyMs: device.latency_ms,
    tunnelProto: "udp",
    lossPercent: 0,
    liveMetrics: {
      decoderName: "D3D11VA 硬解",
      softwareDecoder: false,
      activeCodec: "HEVC",
      packetSize: 1392,
      vsyncPacing: true,
      networkWarnings: 0,
      localCursorShown: false,
    },
    localCursorActive: false,
    networkStatus: {
      level: "mild",
      label: "网络略有波动",
      detail: "已开启平滑缓冲，操作响应可能稍慢",
    },
    canUpgradeRoute: true,
    linkHint: "已打通 P2P 直连，点击可升档至 120FPS · 35Mbps",
    resolvedApp: "Virtual Display",
    availableApps: ["Desktop", "Virtual Display"],
    clientDisplayResolution: "2560x1440",
    clientDisplayRefreshHz: 144,
    hostDisplayResolution: "3840x2160",
    windowRect: null,
    isFullscreen: previewState.settings.preset.displayMode !== "windowed",
    floatingMode: "bar",
    bubbleEdge: "right",
    bubbleExpanded: false,
    reconnecting: false,
    startedAt: Date.now(),
    agentConnected: true,
    displays: PREVIEW_DISPLAYS,
    selectedDisplayId: PREVIEW_DISPLAYS[1].id,
    hostMuted: previewState.settings.preset.muteHostAudio,
    privacyActive: false,
    privacySupported: true,
    autoLockOnDisconnect: previewState.settings.autoLockOnDisconnect,
    clipboardSyncEnabled: true,
    clipboardLastKind: "empty",
    clipboardLastSyncAt: null,
    clipboardError: "",
    transfers: [],
  };
}

// --- Preview-mode file system + clipboard simulation -----------------------

const PREVIEW_RECV_ROOT = "C:\\Users\\Roger\\Desktop\\SilkWarpRecv";
const PREVIEW_ROOTS: RemoteRootDir[] = [
  { label: "接收文件夹", path: PREVIEW_RECV_ROOT },
  { label: "桌面", path: "C:\\Users\\Roger\\Desktop" },
  { label: "下载", path: "C:\\Users\\Roger\\Downloads" },
  { label: "文档", path: "C:\\Users\\Roger\\Documents" },
];

function previewEntry(name: string, parent: string, isDirectory: boolean, size: number): RemoteFileEntry {
  return {
    name,
    path: `${parent}\\${name}`,
    isDirectory,
    size: isDirectory ? 0 : size,
    modifiedAt: Date.now() - 3600_000,
  };
}

function buildPreviewListing(dirPath?: string): RemoteFileListing {
  const currentPath = dirPath?.trim() || PREVIEW_RECV_ROOT;
  const entries: RemoteFileEntry[] = [];
  if (currentPath === PREVIEW_RECV_ROOT) {
    entries.push(
      previewEntry("归档", currentPath, true, 0),
      previewEntry("季度汇报 (终版).pdf", currentPath, false, 2_412_640),
      previewEntry("installer.iso", currentPath, false, 1_048_576_000),
      previewEntry("设计稿.png", currentPath, false, 884_736),
    );
  } else if (currentPath.endsWith("\\归档")) {
    entries.push(previewEntry("2025-年度总结.xlsx", currentPath, false, 512_000));
  }
  const parent = currentPath.includes("\\") ? currentPath.slice(0, currentPath.lastIndexOf("\\")) : null;
  return {
    currentPath,
    parentPath: parent && parent.length > 2 ? parent : null,
    roots: PREVIEW_ROOTS,
    entries,
  };
}

let previewTransfers: TransferTaskItem[] = [];

function previewUploadTasks(localPaths: string[]): TransferTaskItem[] {
  const created = localPaths.map((localPath) => {
    const filename = localPath.split(/[\\/]/).pop() || localPath;
    return {
      id: `preview-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
      direction: "upload" as const,
      filename,
      transferred: 1024 * 1024,
      total: 1024 * 1024,
      status: "done" as const,
      localPath,
      remotePath: `${PREVIEW_RECV_ROOT}\\${filename}`,
    };
  });
  previewTransfers = [...created, ...previewTransfers].slice(0, 12);
  if (previewSessionState) {
    previewSessionState = { ...previewSessionState, transfers: previewTransfers };
  }
  return created;
}

const previewSavedPasswords = new Map<string, string>();

function previewPasswordGate(
  device: DeviceInfo,
  opts?: { password?: string; rememberPassword?: boolean },
): { ok: false; needsPassword: true; message: string } | null {
  if (!device.has_access_password) return null;
  const supplied = opts?.password?.trim() || previewSavedPasswords.get(device.id) || "";
  const accepted =
    Boolean(supplied) &&
    (supplied === previewState.settings.tempAccessPassword || supplied === "silkwarp");
  if (accepted) {
    if (opts?.password && opts.rememberPassword) {
      previewSavedPasswords.set(device.id, opts.password);
    }
    return null;
  }
  return {
    ok: false,
    needsPassword: true,
    message: supplied ? "访问密码错误" : "此主机需要输入访问密码",
  };
}

let previewState: AppRuntimeState = {
  appVersion: "4.0.0",
  authenticated: false,
  user: null,
  bootstrap: null,
  settings: {
    apiUrl: "https://silkwarp.example.com/silkwarp",
    deviceId: "preview-local",
    isHost: true,
    autoApprovePair: true,
    autoStart: false,
    antiUdpQos: false,
    apolloUser: "",
    apolloPass: "",
    preset: {
      resolution: "2560x1440",
      resolutionMode: "follow_client",
      fps: 120,
      bitrateMbps: 35,
      codec: "hevc",
      displayMode: "windowed",
      streamApp: "Virtual Display",
      muteHostAudio: true,
      lowLatency: true,
      adaptiveRelayCap: true,
      absoluteMouse: true,
      localCursor: false,
      showPerfOverlay: false,
      captureSystemKeys: "fullscreen",
      packetSize: "auto",
      fullscreenHotkey: "ctrl_alt_f",
    },
    requireAccessPassword: true,
    hasAccessPassword: true,
    allowSameAccountBypass: true,
    autoLockOnDisconnect: false,
    agentPort: 19580,
    tempAccessPassword: "482913",
    tempAccessPasswordExpiresAt: Date.now() + 30 * 60 * 1000,
  },
  easytier: {
    running: true,
    externalService: false,
    needsElevation: false,
    antiUdpQos: false,
    meshIp: "10.144.0.12",
    peers: [
      {
        ipv4: "10.144.0.1",
        hostname: "silkwarp-relay-node",
        cost: "p2p",
        latencyMs: 11.2,
        loss: "0.0%",
        rx: "12.4 MB",
        tx: "3.1 MB",
        tunnel: "udp",
        nat: "PortRestricted",
      },
      {
        ipv4: "10.144.0.10",
        hostname: "Workstation-4070TiS",
        cost: "p2p",
        latencyMs: 11.4,
        loss: "0.0%",
        rx: "418 MB",
        tx: "24 MB",
        tunnel: "udp",
        nat: "FullCone",
      },
    ],
    error: "",
  },
  host: {
    hostname: "SILKWARP-PC",
    cpu: "Intel Core Ultra 5 225H",
    gpu: "Intel Arc 130T GPU (16GB)",
    macAddress: "00:11:22:33:44:55",
    broadcastIp: "255.255.255.255",
    isElevated: true,
    apolloInstalled: true,
    apolloRunning: true,
    apolloPort: 47984,
    rustdeskInstalled: true,
    rustdeskId: "391820411",
    firewallConfigured: true,
    bootTunnelConfigured: true,
    uuRemoteDetected: false,
    provisionStage: "ready",
    provisionMessage: "已就绪，可随时接受远程连接",
    apolloAuthReady: true,
    agentRunning: true,
    agentPort: 19580,
    lanIps: ["192.168.1.108"],
    ipv6Ips: ["2408:8207:1234::a1"],
  },
  devices: PREVIEW_DEVICES,
  lastPairLogs: [],
  streamQuality: {},
};

function previewInviteTicket(username: string, displayName: string): InviteTicket {
  const code = "SW1.aHR0cHM6Ly9zaWxrd2FycC5leGFtcGxlLmNvbS9zaWxrd2FycA.PreviewInviteToken0000";
  return {
    code,
    message: `邀请你加入 SilkWarp 远程桌面，账号：${displayName}（${username}）\n邀请码：${code}`,
    apiUrl: "https://silkwarp.example.com/silkwarp",
    username,
    display_name: displayName,
    expires_at: new Date(Date.now() + 72 * 3_600_000).toISOString(),
  };
}

const previewFallback: SilkWarpBridge = {
  getState: async () => ({ ...previewState, authenticated: previewAuthed }),
  login: async ({ apiUrl, username }) => {
    previewAuthed = true;
    previewState = {
      ...previewState,
      authenticated: true,
      user: {
        id: "u1",
        username,
        display_name: username === "admin" ? "管理员" : username,
        role: "admin",
        enabled: true,
        created_at: new Date().toISOString(),
      },
      settings: { ...previewState.settings, apiUrl },
    };
    return previewState;
  },
  logout: async () => {
    previewAuthed = false;
    previewState = { ...previewState, authenticated: false, user: null };
    return previewState;
  },
  refresh: async () => previewState,
  updatePreset: async (preset: StreamPreset) => {
    previewState = { ...previewState, settings: { ...previewState.settings, preset } };
    return previewState;
  },
  updateHostSettings: async (patch) => {
    previewState = { ...previewState, settings: { ...previewState.settings, ...patch } };
    return previewState;
  },
  startEasyTier: async () => previewState,
  reconnectEasyTierUdp: async () => {
    previewState = {
      ...previewState,
      settings: { ...previewState.settings, antiUdpQos: false },
      easytier: { ...previewState.easytier, antiUdpQos: false },
    };
    return previewState;
  },
  setAntiUdpQos: async (enabled: boolean) => {
    previewState = {
      ...previewState,
      settings: { ...previewState.settings, antiUdpQos: Boolean(enabled) },
      easytier: { ...previewState.easytier, antiUdpQos: Boolean(enabled) },
    };
    return previewState;
  },
  diagnoseNetwork: async (): Promise<NetworkDiagnosticsReport> => ({
    checkedAt: Date.now(),
    overall: "good",
    easytierRunning: previewState.easytier.running,
    localNatType: "Symmetric",
    ipv6GlobalReady: true,
    ipv6InterfaceCount: 1,
    p2pCount: 1,
    relayCount: 0,
    tcpFallbackCount: 0,
    checks: [
      {
        id: "easytier_core",
        label: "虚拟组网引擎",
        severity: "ok",
        summary: "运行正常",
        detail: "已检测到 1 个在线受控节点。",
      },
      {
        id: "local_nat",
        label: "本机 NAT 类型",
        severity: "ok",
        summary: "Symmetric (IPv6 可辅助直连)",
        detail: "虽然本机 IPv4 为 Symmetric NAT，但已具备公网 IPv6 地址，可直接绕过 IPv4 NAT 限制。",
      },
      {
        id: "ipv6_direct",
        label: "公网 IPv6 直连能力",
        severity: "ok",
        summary: "已就绪（1 个全局 IPv6）",
        detail: "本机已获得 2000::/3 全局单播 IPv6，在跨省复杂 NAT 场景下可显著提升 P2P 直连率。",
      },
      {
        id: "p2p_routing",
        label: "节点直连路径",
        severity: "ok",
        summary: "全部 1 台设备已 P2P 直连",
        detail: "所有在线节点均直接点对点通信，不经过中转服务器。",
      },
      {
        id: "udp_transport",
        label: "底层传输协议",
        severity: "ok",
        summary: "纯 UDP 低延迟传输",
        detail: "所有在线节点均保持 UDP 隧道通信，避免 TCP-over-TCP 队头阻塞。",
      },
    ],
    peers: previewState.easytier.peers
      .filter((p) => p.cost !== "Local" && p.ipv4)
      .map((p) => ({
        ipv4: p.ipv4,
        hostname: p.hostname,
        routeType: p.cost,
        tunnel: p.tunnel,
        nat: p.nat,
        latencyMs: p.latencyMs,
        lossPercent: 0,
        severity: "ok",
        verdict: "P2P 直连",
      })),
    recommendations: ["当前网络链路健康，适合高帧率原画低延迟远程操作。"],
  }),
  checkForUpdates: async (): Promise<UpdateCheckResult> => ({
    status: "up_to_date",
    currentVersion: previewState.appVersion,
    latestVersion: previewState.appVersion,
    hasUpdate: false,
    message: `当前已是最新版本 v${previewState.appVersion}`,
  }),
  downloadUpdate: async (release) => ({
    ok: true,
    filePath: `C:\\Users\\Roger\\Downloads\\${release.assetName}`,
    version: release.version,
    sha256Verified: true,
    message: "预览模式：安装包下载并校验完成",
  }),
  installUpdate: async () => ({
    ok: false,
    message: "预览模式不执行安装包启动",
  }),
  onUpdateProgress: (_cb: (progress: UpdateDownloadProgress) => void) => () => {},
  relaunchAsAdmin: async () => {},
  configureFirewall: async () => previewState,
  configureRustDesk: async () => [],
  installApollo: async () => "",
  installRustDesk: async () => "",
  openExternal: async () => {},
  connectDevice: async (device, opts) => {
    const denied = previewPasswordGate(device, opts);
    if (denied) return denied;
    emitPreviewProgress({
      deviceId: device.id,
      deviceName: device.name,
      stage: "connecting",
      step: 1,
      totalSteps: 3,
      title: `正在连接 ${device.name}`,
      detail: "正在并行建立高速加密通道与安全验证…",
      routeType: device.route_type,
      latencyMs: device.latency_ms,
    });
    await new Promise((r) => setTimeout(r, 220));
    previewSessionState = buildPreviewSession(device);
    emitPreviewProgress(null);
    return { ok: true, stage: "connected", message: `已连接「${device.name}」` };
  },
  prewarmDevice: async () => {},
  retryProvision: async () => previewState,
  streamDevice: async (device, opts) => {
    const denied = previewPasswordGate(device, opts);
    if (denied) return denied;
    previewSessionState = buildPreviewSession(device);
    return { ok: true, stage: "streaming", message: `正在串流 ${device.name}...` };
  },
  openMoonlightGui: async () => {},
  connectRustDesk: async (device, opts) => {
    const denied = previewPasswordGate(device, opts);
    if (denied) return denied;
    return { ok: true, stage: "rustdesk", message: `正在启动 RustDesk 办公模式连接 ${device.name}...` };
  },
  wakeDevice: async () => ({ status: "sent" }),
  requestPair: async () => ({ status: "approved", message: "预览模式自动配对成功" }),
  updateDevice: async () => previewState,
  deleteDevice: async () => previewState,
  adminListUsers: async (): Promise<UserInfo[]> => (previewState.user ? [previewState.user] : []),
  adminCreateUser: async (p) => ({
    id: "u-new",
    username: p.username,
    display_name: p.display_name,
    role: p.role,
    enabled: true,
    created_at: new Date().toISOString(),
  }),
  adminUpdateUser: async () => previewState.user!,
  adminDeleteUser: async () => true,
  adminCreateUserInvite: async (p) => ({
    user: {
      id: "u-new",
      username: p.username,
      display_name: p.display_name,
      role: p.role,
      enabled: true,
      created_at: new Date().toISOString(),
    },
    invite: previewInviteTicket(p.username, p.display_name),
  }),
  adminCreateInvite: async () => previewInviteTicket("member", "成员"),
  inspectInvite: async (text: string): Promise<InvitePreview | null> =>
    text.includes("SW1.")
      ? {
          apiUrl: "https://silkwarp.example.com/silkwarp",
          username: "newbie",
          display_name: "新成员",
          expires_at: new Date(Date.now() + 72 * 3_600_000).toISOString(),
        }
      : null,
  redeemInvite: async (): Promise<AppRuntimeState> => {
    previewAuthed = true;
    previewState = {
      ...previewState,
      authenticated: true,
      user: {
        id: "u-new",
        username: "newbie",
        display_name: "新成员",
        role: "member",
        enabled: true,
        created_at: new Date().toISOString(),
      },
    };
    return previewState;
  },
  getLocalDisplayResolution: async () => "2560x1440",
  getLocalDisplayRefreshHz: async () => 144,
  getSessionState: async (): Promise<ActiveSessionState | null> => {
    if (!previewSessionState && typeof window !== "undefined" && window.location.hash === "#session-bar") {
      previewSessionState = buildPreviewSession(PREVIEW_DEVICES[0]);
    }
    return previewSessionState;
  },
  updateSessionOptions: async (patch: Partial<StreamPreset>) => {
    previewState = {
      ...previewState,
      settings: {
        ...previewState.settings,
        preset: { ...previewState.settings.preset, ...patch },
      },
    };
    if (previewSessionState) {
      previewSessionState = {
        ...previewSessionState,
        preset: previewState.settings.preset,
        effectivePreset: previewState.settings.preset,
      };
    }
    return previewSessionState;
  },
  setSessionResolutionMode: async (mode: ResolutionMode, fixedResolution?: string) => {
    const nextRes =
      mode === "follow_client"
        ? "2560x1440"
        : mode === "follow_host"
          ? "3840x2160"
          : mode === "fit_window"
            ? "1920x1080"
            : fixedResolution || previewState.settings.preset.resolution;
    const nextApp = mode === "follow_host" ? "Desktop" : "Virtual Display";
    const nextPreset: StreamPreset = {
      ...previewState.settings.preset,
      resolutionMode: mode,
      resolution: nextRes,
      streamApp: nextApp,
    };
    previewState = { ...previewState, settings: { ...previewState.settings, preset: nextPreset } };
    if (previewSessionState) {
      previewSessionState = {
        ...previewSessionState,
        preset: nextPreset,
        effectivePreset: nextPreset,
        resolvedApp: nextApp,
      };
    }
    return previewSessionState;
  },
  fitSessionWindow: async () => previewSessionState,
  toggleSessionFullscreen: async () => {
    if (!previewSessionState) return null;
    const nextIsFs = !previewSessionState.isFullscreen;
    const nextMode = nextIsFs ? "borderless" : "windowed";
    previewSessionState = {
      ...previewSessionState,
      isFullscreen: nextIsFs,
      preset: { ...previewSessionState.preset, displayMode: nextMode },
      effectivePreset: { ...previewSessionState.effectivePreset, displayMode: nextMode },
    };
    previewState = {
      ...previewState,
      settings: { ...previewState.settings, preset: previewSessionState.preset },
    };
    return previewSessionState;
  },
  toggleSessionMouseMode: async (absolute?: boolean) => {
    if (!previewSessionState) return null;
    const nextAbsolute =
      typeof absolute === "boolean" ? absolute : !previewSessionState.preset.absoluteMouse;
    previewSessionState = {
      ...previewSessionState,
      preset: { ...previewSessionState.preset, absoluteMouse: nextAbsolute },
      effectivePreset: { ...previewSessionState.effectivePreset, absoluteMouse: nextAbsolute },
      localCursorActive: nextAbsolute ? previewSessionState.preset.localCursor === true : false,
    };
    previewState = {
      ...previewState,
      settings: { ...previewState.settings, preset: previewSessionState.preset },
    };
    return previewSessionState;
  },
  toggleSessionLocalCursor: async (enabled?: boolean) => {
    if (!previewSessionState) return null;
    const cur = previewSessionState.preset.localCursor === true;
    const nextVal = typeof enabled === "boolean" ? enabled : !cur;
    previewSessionState = {
      ...previewSessionState,
      preset: { ...previewSessionState.preset, localCursor: nextVal },
      effectivePreset: { ...previewSessionState.effectivePreset, localCursor: nextVal },
      localCursorActive: previewSessionState.preset.absoluteMouse ? nextVal : false,
    };
    previewState = {
      ...previewState,
      settings: { ...previewState.settings, preset: previewSessionState.preset },
    };
    return previewSessionState;
  },
  sendSessionHotkey: async () => {},
  focusSessionRemote: async () => {},
  upgradeSessionRoute: async () => {
    if (!previewSessionState) return null;
    previewSessionState = {
      ...previewSessionState,
      routeType: "p2p",
      canUpgradeRoute: false,
      linkHint: "",
    };
    return previewSessionState;
  },
  switchSessionOfficeMode: async () => {},
  disconnectSession: async () => {
    previewSessionState = null;
  },
  setSessionBarExpanded: async (expanded: boolean) => {
    if (previewSessionState) {
      previewSessionState = { ...previewSessionState, bubbleExpanded: Boolean(expanded) };
    }
  },
  setSessionFloatingMode: async (mode: FloatingBarMode) => {
    if (!previewSessionState) return null;
    previewSessionState = { ...previewSessionState, floatingMode: mode };
    return previewSessionState;
  },
  startSessionFloatingDrag: async () => {},
  moveSessionFloatingDrag: async () => {},
  endSessionFloatingDrag: async () => {},
  moveSessionBubble: async () => {},
  finishSessionBubbleDrag: async () => {},
  nudgeSessionBarOffset: async () => {},
  refreshSessionDisplays: async () => previewSessionState,
  selectSessionDisplay: async (displayId: string) => {
    if (!previewSessionState) return null;
    const selected = previewSessionState.displays.find((d) => d.id === displayId);
    const streamApp = selected?.isVirtual ? "Virtual Display" : "Desktop";
    previewSessionState = {
      ...previewSessionState,
      selectedDisplayId: displayId,
      preset: { ...previewSessionState.preset, streamApp },
      effectivePreset: { ...previewSessionState.effectivePreset, streamApp },
    };
    return previewSessionState;
  },
  setSessionHostMute: async (muted: boolean) => {
    if (!previewSessionState) return null;
    previewSessionState = {
      ...previewSessionState,
      hostMuted: muted,
      preset: { ...previewSessionState.preset, muteHostAudio: muted },
    };
    previewState = {
      ...previewState,
      settings: { ...previewState.settings, preset: previewSessionState.preset },
    };
    return previewSessionState;
  },
  setSessionPrivacy: async (active: boolean) => {
    if (!previewSessionState) return null;
    previewSessionState = { ...previewSessionState, privacyActive: active, privacySupported: true };
    return previewSessionState;
  },
  runSessionSystemAction: async (action) => ({
    ok: true,
    message: `预览模式：已模拟执行 ${action}`,
  }),
  setSessionAutoLock: async (enabled: boolean) => {
    if (!previewSessionState) return null;
    previewSessionState = { ...previewSessionState, autoLockOnDisconnect: enabled };
    previewState = {
      ...previewState,
      settings: { ...previewState.settings, autoLockOnDisconnect: enabled },
    };
    return previewSessionState;
  },
  listSessionFiles: async (dirPath?: string) => buildPreviewListing(dirPath),
  uploadSessionFiles: async (localPaths: string[]) => previewUploadTasks(localPaths),
  pickAndUploadSessionFiles: async () =>
    previewUploadTasks([`${PREVIEW_RECV_ROOT}\\预览上传-${Date.now()}.txt`]),
  downloadSessionFile: async (remotePath: string, suggestedName?: string) => {
    const task: TransferTaskItem = {
      id: `preview-dl-${Date.now()}`,
      direction: "download",
      filename: suggestedName || remotePath.split(/[\\/]/).pop() || "download.bin",
      transferred: 2_412_640,
      total: 2_412_640,
      status: "done",
      remotePath,
      localPath: `C:\\Users\\Roger\\Downloads\\${suggestedName || remotePath.split(/[\\/]/).pop() || "download.bin"}`,
    };
    previewTransfers = [task, ...previewTransfers].slice(0, 12);
    if (previewSessionState) {
      previewSessionState = { ...previewSessionState, transfers: previewTransfers };
    }
    return task;
  },
  setSessionClipboardSync: async (enabled: boolean) => {
    if (!previewSessionState) return null;
    previewSessionState = {
      ...previewSessionState,
      clipboardSyncEnabled: enabled,
      clipboardError: "",
    };
    return previewSessionState;
  },
  syncSessionClipboardNow: async () => {
    if (!previewSessionState) return null;
    previewSessionState = {
      ...previewSessionState,
      clipboardLastKind: "text",
      clipboardLastSyncAt: Date.now(),
      clipboardError: "",
    };
    return previewSessionState;
  },
  prepareDeviceAgent: async (device: DeviceInfo, opts): Promise<DeviceAgentSessionResult> => {
    const denied = previewPasswordGate(device, opts);
    if (denied) {
      return {
        ok: false,
        needsPassword: true,
        message: denied.message,
        agentPort: device.agent_port || 19580,
        agentToken: "",
      };
    }
    return {
      ok: true,
      message: "预览模式：已连接文件通道",
      agentPort: device.agent_port || 19580,
      agentToken: "preview-agent-token",
    };
  },
  fetchDeviceThumbnail: async (device: DeviceInfo) => {
    if (!device.online) return { ok: false, error: "offline" };
    const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="320" height="180" viewBox="0 0 320 180"><defs><linearGradient id="bg" x1="0" y1="0" x2="1" y2="1"><stop offset="0%" stop-color="#0f172a"/><stop offset="55%" stop-color="#1e293b"/><stop offset="100%" stop-color="#172554"/></linearGradient></defs><rect width="320" height="180" fill="url(#bg)"/><rect x="18" y="18" width="166" height="106" rx="8" fill="#0b1120" stroke="#38bdf8" stroke-opacity="0.35"/><rect x="26" y="28" width="60" height="6" rx="3" fill="#38bdf8" fill-opacity="0.8"/><rect x="26" y="42" width="142" height="4" rx="2" fill="#94a3b8" fill-opacity="0.45"/><rect x="26" y="52" width="118" height="4" rx="2" fill="#94a3b8" fill-opacity="0.35"/><rect x="26" y="66" width="146" height="46" rx="5" fill="#1e293b"/><rect x="196" y="34" width="106" height="86" rx="8" fill="#111827" stroke="#818cf8" stroke-opacity="0.35"/><rect x="206" y="46" width="44" height="5" rx="2.5" fill="#818cf8" fill-opacity="0.75"/><rect x="206" y="58" width="84" height="48" rx="4" fill="#1e1b4b"/><rect x="0" y="156" width="320" height="24" fill="#020617" fill-opacity="0.82"/><circle cx="160" cy="168" r="5" fill="#38bdf8"/></svg>`;
    return {
      ok: true,
      dataUrl: `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`,
      width: 320,
      height: 180,
      capturedAt: Date.now(),
    };
  },
  listDeviceFiles: async (args) => buildPreviewListing(args.dirPath),
  uploadDeviceFiles: async (args) => previewUploadTasks(args.localPaths),
  pickAndUploadDeviceFiles: async () =>
    previewUploadTasks([`${PREVIEW_RECV_ROOT}\\预览快传-${Date.now()}.bin`]),
  downloadDeviceFile: async (args) => {
    const filename = args.suggestedName || args.remotePath.split(/[\\/]/).pop() || "download.bin";
    return {
      id: `preview-device-dl-${Date.now()}`,
      direction: "download",
      filename,
      transferred: 884_736,
      total: 884_736,
      status: "done",
      remotePath: args.remotePath,
      localPath: `C:\\Users\\Roger\\Downloads\\${filename}`,
    };
  },
  getPathForFile: (file: File) => (file as { path?: string }).path || "",
  setAccessPassword: async (payload) => {
    const nextSettings = { ...previewState.settings };
    if (payload.requireAccessPassword !== undefined) {
      nextSettings.requireAccessPassword = payload.requireAccessPassword;
    }
    if (payload.allowSameAccountBypass !== undefined) {
      nextSettings.allowSameAccountBypass = payload.allowSameAccountBypass;
    }
    if (payload.autoLockOnDisconnect !== undefined) {
      nextSettings.autoLockOnDisconnect = payload.autoLockOnDisconnect;
    }
    if (payload.clearPermanentPassword) {
      nextSettings.hasAccessPassword = false;
    } else if (payload.permanentPassword && payload.permanentPassword.trim()) {
      nextSettings.hasAccessPassword = true;
    }
    if (nextSettings.requireAccessPassword) {
      if (!nextSettings.tempAccessPassword) {
        nextSettings.tempAccessPassword = String(100000 + Math.floor(Math.random() * 900000));
        nextSettings.tempAccessPasswordExpiresAt = Date.now() + 30 * 60 * 1000;
      }
    } else {
      nextSettings.tempAccessPassword = "";
      nextSettings.tempAccessPasswordExpiresAt = 0;
    }
    previewState = { ...previewState, settings: nextSettings };
    return previewState;
  },
  rotateTempPassword: async () => {
    previewState = {
      ...previewState,
      settings: {
        ...previewState.settings,
        requireAccessPassword: true,
        tempAccessPassword: String(100000 + Math.floor(Math.random() * 900000)),
        tempAccessPasswordExpiresAt: Date.now() + 30 * 60 * 1000,
      },
    };
    return previewState;
  },
  onSessionChanged: () => () => {},
  onConnectProgress: (cb: (event: ConnectProgressEvent | null) => void) => {
    previewProgressListeners.add(cb);
    return () => {
      previewProgressListeners.delete(cb);
    };
  },
  onStateChanged: () => () => {},
};

export function getBridge(): SilkWarpBridge {
  return window.silkwarp ?? previewFallback;
}
