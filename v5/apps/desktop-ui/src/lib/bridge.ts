export interface AudioOutputDevice {
  id: string;
  name: string;
  isDefault: boolean;
}

export interface AudioPrefsParams {
  audioDeviceId?: string;
  audioVolume?: number;
}

export type HotkeyCategory = 'view' | 'display' | 'quality' | 'audio' | 'remote' | 'session';

export interface HotkeyConflictItem {
  id: string;
  /** 当前生效组合键（规范化格式如 "Ctrl+Alt+Shift+P"）；禁用时为空字符串 "" */
  combo: string;
  /** 注册表默认组合键（永不为空，如 "Ctrl+Alt+P"） */
  defaultCombo: string;
  action: string;
  category: HotkeyCategory;
  /** 本机全局热键冲突状态；disabled === true 时恒为 false */
  conflicted: boolean;
  /** combo !== defaultCombo 时为 true（含改键与禁用） */
  customized: boolean;
  /** combo === "" 时为 true */
  disabled: boolean;
  /** conflicted === true 时非空；否则为 "" */
  suggestion: string;
}

export interface HotkeyConflictReport {
  /** Unix 时间戳（毫秒 UTC） */
  checkedAt: number;
  /** 恒为 21 */
  totalCount: number;
  /** items 中 conflicted === true 的数量 */
  conflictCount: number;
  /** items 中 customized === true 的数量 */
  customizedCount: number;
  items: HotkeyConflictItem[];
}

export type VideoCodecOption = 'av1' | 'hevc' | 'h264';

export type TargetFpsOption = 60 | 120 | 144;

export function normalizeTargetFps(value: unknown): TargetFpsOption {
  if (typeof value !== 'number' || !Number.isFinite(value)) return 60;
  if (value >= 132) return 144;
  if (value >= 90) return 120;
  return 60;
}

export function formatHostPort(host: string, port: number): string {
  const trimmed = host.trim();
  if (!trimmed) return '';
  if (/^\[[^\]]+\]:\d+$/.test(trimmed)) {
    return trimmed;
  }
  if (trimmed.startsWith('[') && trimmed.endsWith(']')) {
    return `${trimmed}:${port}`;
  }
  const colonCount = (trimmed.match(/:/g) ?? []).length;
  if (colonCount >= 2) {
    return `[${trimmed}]:${port}`;
  }
  if (/^[^:\s]+:\d+$/.test(trimmed)) {
    return trimmed;
  }
  return `${trimmed}:${port}`;
}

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
  audioDeviceId: string;
  audioVolume: number;
  arsEnabled: boolean;
  clarityLock?: boolean;
  preferYuv444?: boolean;
  targetFps?: number;
}

export interface HostServiceStatus {
  installed: boolean;
  running: boolean;
  state:
    | 'not_installed'
    | 'stopped'
    | 'running'
    | 'start_pending'
    | 'stop_pending'
    | 'unknown'
    | 'unsupported'
    | string;
  binaryPath: string;
  configPath: string;
}

export interface VirtualDisplayDriverInfo {
  installed: boolean;
  version: string;
  localPackageFound: boolean;
  localPackagePath: string;
  guideUrl: string;
}

export const VDA_DEPLOY_PROGRESS_EVENT = 'v5://vda-deploy-progress';

export type VirtualDisplayDeployStage =
  | 'probing'
  | 'downloading'
  | 'verifying'
  | 'installing'
  | 'rechecking'
  | 'done'
  | 'fallback';

export interface VirtualDisplayDeployProgress {
  stage: VirtualDisplayDeployStage;
  percent: number;
  bytesDownloaded: number;
  bytesTotal: number;
  message: string;
}

export interface VirtualDisplayActionResult {
  action:
    | 'already_installed'
    | 'installed_local'
    | 'installed_online'
    | 'installed_imported'
    | 'reboot_required'
    | 'opened_guide'
    | 'unsupported'
    | string;
  installed: boolean;
  version: string;
  message: string;
  guideUrl: string;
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
  hostServiceInstalled: boolean;
  hostServiceRunning: boolean;
  hostServiceState: string;
  virtualDisplayDriverInstalled: boolean;
  virtualDisplayDriverVersion: string;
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
  codec: VideoCodecOption;
  fps: number;
  targetFps?: number;
  bitrateKbps: number;
  audioDeviceId?: string;
  audioVolume?: number;
  clarityLock?: boolean;
  preferYuv444?: boolean;
}

export interface StartHostParams {
  bind: string;
  codec: VideoCodecOption;
  fps: number;
  bitrateKbps: number;
  audioEnabled: boolean;
  muteHostOnConnect: boolean;
  arsEnabled: boolean;
}

declare global {
  interface Window {
    __TAURI_INTERNALS__?: {
      invoke: <T>(cmd: string, args?: Record<string, unknown>) => Promise<T>;
      transformCallback?: <T>(cb: (data: T) => void, once?: boolean) => number;
      unregisterCallback?: (id: number) => void;
    };
    __TAURI_EVENT_PLUGIN_INTERNALS__?: {
      unregisterListener?: (event: string, eventId: number) => void;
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
  audioDeviceId: '',
  audioVolume: 100,
  arsEnabled: true,
  clarityLock: false,
  preferYuv444: false,
  targetFps: 60,
};

const MOCK_WEB_AUDIO_DEVICES: AudioOutputDevice[] = [
  {
    id: 'mock-wasapi-speakers',
    name: '扬声器 (Realtek High Definition Audio)',
    isDefault: true,
  },
  {
    id: 'mock-wasapi-headset',
    name: '耳机 (USB-C Studio DAC)',
    isDefault: false,
  },
  {
    id: 'mock-wasapi-monitor',
    name: '显示器音频 (DisplayPort Audio)',
    isDefault: false,
  },
];

interface DefaultHotkeySpec {
  id: string;
  defaultCombo: string;
  action: string;
  category: HotkeyCategory;
}

const WEB_PREVIEW_HOTKEYS: ReadonlyArray<DefaultHotkeySpec> = [
  { id: 'toggle_fullscreen', defaultCombo: 'Alt+Enter', action: '切换无边框全屏', category: 'view' },
  { id: 'toggle_hud', defaultCombo: 'Ctrl+Alt+T', action: '展开/收起顶部悬浮工具条', category: 'view' },
  { id: 'toggle_passthrough', defaultCombo: 'Ctrl+Alt+P', action: '开启/退出全键透传模式', category: 'view' },
  { id: 'toggle_relative_mouse', defaultCombo: 'Ctrl+Alt+G', action: '开启/退出相对鼠标模式 (3D/游戏)', category: 'view' },
  { id: 'cycle_resolution', defaultCombo: 'Ctrl+Alt+R', action: '切换远程屏幕分辨率', category: 'display' },
  { id: 'switch_next_monitor', defaultCombo: 'Ctrl+Alt+S', action: '切换下一块远程显示器', category: 'display' },
  { id: 'select_monitor_1', defaultCombo: 'Ctrl+Alt+F1', action: '直切远程显示器 1', category: 'display' },
  { id: 'select_monitor_2', defaultCombo: 'Ctrl+Alt+F2', action: '直切远程显示器 2', category: 'display' },
  { id: 'select_monitor_3', defaultCombo: 'Ctrl+Alt+F3', action: '直切远程显示器 3', category: 'display' },
  { id: 'select_monitor_4', defaultCombo: 'Ctrl+Alt+F4', action: '直切远程显示器 4', category: 'display' },
  { id: 'bitrate_5m', defaultCombo: 'Ctrl+Alt+1', action: '画质切至 5M 省流', category: 'quality' },
  { id: 'bitrate_10m', defaultCombo: 'Ctrl+Alt+2', action: '画质切至 10M 流畅', category: 'quality' },
  { id: 'bitrate_20m', defaultCombo: 'Ctrl+Alt+3', action: '画质切至 20M 高清', category: 'quality' },
  { id: 'bitrate_35m', defaultCombo: 'Ctrl+Alt+4', action: '画质切至 35M 超清', category: 'quality' },
  { id: 'toggle_host_mute', defaultCombo: 'Ctrl+Alt+M', action: '切换被控端防打扰静音', category: 'audio' },
  { id: 'remote_show_desktop', defaultCombo: 'Ctrl+Alt+D', action: '发送远端显示桌面 (Win+D)', category: 'remote' },
  { id: 'remote_lock_screen', defaultCombo: 'Ctrl+Alt+L', action: '锁定远程电脑', category: 'remote' },
  { id: 'remote_task_manager', defaultCombo: 'Ctrl+Alt+End', action: '打开远端任务管理器', category: 'remote' },
  { id: 'pull_clipboard_files', defaultCombo: 'Ctrl+Alt+Shift+V', action: '拉取远端剪贴板文件/文件夹', category: 'remote' },
  { id: 'toggle_privacy_curtain', defaultCombo: 'Ctrl+Alt+B', action: '切换远端防窥黑屏', category: 'remote' },
  { id: 'disconnect_session', defaultCombo: 'Ctrl+Alt+Backspace', action: '断开当前远控会话', category: 'session' },
];

export function getDefaultHotkeyCombo(id: string): string {
  return WEB_PREVIEW_HOTKEYS.find((item) => item.id === id)?.defaultCombo ?? '';
}

/**
 * 与后端 sw-render-win::hotkeys::parse_hotkey_combo 100% 同构的 26 个命名与 OEM 主键映射表
 * （不含 Numpad0..9，确保 KeyboardEvent.code 与 Win32 VK 一一对应）。
 */
export const CODE_TO_CANONICAL_KEY: Readonly<Record<string, string>> = {
  Enter: 'Enter',
  NumpadEnter: 'Enter',
  Backspace: 'Backspace',
  Tab: 'Tab',
  Space: 'Space',
  Insert: 'Insert',
  Delete: 'Delete',
  Home: 'Home',
  End: 'End',
  PageUp: 'PageUp',
  PageDown: 'PageDown',
  ArrowUp: 'Up',
  ArrowDown: 'Down',
  ArrowLeft: 'Left',
  ArrowRight: 'Right',
  BracketLeft: '[',
  BracketRight: ']',
  Minus: '-',
  Equal: '=',
  Semicolon: ';',
  Quote: "'",
  Comma: ',',
  Period: '.',
  Slash: '/',
  Backslash: '\\',
  Backquote: '`',
};

const KEY_ALIAS_TO_CANONICAL: Readonly<Record<string, string>> = {
  enter: 'Enter',
  return: 'Enter',
  backspace: 'Backspace',
  back: 'Backspace',
  tab: 'Tab',
  space: 'Space',
  spacebar: 'Space',
  insert: 'Insert',
  ins: 'Insert',
  delete: 'Delete',
  del: 'Delete',
  home: 'Home',
  end: 'End',
  pageup: 'PageUp',
  pgup: 'PageUp',
  pagedown: 'PageDown',
  pgdn: 'PageDown',
  pgdown: 'PageDown',
  up: 'Up',
  arrowup: 'Up',
  down: 'Down',
  arrowdown: 'Down',
  left: 'Left',
  arrowleft: 'Left',
  right: 'Right',
  arrowright: 'Right',
  '[': '[',
  bracketleft: '[',
  lbracket: '[',
  ']': ']',
  bracketright: ']',
  rbracket: ']',
  '-': '-',
  minus: '-',
  '=': '=',
  equal: '=',
  equals: '=',
  ';': ';',
  semicolon: ';',
  "'": "'",
  quote: "'",
  ',': ',',
  comma: ',',
  '.': '.',
  period: '.',
  '/': '/',
  slash: '/',
  '\\': '\\',
  backslash: '\\',
  '`': '`',
  backquote: '`',
  grave: '`',
};

const WEB_HOTKEY_OVERRIDES_KEY = 'sw5_web_hotkey_overrides';
let webHotkeyOverridesMemory: Record<string, string> = {};

function parseWebHotkeyCombo(raw: string): { ok: true; canonical: string } | { ok: false; error: string } {
  const trimmed = raw.trim();
  if (!trimmed) {
    return { ok: false, error: '快捷键组合不能为空' };
  }
  const rawParts = trimmed.split('+');
  let hasCtrl = false;
  let hasAlt = false;
  let hasShift = false;
  const mainTokens: string[] = [];

  for (const part of rawParts) {
    const token = part.trim();
    if (!token) {
      return { ok: false, error: '快捷键格式无效，请重新录制组合键' };
    }
    const lower = token.toLowerCase();
    if (lower === 'ctrl' || lower === 'control') {
      if (hasCtrl) return { ok: false, error: '快捷键包含重复的修饰键，请重新录制' };
      hasCtrl = true;
    } else if (lower === 'alt' || lower === 'menu') {
      if (hasAlt) return { ok: false, error: '快捷键包含重复的修饰键，请重新录制' };
      hasAlt = true;
    } else if (lower === 'shift') {
      if (hasShift) return { ok: false, error: '快捷键包含重复的修饰键，请重新录制' };
      hasShift = true;
    } else if (
      lower === 'win' ||
      lower === 'meta' ||
      lower === 'super' ||
      lower === 'cmd' ||
      lower === 'command' ||
      lower === 'lwin' ||
      lower === 'rwin'
    ) {
      return { ok: false, error: '不支持使用 Win / Meta 系统键作为远控快捷键' };
    } else {
      mainTokens.push(token);
    }
  }

  if (mainTokens.length === 0) {
    return { ok: false, error: '缺少主键，请按下 Ctrl 或 Alt 搭配一个主键（如 Ctrl+Alt+P）' };
  }
  if (mainTokens.length > 1) {
    return { ok: false, error: '组合键只能包含一个主键' };
  }

  const mainToken = mainTokens[0];
  const mainLower = mainToken.toLowerCase();
  if (mainLower === 'f12') {
    return { ok: false, error: 'F12 为 Windows 系统调试保留键，不支持绑定' };
  }

  let canonicalKey: string | undefined;
  if (/^[a-z]$/.test(mainLower)) {
    canonicalKey = mainLower.toUpperCase();
  } else if (/^[0-9]$/.test(mainLower)) {
    canonicalKey = mainLower;
  } else {
    const fnMatch = /^f([1-9]|1[01])$/.exec(mainLower);
    if (fnMatch) {
      canonicalKey = `F${fnMatch[1]}`;
    } else {
      canonicalKey = KEY_ALIAS_TO_CANONICAL[mainLower];
    }
  }

  if (!canonicalKey) {
    return {
      ok: false,
      error: `不支持的主键「${mainToken}」，请使用主键盘字母/数字、F1–F11、方向/编辑键或常用符号键`,
    };
  }

  if (!hasCtrl && !hasAlt) {
    return {
      ok: false,
      error: '快捷键必须包含 Ctrl 或 Alt 修饰键，禁止裸单键或仅 Shift 组合以防误拦截远端输入',
    };
  }

  if (hasCtrl && hasAlt && !hasShift && canonicalKey === 'Delete') {
    return { ok: false, error: 'Ctrl+Alt+Delete 为 Windows 系统安全保留键，不支持绑定' };
  }
  if (!hasCtrl && hasAlt && canonicalKey === 'Tab') {
    return { ok: false, error: 'Alt+Tab 为系统窗口切换保留键，不支持绑定' };
  }
  if (!hasCtrl && hasAlt && !hasShift && canonicalKey === 'F4') {
    return { ok: false, error: 'Alt+F4 为系统关闭窗口保留键，不支持绑定' };
  }

  const parts: string[] = [];
  if (hasCtrl) parts.push('Ctrl');
  if (hasAlt) parts.push('Alt');
  if (hasShift) parts.push('Shift');
  parts.push(canonicalKey);
  return { ok: true, canonical: parts.join('+') };
}

function sanitizeWebHotkeyOverrides(raw: unknown): Record<string, string> {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
    return {};
  }
  const obj = raw as Record<string, unknown>;
  let sourceMap: Record<string, unknown> | null = null;
  if (
    Object.prototype.hasOwnProperty.call(obj, 'overrides') &&
    obj.overrides &&
    typeof obj.overrides === 'object' &&
    !Array.isArray(obj.overrides)
  ) {
    sourceMap = obj.overrides as Record<string, unknown>;
  } else if (
    !Object.prototype.hasOwnProperty.call(obj, 'overrides') &&
    !Object.prototype.hasOwnProperty.call(obj, 'version')
  ) {
    sourceMap = obj;
  }
  if (!sourceMap) return {};

  const cleaned: Record<string, string> = {};
  for (const spec of WEB_PREVIEW_HOTKEYS) {
    if (!Object.prototype.hasOwnProperty.call(sourceMap, spec.id)) continue;
    const val = sourceMap[spec.id];
    if (typeof val !== 'string') continue;
    const trimmed = val.trim();
    if (!trimmed) {
      cleaned[spec.id] = '';
      continue;
    }
    const parsed = parseWebHotkeyCombo(trimmed);
    if (!parsed.ok) continue;
    if (parsed.canonical !== spec.defaultCombo) {
      cleaned[spec.id] = parsed.canonical;
    }
  }

  for (let pass = 0; pass <= WEB_PREVIEW_HOTKEYS.length; pass += 1) {
    const seen = new Map<string, string>();
    let resolvedDuplicate = false;
    for (const spec of WEB_PREVIEW_HOTKEYS) {
      const hasOverride = Object.prototype.hasOwnProperty.call(cleaned, spec.id);
      const effective = hasOverride ? cleaned[spec.id] : spec.defaultCombo;
      if (!effective) continue;
      const existingId = seen.get(effective);
      if (existingId !== undefined) {
        const existingOverridden = Object.prototype.hasOwnProperty.call(cleaned, existingId);
        if (hasOverride && !existingOverridden) {
          delete cleaned[spec.id];
        } else if (!hasOverride && existingOverridden) {
          delete cleaned[existingId];
        } else {
          delete cleaned[spec.id];
        }
        resolvedDuplicate = true;
        break;
      }
      seen.set(effective, spec.id);
    }
    if (!resolvedDuplicate) {
      return cleaned;
    }
  }
  return {};
}

function readWebHotkeyOverrides(): Record<string, string> {
  try {
    const raw = localStorage.getItem(WEB_HOTKEY_OVERRIDES_KEY);
    if (!raw) {
      return { ...webHotkeyOverridesMemory };
    }
    const sanitized = sanitizeWebHotkeyOverrides(JSON.parse(raw));
    webHotkeyOverridesMemory = { ...sanitized };
    return sanitized;
  } catch {
    return { ...webHotkeyOverridesMemory };
  }
}

function writeWebHotkeyOverrides(next: Record<string, string>): void {
  webHotkeyOverridesMemory = { ...next };
  try {
    localStorage.setItem(
      WEB_HOTKEY_OVERRIDES_KEY,
      JSON.stringify({ version: 1, overrides: next }, null, 2)
    );
  } catch {
    // ignore storage errors, keep in-memory fallback
  }
}

function buildWebPreviewHotkeyReport(overrides: Record<string, string>): HotkeyConflictReport {
  const items: HotkeyConflictItem[] = WEB_PREVIEW_HOTKEYS.map((spec) => {
    const hasOverride = Object.prototype.hasOwnProperty.call(overrides, spec.id);
    const combo = hasOverride ? overrides[spec.id] : spec.defaultCombo;
    const disabled = combo === '';
    const customized = combo !== spec.defaultCombo;
    return {
      id: spec.id,
      combo,
      defaultCombo: spec.defaultCombo,
      action: spec.action,
      category: spec.category,
      conflicted: false,
      customized,
      disabled,
      suggestion: '',
    };
  });
  return {
    checkedAt: Date.now(),
    totalCount: items.length,
    conflictCount: 0,
    customizedCount: items.filter((item) => item.customized).length,
    items,
  };
}

export async function checkHotkeyConflicts(): Promise<HotkeyConflictReport> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<HotkeyConflictReport>('check_hotkey_conflicts');
  }
  return buildWebPreviewHotkeyReport(readWebHotkeyOverrides());
}

export async function saveHotkeyOverride(id: string, combo: string): Promise<HotkeyConflictReport> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<HotkeyConflictReport>('save_hotkey_override', {
      id,
      combo,
    });
  }
  const spec = WEB_PREVIEW_HOTKEYS.find((item) => item.id === id);
  if (!spec) {
    throw new Error(`未知的快捷键功能 ID：${id}`);
  }
  const overrides = readWebHotkeyOverrides();
  const trimmed = combo.trim();
  if (!trimmed) {
    overrides[spec.id] = '';
    writeWebHotkeyOverrides(overrides);
    return buildWebPreviewHotkeyReport(overrides);
  }
  const parsed = parseWebHotkeyCombo(trimmed);
  if (!parsed.ok) {
    throw new Error(parsed.error);
  }
  for (const other of WEB_PREVIEW_HOTKEYS) {
    if (other.id === spec.id) continue;
    const otherCombo = Object.prototype.hasOwnProperty.call(overrides, other.id)
      ? overrides[other.id]
      : other.defaultCombo;
    if (otherCombo && otherCombo === parsed.canonical) {
      throw new Error(
        `快捷键 ${parsed.canonical} 已被「${other.action}」占用，请先修改或禁用该功能，或换用其他组合键`
      );
    }
  }
  if (parsed.canonical === spec.defaultCombo) {
    delete overrides[spec.id];
  } else {
    overrides[spec.id] = parsed.canonical;
  }
  writeWebHotkeyOverrides(overrides);
  return buildWebPreviewHotkeyReport(overrides);
}

export async function resetHotkeyOverrides(id?: string): Promise<HotkeyConflictReport> {
  const normalizedId = id && id.trim().length > 0 ? id.trim() : null;
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<HotkeyConflictReport>('reset_hotkey_overrides', {
      id: normalizedId,
    });
  }
  if (normalizedId === null) {
    writeWebHotkeyOverrides({});
    return buildWebPreviewHotkeyReport({});
  }
  const spec = WEB_PREVIEW_HOTKEYS.find((item) => item.id === normalizedId);
  if (!spec) {
    throw new Error(`未知的快捷键功能 ID：${normalizedId}`);
  }
  const overrides = readWebHotkeyOverrides();
  for (const other of WEB_PREVIEW_HOTKEYS) {
    if (other.id === spec.id) continue;
    const otherCombo = Object.prototype.hasOwnProperty.call(overrides, other.id)
      ? overrides[other.id]
      : other.defaultCombo;
    if (otherCombo && otherCombo === spec.defaultCombo) {
      throw new Error(
        `无法恢复默认快捷键 ${spec.defaultCombo}，当前已被「${other.action}」占用，请先修改该功能或点击「恢复全部默认」`
      );
    }
  }
  delete overrides[spec.id];
  writeWebHotkeyOverrides(overrides);
  return buildWebPreviewHotkeyReport(overrides);
}

function clampAudioVolume(value: number): number {
  if (!Number.isFinite(value)) return 100;
  return Math.max(0, Math.min(150, Math.round(value)));
}

function readWebSession(): PersistedSession {
  try {
    const saved = localStorage.getItem('sw5_web_session');
    if (!saved) return { ...EMPTY_SESSION };
    const parsed = JSON.parse(saved) as Partial<PersistedSession>;
    return {
      ...EMPTY_SESSION,
      ...parsed,
      audioDeviceId: typeof parsed.audioDeviceId === 'string' ? parsed.audioDeviceId : '',
      audioVolume: clampAudioVolume(typeof parsed.audioVolume === 'number' ? parsed.audioVolume : 100),
      arsEnabled: parsed.arsEnabled !== false,
      clarityLock: Boolean(parsed.clarityLock),
      preferYuv444: Boolean(parsed.preferYuv444),
      targetFps: normalizeTargetFps(parsed.targetFps),
      autoUpdate: parsed.autoUpdate !== false,
    };
  } catch {
    return { ...EMPTY_SESSION };
  }
}

const VIRTUAL_DISPLAY_GUIDE_URL = 'https://github.com/ClassicOldSong/Apollo/releases';

function readWebHostServiceMock(): HostServiceStatus {
  try {
    const raw = localStorage.getItem('sw5_web_host_service');
    if (raw) {
      const parsed = JSON.parse(raw) as Partial<HostServiceStatus>;
      return {
        installed: Boolean(parsed.installed),
        running: Boolean(parsed.running),
        state: typeof parsed.state === 'string' && parsed.state ? parsed.state : 'not_installed',
        binaryPath: typeof parsed.binaryPath === 'string' ? parsed.binaryPath : '',
        configPath:
          typeof parsed.configPath === 'string'
            ? parsed.configPath
            : 'C:\\ProgramData\\SilkWarpV5\\service-config.json',
      };
    }
  } catch {
    // ignore storage errors
  }
  return {
    installed: false,
    running: false,
    state: 'not_installed',
    binaryPath: '',
    configPath: 'C:\\ProgramData\\SilkWarpV5\\service-config.json',
  };
}

function writeWebHostServiceMock(next: HostServiceStatus): void {
  try {
    localStorage.setItem('sw5_web_host_service', JSON.stringify(next));
  } catch {
    // ignore storage errors
  }
}

export async function getRuntimeInfo(): Promise<NativeRuntimeInfo> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<NativeRuntimeInfo>('v5_get_runtime_info');
  }
  const session = readWebSession();
  const svc = readWebHostServiceMock();
  return {
    isTauri: false,
    appVersion: '5.0.0-beta.27',
    os: 'windows',
    arch: 'x86_64',
    hostRunning: true,
    hostElevated: false,
    hostBind: '0.0.0.0:19850',
    nativeBinariesReady: true,
    suggestedApiUrl: session.apiUrl,
    legacyApolloRunning: false,
    hostServiceInstalled: svc.installed,
    hostServiceRunning: svc.running,
    hostServiceState: svc.state,
    virtualDisplayDriverInstalled: false,
    virtualDisplayDriverVersion: '',
    session,
  };
}

export async function getHostServiceStatus(): Promise<HostServiceStatus> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<HostServiceStatus>('v5_get_host_service_status');
  }
  return readWebHostServiceMock();
}

export async function installHostService(params: StartHostParams): Promise<HostServiceStatus> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<HostServiceStatus>('v5_install_host_service', {
      params,
    });
  }
  const session = readWebSession();
  session.arsEnabled = params.arsEnabled;
  localStorage.setItem('sw5_web_session', JSON.stringify(session));
  const next: HostServiceStatus = {
    installed: true,
    running: true,
    state: 'running',
    binaryPath:
      '"C:\\ProgramData\\SilkWarpV5\\bin\\sw-host.exe" --service-run --service-config "C:\\ProgramData\\SilkWarpV5\\service-config.json"',
    configPath: 'C:\\ProgramData\\SilkWarpV5\\service-config.json',
  };
  writeWebHostServiceMock(next);
  return next;
}

export async function uninstallHostService(): Promise<HostServiceStatus> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<HostServiceStatus>('v5_uninstall_host_service');
  }
  const next: HostServiceStatus = {
    installed: false,
    running: false,
    state: 'not_installed',
    binaryPath: '',
    configPath: 'C:\\ProgramData\\SilkWarpV5\\service-config.json',
  };
  writeWebHostServiceMock(next);
  return next;
}

export async function checkVirtualDisplayDriver(): Promise<VirtualDisplayDriverInfo> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<VirtualDisplayDriverInfo>(
      'v5_check_virtual_display_driver'
    );
  }
  return {
    installed: false,
    version: '',
    localPackageFound: false,
    localPackagePath: '',
    guideUrl: VIRTUAL_DISPLAY_GUIDE_URL,
  };
}

export async function installOrGuideVirtualDisplayDriver(): Promise<VirtualDisplayActionResult> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<VirtualDisplayActionResult>(
      'v5_install_or_guide_virtual_display_driver'
    );
  }
  return {
    action: 'opened_guide',
    installed: false,
    version: '',
    message:
      '预览模式：正式客户端将优先检测本机签名驱动包或自动打开官方 SudoVDA（Apollo）发布页，安装后点击「复检状态」即可就绪。',
    guideUrl: VIRTUAL_DISPLAY_GUIDE_URL,
  };
}

export async function autoDeployVirtualDisplayDriver(): Promise<VirtualDisplayActionResult> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<VirtualDisplayActionResult>(
      'v5_auto_deploy_virtual_display_driver'
    );
  }
  return {
    action: 'opened_guide',
    installed: false,
    version: '',
    message:
      '预览模式：正式 Windows 客户端将自动探测本机预置包或拉取官方签名版 SudoVDA 驱动包，完成完整性与数字签名校验后提权注册并自动复检。',
    guideUrl: VIRTUAL_DISPLAY_GUIDE_URL,
  };
}

export async function pickVirtualDisplayDriverPackage(): Promise<string | null> {
  if (isTauriRuntime()) {
    const picked = await window.__TAURI_INTERNALS__!.invoke<string | null>(
      'v5_pick_virtual_display_driver_package'
    );
    return typeof picked === 'string' && picked.trim().length > 0 ? picked : null;
  }
  return null;
}

export async function importVirtualDisplayDriverPackage(
  packagePath: string
): Promise<VirtualDisplayActionResult> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<VirtualDisplayActionResult>(
      'v5_import_virtual_display_driver_package',
      { packagePath }
    );
  }
  return {
    action: 'opened_guide',
    installed: false,
    version: '',
    message: `预览模式：正式 Windows 客户端将对本地包（${packagePath || 'SudoVDA.zip / SudoVDA.inf'}）执行完整性与数字签名校验并提权注册安装。`,
    guideUrl: VIRTUAL_DISPLAY_GUIDE_URL,
  };
}

export async function openVirtualDisplayGuide(): Promise<VirtualDisplayActionResult> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<VirtualDisplayActionResult>(
      'v5_open_virtual_display_guide'
    );
  }
  try {
    if (typeof window !== 'undefined' && typeof window.open === 'function') {
      window.open(VIRTUAL_DISPLAY_GUIDE_URL, '_blank', 'noopener,noreferrer');
    }
  } catch {
    // ignore popup blocker in preview mode
  }
  return {
    action: 'opened_guide',
    installed: false,
    version: '',
    message:
      '已打开官方 SudoVDA（Apollo）发布页。下载官方驱动包后，可使用「导入本地包（.zip/.inf）」完成离线校验与安装。',
    guideUrl: VIRTUAL_DISPLAY_GUIDE_URL,
  };
}

export async function onVirtualDisplayDeployProgress(
  handler: (progress: VirtualDisplayDeployProgress) => void
): Promise<() => void> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  const internals = window.__TAURI_INTERNALS__;
  if (!internals?.invoke || !internals.transformCallback) {
    return () => {};
  }
  const handlerId = internals.transformCallback<{
    event: string;
    id: number;
    payload: VirtualDisplayDeployProgress;
  }>((ev) => {
    if (ev && ev.payload) {
      handler(ev.payload);
    }
  }, false);
  let eventId: number;
  try {
    eventId = await internals.invoke<number>('plugin:event|listen', {
      event: VDA_DEPLOY_PROGRESS_EVENT,
      target: { kind: 'Any' },
      handler: handlerId,
    });
  } catch {
    internals.unregisterCallback?.(handlerId);
    return () => {};
  }
  let disposed = false;
  return () => {
    if (disposed) return;
    disposed = true;
    window.__TAURI_EVENT_PLUGIN_INTERNALS__?.unregisterListener?.(
      VDA_DEPLOY_PROGRESS_EVENT,
      eventId
    );
    internals.unregisterCallback?.(handlerId);
    internals
      .invoke('plugin:event|unlisten', {
        event: VDA_DEPLOY_PROGRESS_EVENT,
        eventId,
      })
      .catch(() => {});
  };
}

export async function listAudioOutputDevices(): Promise<AudioOutputDevice[]> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<AudioOutputDevice[]>('v5_list_audio_devices');
  }
  return MOCK_WEB_AUDIO_DEVICES.map((d) => ({ ...d }));
}

export async function saveAudioPrefs(params: AudioPrefsParams): Promise<PersistedSession> {
  const payload: AudioPrefsParams = {};
  if (params.audioDeviceId !== undefined) {
    payload.audioDeviceId = params.audioDeviceId.trim();
  }
  if (params.audioVolume !== undefined) {
    payload.audioVolume = clampAudioVolume(params.audioVolume);
  }
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<PersistedSession>('v5_set_audio_prefs', {
      params: payload,
    });
  }
  const session = readWebSession();
  if (payload.audioDeviceId !== undefined) {
    session.audioDeviceId = payload.audioDeviceId;
  }
  if (payload.audioVolume !== undefined) {
    session.audioVolume = payload.audioVolume;
  }
  localStorage.setItem('sw5_web_session', JSON.stringify(session));
  return session;
}

export async function loginControlPlane(params: LoginParams): Promise<PersistedSession> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<PersistedSession>('v5_login', { params });
  }
  const prev = readWebSession();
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
    autoUpdate: prev.autoUpdate,
    audioDeviceId: prev.audioDeviceId,
    audioVolume: prev.audioVolume,
    arsEnabled: prev.arsEnabled,
    clarityLock: Boolean(prev.clarityLock),
    preferYuv444: Boolean(prev.preferYuv444),
    targetFps: normalizeTargetFps(prev.targetFps),
  };
  localStorage.setItem('sw5_web_session', JSON.stringify(sess));
  return sess;
}

export async function logoutControlPlane(): Promise<void> {
  if (isTauriRuntime()) {
    await window.__TAURI_INTERNALS__!.invoke('v5_logout');
    return;
  }
  const prev = readWebSession();
  const cleared: PersistedSession = {
    ...prev,
    token: '',
    username: '',
    displayName: '',
    networkSecret: '',
  };
  localStorage.setItem('sw5_web_session', JSON.stringify(cleared));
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
  const session = readWebSession();
  const effectiveClarityLock = params.clarityLock ?? Boolean(session.clarityLock);
  const effectivePreferYuv444 = params.preferYuv444 ?? Boolean(session.preferYuv444);
  const rawFps = params.targetFps ?? params.fps;
  const effectiveTargetFps = normalizeTargetFps(
    typeof rawFps === 'number' && Number.isFinite(rawFps) ? rawFps : session.targetFps
  );
  let sessionChanged = false;
  if (params.clarityLock !== undefined && Boolean(session.clarityLock) !== params.clarityLock) {
    session.clarityLock = params.clarityLock;
    sessionChanged = true;
  }
  if (params.preferYuv444 !== undefined && Boolean(session.preferYuv444) !== params.preferYuv444) {
    session.preferYuv444 = params.preferYuv444;
    sessionChanged = true;
  }
  if (normalizeTargetFps(session.targetFps) !== effectiveTargetFps) {
    session.targetFps = effectiveTargetFps;
    sessionChanged = true;
  }
  if (sessionChanged) {
    try {
      localStorage.setItem('sw5_web_session', JSON.stringify(session));
    } catch {
      // ignore storage errors
    }
  }
  const vol = clampAudioVolume(params.audioVolume ?? session.audioVolume);
  const targetDisplay = params.hostId || formatHostPort(params.host, params.port) || params.host;
  return `预览会话已建立 · ${targetDisplay} (${params.codec.toUpperCase()}${effectivePreferYuv444 ? ' 4:4:4' : ''} ${effectiveTargetFps}Hz ${Math.round(params.bitrateKbps / 1000)}M${effectiveClarityLock ? ' · 原画锁定' : ''} · 音量 ${vol}%)`;
}

export async function startNativeHost(params: StartHostParams): Promise<string> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<string>('v5_start_host', { params });
  }
  const session = readWebSession();
  session.arsEnabled = params.arsEnabled;
  localStorage.setItem('sw5_web_session', JSON.stringify(session));
  return `受控内核已就绪 (${params.bind} · ${params.codec.toUpperCase()} ${params.fps}fps · ${params.arsEnabled ? 'ARS 开启' : 'ARS 关闭'})`;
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
  const session = readWebSession();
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
    currentVersion: '5.0.0-beta.27',
    latestVersion: '5.0.0-beta.27',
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
