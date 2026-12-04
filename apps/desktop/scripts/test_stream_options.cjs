"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");

const {
  DEFAULT_STREAM_PRESET,
  QUALITY_PROFILES,
  applyQualityProfile,
  buildMoonlightSpawnEnv,
  buildMoonlightStreamArgs,
  computeEffectivePreset,
  detectQualityProfile,
  formatFullscreenHotkeyLabel,
  isDegradedLink,
  isGlobalUnicastIpv6,
  isLocalLanLink,
  isLowLatencyRelay,
  isPrivateLanIpv4,
  isTcpOnlyTunnel,
  normalizeStreamPreset,
  normalizeWindowResolution,
  parseLossPercent,
  pickDirectIpv6Candidates,
  pickHostNativeDisplay,
  pickOptimalFpsForDisplay,
  pickSameSubnetLanCandidates,
  resolvePacketSize,
  resolveStreamAppTarget,
  resolveTargetResolution,
  shouldUseVSyncPacing,
} = require("../dist-electron/services/streamOptions.js");

test("normalizeStreamPreset: undefined returns the full default preset", () => {
  assert.deepEqual(normalizeStreamPreset(undefined), DEFAULT_STREAM_PRESET);
  assert.deepEqual(normalizeStreamPreset(null), DEFAULT_STREAM_PRESET);
  assert.equal(DEFAULT_STREAM_PRESET.displayMode, "windowed");
  assert.equal(DEFAULT_STREAM_PRESET.resolutionMode, "follow_client");
  assert.equal(DEFAULT_STREAM_PRESET.fps, 120);
  assert.equal(DEFAULT_STREAM_PRESET.bitrateMbps, 20);
  assert.equal(DEFAULT_STREAM_PRESET.muteHostAudio, true);
  assert.equal(DEFAULT_STREAM_PRESET.lowLatency, true);
  assert.equal(DEFAULT_STREAM_PRESET.localCursor, false);
  assert.equal(DEFAULT_STREAM_PRESET.streamApp, "Virtual Display");
  assert.equal(DEFAULT_STREAM_PRESET.yuv444, false);
  assert.equal(DEFAULT_STREAM_PRESET.packetSize, "auto");
  assert.equal(DEFAULT_STREAM_PRESET.fullscreenHotkey, "ctrl_alt_f");
  assert.equal(formatFullscreenHotkeyLabel("ctrl_alt_f"), "Ctrl+Alt+F");
  assert.equal(formatFullscreenHotkeyLabel("alt_enter"), "Alt+Enter");
  assert.equal(formatFullscreenHotkeyLabel("ctrl_shift_f11"), "Ctrl+Shift+F11");
});

test("normalizeStreamPreset: migrates legacy 4-field presets", () => {
  const migrated = normalizeStreamPreset({
    resolution: "1920x1080",
    fps: 60,
    bitrateMbps: 15,
    codec: "h264",
  });
  assert.deepEqual(migrated, {
    ...DEFAULT_STREAM_PRESET,
    resolution: "1920x1080",
    fps: 60,
    bitrateMbps: 15,
    codec: "h264",
  });
});

test("normalizeStreamPreset: clamps and falls back on invalid values", () => {
  assert.equal(normalizeStreamPreset({ resolution: "not-a-resolution" }).resolution, "2560x1440");
  assert.equal(normalizeStreamPreset({ resolution: "12x34" }).resolution, "2560x1440");
  assert.equal(normalizeStreamPreset({ fps: 75 }).fps, 120);
  assert.equal(normalizeStreamPreset({ bitrateMbps: 2 }).bitrateMbps, 4);
  assert.equal(normalizeStreamPreset({ bitrateMbps: 500 }).bitrateMbps, 100);
  assert.equal(normalizeStreamPreset({ bitrateMbps: Number.NaN }).bitrateMbps, 20);
  assert.equal(normalizeStreamPreset({ codec: "vp9" }).codec, "hevc");
  assert.equal(normalizeStreamPreset({ displayMode: "picture-in-picture" }).displayMode, "windowed");
  assert.equal(normalizeStreamPreset({ streamApp: "Unknown" }).streamApp, "Virtual Display");
  assert.equal(normalizeStreamPreset({ captureSystemKeys: "sometimes" }).captureSystemKeys, "fullscreen");
  assert.equal(normalizeStreamPreset({ packetSize: 100 }).packetSize, "auto");
  assert.equal(normalizeStreamPreset({ packetSize: 2000 }).packetSize, "auto");
  assert.equal(normalizeStreamPreset({ packetSize: 1100 }).packetSize, 1100);
  assert.equal(normalizeStreamPreset({ muteHostAudio: "yes" }).muteHostAudio, true);
  assert.equal(normalizeStreamPreset({ lowLatency: 0 }).lowLatency, true);
  assert.equal(normalizeStreamPreset({ localCursor: true }).localCursor, true);
  assert.equal(normalizeStreamPreset({ localCursor: false }).localCursor, false);
  assert.equal(normalizeStreamPreset({ localCursor: "no" }).localCursor, false);
  assert.equal(normalizeStreamPreset({ showPerfOverlay: true }).showPerfOverlay, true);
  assert.equal(normalizeStreamPreset({ fullscreenHotkey: "alt_enter" }).fullscreenHotkey, "alt_enter");
  assert.equal(normalizeStreamPreset({ fullscreenHotkey: "ctrl_shift_f11" }).fullscreenHotkey, "ctrl_shift_f11");
  assert.equal(normalizeStreamPreset({ fullscreenHotkey: "invalid_key" }).fullscreenHotkey, "ctrl_alt_f");
});

test("normalizeWindowResolution: aligns odd sizes down to even pixels", () => {
  assert.equal(normalizeWindowResolution(1367, 769), "1366x768");
  assert.equal(normalizeWindowResolution(300, 200), "800x600");
  assert.equal(normalizeWindowResolution(5000, 3000), "3840x2160");
  assert.equal(normalizeWindowResolution(Number.NaN, Number.POSITIVE_INFINITY), "1920x1080");
  assert.equal(normalizeWindowResolution(1920.9, 1080.9), "1920x1080");
});

test("resolvePacketSize: lan_direct / p2p / relay defaults and explicit overrides", () => {
  const preset = normalizeStreamPreset();
  assert.equal(resolvePacketSize(preset, "lan_direct"), 1392);
  assert.equal(resolvePacketSize(preset, "p2p"), 1240);
  assert.equal(resolvePacketSize(preset, "local"), 1240);
  assert.equal(resolvePacketSize(preset, "relay"), 1024);
  assert.equal(resolvePacketSize(preset, "relay(2)"), 1024);
  assert.equal(resolvePacketSize(preset, " RELAY "), 1024);
  assert.equal(resolvePacketSize({ ...preset, packetSize: 1100 }, "p2p"), 1100);
  assert.equal(resolvePacketSize({ ...preset, packetSize: 100 }, "p2p"), 1024);
  assert.equal(resolvePacketSize({ ...preset, packetSize: 9999 }, "p2p"), 1320);
  assert.equal(resolvePacketSize({ ...preset, packetSize: 9999 }, "lan_direct"), 1392);
});

test("computeEffectivePreset: never downgrades resolution; trims >60fps and shields WAN relay bitrate cleanly", () => {
  const preset = normalizeStreamPreset({ resolution: "2560x1440", fps: 120, bitrateMbps: 35, adaptiveRelayCap: true });
  const relayed = computeEffectivePreset(preset, "relay(2)");
  assert.equal(relayed.resolution, "2560x1440");
  assert.equal(relayed.fps, 60);
  assert.equal(relayed.bitrateMbps, 12);
  // The persisted preset must not be mutated.
  assert.equal(preset.resolution, "2560x1440");
  assert.equal(preset.fps, 120);
  assert.equal(preset.bitrateMbps, 35);

  const relayed1080 = computeEffectivePreset({ ...preset, resolution: "1920x1080" }, "relay");
  assert.equal(relayed1080.resolution, "1920x1080");
  assert.equal(relayed1080.bitrateMbps, 10);

  const relayed4k = computeEffectivePreset({ ...preset, resolution: "3840x2160", bitrateMbps: 60 }, "relay");
  assert.equal(relayed4k.resolution, "3840x2160");
  assert.equal(relayed4k.bitrateMbps, 18);

  const cappedOff = computeEffectivePreset({ ...preset, adaptiveRelayCap: false }, "relay(2)");
  assert.equal(cappedOff.resolution, "2560x1440");
  assert.equal(cappedOff.fps, 120);
  assert.equal(cappedOff.bitrateMbps, 35);

  const p2p = computeEffectivePreset(preset, "p2p");
  assert.equal(p2p.resolution, "2560x1440");
  assert.equal(p2p.fps, 120);
  assert.equal(p2p.bitrateMbps, 35);
});

test("computeEffectivePreset: does not raise low fps/bitrate", () => {
  const preset = normalizeStreamPreset({ resolution: "1920x1080", fps: 30, bitrateMbps: 6, adaptiveRelayCap: true });
  const effective = computeEffectivePreset(preset, "relay");
  assert.equal(effective.resolution, "1920x1080");
  assert.equal(effective.fps, 30);
  assert.equal(effective.bitrateMbps, 6);
});

test("resolveStreamAppTarget: prefers Virtual Display, falls back to Desktop", () => {
  assert.equal(resolveStreamAppTarget("Virtual Display", ["Desktop", "Virtual Display"]), "Virtual Display");
  assert.equal(resolveStreamAppTarget("Virtual Display", ["virtual display"]), "Virtual Display");
  assert.equal(resolveStreamAppTarget("Virtual Display", ["Desktop", "Steam"]), "Desktop");
  assert.equal(resolveStreamAppTarget("Virtual Display", []), "Desktop");
  assert.equal(resolveStreamAppTarget("Desktop", ["Virtual Display"]), "Desktop");
});

test("buildMoonlightStreamArgs: low-latency clean P2P skips vsync+pacing while WAN >=45ms or degraded enables paired --vsync + --frame-pacing", () => {
  const preset = normalizeStreamPreset();
  const lanArgs = buildMoonlightStreamArgs("10.144.0.11", preset, "p2p", "Virtual Display", {
    tunnel: "udp",
    latencyMs: 3,
    lossPercent: 0,
  });

  const lanVal = (flag) => lanArgs[lanArgs.indexOf(flag) + 1];
  assert.equal(lanVal("--display-mode"), "windowed");
  assert.equal(lanVal("--packet-size"), "1240");
  assert.equal(lanVal("--resolution"), "2560x1440");
  assert.equal(lanVal("--fps"), "120");
  assert.equal(lanVal("--bitrate"), "20000");
  assert.equal(lanVal("--video-codec"), "HEVC");
  assert.equal(lanVal("--audio-config"), "stereo");
  assert.equal(lanVal("--capture-system-keys"), "fullscreen");
  assert.equal(lanVal("--video-decoder"), "auto");

  for (const flag of [
    "--no-hdr",
    "--keep-awake",
    "--no-vsync",
    "--no-frame-pacing",
    "--no-game-optimization",
    "--no-audio-on-host",
    "--absolute-mouse",
    "--no-performance-overlay",
  ]) {
    assert.ok(lanArgs.includes(flag), `expected ${flag} in ${lanArgs.join(" ")}`);
  }
  assert.ok(!lanArgs.includes("--vsync"));
  assert.ok(!lanArgs.includes("--frame-pacing"));
  assert.ok(!lanArgs.includes("--audio-on-host"));
  assert.ok(!lanArgs.includes("--performance-overlay"));

  assert.deepEqual(lanArgs.slice(-3), ["stream", "10.144.0.11", "Virtual Display"]);
  assert.equal(lanArgs.lastIndexOf("stream"), lanArgs.length - 3);

  // Clean 30ms cross-city P2P fiber keeps zero-queue --no-vsync --no-frame-pacing and 1240B packets
  const cleanWanArgs = buildMoonlightStreamArgs("10.144.0.11", preset, "p2p", "Virtual Display", {
    tunnel: "udp",
    latencyMs: 30,
    lossPercent: 0,
  });
  assert.ok(cleanWanArgs.includes("--no-vsync"));
  assert.ok(cleanWanArgs.includes("--no-frame-pacing"));
  assert.equal(cleanWanArgs[cleanWanArgs.indexOf("--packet-size") + 1], "1240");

  // WAN >=45ms or degraded P2P enables BOTH --vsync and --frame-pacing
  const highLatWanArgs = buildMoonlightStreamArgs("10.144.0.11", preset, "p2p", "Virtual Display", {
    tunnel: "udp",
    latencyMs: 65,
    lossPercent: 0,
  });
  assert.ok(highLatWanArgs.includes("--vsync"));
  assert.ok(highLatWanArgs.includes("--frame-pacing"));
  assert.ok(!highLatWanArgs.includes("--no-vsync"));
  assert.ok(!highLatWanArgs.includes("--no-frame-pacing"));
  assert.equal(highLatWanArgs[highLatWanArgs.indexOf("--packet-size") + 1], "1024");
  assert.equal(highLatWanArgs[highLatWanArgs.indexOf("--video-decoder") + 1], "auto");
});

test("buildMoonlightStreamArgs: relay preserves native 2K resolution with 12Mbps WAN stability ceiling, 1024-byte packets and paired vsync+frame-pacing", () => {
  const preset = normalizeStreamPreset();
  const args = buildMoonlightStreamArgs("10.144.0.12", preset, "relay(2)", "Desktop");
  const flagValue = (flag) => args[args.indexOf(flag) + 1];
  assert.equal(flagValue("--resolution"), "2560x1440");
  assert.equal(flagValue("--packet-size"), "1024");
  assert.equal(flagValue("--fps"), "60");
  assert.equal(flagValue("--bitrate"), "12000");
  assert.ok(args.includes("--vsync"));
  assert.ok(args.includes("--frame-pacing"));
  assert.ok(!args.includes("--no-vsync"));
  assert.equal(flagValue("--video-decoder"), "auto");
  assert.deepEqual(args.slice(-3), ["stream", "10.144.0.12", "Desktop"]);
});

test("buildMoonlightStreamArgs: buffered mode, host audio and perf overlay", () => {
  const preset = normalizeStreamPreset({
    lowLatency: false,
    muteHostAudio: false,
    showPerfOverlay: true,
    absoluteMouse: false,
    displayMode: "borderless",
    codec: "av1",
    captureSystemKeys: "always",
  });
  const args = buildMoonlightStreamArgs("10.144.0.11", preset, "p2p", "Desktop");
  const flagValue = (flag) => args[args.indexOf(flag) + 1];

  assert.equal(flagValue("--display-mode"), "borderless");
  assert.equal(flagValue("--capture-system-keys"), "always");
  assert.equal(flagValue("--video-codec"), "AV1");
  assert.equal(flagValue("--video-decoder"), "auto");

  for (const flag of ["--vsync", "--frame-pacing", "--audio-on-host", "--performance-overlay", "--no-absolute-mouse"]) {
    assert.ok(args.includes(flag), `expected ${flag} in ${args.join(" ")}`);
  }
  assert.ok(!args.includes("--no-vsync"));
  assert.ok(!args.includes("--no-frame-pacing"));
  assert.ok(args.includes("--no-game-optimization"));
  assert.ok(!args.includes("--no-audio-on-host"));
  assert.ok(!args.includes("--no-performance-overlay"));
  assert.ok(!args.includes("--absolute-mouse"));
});

test("buildMoonlightStreamArgs: h264 codec maps to H.264", () => {
  const preset = normalizeStreamPreset({ codec: "h264" });
  const args = buildMoonlightStreamArgs("10.144.0.11", preset, "p2p", "Desktop");
  assert.equal(args[args.indexOf("--video-codec") + 1], "H.264");
});

test("normalizeStreamPreset: resolutionMode validates and preserves allowed modes", () => {
  for (const mode of ["follow_client", "follow_host", "fit_window", "fixed"]) {
    assert.equal(normalizeStreamPreset({ resolutionMode: mode }).resolutionMode, mode);
  }
  assert.equal(normalizeStreamPreset({ resolutionMode: "bogus" }).resolutionMode, "follow_client");
});

test("pickHostNativeDisplay and resolveTargetResolution cover all 4 resolution modes", () => {
  const displays = [
    {
      index: 0,
      id: "\\\\.\\DISPLAY1",
      deviceName: "\\\\.\\DISPLAY1",
      friendlyName: "Primary 4K",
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

  assert.equal(pickHostNativeDisplay(displays).id, "\\\\.\\DISPLAY1");

  const fc = resolveTargetResolution("follow_client", "1920x1080", {
    clientSize: { width: 2561, height: 1601 },
    availableApps: ["Desktop", "Virtual Display"],
  });
  assert.deepEqual(fc, { resolution: "2560x1600", streamApp: "Virtual Display" });

  const fcMatch = resolveTargetResolution("follow_client", "1920x1080", {
    clientSize: { width: 2560, height: 1440 },
    hostDisplays: [displays[1]],
    availableApps: ["Desktop", "Virtual Display"],
  });
  assert.deepEqual(fcMatch, { resolution: "2560x1440", streamApp: "Desktop" });

  const fh = resolveTargetResolution("follow_host", "1920x1080", {
    hostDisplays: displays,
    selectedDisplayId: "\\\\.\\DISPLAY2",
    availableApps: ["Desktop", "Virtual Display"],
  });
  assert.deepEqual(fh, { resolution: "3840x2160", streamApp: "Desktop" });

  const fw = resolveTargetResolution("fit_window", "1920x1080", {
    windowRect: {
      x: 0,
      y: 0,
      width: 1400,
      height: 900,
      clientWidth: 1367,
      clientHeight: 769,
      visible: true,
      minimized: false,
      foreground: true,
    },
    availableApps: ["Desktop", "Virtual Display"],
  });
  assert.deepEqual(fw, { resolution: "1366x768", streamApp: "Virtual Display" });

  const fx = resolveTargetResolution("fixed", "2560x1440", {
    clientSize: { width: 1280, height: 720 },
    hostDisplays: displays,
    currentStreamApp: "Desktop",
  });
  assert.deepEqual(fx, { resolution: "2560x1440", streamApp: "Desktop" });
});

test("buildMoonlightSpawnEnv injects SDL2 IME, DPI, timer, focus and mouse scaling hints", () => {
  const env = buildMoonlightSpawnEnv({ PATH: "C:\\Windows" });
  assert.equal(env.PATH, "C:\\Windows");
  assert.equal(env.SDL_IME_SHOW_UI, "0");
  assert.equal(env.SDL_IME_IMPLEMENTED_UI, "composition,candidates");
  assert.equal(env.SDL_MOUSE_RELATIVE_SCALING, "0");
  assert.equal(env.SDL_MOUSE_RELATIVE_SYSTEM_SCALE, "0");
  assert.equal(env.SDL_MOUSE_RELATIVE_MODE_WARP, "0");
  assert.equal(env.SDL_MOUSE_AUTO_CAPTURE, "1");
  assert.equal(env.SDL_MOUSE_FOCUS_CLICKTHROUGH, "1");
  assert.equal(env.SDL_WINDOWS_DPI_AWARENESS, "permonitorv2");
  assert.equal(env.SDL_TIMER_RESOLUTION, "1");
  assert.equal(env.SDL_VIDEO_MINIMIZE_ON_FOCUS_LOSS, "0");
});

test("pickOptimalFpsForDisplay & shouldUseVSyncPacing & host refreshHz reuse guard", () => {
  assert.equal(pickOptimalFpsForDisplay(60), 60);
  assert.equal(pickOptimalFpsForDisplay(120), 120);
  assert.equal(pickOptimalFpsForDisplay(144), 144);
  assert.equal(pickOptimalFpsForDisplay(240), 120);
  assert.equal(pickOptimalFpsForDisplay(null), 120);

  const ll = normalizeStreamPreset({ lowLatency: true });
  assert.equal(shouldUseVSyncPacing(ll, "lan_direct", { tunnel: "lan", latencyMs: 1, lossPercent: 0 }), false);
  assert.equal(shouldUseVSyncPacing(ll, "local", { tunnel: "udp", latencyMs: 1, lossPercent: 0 }), false);
  assert.equal(shouldUseVSyncPacing(ll, "p2p", { tunnel: "udp", latencyMs: 30, lossPercent: 0 }), false);
  assert.equal(shouldUseVSyncPacing(ll, "p2p", { tunnel: "udp", latencyMs: 48, lossPercent: 0 }), true);
  assert.equal(shouldUseVSyncPacing(ll, "p2p", { tunnel: "udp", latencyMs: 12, lossPercent: 0.8 }), true);
  assert.equal(shouldUseVSyncPacing(ll, "relay", { tunnel: "udp", latencyMs: 15, lossPercent: 0 }), true);
  assert.equal(shouldUseVSyncPacing(ll, "p2p", { tunnel: "tcp", latencyMs: 5, lossPercent: 0 }), true);
  assert.equal(shouldUseVSyncPacing({ ...ll, lowLatency: false }, "local"), true);

  const host60Hz = [
    {
      index: 0,
      id: "\\\\.\\DISPLAY1",
      deviceName: "\\\\.\\DISPLAY1",
      friendlyName: "Host 60Hz",
      width: 2560,
      height: 1440,
      refreshHz: 60,
      x: 0,
      y: 0,
      isPrimary: true,
      isVirtual: false,
      active: true,
    },
  ];
  assert.deepEqual(
    resolveTargetResolution("follow_client", "2560x1440", {
      clientSize: { width: 2560, height: 1440 },
      hostDisplays: host60Hz,
      availableApps: ["Desktop", "Virtual Display"],
      targetFps: 120,
    }),
    { resolution: "2560x1440", streamApp: "Virtual Display" },
  );
  assert.deepEqual(
    resolveTargetResolution("follow_client", "2560x1440", {
      clientSize: { width: 2560, height: 1440 },
      hostDisplays: host60Hz,
      availableApps: ["Desktop", "Virtual Display"],
      targetFps: 60,
    }),
    { resolution: "2560x1440", streamApp: "Desktop" },
  );
});

test("parseLossPercent & isTcpOnlyTunnel & isLocalLanLink & isDegradedLink classify link health accurately", () => {
  assert.equal(parseLossPercent("0.0%"), 0);
  assert.equal(parseLossPercent("2.5%"), 2.5);
  assert.equal(parseLossPercent("-"), null);
  assert.equal(parseLossPercent(undefined), null);

  assert.equal(isTcpOnlyTunnel("tcp"), true);
  assert.equal(isTcpOnlyTunnel("tcp,udp"), false);
  assert.equal(isTcpOnlyTunnel("udp"), false);
  assert.equal(isTcpOnlyTunnel("-"), false);

  assert.equal(isLocalLanLink("local"), true);
  assert.equal(isLocalLanLink("p2p", { tunnel: "udp", latencyMs: 3, lossPercent: 0 }), true);
  assert.equal(isLocalLanLink("p2p", { tunnel: "udp", latencyMs: 18, lossPercent: 0 }), false);
  assert.equal(isLocalLanLink("p2p", { tunnel: "tcp", latencyMs: 2, lossPercent: 0 }), false);
  assert.equal(isLocalLanLink("relay(2)", { tunnel: "udp", latencyMs: 5, lossPercent: 0 }), false);

  assert.equal(isDegradedLink("p2p", { tunnel: "udp", latencyMs: 5, lossPercent: 0 }), false);
  assert.equal(isDegradedLink("p2p", { tunnel: "tcp", latencyMs: 2, lossPercent: 0 }), true);
  assert.equal(isDegradedLink("p2p", { tunnel: "udp", latencyMs: 75, lossPercent: 0 }), true);
  assert.equal(isDegradedLink("p2p", { tunnel: "udp", latencyMs: 5, lossPercent: 1.5 }), true);
  assert.equal(isDegradedLink("relay(2)", { tunnel: "udp", latencyMs: 25, lossPercent: 0 }), true);
  assert.equal(isDegradedLink("relay(2)", { tunnel: "udp", latencyMs: 3, lossPercent: 0 }), false);
  assert.equal(isDegradedLink("relay(2)", { tunnel: "", latencyMs: 2, lossPercent: 0 }), false);
  assert.equal(isDegradedLink("relay(2)", { tunnel: "tcp", latencyMs: 2, lossPercent: 0 }), true);
  assert.equal(isDegradedLink("relay(2)", null), true);

  assert.equal(isLowLatencyRelay("relay(2)", { tunnel: "", latencyMs: 2, lossPercent: 0 }), true);
  assert.equal(isLowLatencyRelay("relay(2)", { tunnel: "udp", latencyMs: 14, lossPercent: 0.4 }), true);
  assert.equal(isLowLatencyRelay("relay(2)", { tunnel: "udp", latencyMs: 15, lossPercent: 0 }), false);
  assert.equal(isLowLatencyRelay("relay(2)", { tunnel: "tcp", latencyMs: 2, lossPercent: 0 }), false);
  assert.equal(isLowLatencyRelay("relay(2)", { tunnel: "udp", latencyMs: 2, lossPercent: 0.5 }), false);
  assert.equal(isLowLatencyRelay("relay(2)", undefined), false);
  assert.equal(isLowLatencyRelay("p2p", { tunnel: "udp", latencyMs: 2, lossPercent: 0 }), false);
});

test("low-latency LAN relay keeps zero-queue vsync off, full FPS/bitrate, YUV444 and 1240B packets", () => {
  const preset = normalizeStreamPreset({
    resolution: "2560x1440",
    fps: 120,
    bitrateMbps: 35,
    yuv444: true,
    adaptiveRelayCap: true,
    lowLatency: true,
  });
  const lanRelay = { tunnel: "", latencyMs: 2, lossPercent: 0 };
  assert.equal(shouldUseVSyncPacing(preset, "relay(2)", lanRelay), false);
  assert.equal(resolvePacketSize(preset, "relay(2)", lanRelay), 1240);
  const eff = computeEffectivePreset(preset, "relay(2)", lanRelay);
  assert.equal(eff.fps, 120);
  assert.equal(eff.bitrateMbps, 35);
  assert.equal(eff.yuv444, true);

  const args = buildMoonlightStreamArgs("10.144.0.11", preset, "relay(2)", "Desktop", lanRelay);
  assert.ok(args.includes("--no-vsync"));
  assert.ok(args.includes("--no-frame-pacing"));
  assert.ok(args.includes("--yuv444"));
  assert.equal(args[args.indexOf("--packet-size") + 1], "1240");
  assert.equal(args[args.indexOf("--bitrate") + 1], "35000");
});

test("computeEffectivePreset preserves full resolution while shielding TCP, lossy WAN, and black-screen recovery", () => {
  const highPreset = normalizeStreamPreset({ resolution: "2560x1440", fps: 120, bitrateMbps: 35, adaptiveRelayCap: true });

  const tcpCap = computeEffectivePreset(highPreset, "p2p", { tunnel: "tcp", latencyMs: 2, lossPercent: 0 });
  assert.equal(tcpCap.resolution, "2560x1440");
  assert.equal(tcpCap.fps, 60);
  assert.equal(tcpCap.bitrateMbps, 12);

  const highLatCap = computeEffectivePreset(highPreset, "p2p", { tunnel: "udp", latencyMs: 65, lossPercent: 0 });
  assert.equal(highLatCap.resolution, "2560x1440");
  assert.equal(highLatCap.fps, 120);
  assert.equal(highLatCap.bitrateMbps, 35);

  const extremeCap = computeEffectivePreset(highPreset, "relay(2)", { tunnel: "udp", latencyMs: 160, lossPercent: 5 });
  assert.equal(extremeCap.resolution, "2560x1440");
  assert.equal(extremeCap.fps, 60);
  assert.equal(extremeCap.bitrateMbps, 9);

  const recoveryCap = computeEffectivePreset(highPreset, "p2p", {
    tunnel: "udp",
    latencyMs: 25,
    lossPercent: 0,
    recoveryBitrateCapMbps: 8,
  });
  assert.equal(recoveryCap.resolution, "2560x1440");
  assert.equal(recoveryCap.bitrateMbps, 8);

  const hzCap = computeEffectivePreset(highPreset, "p2p", {
    tunnel: "udp",
    latencyMs: 2,
    lossPercent: 0,
    clientRefreshHz: 59,
  });
  assert.equal(hzCap.resolution, "2560x1440");
  assert.equal(hzCap.fps, 60);
  assert.equal(hzCap.bitrateMbps, 35);

  const tcpArgs = buildMoonlightStreamArgs("10.144.0.11", highPreset, "p2p", "Desktop", {
    tunnel: "tcp",
    latencyMs: 115,
    lossPercent: 0,
  });
  const flagValue = (flag) => tcpArgs[tcpArgs.indexOf(flag) + 1];
  assert.equal(flagValue("--resolution"), "2560x1440");
  assert.equal(flagValue("--packet-size"), "1024");
  assert.equal(flagValue("--bitrate"), "12000");
  assert.equal(flagValue("--fps"), "60");
  assert.equal(flagValue("--video-decoder"), "auto");
  assert.ok(tcpArgs.includes("--vsync"));
  assert.ok(tcpArgs.includes("--frame-pacing"));
  assert.ok(!tcpArgs.includes("--no-frame-pacing"));
  assert.ok(tcpArgs.includes("--no-hdr"));
  assert.ok(tcpArgs.includes("--keep-awake"));
  assert.equal(flagValue("--audio-config"), "stereo");
});

test("yuv444 mode: emits --yuv444 on healthy P2P and auto-disables on relay/TCP/loss/recovery without lowering resolution", () => {
  const preset = normalizeStreamPreset({ resolution: "2560x1440", yuv444: true, adaptiveRelayCap: true });
  assert.equal(preset.yuv444, true);
  assert.equal(normalizeStreamPreset({ yuv444: "yes" }).yuv444, false);

  const p2pArgs = buildMoonlightStreamArgs("10.144.0.11", preset, "p2p", "Desktop", {
    tunnel: "udp",
    latencyMs: 12,
    lossPercent: 0,
  });
  assert.ok(p2pArgs.includes("--yuv444"));
  assert.ok(!p2pArgs.includes("--no-yuv444"));

  const defaultArgs = buildMoonlightStreamArgs("10.144.0.11", normalizeStreamPreset(), "p2p", "Desktop");
  assert.ok(defaultArgs.includes("--no-yuv444"));
  assert.ok(!defaultArgs.includes("--yuv444"));

  const relayEff = computeEffectivePreset(preset, "relay(2)");
  assert.equal(relayEff.resolution, "2560x1440");
  assert.equal(relayEff.yuv444, false);

  const tcpEff = computeEffectivePreset(preset, "p2p", { tunnel: "tcp", latencyMs: 10, lossPercent: 0 });
  assert.equal(tcpEff.yuv444, false);

  const lossEff = computeEffectivePreset(preset, "p2p", { tunnel: "udp", latencyMs: 15, lossPercent: 2.5 });
  assert.equal(lossEff.yuv444, false);

  const recoveryEvenManual = computeEffectivePreset(
    { ...preset, adaptiveRelayCap: false },
    "p2p",
    { tunnel: "udp", latencyMs: 15, lossPercent: 0, recoveryBitrateCapMbps: 8 },
  );
  assert.equal(recoveryEvenManual.resolution, "2560x1440");
  assert.equal(recoveryEvenManual.yuv444, false);
});

test("LAN direct bypass helpers: isPrivateLanIpv4, pickSameSubnetLanCandidates, and 1392B direct LAN args", () => {
  assert.equal(isPrivateLanIpv4("192.168.1.50"), true);
  assert.equal(isPrivateLanIpv4("10.0.0.8"), true);
  assert.equal(isPrivateLanIpv4("172.16.5.9"), true);
  assert.equal(isPrivateLanIpv4("10.144.0.12"), false, "mesh CIDR must be excluded");
  assert.equal(isPrivateLanIpv4("127.0.0.1"), false);
  assert.equal(isPrivateLanIpv4("169.254.1.2"), false);
  assert.equal(isPrivateLanIpv4("8.8.8.8"), false);

  const localNics = [{ address: "192.168.1.118", netmask: "255.255.255.0" }];
  assert.deepEqual(
    pickSameSubnetLanCandidates(localNics, ["10.144.0.10", "192.168.1.118", "192.168.1.50", "192.168.2.20"]),
    ["192.168.1.50"],
  );
  assert.deepEqual(pickSameSubnetLanCandidates(localNics, ["10.0.0.5"]), []);

  const preset = normalizeStreamPreset({ fps: 120, bitrateMbps: 35, lowLatency: true });
  const args = buildMoonlightStreamArgs("192.168.1.50", preset, "lan_direct", "Desktop", {
    tunnel: "lan",
    latencyMs: 1,
    lossPercent: 0,
    clientRefreshHz: 75,
  });
  assert.equal(args[args.indexOf("--packet-size") + 1], "1392");
  assert.equal(args[args.indexOf("--fps") + 1], "60", "75Hz client monitor must cap 120fps to cadence-safe 60fps");
  assert.ok(args.includes("--no-vsync"));
  assert.ok(args.includes("--no-frame-pacing"));
  assert.deepEqual(args.slice(-3), ["stream", "192.168.1.50", "Desktop"]);
});

test("IPv6 direct bypass helpers: isGlobalUnicastIpv6, pickDirectIpv6Candidates, and 1184B packet size", () => {
  assert.equal(isGlobalUnicastIpv6("2408:8207:1234::a1"), true);
  assert.equal(isGlobalUnicastIpv6("2001:db8::1"), true);
  assert.equal(isGlobalUnicastIpv6("3fff::10"), true);
  assert.equal(isGlobalUnicastIpv6("fe80::1"), false);
  assert.equal(isGlobalUnicastIpv6("fd12:3456::1"), false);
  assert.equal(isGlobalUnicastIpv6("fc00::1"), false);
  assert.equal(isGlobalUnicastIpv6("::1"), false);
  assert.equal(isGlobalUnicastIpv6("::ffff:192.168.1.1"), false);
  assert.equal(isGlobalUnicastIpv6("192.168.1.10"), false);

  assert.deepEqual(
    pickDirectIpv6Candidates(["2408:8207:1::10"], ["fe80::2", "2408:8207:1::10", "2409:8a00::20", "fd00::5"]),
    ["2409:8a00::20"],
  );
  assert.deepEqual(pickDirectIpv6Candidates(["fe80::1"], ["2409:8a00::20"]), []);

  const preset = normalizeStreamPreset({ fps: 120, bitrateMbps: 35, lowLatency: true });
  const healthyArgs = buildMoonlightStreamArgs("2409:8a00::20", preset, "ipv6_direct", "Desktop", {
    tunnel: "ipv6",
    latencyMs: 14,
    lossPercent: 0,
  });
  assert.equal(healthyArgs[healthyArgs.indexOf("--packet-size") + 1], "1184");
  assert.deepEqual(healthyArgs.slice(-3), ["stream", "2409:8a00::20", "Desktop"]);

  assert.equal(
    resolvePacketSize("auto", "ipv6_direct", { tunnel: "ipv6", latencyMs: 75, lossPercent: 2 }),
    1024,
  );
});

test("UU-style 1-click quality profiles: applyQualityProfile matches display Hz and detectQualityProfile round-trips", () => {
  assert.equal(QUALITY_PROFILES.length, 4);
  const base = normalizeStreamPreset({
    displayMode: "borderless",
    absoluteMouse: false,
    muteHostAudio: false,
    fullscreenHotkey: "alt_enter",
  });

  const smooth = applyQualityProfile(base, "smooth", 144);
  assert.equal(smooth.resolutionMode, "fixed");
  assert.equal(smooth.resolution, "1920x1080");
  assert.equal(smooth.fps, 60);
  assert.equal(smooth.bitrateMbps, 10);
  assert.equal(smooth.lowLatency, false);
  assert.equal(smooth.displayMode, "borderless", "must preserve window mode");
  assert.equal(smooth.absoluteMouse, false, "must preserve mouse mode");
  assert.equal(smooth.fullscreenHotkey, "alt_enter", "must preserve hotkey");
  assert.equal(detectQualityProfile(smooth), "smooth");

  const balanced = applyQualityProfile(base, "balanced", 144);
  assert.equal(balanced.resolutionMode, "follow_client");
  assert.equal(balanced.fps, 60);
  assert.equal(balanced.bitrateMbps, 20);
  assert.equal(balanced.lowLatency, true);
  assert.equal(detectQualityProfile(balanced), "balanced");

  const ultra144 = applyQualityProfile(base, "ultra", 144);
  assert.equal(ultra144.fps, 144, "144Hz client monitor should auto-match 144fps");
  assert.equal(ultra144.bitrateMbps, 35);
  assert.equal(ultra144.yuv444, false);
  assert.equal(detectQualityProfile(ultra144), "ultra");

  const ultra60 = applyQualityProfile(base, "ultra", 60);
  assert.equal(ultra60.fps, 60, "60Hz client monitor should cap ultra profile to 60fps");

  const truecolor = applyQualityProfile(base, "truecolor", 120);
  assert.equal(truecolor.fps, 120);
  assert.equal(truecolor.bitrateMbps, 50);
  assert.equal(truecolor.yuv444, true);
  assert.equal(detectQualityProfile(truecolor), "truecolor");

  const custom = normalizeStreamPreset({ ...ultra144, bitrateMbps: 70 });
  assert.equal(detectQualityProfile(custom), "custom");
});
