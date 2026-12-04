import type {
  DisplayMode,
  DisplayMonitorInfo,
  FullscreenHotkeyPreset,
  ResolutionMode,
  StreamAppTarget,
  StreamPreset,
  SystemKeyCaptureMode,
  WindowRect,
} from "../types";

/**
 * Pure stream-preset helpers shared by the Electron main process, the state
 * store and the Node unit tests.
 *
 * IMPORTANT: this module must not import `electron` or any native GUI module so
 * that `node --test scripts/test_stream_options.cjs` can load the compiled
 * CommonJS output directly.
 */

export const DEFAULT_STREAM_PRESET: StreamPreset = {
  resolution: "2560x1440",
  resolutionMode: "follow_client",
  fps: 120,
  bitrateMbps: 20,
  codec: "hevc",
  displayMode: "windowed",
  streamApp: "Virtual Display",
  muteHostAudio: true,
  lowLatency: true,
  adaptiveRelayCap: true,
  yuv444: false,
  absoluteMouse: true,
  localCursor: false,
  showPerfOverlay: false,
  captureSystemKeys: "fullscreen",
  packetSize: "auto",
  fullscreenHotkey: "ctrl_alt_f",
};

const FULLSCREEN_HOTKEY_LABELS: Record<FullscreenHotkeyPreset, string> = {
  ctrl_alt_f: "Ctrl+Alt+F",
  alt_enter: "Alt+Enter",
  ctrl_shift_f11: "Ctrl+Shift+F11",
};

export function formatFullscreenHotkeyLabel(preset?: FullscreenHotkeyPreset): string {
  return (preset && FULLSCREEN_HOTKEY_LABELS[preset]) || FULLSCREEN_HOTKEY_LABELS.ctrl_alt_f;
}

export type QualityProfileId = "smooth" | "balanced" | "ultra" | "truecolor";

export interface QualityProfileSpec {
  id: QualityProfileId;
  label: string;
  badge: string;
  subtitle: string;
  summary: string;
}

export const QUALITY_PROFILES: readonly QualityProfileSpec[] = [
  {
    id: "smooth",
    label: "流畅省流",
    badge: "弱网推荐",
    subtitle: "1080P · 60Hz · 10M · 平滑防抖",
    summary: "适合热点、差旅或跨省波动网络，自动开启平滑帧步调",
  },
  {
    id: "balanced",
    label: "高清均衡",
    badge: "日常办公",
    subtitle: "跟随主控 · 60Hz · 20M · 低延迟",
    summary: "清晰度与带宽均衡，文字清晰、响应轻快",
  },
  {
    id: "ultra",
    label: "超清高刷",
    badge: "旗舰推荐",
    subtitle: "跟随主控 · 自动匹配高刷 · 35M",
    summary: "自动贴合本机 120/144Hz 刷新率，丝滑零拖影",
  },
  {
    id: "truecolor",
    label: "真彩原画",
    badge: "4:4:4 锐利",
    subtitle: "跟随主控 · 高刷 · 50M · YUV 4:4:4",
    summary: "无色度压缩，代码/设计/表格细字如原生屏幕般锐利",
  },
] as const;

/**
 * Applies a UU-Remote-style 1-click quality profile onto an existing preset
 * while preserving window mode, mouse mode, audio mute, and hotkey preferences.
 */
export function applyQualityProfile(
  current: StreamPreset,
  profileId: QualityProfileId,
  clientRefreshHz?: number | null,
): StreamPreset {
  const highFps = pickOptimalFpsForDisplay(clientRefreshHz, 120);
  if (profileId === "smooth") {
    return normalizeStreamPreset({
      ...current,
      resolutionMode: "fixed",
      resolution: "1920x1080",
      fps: 60,
      bitrateMbps: 10,
      codec: "hevc",
      yuv444: false,
      lowLatency: false,
      adaptiveRelayCap: true,
    });
  }
  if (profileId === "balanced") {
    return normalizeStreamPreset({
      ...current,
      resolutionMode: "follow_client",
      fps: 60,
      bitrateMbps: 20,
      codec: "hevc",
      yuv444: false,
      lowLatency: true,
      adaptiveRelayCap: true,
    });
  }
  if (profileId === "truecolor") {
    return normalizeStreamPreset({
      ...current,
      resolutionMode: "follow_client",
      fps: highFps,
      bitrateMbps: 50,
      codec: "hevc",
      yuv444: true,
      lowLatency: true,
      adaptiveRelayCap: true,
    });
  }
  // "ultra"
  return normalizeStreamPreset({
    ...current,
    resolutionMode: "follow_client",
    fps: highFps,
    bitrateMbps: 35,
    codec: "hevc",
    yuv444: false,
    lowLatency: true,
    adaptiveRelayCap: true,
  });
}

/**
 * Detects which 1-click quality profile best matches the current preset, or
 * returns `"custom"` when the user tuned individual sliders manually.
 */
export function detectQualityProfile(preset: StreamPreset): QualityProfileId | "custom" {
  if (
    preset.resolutionMode === "fixed" &&
    preset.resolution === "1920x1080" &&
    preset.fps <= 60 &&
    preset.bitrateMbps <= 12 &&
    !preset.yuv444
  ) {
    return "smooth";
  }
  if (
    preset.resolutionMode === "follow_client" &&
    preset.fps === 60 &&
    preset.bitrateMbps >= 16 &&
    preset.bitrateMbps <= 24 &&
    !preset.yuv444
  ) {
    return "balanced";
  }
  if (
    preset.resolutionMode === "follow_client" &&
    preset.yuv444 === true &&
    preset.bitrateMbps >= 40
  ) {
    return "truecolor";
  }
  if (
    preset.resolutionMode === "follow_client" &&
    preset.fps >= 120 &&
    preset.bitrateMbps >= 28 &&
    preset.bitrateMbps <= 45 &&
    !preset.yuv444
  ) {
    return "ultra";
  }
  return "custom";
}

/**
 * Picks the cadence-matched FPS tier for a client display refresh rate so
 * presentation avoids fractional pulldown judder (e.g. 144Hz -> 144fps).
 */
export function pickOptimalFpsForDisplay(
  displayHz?: number | null,
  fallback: StreamPreset["fps"] = 120,
): StreamPreset["fps"] {
  if (typeof displayHz !== "number" || !Number.isFinite(displayHz) || displayHz <= 0) {
    return fallback;
  }
  if (displayHz <= 65) return 60;
  if (displayHz >= 138 && displayHz <= 155) return 144;
  if (displayHz >= 115) return 120;
  return 60;
}

/**
 * Determines whether Moonlight's VSync + frame-pacing pipeline should be active.
 * In moonlight-qt (`session.cpp`), `enableFramePacing = enableVsync && framePacing`,
 * so emitting `--no-vsync --frame-pacing` silently disables frame pacing. We keep
 * zero-queue `--no-vsync --no-frame-pacing` for sub-25ms direct links and enable
 * paired `--vsync --frame-pacing` on >=25ms WAN, degraded/relay links, or buffered mode.
 */
export function shouldUseVSyncPacing(
  effective: StreamPreset,
  routeType: string,
  link?: StreamLinkQuality | null,
): boolean {
  if (!effective.lowLatency) return true;
  if (routeType.trim().toLowerCase() === "lan_direct") return false;
  if (isDegradedLink(routeType, link)) return true;
  const loss = typeof link?.lossPercent === "number" && Number.isFinite(link.lossPercent) ? link.lossPercent : 0;
  if (loss >= 0.5) return true;
  return (
    typeof link?.latencyMs === "number" &&
    Number.isFinite(link.latencyMs) &&
    link.latencyMs >= 45
  );
}

export interface StreamLinkQuality {
  tunnel?: string | null;
  latencyMs?: number | null;
  lossPercent?: number | null;
  clientRefreshHz?: number | null;
  recoveryBitrateCapMbps?: number | null;
}

export function parseLossPercent(raw?: string | null): number | null {
  if (typeof raw !== "string") return null;
  const cleaned = raw.trim().replace(/%$/, "");
  if (!cleaned || cleaned === "-") return null;
  const val = Number.parseFloat(cleaned);
  return Number.isFinite(val) && val >= 0 ? val : null;
}

export function isTcpOnlyTunnel(tunnel?: string | null): boolean {
  if (typeof tunnel !== "string") return false;
  const t = tunnel.trim().toLowerCase();
  if (!t || t === "-") return false;
  return t.includes("tcp") && !t.includes("udp");
}

export function isLocalLanLink(routeType: string, link?: StreamLinkQuality | null): boolean {
  const route = routeType.trim().toLowerCase();
  if (route === "local" || route === "lan_direct") return true;
  if (route !== "p2p") return false;
  if (isTcpOnlyTunnel(link?.tunnel)) return false;
  if (typeof link?.latencyMs === "number" && Number.isFinite(link.latencyMs) && link.latencyMs < 8) {
    const loss = typeof link?.lossPercent === "number" && Number.isFinite(link.lossPercent) ? link.lossPercent : 0;
    return loss < 0.5;
  }
  return false;
}

/**
 * Detects a low-latency local/near-LAN relay hop (e.g. symmetric-NAT peers on the
 * same LAN hopping through a local node at <15ms UDP RTT with negligible loss)
 * so we do not needlessly force VSync queuing or 60fps/12Mbps WAN throttling.
 */
export function isLowLatencyRelay(routeType: string, link?: StreamLinkQuality | null): boolean {
  if (!routeType.trim().toLowerCase().startsWith("relay")) return false;
  if (isTcpOnlyTunnel(link?.tunnel)) return false;
  if (typeof link?.latencyMs !== "number" || !Number.isFinite(link.latencyMs) || link.latencyMs >= 15) {
    return false;
  }
  const loss = typeof link?.lossPercent === "number" && Number.isFinite(link.lossPercent) ? link.lossPercent : 0;
  return loss < 0.5;
}

export function isDegradedLink(routeType: string, link?: StreamLinkQuality | null): boolean {
  if (routeType.trim().toLowerCase().startsWith("relay") && !isLowLatencyRelay(routeType, link)) return true;
  if (isTcpOnlyTunnel(link?.tunnel)) return true;
  if (typeof link?.latencyMs === "number" && Number.isFinite(link.latencyMs) && link.latencyMs >= 60) {
    return true;
  }
  if (typeof link?.lossPercent === "number" && Number.isFinite(link.lossPercent) && link.lossPercent >= 1) {
    return true;
  }
  return false;
}

const RESOLUTION_RE = /^\d{3,4}x\d{3,4}$/;
const ALLOWED_FPS = [30, 60, 120, 144] as const;
const ALLOWED_CODECS = ["hevc", "av1", "h264"] as const;
const ALLOWED_DISPLAY_MODES: DisplayMode[] = ["windowed", "borderless", "fullscreen"];
const ALLOWED_RESOLUTION_MODES: ResolutionMode[] = ["follow_client", "follow_host", "fit_window", "fixed"];
const ALLOWED_STREAM_APPS: StreamAppTarget[] = ["Virtual Display", "Desktop"];
const ALLOWED_SYSTEM_KEY_MODES: SystemKeyCaptureMode[] = ["always", "fullscreen", "never"];
const ALLOWED_FULLSCREEN_HOTKEYS: FullscreenHotkeyPreset[] = ["ctrl_alt_f", "alt_enter", "ctrl_shift_f11"];

const MIN_BITRATE_MBPS = 4;
const MAX_BITRATE_MBPS = 100;
const MIN_PACKET_SIZE = 1024;
const MAX_PACKET_SIZE = 1392;
const MAX_TUNNEL_PACKET_SIZE = 1320;

function clampBitrate(raw: unknown): number {
  if (typeof raw !== "number" || !Number.isFinite(raw)) return DEFAULT_STREAM_PRESET.bitrateMbps;
  return Math.min(MAX_BITRATE_MBPS, Math.max(MIN_BITRATE_MBPS, Math.round(raw)));
}

function normalizePacketSize(raw: unknown): "auto" | number {
  if (raw === "auto" || raw === undefined || raw === null) return "auto";
  if (typeof raw !== "number" || !Number.isFinite(raw)) return "auto";
  const rounded = Math.round(raw);
  if (rounded < MIN_PACKET_SIZE || rounded > MAX_PACKET_SIZE) return "auto";
  return rounded;
}

function boolOr(raw: unknown, fallback: boolean): boolean {
  return typeof raw === "boolean" ? raw : fallback;
}

/**
 * Migrates legacy 4-field presets (`resolution` / `fps` / `bitrateMbps` /
 * `codec`) and fills every new stage-1 field with a safe default.
 */
export function normalizeStreamPreset(raw?: Partial<StreamPreset> | null): StreamPreset {
  const src = raw ?? {};
  const d = DEFAULT_STREAM_PRESET;

  const resolution =
    typeof src.resolution === "string" && RESOLUTION_RE.test(src.resolution)
      ? src.resolution
      : d.resolution;

  const fps = ALLOWED_FPS.includes(src.fps as (typeof ALLOWED_FPS)[number]) ? (src.fps as StreamPreset["fps"]) : d.fps;

  const codec = ALLOWED_CODECS.includes(src.codec as (typeof ALLOWED_CODECS)[number])
    ? (src.codec as StreamPreset["codec"])
    : d.codec;

  const resolutionMode = ALLOWED_RESOLUTION_MODES.includes(src.resolutionMode as ResolutionMode)
    ? (src.resolutionMode as ResolutionMode)
    : d.resolutionMode;

  const displayMode = ALLOWED_DISPLAY_MODES.includes(src.displayMode as DisplayMode)
    ? (src.displayMode as DisplayMode)
    : d.displayMode;

  const streamApp = ALLOWED_STREAM_APPS.includes(src.streamApp as StreamAppTarget)
    ? (src.streamApp as StreamAppTarget)
    : d.streamApp;

  const captureSystemKeys = ALLOWED_SYSTEM_KEY_MODES.includes(src.captureSystemKeys as SystemKeyCaptureMode)
    ? (src.captureSystemKeys as SystemKeyCaptureMode)
    : d.captureSystemKeys;

  const fullscreenHotkey = ALLOWED_FULLSCREEN_HOTKEYS.includes(src.fullscreenHotkey as FullscreenHotkeyPreset)
    ? (src.fullscreenHotkey as FullscreenHotkeyPreset)
    : d.fullscreenHotkey;

  return {
    resolution,
    resolutionMode,
    fps,
    bitrateMbps: clampBitrate(src.bitrateMbps),
    codec,
    displayMode,
    streamApp,
    muteHostAudio: boolOr(src.muteHostAudio, d.muteHostAudio),
    lowLatency: boolOr(src.lowLatency, d.lowLatency),
    adaptiveRelayCap: boolOr(src.adaptiveRelayCap, d.adaptiveRelayCap),
    yuv444: boolOr(src.yuv444, Boolean(d.yuv444)),
    absoluteMouse: boolOr(src.absoluteMouse, d.absoluteMouse),
    localCursor: boolOr(src.localCursor, Boolean(d.localCursor)),
    showPerfOverlay: boolOr(src.showPerfOverlay, d.showPerfOverlay),
    captureSystemKeys,
    packetSize: normalizePacketSize(src.packetSize),
    fullscreenHotkey,
  };
}

/**
 * Turns an arbitrary client-area size into an even-pixel resolution string that
 * hardware YUV420 encoders accept, clamped to sane streaming bounds.
 */
export function normalizeWindowResolution(width: number, height: number): string {
  const safeWidth = Number.isFinite(width) ? width : 1920;
  const safeHeight = Number.isFinite(height) ? height : 1080;
  const w = Math.floor(Math.min(3840, Math.max(800, safeWidth))) & ~1;
  const h = Math.floor(Math.min(2160, Math.max(600, safeHeight))) & ~1;
  return `${w}x${h}`;
}

/**
 * Picks the best host display for "follow host native resolution": prefers
 * the selected physical monitor, then primary physical monitor, then any valid monitor.
 */
export function pickHostNativeDisplay(
  displays: DisplayMonitorInfo[],
  selectedDisplayId?: string,
): DisplayMonitorInfo | null {
  const valid = displays.filter((d) => d && d.width > 0 && d.height > 0);
  if (valid.length === 0) return null;

  if (selectedDisplayId) {
    const selected = valid.find((d) => d.id === selectedDisplayId && !d.isVirtual);
    if (selected) return selected;
  }

  return (
    valid.find((d) => d.isPrimary && !d.isVirtual) ??
    valid.find((d) => !d.isVirtual) ??
    valid.find((d) => d.isPrimary) ??
    valid[0]
  );
}

/**
 * Resolves effective stream resolution and stream source based on UU-Remote-style
 * resolution mode (`follow_client`, `follow_host`, `fit_window`, `fixed`).
 */
export function resolveTargetResolution(
  mode: ResolutionMode,
  fallbackResolution: string,
  ctx: {
    clientSize?: { width: number; height: number } | null;
    hostDisplays?: DisplayMonitorInfo[];
    selectedDisplayId?: string;
    windowRect?: WindowRect | null;
    availableApps?: string[];
    currentStreamApp?: StreamAppTarget;
    targetFps?: number;
  },
): { resolution: string; streamApp: StreamAppTarget } {
  const preferVirtual = (): StreamAppTarget => {
    if (ctx.availableApps && ctx.availableApps.length > 0) {
      return ctx.availableApps.some((a) => a.trim().toLowerCase() === "virtual display")
        ? "Virtual Display"
        : "Desktop";
    }
    return ctx.currentStreamApp ?? "Virtual Display";
  };

  if (mode === "follow_client") {
    const cs = ctx.clientSize;
    if (cs && Number.isFinite(cs.width) && cs.width > 0 && Number.isFinite(cs.height) && cs.height > 0) {
      const normalizedClient = normalizeWindowResolution(cs.width, cs.height);
      const native = pickHostNativeDisplay(ctx.hostDisplays ?? [], ctx.selectedDisplayId);
      const hostMatchesClient =
        native !== null && normalizeWindowResolution(native.width, native.height) === normalizedClient;
      const hostRefreshSufficient =
        native !== null &&
        (!native.refreshHz || !ctx.targetFps || native.refreshHz + 5 >= ctx.targetFps);
      return {
        resolution: normalizedClient,
        streamApp: hostMatchesClient && hostRefreshSufficient ? "Desktop" : preferVirtual(),
      };
    }
    return { resolution: fallbackResolution, streamApp: preferVirtual() };
  }

  if (mode === "follow_host") {
    const native = pickHostNativeDisplay(ctx.hostDisplays ?? [], ctx.selectedDisplayId);
    return {
      resolution: native ? normalizeWindowResolution(native.width, native.height) : fallbackResolution,
      streamApp: "Desktop",
    };
  }

  if (mode === "fit_window") {
    const rect = ctx.windowRect;
    if (rect) {
      const w = rect.clientWidth > 0 ? rect.clientWidth : rect.width - 16;
      const h = rect.clientHeight > 0 ? rect.clientHeight : rect.height - 39;
      return {
        resolution: normalizeWindowResolution(w, h),
        streamApp: preferVirtual(),
      };
    }
    return { resolution: fallbackResolution, streamApp: preferVirtual() };
  }

  return {
    resolution: fallbackResolution,
    streamApp: ctx.currentStreamApp ?? "Virtual Display",
  };
}

/**
 * Configures SDL2 environment variables so the local client IME does not
 * hijack text input, relative mouse scaling/warp stay 1:1 on Windows DPI,
 * and focus loss does not minimize full-screen sessions.
 */
export function buildMoonlightSpawnEnv(baseEnv?: NodeJS.ProcessEnv): NodeJS.ProcessEnv {
  return {
    ...(baseEnv ?? process.env),
    SDL_IME_SHOW_UI: "0",
    SDL_IME_IMPLEMENTED_UI: "composition,candidates",
    SDL_MOUSE_RELATIVE_SCALING: "0",
    SDL_MOUSE_RELATIVE_SYSTEM_SCALE: "0",
    SDL_MOUSE_RELATIVE_MODE_WARP: "0",
    SDL_MOUSE_AUTO_CAPTURE: "1",
    SDL_MOUSE_FOCUS_CLICKTHROUGH: "1",
    SDL_WINDOWS_DPI_AWARENESS: "permonitorv2",
    SDL_TIMER_RESOLUTION: "1",
    SDL_VIDEO_MINIMIZE_ON_FOCUS_LOSS: "0",
  };
}

/**
 * Resolves the UDP payload size passed to Moonlight:
 * - Direct physical LAN (`lan_direct`, Ethernet/Wi-Fi MTU 1500): 1392 bytes
 *   (Moonlight native zero-fragmentation LAN payload).
 * - Healthy EasyTier tunnel (Wintun MTU 1360): 1240 bytes (`1240 + 28 IP/UDP +
 *   ~16 RTP/NV = 1284 < 1360`), eliminating IP fragmentation while cutting
 *   UDP packets-per-second and tunnel encryption overhead vs 1024 bytes.
 * - Degraded / relay / TCP / lossy links: 1024 bytes (Moonlight 6.2.0 CLI minimum).
 */
export function resolvePacketSize(
  preset: StreamPreset,
  routeType: string,
  link?: StreamLinkQuality | null,
): number {
  const normalizedRoute = routeType.trim().toLowerCase();
  const isLanDirect = normalizedRoute === "lan_direct";
  const isIpv6Direct = normalizedRoute === "ipv6_direct";
  const ceiling = isLanDirect ? MAX_PACKET_SIZE : isIpv6Direct ? 1184 : MAX_TUNNEL_PACKET_SIZE;
  if (typeof preset.packetSize === "number" && Number.isFinite(preset.packetSize)) {
    return Math.min(ceiling, Math.max(MIN_PACKET_SIZE, Math.round(preset.packetSize)));
  }
  if (isLanDirect) return 1392;
  if (isIpv6Direct) return isDegradedLink(routeType, link) ? 1024 : 1184;
  return isDegradedLink(routeType, link) ? 1024 : 1240;
}

/**
 * Returns true if `ip` is a global unicast IPv6 literal (`2000::/3`), rejecting
 * loopback (`::1`), link-local (`fe80::`), ULA (`fc00::/7`), multicast (`ff00::`),
 * IPv4-mapped (`::ffff:`), and zone-scoped strings (`%...`).
 */
export function isGlobalUnicastIpv6(ip: string): boolean {
  const raw = String(ip || "").trim().replace(/^\[|\]$/g, "");
  if (!raw || raw.includes("%") || raw.includes(".") || !raw.includes(":")) return false;
  if (!/^[0-9a-f:]+$/i.test(raw)) return false;
  const doubleColons = raw.split("::").length - 1;
  if (doubleColons > 1) return false;
  const groups = raw.split(":");
  if (doubleColons === 0 && groups.length !== 8) return false;
  if (doubleColons === 1 && groups.length > 8) return false;
  const first = groups[0];
  if (!first || first.length > 4) return false;
  const firstHex = Number.parseInt(first, 16);
  if (!Number.isFinite(firstHex)) return false;
  return firstHex >= 0x2000 && firstHex <= 0x3fff;
}

/**
 * Selects global unicast IPv6 candidates for direct cross-network bypass when
 * BOTH the client and the remote host hold at least one global unicast IPv6.
 */
export function pickDirectIpv6Candidates(
  localIpv6Ips: readonly string[],
  remoteIpv6Ips: readonly string[],
): string[] {
  const localValid = new Set(
    localIpv6Ips
      .map((ip) => String(ip || "").trim().toLowerCase())
      .filter((ip) => isGlobalUnicastIpv6(ip)),
  );
  if (localValid.size === 0) return [];

  const matched: string[] = [];
  const seen = new Set<string>();
  for (const raw of remoteIpv6Ips) {
    const ip = String(raw || "").trim().replace(/^\[|\]$/g, "");
    const key = ip.toLowerCase();
    if (!ip || seen.has(key) || localValid.has(key) || !isGlobalUnicastIpv6(ip)) continue;
    seen.add(key);
    matched.push(ip);
  }
  return matched;
}

function parseIpv4ToUint32(ip: string): number | null {
  const parts = String(ip || "").trim().split(".");
  if (parts.length !== 4) return null;
  let value = 0;
  for (const part of parts) {
    if (!/^\d{1,3}$/.test(part)) return null;
    const n = Number(part);
    if (n < 0 || n > 255) return null;
    value = ((value << 8) | n) >>> 0;
  }
  return value;
}

function parseCidrMask(cidr: string): { network: number; mask: number } | null {
  const [base, prefixRaw] = String(cidr || "").trim().split("/");
  const baseInt = parseIpv4ToUint32(base);
  const prefix = Number(prefixRaw);
  if (baseInt === null || !Number.isInteger(prefix) || prefix < 0 || prefix > 32) return null;
  const mask = prefix === 0 ? 0 : (0xffffffff << (32 - prefix)) >>> 0;
  return { network: (baseInt & mask) >>> 0, mask };
}

/**
 * Returns true if `ip` is a routable RFC1918 private LAN IPv4 address outside
 * SilkWarp's virtual mesh CIDR (`10.144.0.0/24` by default).
 */
export function isPrivateLanIpv4(ip: string, meshCidr = "10.144.0.0/24"): boolean {
  const v = parseIpv4ToUint32(ip);
  if (v === null) return false;
  const a = (v >>> 24) & 0xff;
  const b = (v >>> 16) & 0xff;
  const isRfc1918 =
    a === 10 ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168);
  if (!isRfc1918) return false;
  const mesh = parseCidrMask(meshCidr);
  if (mesh && ((v & mesh.mask) >>> 0) === mesh.network) {
    return false;
  }
  return true;
}

/**
 * Selects remote LAN IPv4 candidates that share an exact IPv4 subnet with at
 * least one local physical interface, avoiding needless LAN probes over WAN.
 */
export function pickSameSubnetLanCandidates(
  localInterfaces: readonly { address: string; netmask: string }[],
  remoteLanIps: readonly string[],
  meshCidr = "10.144.0.0/24",
): string[] {
  const localNets: Array<{ addr: number; net: number; mask: number }> = [];
  for (const nic of localInterfaces) {
    if (!isPrivateLanIpv4(nic.address, meshCidr)) continue;
    const addr = parseIpv4ToUint32(nic.address);
    const mask = parseIpv4ToUint32(nic.netmask);
    if (addr === null || mask === null || mask === 0) continue;
    localNets.push({ addr, net: (addr & mask) >>> 0, mask });
  }
  if (localNets.length === 0) return [];

  const matched: string[] = [];
  const seen = new Set<string>();
  for (const raw of remoteLanIps) {
    const ip = String(raw || "").trim();
    if (!ip || seen.has(ip) || !isPrivateLanIpv4(ip, meshCidr)) continue;
    const remoteInt = parseIpv4ToUint32(ip);
    if (remoteInt === null) continue;
    const sameSubnet = localNets.some(
      (local) => remoteInt !== local.addr && ((remoteInt & local.mask) >>> 0) === local.net,
    );
    if (sameSubnet) {
      seen.add(ip);
      matched.push(ip);
    }
  }
  return matched;
}

/**
 * Computes effective stream bitrate/FPS while NEVER downgrading resolution:
 * - Applies emergency `recoveryBitrateCapMbps` if provided after black-screen retry
 * - Respects `adaptiveRelayCap: false` for all passive WAN/relay caps
 * - Trims >60 FPS when display <=65 Hz or on relay / TCP fallback
 * - Caps WAN relay / TCP / lossy bitrate (10/12/18 Mbps for 1080p/2K/4K, scaled
 *   by 0.75 on >=2% loss) so home upload pipes never drop 2K keyframes.
 */
export function computeEffectivePreset(
  preset: StreamPreset,
  routeType: string,
  link?: StreamLinkQuality | null,
): StreamPreset {
  let bitrateMbps = preset.bitrateMbps;
  const hasRecoveryCap =
    typeof link?.recoveryBitrateCapMbps === "number" && Number.isFinite(link.recoveryBitrateCapMbps);
  if (hasRecoveryCap) {
    const recoveryCap = clampBitrate(link.recoveryBitrateCapMbps);
    bitrateMbps = Math.min(bitrateMbps, recoveryCap);
  }

  if (!preset.adaptiveRelayCap) {
    return {
      ...preset,
      bitrateMbps,
      yuv444: hasRecoveryCap ? false : Boolean(preset.yuv444),
    };
  }

  const tcpOnly = isTcpOnlyTunnel(link?.tunnel);
  const isRelay = routeType.trim().toLowerCase().startsWith("relay");
  const wanRelay = isRelay && !isLowLatencyRelay(routeType, link);
  const loss = typeof link?.lossPercent === "number" && Number.isFinite(link.lossPercent) ? link.lossPercent : 0;
  const hasDisplayHz =
    typeof link?.clientRefreshHz === "number" &&
    Number.isFinite(link.clientRefreshHz) &&
    link.clientRefreshHz > 0;
  const displayCadenceCap = hasDisplayHz
    ? pickOptimalFpsForDisplay(link?.clientRefreshHz, preset.fps)
    : preset.fps;

  let fps: StreamPreset["fps"] = preset.fps;
  if (hasDisplayHz && displayCadenceCap < fps) {
    fps = displayCadenceCap;
  }
  if ((wanRelay || tcpOnly) && fps > 60) {
    fps = 60;
  }

  if (wanRelay || tcpOnly || loss >= 2) {
    const m = /^(\d{3,4})x(\d{3,4})$/.exec(preset.resolution);
    const pixels = m ? Number(m[1]) * Number(m[2]) : 2560 * 1440;
    let ceiling = pixels <= 1920 * 1080 ? 10 : pixels <= 2560 * 1440 ? 12 : 18;
    if (loss >= 2) {
      ceiling = Math.max(pixels <= 1920 * 1080 ? 6 : 8, Math.round(ceiling * 0.75));
    }
    bitrateMbps = Math.min(bitrateMbps, ceiling);
  }

  const yuv444 =
    Boolean(preset.yuv444) && !wanRelay && !tcpOnly && loss < 2 && !hasRecoveryCap;

  return {
    ...preset,
    fps,
    bitrateMbps,
    yuv444,
  };
}

/**
 * Picks the remote app to stream. `Virtual Display` is preferred when the host
 * advertises it; an empty list (probe failed) or a host without the app safely
 * falls back to the physical desktop so a connection is never blocked.
 */
export function resolveStreamAppTarget(preferred: StreamAppTarget, availableApps: string[]): StreamAppTarget {
  if (preferred === "Desktop") return "Desktop";
  if (availableApps.some((a) => a.trim().toLowerCase() === "virtual display")) {
    return "Virtual Display";
  }
  return "Desktop";
}

/**
 * Builds the full Moonlight CLI argument vector. All `--option` flags come
 * first, followed by the `stream <meshIp> <app>` verb tail.
 */
export function buildMoonlightStreamArgs(
  meshIp: string,
  preset: StreamPreset,
  routeType: string,
  resolvedApp: StreamAppTarget,
  link?: StreamLinkQuality | null,
): string[] {
  const effective = computeEffectivePreset(preset, routeType, link);
  const packetSize = resolvePacketSize(effective, routeType, link);
  const useVSyncPacing = shouldUseVSyncPacing(effective, routeType, link);
  const codecMap: Record<StreamPreset["codec"], string> = {
    hevc: "HEVC",
    av1: "AV1",
    h264: "H.264",
  };

  const args: string[] = [
    "--resolution",
    effective.resolution,
    "--fps",
    String(effective.fps),
    "--bitrate",
    String(effective.bitrateMbps * 1000),
    "--video-codec",
    codecMap[effective.codec] || "HEVC",
    "--packet-size",
    String(packetSize),
    "--display-mode",
    effective.displayMode,
    "--audio-config",
    "stereo",
    "--no-hdr",
    effective.yuv444 ? "--yuv444" : "--no-yuv444",
    "--keep-awake",
    "--capture-system-keys",
    effective.captureSystemKeys,
    effective.absoluteMouse ? "--absolute-mouse" : "--no-absolute-mouse",
    effective.muteHostAudio ? "--no-audio-on-host" : "--audio-on-host",
    effective.showPerfOverlay ? "--performance-overlay" : "--no-performance-overlay",
  ];

  if (useVSyncPacing) {
    args.push("--vsync", "--frame-pacing", "--no-game-optimization", "--video-decoder", "auto");
  } else {
    args.push(
      "--no-vsync",
      "--no-frame-pacing",
      "--no-game-optimization",
      "--video-decoder",
      "auto",
    );
  }

  args.push("stream", meshIp, resolvedApp);
  return args;
}
