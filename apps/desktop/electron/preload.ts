import { contextBridge, ipcRenderer, webUtils } from "electron";
import type {
  ActiveSessionState,
  AppRuntimeState,
  ConnectDeviceResult,
  ConnectProgressEvent,
  DeviceAgentSessionResult,
  DeviceInfo,
  FloatingBarMode,
  InvitePreview,
  InviteTicket,
  NetworkDiagnosticsReport,
  RemoteFileListing,
  ResolutionMode,
  SessionHotkeyAction,
  StreamPreset,
  SystemActionType,
  TransferTaskItem,
  UpdateCheckResult,
  UpdateDownloadProgress,
  UpdateDownloadResult,
  UpdateReleaseInfo,
  UserInfo,
} from "./types";

export interface AccessPasswordPayload {
  requireAccessPassword?: boolean;
  permanentPassword?: string;
  clearPermanentPassword?: boolean;
  allowSameAccountBypass?: boolean;
  autoLockOnDisconnect?: boolean;
}

export interface ConnectOptions {
  password?: string;
  rememberPassword?: boolean;
}

const api = {
  getState: (): Promise<AppRuntimeState> => ipcRenderer.invoke("app:getState"),
  login: (args: { apiUrl: string; username: string; password: string }): Promise<AppRuntimeState> =>
    ipcRenderer.invoke("auth:login", args),
  logout: (): Promise<AppRuntimeState> => ipcRenderer.invoke("auth:logout"),
  refresh: (): Promise<AppRuntimeState> => ipcRenderer.invoke("app:refresh"),
  updatePreset: (preset: StreamPreset): Promise<AppRuntimeState> => ipcRenderer.invoke("settings:updatePreset", preset),
  updateHostSettings: (patch: {
    isHost?: boolean;
    autoApprovePair?: boolean;
    autoStart?: boolean;
    apolloUser?: string;
    apolloPass?: string;
  }): Promise<AppRuntimeState> => ipcRenderer.invoke("host:updateSettings", patch),
  startEasyTier: (): Promise<AppRuntimeState> => ipcRenderer.invoke("easytier:start"),
  reconnectEasyTierUdp: (): Promise<AppRuntimeState> => ipcRenderer.invoke("easytier:reconnectUdp"),
  setAntiUdpQos: (enabled: boolean): Promise<AppRuntimeState> =>
    ipcRenderer.invoke("easytier:setAntiUdpQos", enabled),
  diagnoseNetwork: (): Promise<NetworkDiagnosticsReport> => ipcRenderer.invoke("network:diagnose"),
  checkForUpdates: (): Promise<UpdateCheckResult> => ipcRenderer.invoke("updater:check"),
  downloadUpdate: (release: UpdateReleaseInfo): Promise<UpdateDownloadResult> =>
    ipcRenderer.invoke("updater:download", release),
  installUpdate: (filePath: string): Promise<{ ok: boolean; message: string }> =>
    ipcRenderer.invoke("updater:install", filePath),
  onUpdateProgress: (cb: (progress: UpdateDownloadProgress) => void): (() => void) => {
    const listener = (_evt: Electron.IpcRendererEvent, progress: UpdateDownloadProgress) => cb(progress);
    ipcRenderer.on("updater:progress", listener);
    return () => ipcRenderer.removeListener("updater:progress", listener);
  },
  relaunchAsAdmin: (): Promise<void> => ipcRenderer.invoke("app:relaunchAdmin"),
  configureFirewall: (): Promise<AppRuntimeState> => ipcRenderer.invoke("host:configureFirewall"),
  configureRustDesk: (): Promise<string[]> => ipcRenderer.invoke("host:configureRustDesk"),
  installApollo: (): Promise<string> => ipcRenderer.invoke("host:installApollo"),
  installRustDesk: (): Promise<string> => ipcRenderer.invoke("host:installRustDesk"),
  openExternal: (url: string): Promise<void> => ipcRenderer.invoke("app:openExternal", url),
  connectDevice: (device: DeviceInfo, opts?: ConnectOptions): Promise<ConnectDeviceResult> =>
    ipcRenderer.invoke("device:connect", device, opts),
  prewarmDevice: (device: DeviceInfo): Promise<void> => ipcRenderer.invoke("device:prewarm", device),
  retryProvision: (): Promise<AppRuntimeState> => ipcRenderer.invoke("host:retryProvision"),
  streamDevice: (device: DeviceInfo, opts?: ConnectOptions): Promise<ConnectDeviceResult> =>
    ipcRenderer.invoke("device:stream", device, opts),
  openMoonlightGui: (): Promise<void> => ipcRenderer.invoke("device:moonlightGui"),
  connectRustDesk: (device: DeviceInfo, opts?: ConnectOptions): Promise<ConnectDeviceResult> =>
    ipcRenderer.invoke("device:rustdesk", device, opts),
  wakeDevice: (device: DeviceInfo): Promise<{ status: string; methods?: string[] }> =>
    ipcRenderer.invoke("device:wake", device),
  requestPair: (args: { hostDeviceId: string; pin: string }): Promise<{ status: string; message?: string }> =>
    ipcRenderer.invoke("device:pairRequest", args),
  updateDevice: (args: {
    deviceId: string;
    patch: Partial<Pick<DeviceInfo, "name" | "mac_address" | "broadcast_ip" | "visibility">>;
  }): Promise<AppRuntimeState> => ipcRenderer.invoke("device:update", args),
  deleteDevice: (deviceId: string): Promise<AppRuntimeState> => ipcRenderer.invoke("device:delete", deviceId),
  adminListUsers: (): Promise<UserInfo[]> => ipcRenderer.invoke("admin:listUsers"),
  adminCreateUser: (payload: {
    username: string;
    display_name: string;
    password: string;
    role: "admin" | "member";
  }): Promise<UserInfo> => ipcRenderer.invoke("admin:createUser", payload),
  adminUpdateUser: (args: {
    userId: string;
    patch: { display_name?: string; role?: "admin" | "member"; enabled?: boolean; password?: string };
  }): Promise<UserInfo> => ipcRenderer.invoke("admin:updateUser", args),
  adminDeleteUser: (userId: string): Promise<boolean> => ipcRenderer.invoke("admin:deleteUser", userId),
  adminCreateUserInvite: (payload: {
    username: string;
    display_name: string;
    role: "admin" | "member";
  }): Promise<{ user: UserInfo; invite: InviteTicket }> => ipcRenderer.invoke("admin:createUserInvite", payload),
  adminCreateInvite: (userId: string): Promise<InviteTicket> => ipcRenderer.invoke("admin:createInvite", userId),
  inspectInvite: (text: string): Promise<InvitePreview | null> => ipcRenderer.invoke("auth:inspectInvite", text),
  redeemInvite: (args: { text: string; password: string }): Promise<AppRuntimeState> =>
    ipcRenderer.invoke("auth:redeemInvite", args),
  getLocalDisplayResolution: (): Promise<string> => ipcRenderer.invoke("app:getLocalDisplayResolution"),
  getLocalDisplayRefreshHz: (): Promise<number | null> => ipcRenderer.invoke("app:getLocalDisplayRefreshHz"),
  getSessionState: (): Promise<ActiveSessionState | null> => ipcRenderer.invoke("session:getState"),
  updateSessionOptions: (patch: Partial<StreamPreset>): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:updateOptions", patch),
  setSessionResolutionMode: (mode: ResolutionMode, fixedResolution?: string): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:setResolutionMode", { mode, fixedResolution }),
  fitSessionWindow: (): Promise<ActiveSessionState | null> => ipcRenderer.invoke("session:fitWindow"),
  toggleSessionFullscreen: (): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:toggleFullscreen"),
  toggleSessionMouseMode: (absolute?: boolean): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:toggleMouseMode", absolute),
  toggleSessionLocalCursor: (enabled?: boolean): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:toggleLocalCursor", enabled),
  sendSessionHotkey: (action: SessionHotkeyAction): Promise<void> =>
    ipcRenderer.invoke("session:sendHotkey", action),
  focusSessionRemote: (): Promise<void> => ipcRenderer.invoke("session:focusRemote"),
  upgradeSessionRoute: (): Promise<ActiveSessionState | null> => ipcRenderer.invoke("session:upgradeRoute"),
  switchSessionOfficeMode: (): Promise<void> => ipcRenderer.invoke("session:switchOfficeMode"),
  disconnectSession: (): Promise<void> => ipcRenderer.invoke("session:disconnect"),
  setSessionBarExpanded: (expanded: boolean): Promise<void> =>
    ipcRenderer.invoke("session:setBarExpanded", expanded),
  setSessionFloatingMode: (mode: FloatingBarMode): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:setFloatingMode", mode),
  startSessionFloatingDrag: (): Promise<void> => ipcRenderer.invoke("session:startDrag"),
  moveSessionFloatingDrag: (): Promise<void> => ipcRenderer.invoke("session:dragMove"),
  endSessionFloatingDrag: (): Promise<void> => ipcRenderer.invoke("session:endDrag"),
  moveSessionBubble: (x: number, y: number): Promise<void> =>
    ipcRenderer.invoke("session:moveBubble", { x, y }),
  finishSessionBubbleDrag: (): Promise<void> => ipcRenderer.invoke("session:finishBubbleDrag"),
  nudgeSessionBarOffset: (deltaX: number): Promise<void> =>
    ipcRenderer.invoke("session:setBarOffset", deltaX),
  refreshSessionDisplays: (): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:refreshDisplays"),
  selectSessionDisplay: (displayId: string): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:selectDisplay", displayId),
  setSessionHostMute: (muted: boolean): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:setHostMute", muted),
  setSessionPrivacy: (active: boolean): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:setPrivacy", active),
  runSessionSystemAction: (action: SystemActionType): Promise<{ ok: boolean; message: string }> =>
    ipcRenderer.invoke("session:runSystemAction", action),
  setSessionAutoLock: (enabled: boolean): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:setAutoLock", enabled),
  // --- Stage 3: session-scoped file transfer + clipboard sync ---
  listSessionFiles: (dirPath?: string): Promise<RemoteFileListing> =>
    ipcRenderer.invoke("session:listRemoteFiles", dirPath),
  uploadSessionFiles: (localPaths: string[], targetDir?: string): Promise<TransferTaskItem[]> =>
    ipcRenderer.invoke("session:uploadFiles", { localPaths, targetDir }),
  pickAndUploadSessionFiles: (targetDir?: string): Promise<TransferTaskItem[]> =>
    ipcRenderer.invoke("session:pickAndUploadFiles", targetDir),
  downloadSessionFile: (remotePath: string, suggestedName?: string): Promise<TransferTaskItem | null> =>
    ipcRenderer.invoke("session:downloadRemoteFile", { remotePath, suggestedName }),
  setSessionClipboardSync: (enabled: boolean): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:setClipboardSync", enabled),
  syncSessionClipboardNow: (): Promise<ActiveSessionState | null> =>
    ipcRenderer.invoke("session:syncClipboardNow"),
  // --- Stage 3: device-scoped file transfer (no video session needed) ---
  prepareDeviceAgent: (
    device: DeviceInfo,
    opts?: ConnectOptions,
  ): Promise<DeviceAgentSessionResult> => ipcRenderer.invoke("device:prepareAgent", device, opts),
  fetchDeviceThumbnail: (
    device: DeviceInfo,
  ): Promise<{ ok: boolean; dataUrl?: string; width?: number; height?: number; capturedAt?: number; error?: string }> =>
    ipcRenderer.invoke("device:thumbnail", device),
  listDeviceFiles: (args: {
    meshIp: string;
    port: number;
    token: string;
    dirPath?: string;
  }): Promise<RemoteFileListing> => ipcRenderer.invoke("transfer:listFiles", args),
  uploadDeviceFiles: (args: {
    meshIp: string;
    port: number;
    token: string;
    localPaths: string[];
    targetDir?: string;
  }): Promise<TransferTaskItem[]> => ipcRenderer.invoke("transfer:uploadFiles", args),
  pickAndUploadDeviceFiles: (args: {
    meshIp: string;
    port: number;
    token: string;
    targetDir?: string;
  }): Promise<TransferTaskItem[]> => ipcRenderer.invoke("transfer:pickAndUploadFiles", args),
  downloadDeviceFile: (args: {
    meshIp: string;
    port: number;
    token: string;
    remotePath: string;
    suggestedName?: string;
  }): Promise<TransferTaskItem | null> => ipcRenderer.invoke("transfer:downloadFile", args),
  /** Electron 35: `File.path` was removed; resolve OS paths via `webUtils`. */
  getPathForFile: (file: File): string => webUtils.getPathForFile(file),
  setAccessPassword: (payload: AccessPasswordPayload): Promise<AppRuntimeState> =>
    ipcRenderer.invoke("host:setAccessPassword", payload),
  rotateTempPassword: (): Promise<AppRuntimeState> => ipcRenderer.invoke("host:rotateTempPassword"),
  onSessionChanged: (cb: (state: ActiveSessionState | null) => void): (() => void) => {
    const listener = (_evt: Electron.IpcRendererEvent, state: ActiveSessionState | null) => cb(state);
    ipcRenderer.on("session:stateChanged", listener);
    return () => ipcRenderer.removeListener("session:stateChanged", listener);
  },
  onConnectProgress: (cb: (event: ConnectProgressEvent | null) => void): (() => void) => {
    const listener = (_evt: Electron.IpcRendererEvent, event: ConnectProgressEvent | null) => cb(event);
    ipcRenderer.on("connect:progress", listener);
    return () => ipcRenderer.removeListener("connect:progress", listener);
  },
  onStateChanged: (cb: (state: AppRuntimeState) => void): (() => void) => {
    const listener = (_evt: Electron.IpcRendererEvent, state: AppRuntimeState) => cb(state);
    ipcRenderer.on("app:stateChanged", listener);
    return () => ipcRenderer.removeListener("app:stateChanged", listener);
  },
};

contextBridge.exposeInMainWorld("silkwarp", api);

export type SilkWarpBridge = typeof api;
