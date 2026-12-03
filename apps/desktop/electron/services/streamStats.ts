import fs from "node:fs";
import path from "node:path";

/**
 * Moonlight session statistics.
 *
 * When a stream ends gracefully Moonlight writes a "Global video stats" block to
 * stderr (frame rates, network/jitter frame drops, network latency, decode and
 * render time). These helpers parse that block, grade the session, and append a
 * sanitized record (no IP addresses) to a local JSONL log, so tuning decisions
 * can be based on measured numbers.
 *
 * IMPORTANT: no `electron` import so unit tests can load the compiled module.
 */

export interface MoonlightVideoStats {
  incomingFps: number | null;
  decodedFps: number | null;
  renderedFps: number | null;
  hostLatencyMinMs: number | null;
  hostLatencyMaxMs: number | null;
  hostLatencyAvgMs: number | null;
  networkDropPercent: number | null;
  jitterDropPercent: number | null;
  networkLatencyMs: number | null;
  networkLatencyVarianceMs: number | null;
  decodeMs: number | null;
  queueDelayMs: number | null;
  renderMs: number | null;
}

const GLOBAL_STATS_MARKER = /Global video stats/i;

const NUM = "(-?\\d+(?:\\.\\d+)?)";
const SINGLE_VALUE_PATTERNS: Array<[keyof MoonlightVideoStats, RegExp]> = [
  ["incomingFps", new RegExp(`Incoming frame rate from network:\\s*${NUM}`, "i")],
  ["decodedFps", new RegExp(`Decoding frame rate:\\s*${NUM}`, "i")],
  ["renderedFps", new RegExp(`Rendering frame rate:\\s*${NUM}`, "i")],
  ["networkDropPercent", new RegExp(`Frames dropped by your network connection:\\s*${NUM}`, "i")],
  ["jitterDropPercent", new RegExp(`Frames dropped due to network jitter:\\s*${NUM}`, "i")],
  ["decodeMs", new RegExp(`Average decoding time:\\s*${NUM}`, "i")],
  ["queueDelayMs", new RegExp(`Average frame queue delay:\\s*${NUM}`, "i")],
  ["renderMs", new RegExp(`Average rendering time[^:]*:\\s*${NUM}`, "i")],
];
const HOST_LATENCY_PATTERN = new RegExp(`Host processing latency min/max/average:\\s*${NUM}/${NUM}/${NUM}`, "i");
const NETWORK_LATENCY_PATTERN = new RegExp(`Average network latency:\\s*${NUM}\\s*ms(?:\\s*\\(variance:\\s*${NUM}\\s*ms\\))?`, "i");

function emptyStats(): MoonlightVideoStats {
  return {
    incomingFps: null,
    decodedFps: null,
    renderedFps: null,
    hostLatencyMinMs: null,
    hostLatencyMaxMs: null,
    hostLatencyAvgMs: null,
    networkDropPercent: null,
    jitterDropPercent: null,
    networkLatencyMs: null,
    networkLatencyVarianceMs: null,
    decodeMs: null,
    queueDelayMs: null,
    renderMs: null,
  };
}

function toNumber(raw: string | undefined): number | null {
  if (raw === undefined) return null;
  const value = Number.parseFloat(raw);
  return Number.isFinite(value) ? value : null;
}

/**
 * Collects Moonlight stderr lines and extracts the final "Global video stats"
 * block. Values are only accepted after the marker line, so unrelated log lines
 * can never be misread as statistics.
 */
export class MoonlightStatsCollector {
  private seenMarker = false;
  private fields = 0;
  private stats: MoonlightVideoStats = emptyStats();

  push(line: string): void {
    const text = String(line || "");
    if (!text) return;
    if (GLOBAL_STATS_MARKER.test(text)) {
      // A later block supersedes an earlier one (e.g. decoder re-created mid-stream).
      this.seenMarker = true;
      this.fields = 0;
      this.stats = emptyStats();
      return;
    }
    if (!this.seenMarker) return;

    for (const [key, pattern] of SINGLE_VALUE_PATTERNS) {
      const match = pattern.exec(text);
      if (match) {
        this.stats[key] = toNumber(match[1]);
        this.fields += 1;
        return;
      }
    }
    const host = HOST_LATENCY_PATTERN.exec(text);
    if (host) {
      this.stats.hostLatencyMinMs = toNumber(host[1]);
      this.stats.hostLatencyMaxMs = toNumber(host[2]);
      this.stats.hostLatencyAvgMs = toNumber(host[3]);
      this.fields += 1;
      return;
    }
    const net = NETWORK_LATENCY_PATTERN.exec(text);
    if (net) {
      this.stats.networkLatencyMs = toNumber(net[1]);
      this.stats.networkLatencyVarianceMs = toNumber(net[2]);
      this.fields += 1;
    }
  }

  result(): MoonlightVideoStats | null {
    return this.seenMarker && this.fields > 0 ? { ...this.stats } : null;
  }
}

/**
 * Splits a chunked stream into complete lines. stderr `data` events do not
 * respect line boundaries, so a line can arrive in two chunks.
 */
export class LineSplitter {
  private pending = "";

  push(chunk: string): string[] {
    const text = this.pending + chunk;
    const parts = text.split(/\r?\n/);
    this.pending = parts.pop() ?? "";
    if (this.pending.length > 8192) {
      parts.push(this.pending);
      this.pending = "";
    }
    return parts.map((l) => l.trim()).filter(Boolean);
  }

  flush(): string[] {
    const rest = this.pending.trim();
    this.pending = "";
    return rest ? [rest] : [];
  }
}

export type StreamQualityLevel = "good" | "fair" | "poor";

export interface StreamQualityAssessment {
  level: StreamQualityLevel;
  reasons: string[];
  hint: string;
}

/**
 * Grades a finished session and names the dominant bottleneck. Order matters:
 * the first matching cause supplies the hint because it is the most likely
 * root cause (network loss, then jitter, then client decode, then latency
 * variance). A low host frame rate is listed last and never lowers the level.
 */
export function assessStreamQuality(
  stats: MoonlightVideoStats,
  ctx: { targetFps: number },
): StreamQualityAssessment {
  const reasons: string[] = [];
  const hints: string[] = [];
  let poor = false;
  let fair = false;

  const netDrop = stats.networkDropPercent ?? 0;
  if (netDrop >= 0.5) {
    reasons.push(`网络丢包掉帧 ${netDrop.toFixed(1)}%`);
    hints.push("码率可能超过链路上行带宽：在会话栏把「码率」降到 10–15 Mbps，或让主机改用有线网络。");
    if (netDrop >= 2) poor = true;
    else fair = true;
  }

  const jitterDrop = stats.jitterDropPercent ?? 0;
  if (jitterDrop >= 1) {
    reasons.push(`网络抖动掉帧 ${jitterDrop.toFixed(1)}%`);
    hints.push("链路抖动偏大：在会话栏关闭「极速低延迟」，改用垂直同步 + 帧调度的流畅优先模式。");
    if (jitterDrop >= 3) poor = true;
    else fair = true;
  }

  // Decode time only hurts when it eats into the per-frame budget of the target rate.
  const target = ctx.targetFps > 0 ? ctx.targetFps : 60;
  const frameBudgetMs = 1000 / target;
  const decode = stats.decodeMs;
  if (decode !== null && decode >= Math.max(4, frameBudgetMs * 0.5)) {
    reasons.push(`本机解码 ${decode.toFixed(1)} ms`);
    hints.push("本机解码跟不上目标帧率：改用 HEVC 或 H.264，或降低分辨率/帧率。");
    if (decode >= frameBudgetMs * 0.9) poor = true;
    else fair = true;
  }

  const hostAvg = stats.hostLatencyAvgMs;
  const hostMax = stats.hostLatencyMaxMs;
  if ((hostAvg !== null && hostAvg >= 15) || (hostMax !== null && hostMax >= 45)) {
    if (hostAvg !== null && hostAvg >= 15) {
      reasons.push(`主机编码延迟 ${hostAvg.toFixed(0)} ms`);
    } else if (hostMax !== null) {
      reasons.push(`主机编码峰值 ${hostMax.toFixed(0)} ms`);
    }
    hints.push(
      "被控端采集/编码延迟偏高（易导致鼠标发黏）：请将双方升级到最新版以应用低延迟编码参数，或切换「物理桌面」避免虚拟屏跨显卡开销。",
    );
    if ((hostAvg !== null && hostAvg >= 25) || (hostMax !== null && hostMax >= 65)) poor = true;
    else fair = true;
  }

  const variance = stats.networkLatencyVarianceMs;
  if (variance !== null && variance >= 10) {
    reasons.push(`网络延迟波动 ±${variance.toFixed(0)} ms`);
    hints.push("网络延迟波动大：优先检查 Wi-Fi 信号，或在路由器开启 IPv6 以争取直连。");
    fair = true;
  }

  // Apollo captures at a variable frame rate, so a static desktop legitimately
  // sends far fewer frames than the target. Report it, but never grade on it.
  const incoming = stats.incomingFps;
  if (incoming !== null && incoming > 0 && incoming < target * 0.7) {
    reasons.push(`主机出帧 ${incoming.toFixed(0)}/${target} FPS`);
    hints.push(
      "主机出帧低于目标帧率：画面静止时属正常；若画面运动时也卡顿，检查主机显卡负载，或关闭主机上同时运行的其他远控软件。",
    );
  }

  return {
    level: poor ? "poor" : fair ? "fair" : "good",
    reasons,
    hint: hints[0] ?? "",
  };
}

export type StreamExitReason = "app_stopped" | "user_closed" | "unexpected";

export interface StreamSessionRecord {
  version: 1;
  endedAt: string;
  deviceId: string;
  deviceName: string;
  durationSec: number;
  exitReason: StreamExitReason;
  exitCode: number | null;
  route: { type: string; tunnel: string; latencyMs: number | null; lossPercent: number | null };
  config: {
    resolution: string;
    fps: number;
    bitrateMbps: number;
    codec: string;
    yuv444: boolean;
    displayMode: string;
    app: string;
    packetSize: number;
    vsyncPacing: boolean;
  };
  stats: MoonlightVideoStats | null;
  quality: StreamQualityAssessment | null;
}

/** Compact per-device summary persisted in app state and shown on device cards. */
export interface StreamQualitySummary {
  recordedAt: number;
  durationSec: number;
  level: StreamQualityLevel;
  reasons: string[];
  hint: string;
  routeType: string;
  resolution: string;
  fps: number;
  bitrateMbps: number;
  codec: string;
  vsyncPacing: boolean;
  renderedFps: number | null;
  networkDropPercent: number | null;
  jitterDropPercent: number | null;
  networkLatencyMs: number | null;
  decodeMs: number | null;
  renderMs: number | null;
  hostLatencyAvgMs?: number | null;
}

/** Sessions shorter than this are reload blips, not representative quality. */
export const MIN_SUMMARY_DURATION_SEC = 15;

export function summarizeSessionRecord(record: StreamSessionRecord, now = Date.now()): StreamQualitySummary | null {
  if (!record.stats || !record.quality || record.durationSec < MIN_SUMMARY_DURATION_SEC) return null;
  return {
    recordedAt: now,
    durationSec: record.durationSec,
    level: record.quality.level,
    reasons: record.quality.reasons.slice(0, 4),
    hint: record.quality.hint,
    routeType: record.route.type,
    resolution: record.config.resolution,
    fps: record.config.fps,
    bitrateMbps: record.config.bitrateMbps,
    codec: record.config.codec,
    vsyncPacing: record.config.vsyncPacing,
    renderedFps: record.stats.renderedFps,
    networkDropPercent: record.stats.networkDropPercent,
    jitterDropPercent: record.stats.jitterDropPercent,
    networkLatencyMs: record.stats.networkLatencyMs,
    decodeMs: record.stats.decodeMs,
    renderMs: record.stats.renderMs,
    hostLatencyAvgMs: record.stats.hostLatencyAvgMs,
  };
}

export const STREAM_LOG_FILENAME = "stream-sessions.jsonl";
const STREAM_LOG_MAX_BYTES = 512 * 1024;

/**
 * Appends one JSON line to `<dir>/stream-sessions.jsonl`. When the file grows
 * past `maxBytes`, only the newest half of the lines is kept. Never throws.
 */
export function appendSessionRecord(
  dir: string,
  record: StreamSessionRecord,
  maxBytes = STREAM_LOG_MAX_BYTES,
): string | null {
  try {
    fs.mkdirSync(dir, { recursive: true });
    const file = path.join(dir, STREAM_LOG_FILENAME);
    fs.appendFileSync(file, `${JSON.stringify(record)}\n`, { encoding: "utf-8", mode: 0o600 });
    if (fs.statSync(file).size > maxBytes) {
      const lines = fs.readFileSync(file, "utf-8").split("\n").filter(Boolean);
      const keep = lines.slice(Math.floor(lines.length / 2));
      fs.writeFileSync(file, `${keep.join("\n")}\n`, { encoding: "utf-8", mode: 0o600 });
    }
    return file;
  } catch {
    return null;
  }
}

export interface LiveDiagnosticsSnapshot {
  decoderName: string;
  softwareDecoder: boolean;
  activeCodec: string;
  networkWarnings: number;
  lastWarningAt?: number;
  localCursorShown: boolean;
}

/**
 * Lightweight real-time stderr observer for a running Moonlight session.
 * Surfaces active hardware/software decoder choice, local-cursor toggle state,
 * and live network warnings without polling or adding IPC noise unless a
 * displayed field changes.
 */
export class LiveStreamDiagnosticsParser {
  private decoderName = "硬解自动";
  private softwareDecoder = false;
  private activeCodec: string;
  private networkWarnings = 0;
  private lastWarningAt = 0;
  private localCursorShown = false;

  constructor(initialCodec = "HEVC") {
    this.activeCodec = initialCodec;
  }

  push(line: string): boolean {
    const text = String(line || "");
    if (!text) return false;
    let changed = false;

    if (/Using software decoding|software video decoder|falling back to software/i.test(text)) {
      if (!this.softwareDecoder || this.decoderName !== "软件解码") {
        this.softwareDecoder = true;
        this.decoderName = "软件解码";
        changed = true;
      }
    } else if (/Using D3D11VA accelerated renderer|D3D11VA/i.test(text) && !/Failed to initialize D3D11VA/i.test(text)) {
      if (this.decoderName !== "D3D11VA 硬解" || this.softwareDecoder) {
        this.decoderName = "D3D11VA 硬解";
        this.softwareDecoder = false;
        changed = true;
      }
    } else if (/Using DXVA2 accelerated renderer|DXVA2/i.test(text) && !/Failed to allocate DXVA2/i.test(text)) {
      if (this.decoderName !== "DXVA2 硬解" || this.softwareDecoder) {
        this.decoderName = "DXVA2 硬解";
        this.softwareDecoder = false;
        changed = true;
      }
    } else if (/Using CUDA|NVDEC/i.test(text)) {
      if (this.decoderName !== "NVDEC 硬解" || this.softwareDecoder) {
        this.decoderName = "NVDEC 硬解";
        this.softwareDecoder = false;
        changed = true;
      }
    } else if (/Using Vulkan|Vulkan video/i.test(text)) {
      if (this.decoderName !== "Vulkan 硬解" || this.softwareDecoder) {
        this.decoderName = "Vulkan 硬解";
        this.softwareDecoder = false;
        changed = true;
      }
    }

    if (/\bAV1\b/i.test(text) && /codec|stream|video/i.test(text)) {
      if (this.activeCodec !== "AV1") {
        this.activeCodec = "AV1";
        changed = true;
      }
    } else if (/\bHEVC\b|\bH\.?265\b/i.test(text) && /codec|stream|video/i.test(text)) {
      if (this.activeCodec !== "HEVC") {
        this.activeCodec = "HEVC";
        changed = true;
      }
    } else if (/\bH\.?264\b|\bAVC\b/i.test(text) && /codec|stream|video/i.test(text)) {
      if (this.activeCodec !== "H.264") {
        this.activeCodec = "H.264";
        changed = true;
      }
    }

    if (/Slow connection to PC|Poor connection to PC|Reduce your bitrate/i.test(text)) {
      this.networkWarnings += 1;
      this.lastWarningAt = Date.now();
      changed = true;
    }

    if (/Detected show mouse combo/i.test(text)) {
      this.localCursorShown = !this.localCursorShown;
      changed = true;
    }

    return changed;
  }

  snapshot(): LiveDiagnosticsSnapshot {
    return {
      decoderName: this.decoderName,
      softwareDecoder: this.softwareDecoder,
      activeCodec: this.activeCodec,
      networkWarnings: this.networkWarnings,
      ...(this.lastWarningAt > 0 ? { lastWarningAt: this.lastWarningAt } : {}),
      localCursorShown: this.localCursorShown,
    };
  }
}
