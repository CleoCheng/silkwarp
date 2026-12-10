export interface PersistedSession {
  apiUrl: string;
  token: string;
  username: string;
  displayName: string;
  role: string;
  deviceId: string;
  deviceName: string;
  meshIp: string;
  relayEndpoints: string[];
  networkSecret: string;
  autoUpdate: boolean;
}

export interface NativeRuntimeInfo {
  isTauri: boolean;
  appVersion: string;
  os: string;
  arch: string;
  hostRunning: boolean;
  hostElevated: boolean;
  hostBind: string;
  nativeBinariesReady: boolean;
  suggestedApiUrl: string;
  legacyApolloRunning: boolean;
  session: PersistedSession;
}

export interface UpdateCheckResult {
  currentVersion: string;
  latestVersion: string;
  hasUpdate: boolean;
  source: string;
  notes: string;
  fileName: string;
  size: number;
  sha256: string;
  downloadUrls: string[];
  releasePageUrl: string;
}

export interface ControlPlaneDevice {
  id: string;
  name: string;
  os: string;
  meshIp: string;
  ownerUsername: string;
  gpu: string;
  cpu: string;
  routeType: string;
  latencyMs: number | null;
  isHost: boolean;
  apolloReady: boolean;
  online: boolean;
  lastSeen: string;
  visibility?: 'team' | 'private' | string;
  macAddress?: string;
  broadcastIp?: string;
}

export interface UpdateDeviceParams {
  deviceId: string;
  name: string;
  visibility?: 'team' | 'private';
  macAddress?: string;
  broadcastIp?: string;
}

export interface LoginParams {
  apiUrl: string;
  username: string;
  password: string;
}

export interface LaunchClientParams {
  host: string;
  port: number;
  hostId?: string;
  relayCsv?: string;
  secret?: string;
  forceRelay?: boolean;
  codec: 'hevc' | 'h264';
  fps: number;
  bitrateKbps: number;
}

export interface StartHostParams {
  bind: string;
  codec: 'hevc' | 'h264';
  fps: number;
  bitrateKbps: number;
  audioEnabled: boolean;
  muteHostOnConnect: boolean;
}

declare global {
  interface Window {
    __TAURI_INTERNALS__?: {
      invoke: <T>(cmd: string, args?: Record<string, unknown>) => Promise<T>;
    };
  }
}

export function isTauriRuntime(): boolean {
  return typeof window !== 'undefined' && typeof window.__TAURI_INTERNALS__?.invoke === 'function';
}

const EMPTY_SESSION: PersistedSession = {
  apiUrl: '',
  token: '',
  username: '',
  displayName: '',
  role: '',
  deviceId: 'sw5-web-preview',
  deviceName: 'SilkWarp-Web',
  meshIp: '',
  relayEndpoints: [],
  networkSecret: '',
  autoUpdate: true,
};

export async function getRuntimeInfo(): Promise<NativeRuntimeInfo> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<NativeRuntimeInfo>('v5_get_runtime_info');
  }
  const saved = localStorage.getItem('sw5_web_session');
  const session: PersistedSession = saved ? { ...EMPTY_SESSION, ...JSON.parse(saved) } : EMPTY_SESSION;
  return {
    isTauri: false,
    appVersion: '5.0.0-beta.15',
    os: 'windows',
    arch: 'x86_64',
    hostRunning: true,
    hostElevated: false,
    hostBind: '0.0.0.0:19850',
    nativeBinariesReady: true,
    suggestedApiUrl: session.apiUrl,
    legacyApolloRunning: false,
    session,
  };
}

export async function loginControlPlane(params: LoginParams): Promise<PersistedSession> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<PersistedSession>('v5_login', { params });
  }
  const base = params.apiUrl.trim().replace(/\/+$/, '');
  const resp = await fetch(`${base}/api/auth/login`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      username: params.username.trim(),
      password: params.password,
      device_id: EMPTY_SESSION.deviceId,
    }),
  });
  const data = await resp.json().catch(() => ({}));
  if (!resp.ok || !data.token) {
    throw new Error(data.error || `登录失败 (HTTP ${resp.status})`);
  }
  const bsResp = await fetch(
    `${base}/api/bootstrap/config?device_id=${encodeURIComponent(EMPTY_SESSION.deviceId)}&name=SilkWarp-Web&os=windows`,
    { headers: { Authorization: `Bearer ${data.token}` } }
  );
  const bs = await bsResp.json().catch(() => ({}));
  const relays: string[] = [];
  if (Array.isArray(bs?.easytier?.peers)) {
    for (const p of bs.easytier.peers) {
      try {
        const u = new URL(String(p));
        const ep = `${u.hostname}:19851`;
        if (!relays.includes(ep)) relays.push(ep);
      } catch {
        // ignore invalid peer url
      }
    }
  }
  const sess: PersistedSession = {
    apiUrl: base,
    token: String(data.token),
    username: String(data.user?.username || params.username),
    displayName: String(data.user?.display_name || params.username),
    role: String(data.user?.role || 'member'),
    deviceId: EMPTY_SESSION.deviceId,
    deviceName: 'SilkWarp-Web',
    meshIp: String(bs?.mesh_ip || ''),
    relayEndpoints: relays,
    networkSecret: String(bs?.easytier?.network_secret || ''),
    autoUpdate: true,
  };
  localStorage.setItem('sw5_web_session', JSON.stringify(sess));
  return sess;
}

export async function logoutControlPlane(): Promise<void> {
  if (isTauriRuntime()) {
    await window.__TAURI_INTERNALS__!.invoke('v5_logout');
    return;
  }
  localStorage.removeItem('sw5_web_session');
}

export async function fetchControlPlaneDevices(session?: PersistedSession): Promise<ControlPlaneDevice[]> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<ControlPlaneDevice[]>('v5_fetch_devices');
  }
  if (!session?.apiUrl || !session?.token) return [];
  const resp = await fetch(`${session.apiUrl}/api/devices`, {
    headers: { Authorization: `Bearer ${session.token}` },
  });
  if (!resp.ok) throw new Error(`拉取设备失败 (HTTP ${resp.status})`);
  const data = await resp.json();
  return Array.isArray(data.devices)
    ? data.devices.map((d: Record<string, unknown>) => ({
        id: String(d.id || ''),
        name: String(d.name || 'Node'),
        os: String(d.os || 'windows'),
        meshIp: String(d.mesh_ip || ''),
        ownerUsername: String(d.owner_username || ''),
        gpu: String(d.gpu || ''),
        cpu: String(d.cpu || ''),
        routeType: String(d.route_type || 'public_relay'),
        latencyMs: typeof d.latency_ms === 'number' ? d.latency_ms : null,
        isHost: Boolean(d.is_host),
        apolloReady: Boolean(d.apollo_ready),
        online: Boolean(d.online),
        lastSeen: String(d.last_seen || ''),
        visibility: String(d.visibility || 'team'),
        macAddress: String(d.mac_address || ''),
        broadcastIp: String(d.broadcast_ip || '255.255.255.255'),
      }))
    : [];
}

export async function updateControlPlaneDevice(
  params: UpdateDeviceParams,
  session?: PersistedSession
): Promise<ControlPlaneDevice> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<ControlPlaneDevice>('v5_update_device', { params });
  }
  if (!session?.apiUrl || !session?.token) {
    return {
      id: params.deviceId,
      name: params.name.trim(),
      os: 'windows',
      meshIp: '',
      ownerUsername: session?.username || 'admin',
      gpu: 'SilkWarp v5 Native Hardware Engine',
      cpu: '',
      routeType: 'sw5_public',
      latencyMs: null,
      isHost: true,
      apolloReady: true,
      online: true,
      lastSeen: new Date().toISOString(),
      visibility: params.visibility || 'team',
      macAddress: params.macAddress || '',
      broadcastIp: params.broadcastIp || '255.255.255.255',
    };
  }
  const resp = await fetch(`${session.apiUrl}/api/devices/${encodeURIComponent(params.deviceId)}`, {
    method: 'PATCH',
    headers: {
      'Content-Type': 'application/json',
      Authorization: `Bearer ${session.token}`,
    },
    body: JSON.stringify({
      name: params.name.trim(),
      visibility: params.visibility,
      mac_address: params.macAddress,
      broadcast_ip: params.broadcastIp,
    }),
  });
  const data = await resp.json().catch(() => ({}));
  if (!resp.ok || !data.device) {
    throw new Error(data.error || `更新设备失败 (HTTP ${resp.status})`);
  }
  const d = data.device as Record<string, unknown>;
  return {
    id: String(d.id || params.deviceId),
    name: String(d.name || params.name),
    os: String(d.os || 'windows'),
    meshIp: String(d.mesh_ip || ''),
    ownerUsername: String(d.owner_username || ''),
    gpu: String(d.gpu || ''),
    cpu: String(d.cpu || ''),
    routeType: String(d.route_type || 'public_relay'),
    latencyMs: typeof d.latency_ms === 'number' ? d.latency_ms : null,
    isHost: Boolean(d.is_host),
    apolloReady: Boolean(d.apollo_ready),
    online: Boolean(d.online),
    lastSeen: String(d.last_seen || ''),
    visibility: String(d.visibility || 'team'),
    macAddress: String(d.mac_address || ''),
    broadcastIp: String(d.broadcast_ip || '255.255.255.255'),
  };
}

export async function deleteControlPlaneDevice(
  deviceId: string,
  session?: PersistedSession
): Promise<string> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<string>('v5_delete_device', { deviceId });
  }
  if (!session?.apiUrl || !session?.token) {
    return '已移除设备';
  }
  const resp = await fetch(`${session.apiUrl}/api/devices/${encodeURIComponent(deviceId)}`, {
    method: 'DELETE',
    headers: { Authorization: `Bearer ${session.token}` },
  });
  const data = await resp.json().catch(() => ({}));
  if (!resp.ok) {
    throw new Error(data.error || `删除设备失败 (HTTP ${resp.status})`);
  }
  return '已从控制中心移除该设备';
}

export async function sendControlPlaneHeartbeat(hostRunning: boolean): Promise<void> {
  if (isTauriRuntime()) {
    await window.__TAURI_INTERNALS__!.invoke('v5_send_heartbeat', { hostRunning });
  }
}

export async function launchNativeViewer(params: LaunchClientParams): Promise<string> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<string>('v5_launch_viewer', { params });
  }
  return `预览会话已建立 · ${params.hostId || params.host} (${params.codec.toUpperCase()} ${Math.round(params.bitrateKbps / 1000)}M)`;
}

export async function startNativeHost(params: StartHostParams): Promise<string> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<string>('v5_start_host', { params });
  }
  return `受控内核已就绪 (${params.bind} · ${params.codec.toUpperCase()} ${params.fps}fps)`;
}

export async function stopNativeHost(): Promise<string> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<string>('v5_stop_host');
  }
  return '受控内核已停止';
}

export async function stopLegacyApollo(): Promise<string> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<string>('v5_stop_legacy_apollo');
  }
  return '已停止旧版 Apollo 进程';
}

export async function restartElevatedHost(): Promise<string> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<string>('v5_restart_elevated');
  }
  return 'Web 预览模式不支持管理员提权重启';
}

export async function setAutoUpdateEnabled(enabled: boolean): Promise<boolean> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<boolean>('v5_set_auto_update', { enabled });
  }
  const saved = localStorage.getItem('sw5_web_session');
  const session: PersistedSession = saved ? { ...EMPTY_SESSION, ...JSON.parse(saved) } : { ...EMPTY_SESSION };
  session.autoUpdate = enabled;
  localStorage.setItem('sw5_web_session', JSON.stringify(session));
  return enabled;
}

export async function checkAppUpdate(apiUrlOverride?: string): Promise<UpdateCheckResult> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<UpdateCheckResult>('v5_check_update', {
      apiUrlOverride: apiUrlOverride || null,
    });
  }
  return {
    currentVersion: '5.0.0-beta.15',
    latestVersion: '5.0.0-beta.15',
    hasUpdate: false,
    source: '自建高带宽国内镜像',
    notes: '',
    fileName: '',
    size: 0,
    sha256: '',
    downloadUrls: [],
    releasePageUrl: '',
  };
}

export async function downloadAndInstallUpdate(update: UpdateCheckResult, silent = true): Promise<string> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<string>('v5_download_and_install_update', {
      params: {
        fileName: update.fileName,
        sha256: update.sha256,
        downloadUrls: update.downloadUrls,
        silent,
      },
    });
  }
  return 'Web 预览模式跳过安装';
}
