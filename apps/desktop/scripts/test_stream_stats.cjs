"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const {
  LineSplitter,
  LiveStreamDiagnosticsParser,
  MIN_SUMMARY_DURATION_SEC,
  MoonlightStatsCollector,
  STREAM_LOG_FILENAME,
  appendSessionRecord,
  assessStreamQuality,
  summarizeSessionRecord,
} = require("../dist-electron/services/streamStats.js");

// moonlight-qt logs the "Global video stats" title as one line and the stats
// body as a second log call with embedded newlines, so only the first body
// line carries the timestamp prefix.
const GLOBAL_BLOCK = [
  "00:05:12 - SDL Info (0): Global video stats",
  "00:05:12 - SDL Info (0): ----------------------------------------------------------",
  "Video stream: 2560x1440 120.00 FPS (Codec: H.265)",
  "Incoming frame rate from network: 118.40 FPS",
  "Decoding frame rate: 118.20 FPS",
  "Rendering frame rate: 117.90 FPS",
  "Host processing latency min/max/average: 2.1/9.8/4.3 ms",
  "Frames dropped by your network connection: 0.35%",
  "Frames dropped due to network jitter: 0.10%",
  "Average network latency: 14 ms (variance: 2 ms)",
  "Average decoding time: 2.45 ms",
  "Average frame queue delay: 0.80 ms",
  "Average rendering time (including monitor V-sync latency): 4.10 ms",
];

function collect(lines) {
  const collector = new MoonlightStatsCollector();
  for (const line of lines) collector.push(line);
  return collector.result();
}

function cleanStats(overrides = {}) {
  return {
    incomingFps: 60,
    decodedFps: 60,
    renderedFps: 60,
    hostLatencyMinMs: 2,
    hostLatencyMaxMs: 6,
    hostLatencyAvgMs: 3,
    networkDropPercent: 0,
    jitterDropPercent: 0,
    networkLatencyMs: 12,
    networkLatencyVarianceMs: 2,
    decodeMs: 2,
    queueDelayMs: 0.5,
    renderMs: 3,
    ...overrides,
  };
}

function sessionRecord(overrides = {}) {
  const stats = cleanStats({ networkDropPercent: 1 });
  return {
    version: 1,
    endedAt: "2026-12-01T08:00:00.000Z",
    deviceId: "dev-01",
    deviceName: "Test Host",
    durationSec: 120,
    exitReason: "app_stopped",
    exitCode: 0,
    route: { type: "p2p", tunnel: "udp", latencyMs: 12, lossPercent: 0 },
    config: {
      resolution: "2560x1440",
      fps: 60,
      bitrateMbps: 20,
      codec: "hevc",
      yuv444: false,
      displayMode: "windowed",
      app: "Desktop",
      packetSize: 1200,
      vsyncPacing: false,
    },
    stats,
    quality: assessStreamQuality(stats, { targetFps: 60 }),
    ...overrides,
  };
}

test("MoonlightStatsCollector: parses the Global video stats block", () => {
  const stats = collect(["00:00:01 - SDL Info (0): Received first video packet", ...GLOBAL_BLOCK]);
  assert.deepEqual(stats, {
    incomingFps: 118.4,
    decodedFps: 118.2,
    renderedFps: 117.9,
    hostLatencyMinMs: 2.1,
    hostLatencyMaxMs: 9.8,
    hostLatencyAvgMs: 4.3,
    networkDropPercent: 0.35,
    jitterDropPercent: 0.1,
    networkLatencyMs: 14,
    networkLatencyVarianceMs: 2,
    decodeMs: 2.45,
    queueDelayMs: 0.8,
    renderMs: 4.1,
  });
});

test("MoonlightStatsCollector: needs the marker and ignores stat-like lines before it", () => {
  assert.equal(collect(GLOBAL_BLOCK.slice(1)), null);
  assert.equal(collect(["Global video stats"]), null);
  const stats = collect([
    "Frames dropped by your network connection: 50.00%",
    "Global video stats",
    "Frames dropped by your network connection: 1.25%",
  ]);
  assert.equal(stats.networkDropPercent, 1.25);
  assert.equal(stats.decodeMs, null);
});

test("MoonlightStatsCollector: a later block replaces an earlier one", () => {
  const stats = collect([...GLOBAL_BLOCK, "Global video stats", "Average decoding time: 7.50 ms"]);
  assert.equal(stats.decodeMs, 7.5);
  assert.equal(stats.incomingFps, null);
});

test("MoonlightStatsCollector: 'Average network latency: N/A' leaves latency unset", () => {
  const stats = collect(["Global video stats", "Average network latency: N/A", "Average decoding time: 1.00 ms"]);
  assert.equal(stats.networkLatencyMs, null);
  assert.equal(stats.networkLatencyVarianceMs, null);
  assert.equal(stats.decodeMs, 1);
});

test("LineSplitter: joins lines split across chunks and handles CRLF", () => {
  const splitter = new LineSplitter();
  assert.deepEqual(splitter.push("Global video st"), []);
  assert.deepEqual(splitter.push("ats\r\nAverage decoding"), ["Global video stats"]);
  assert.deepEqual(splitter.push(" time: 2.00 ms\r\n\r\npartial"), ["Average decoding time: 2.00 ms"]);
  assert.deepEqual(splitter.flush(), ["partial"]);
  assert.deepEqual(splitter.flush(), []);
});

test("LineSplitter: releases an unterminated line once it passes 8 KiB", () => {
  const splitter = new LineSplitter();
  const out = splitter.push("x".repeat(9000));
  assert.equal(out.length, 1);
  assert.equal(out[0].length, 9000);
  assert.deepEqual(splitter.flush(), []);
});

test("assessStreamQuality: a clean session is good with no hint", () => {
  assert.deepEqual(assessStreamQuality(cleanStats(), { targetFps: 60 }), { level: "good", reasons: [], hint: "" });
});

test("assessStreamQuality: network loss grades first and names the 「码率」 control", () => {
  assert.equal(assessStreamQuality(cleanStats({ networkDropPercent: 0.8 }), { targetFps: 60 }).level, "fair");
  const result = assessStreamQuality(cleanStats({ networkDropPercent: 3.2, jitterDropPercent: 1.5 }), { targetFps: 60 });
  assert.equal(result.level, "poor");
  assert.deepEqual(result.reasons, ["网络丢包掉帧 3.2%", "网络抖动掉帧 1.5%"]);
  assert.match(result.hint, /「码率」/);
});

test("assessStreamQuality: jitter points at the 「极速低延迟」 toggle", () => {
  const result = assessStreamQuality(cleanStats({ jitterDropPercent: 1.2 }), { targetFps: 60 });
  assert.equal(result.level, "fair");
  assert.match(result.hint, /「极速低延迟」/);
  assert.equal(assessStreamQuality(cleanStats({ jitterDropPercent: 3 }), { targetFps: 60 }).level, "poor");
});

test("assessStreamQuality: decode time is judged against the frame budget", () => {
  assert.equal(assessStreamQuality(cleanStats({ decodeMs: 6 }), { targetFps: 60 }).level, "good");
  assert.equal(assessStreamQuality(cleanStats({ decodeMs: 9 }), { targetFps: 60 }).level, "fair");
  assert.equal(assessStreamQuality(cleanStats({ decodeMs: 6 }), { targetFps: 120 }).level, "fair");
  assert.equal(assessStreamQuality(cleanStats({ decodeMs: 7.6 }), { targetFps: 120 }).level, "poor");
});

test("assessStreamQuality: a low host frame rate is informational only", () => {
  const idle = assessStreamQuality(cleanStats({ incomingFps: 18, decodedFps: 18, renderedFps: 18 }), { targetFps: 60 });
  assert.equal(idle.level, "good");
  assert.deepEqual(idle.reasons, ["主机出帧 18/60 FPS"]);
  assert.match(idle.hint, /画面静止时属正常/);

  const lossy = assessStreamQuality(cleanStats({ incomingFps: 18, networkDropPercent: 1 }), { targetFps: 60 });
  assert.equal(lossy.level, "fair");
  assert.deepEqual(lossy.reasons, ["网络丢包掉帧 1.0%", "主机出帧 18/60 FPS"]);
  assert.match(lossy.hint, /「码率」/);
});

test("assessStreamQuality: latency variance alone is fair", () => {
  const result = assessStreamQuality(cleanStats({ networkLatencyVarianceMs: 15 }), { targetFps: 60 });
  assert.equal(result.level, "fair");
  assert.deepEqual(result.reasons, ["网络延迟波动 ±15 ms"]);
});

test("assessStreamQuality: flags high host capture/encode latency", () => {
  const fairHost = assessStreamQuality(cleanStats({ hostLatencyAvgMs: 18, hostLatencyMaxMs: 32 }), { targetFps: 60 });
  assert.equal(fairHost.level, "fair");
  assert.deepEqual(fairHost.reasons, ["主机编码延迟 18 ms"]);
  assert.match(fairHost.hint, /采集\/编码延迟偏高/);

  const poorHostAvg = assessStreamQuality(cleanStats({ hostLatencyAvgMs: 25, hostLatencyMaxMs: 76 }), { targetFps: 60 });
  assert.equal(poorHostAvg.level, "poor");

  const poorHostPeak = assessStreamQuality(cleanStats({ hostLatencyAvgMs: 9, hostLatencyMaxMs: 68 }), { targetFps: 60 });
  assert.equal(poorHostPeak.level, "poor");
  assert.deepEqual(poorHostPeak.reasons, ["主机编码峰值 68 ms"]);
});

test("summarizeSessionRecord: skips short or stat-less sessions", () => {
  assert.equal(summarizeSessionRecord(sessionRecord({ durationSec: MIN_SUMMARY_DURATION_SEC - 1 })), null);
  assert.equal(summarizeSessionRecord(sessionRecord({ stats: null, quality: null })), null);
});

test("summarizeSessionRecord: keeps what the device card shows", () => {
  const summary = summarizeSessionRecord(sessionRecord(), 1234);
  assert.equal(summary.recordedAt, 1234);
  assert.equal(summary.level, "fair");
  assert.equal(summary.durationSec, 120);
  assert.equal(summary.networkDropPercent, 1);
  assert.equal(summary.networkLatencyMs, 12);
  assert.equal(summary.resolution, "2560x1440");
  assert.equal(summary.vsyncPacing, false);
  assert.equal(summary.hostLatencyAvgMs, 3);
  assert.match(summary.hint, /「码率」/);
});

test("appendSessionRecord: writes JSON lines, trims to the newest half and never throws", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "silkwarp-stats-"));
  try {
    const file = appendSessionRecord(dir, sessionRecord({ deviceId: "dev-00" }));
    assert.equal(file, path.join(dir, STREAM_LOG_FILENAME));
    const firstLine = fs.readFileSync(file, "utf-8").trim();
    assert.equal(JSON.parse(firstLine).deviceId, "dev-00");

    const lineBytes = Buffer.byteLength(firstLine, "utf-8") + 1;
    for (let i = 1; i < 10; i += 1) {
      appendSessionRecord(dir, sessionRecord({ deviceId: `dev-0${i}` }), lineBytes * 100);
    }
    assert.equal(fs.readFileSync(file, "utf-8").trim().split("\n").length, 10);

    // The 11th line pushes the file over the cap, so the newest 6 of 11 lines stay.
    appendSessionRecord(dir, sessionRecord({ deviceId: "dev-10" }), Math.floor(lineBytes * 10.5));
    const kept = fs
      .readFileSync(file, "utf-8")
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line).deviceId);
    assert.deepEqual(kept, ["dev-05", "dev-06", "dev-07", "dev-08", "dev-09", "dev-10"]);

    // A directory below a regular file cannot be created; the helper returns null instead of throwing.
    assert.equal(appendSessionRecord(path.join(file, "nested"), sessionRecord()), null);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("LiveStreamDiagnosticsParser: detects hardware/software decoder, codec, and slow-connection warnings", () => {
  const hw = new LiveStreamDiagnosticsParser("H.264");
  assert.equal(hw.push("00:00:01 - SDL Info (0): Using D3D11VA accelerated renderer"), true);
  assert.equal(hw.push("00:00:01 - SDL Info (0): Video stream is 2560x1440x120 (format 0x100)"), false);
  assert.equal(hw.push("00:00:01 - SDL Info (0): Using HEVC video codec"), true);
  assert.equal(hw.push("00:00:01 - SDL Info (0): Using HEVC video codec"), false);
  assert.equal(hw.push("00:00:05 - SDL Warn (0): Slow connection to PC"), true);
  assert.equal(hw.push("00:00:06 - SDL Warn (0): Reduce your bitrate"), true);
  const hwSnap = hw.snapshot();
  assert.equal(hwSnap.decoderName, "D3D11VA 硬解");
  assert.equal(hwSnap.softwareDecoder, false);
  assert.equal(hwSnap.activeCodec, "HEVC");
  assert.equal(hwSnap.networkWarnings, 2);
  assert.ok(typeof hwSnap.lastWarningAt === "number" && hwSnap.lastWarningAt > 0);
  assert.equal(hwSnap.localCursorShown, false);

  // Confirm closed-loop local hardware cursor toggle detection (Ctrl+Alt+Shift+C)
  assert.equal(hw.push("00:00:07 - SDL Info (0): Detected show mouse combo"), true);
  assert.equal(hw.snapshot().localCursorShown, true);
  assert.equal(hw.push("00:00:09 - SDL Info (0): Detected show mouse combo"), true);
  assert.equal(hw.snapshot().localCursorShown, false);

  const sw = new LiveStreamDiagnosticsParser();
  assert.equal(sw.push("00:00:01 - SDL Warn (0): Using software decoding"), true);
  const swSnap = sw.snapshot();
  assert.equal(swSnap.decoderName, "软件解码");
  assert.equal(swSnap.softwareDecoder, true);
});
