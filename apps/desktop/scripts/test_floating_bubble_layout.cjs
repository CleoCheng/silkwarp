"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const path = require("node:path");

const {
  BAR_SIZE,
  BUBBLE_SIZE,
  DEFAULT_BUBBLE_ANCHOR,
  EDGE_MARGIN,
  PANEL_MAX_SIZE,
  clampBubbleFreeBounds,
  clampFloatingWindowPosition,
  computeFloatingWindowBounds,
  normalizeBubbleAnchor,
  normalizeBubbleMode,
  resolveFloatingBarHtmlPath,
  resolveViewportRect,
  snapBubbleToEdge,
} = require("../dist-electron/services/floatingBubbleLayout.js");

const DESKTOP_1440P_WORK = { x: 0, y: 0, width: 2560, height: 1392 };
const DESKTOP_1440P_FULL = { x: 0, y: 0, width: 2560, height: 1440 };

test("normalizeBubbleMode & normalizeBubbleAnchor: validate modes and clamp ratio bounds", () => {
  assert.equal(normalizeBubbleMode("bar"), "bar");
  assert.equal(normalizeBubbleMode("bubble"), "bubble");
  assert.equal(normalizeBubbleMode("hidden"), "hidden");
  assert.equal(normalizeBubbleMode("unknown"), "bar");

  assert.deepEqual(normalizeBubbleAnchor(undefined), DEFAULT_BUBBLE_ANCHOR);
  assert.deepEqual(normalizeBubbleAnchor({ edge: "bottom", ratio: 5 }), { edge: "right", ratio: 0.96 });
  assert.deepEqual(normalizeBubbleAnchor({ edge: "left", ratio: -1 }), { edge: "left", ratio: 0.04 });
  assert.deepEqual(normalizeBubbleAnchor({ edge: "top", ratio: Number.NaN }), {
    edge: "top",
    ratio: DEFAULT_BUBBLE_ANCHOR.ratio,
  });
});

test("computeFloatingWindowBounds: collapsed bubble docks cleanly on right, left, and top edges", () => {
  const right = computeFloatingWindowBounds({
    mode: "bubble",
    expanded: false,
    anchor: { edge: "right", ratio: 0.28 },
    containerRect: DESKTOP_1440P_FULL,
    boundsRect: DESKTOP_1440P_FULL,
    barOffsetX: 0,
  });
  assert.equal(right.width, BUBBLE_SIZE.width);
  assert.equal(right.height, BUBBLE_SIZE.height);
  assert.equal(right.x, 2560 - BUBBLE_SIZE.width - EDGE_MARGIN);
  assert.equal(right.y, Math.round((1440 - BUBBLE_SIZE.height) * 0.28));

  const left = computeFloatingWindowBounds({
    mode: "bubble",
    expanded: false,
    anchor: { edge: "left", ratio: 0.5 },
    containerRect: DESKTOP_1440P_WORK,
    boundsRect: DESKTOP_1440P_WORK,
    barOffsetX: 0,
  });
  assert.equal(left.x, EDGE_MARGIN);
  assert.equal(left.y, Math.round((1392 - BUBBLE_SIZE.height) * 0.5));

  const top = computeFloatingWindowBounds({
    mode: "bubble",
    expanded: false,
    anchor: { edge: "top", ratio: 0.5 },
    containerRect: DESKTOP_1440P_WORK,
    boundsRect: DESKTOP_1440P_WORK,
    barOffsetX: 0,
  });
  assert.equal(top.y, EDGE_MARGIN);
  assert.equal(top.x, Math.round((2560 - BUBBLE_SIZE.width) * 0.5));
});

test("computeFloatingWindowBounds: expanded drawer opens away from docked edge and clamps inside small displays", () => {
  const rightOpen = computeFloatingWindowBounds({
    mode: "bubble",
    expanded: true,
    anchor: { edge: "right", ratio: 0.25 },
    containerRect: DESKTOP_1440P_WORK,
    boundsRect: DESKTOP_1440P_WORK,
    barOffsetX: 0,
  });
  const rightCollapsed = computeFloatingWindowBounds({
    mode: "bubble",
    expanded: false,
    anchor: { edge: "right", ratio: 0.25 },
    containerRect: DESKTOP_1440P_WORK,
    boundsRect: DESKTOP_1440P_WORK,
    barOffsetX: 0,
  });
  assert.equal(rightOpen.width, PANEL_MAX_SIZE.width);
  assert.equal(rightOpen.height, PANEL_MAX_SIZE.height);
  assert.equal(rightOpen.x + rightOpen.width, rightCollapsed.x + BUBBLE_SIZE.width);

  const leftOpen = computeFloatingWindowBounds({
    mode: "bubble",
    expanded: true,
    anchor: { edge: "left", ratio: 0.92 },
    containerRect: DESKTOP_1440P_WORK,
    boundsRect: DESKTOP_1440P_WORK,
    barOffsetX: 0,
  });
  assert.equal(leftOpen.x, EDGE_MARGIN);
  assert.ok(leftOpen.y + leftOpen.height <= DESKTOP_1440P_WORK.height - EDGE_MARGIN);

  // Small laptop work area (e.g. 1280x560) adapts drawer height cleanly.
  const smallBounds = { x: 0, y: 0, width: 1280, height: 560 };
  const smallOpen = computeFloatingWindowBounds({
    mode: "bubble",
    expanded: true,
    anchor: { edge: "top", ratio: 0.5 },
    containerRect: smallBounds,
    boundsRect: smallBounds,
    barOffsetX: 0,
  });
  assert.equal(smallOpen.height, 560 - EDGE_MARGIN * 2);
  assert.equal(smallOpen.y, EDGE_MARGIN);
});

test("computeFloatingWindowBounds & clampBubbleFreeBounds: classic bar mode & free drag clamping", () => {
  const barCollapsed = computeFloatingWindowBounds({
    mode: "bar",
    expanded: false,
    anchor: DEFAULT_BUBBLE_ANCHOR,
    containerRect: { x: 200, y: 100, width: 1200, height: 800 },
    boundsRect: DESKTOP_1440P_WORK,
    barOffsetX: 5000,
  });
  assert.equal(barCollapsed.width, BAR_SIZE.width);
  assert.equal(barCollapsed.height, BAR_SIZE.height);
  assert.equal(barCollapsed.x, DESKTOP_1440P_WORK.width - BAR_SIZE.width - EDGE_MARGIN);
  assert.ok(barCollapsed.clampedBarOffsetX < 5000);

  const dragged = clampBubbleFreeBounds({ x: -100, y: 5000, boundsRect: DESKTOP_1440P_WORK });
  assert.equal(dragged.x, EDGE_MARGIN);
  assert.equal(dragged.y, DESKTOP_1440P_WORK.height - BUBBLE_SIZE.height - EDGE_MARGIN);

  // 2D bar drag offsets (both X and Y) are preserved and clamped cleanly within boundsRect.
  const barMoved2d = computeFloatingWindowBounds({
    mode: "bar",
    expanded: false,
    anchor: DEFAULT_BUBBLE_ANCHOR,
    containerRect: { x: 200, y: 100, width: 1200, height: 800 },
    boundsRect: DESKTOP_1440P_WORK,
    barOffsetX: -120,
    barOffsetY: 240,
  });
  assert.equal(barMoved2d.clampedBarOffsetX, -120);
  assert.equal(barMoved2d.clampedBarOffsetY, 240);
  assert.equal(barMoved2d.y, 100 + EDGE_MARGIN + 240);

  const clampedGeneric = clampFloatingWindowPosition({
    x: 2400,
    y: -50,
    width: BAR_SIZE.width,
    height: BAR_SIZE.height,
    boundsRect: DESKTOP_1440P_WORK,
  });
  assert.equal(clampedGeneric.x, DESKTOP_1440P_WORK.width - BAR_SIZE.width - EDGE_MARGIN);
  assert.equal(clampedGeneric.y, EDGE_MARGIN);
});

test("snapBubbleToEdge: chooses nearest edge with top-corner anti-hijack guard", () => {
  const containerRect = { x: 100, y: 50, width: 1600, height: 900 };

  const nearRight = snapBubbleToEdge({
    bubbleRect: { x: 1600, y: 300, width: 64, height: 64 },
    containerRect,
  });
  assert.equal(nearRight.edge, "right");

  const nearLeft = snapBubbleToEdge({
    bubbleRect: { x: 120, y: 450, width: 64, height: 64 },
    containerRect,
  });
  assert.equal(nearLeft.edge, "left");

  // Top-right corner within 44px of top edge but even closer to right edge stays docked on right.
  const topRightCorner = snapBubbleToEdge({
    bubbleRect: { x: 1626, y: 56, width: 64, height: 64 },
    containerRect,
  });
  assert.equal(topRightCorner.edge, "right");

  // Dragged squarely to top-center snaps to top edge.
  const topCenter = snapBubbleToEdge({
    bubbleRect: { x: 868, y: 54, width: 64, height: 64 },
    containerRect,
  });
  assert.equal(topCenter.edge, "top");
});

test("resolveFloatingBarHtmlPath: points to ../../dist/index.html from dist-electron/services with appPath fallback", () => {
  const serviceDir = path.resolve(__dirname, "../dist-electron/services");
  const fallbackApp = path.resolve(__dirname, "fallback-app");
  const resolved = resolveFloatingBarHtmlPath(serviceDir, fallbackApp, (candidate) =>
    candidate === path.resolve(__dirname, "../dist/index.html"),
  );
  assert.equal(resolved, path.resolve(__dirname, "../dist/index.html"));

  const fallback = resolveFloatingBarHtmlPath(serviceDir, fallbackApp, (candidate) =>
    candidate === path.join(fallbackApp, "dist", "index.html"),
  );
  assert.equal(fallback, path.join(fallbackApp, "dist", "index.html"));
});

test("resolveViewportRect: strips outer Win32 frame when windowed and keeps full bounds in fullscreen", () => {
  const windowedExplicit = resolveViewportRect({
    x: 100,
    y: 40,
    width: 1616,
    height: 939,
    clientX: 108,
    clientY: 71,
    clientWidth: 1600,
    clientHeight: 900,
    visible: true,
    minimized: false,
    foreground: true,
    fullscreen: false,
  });
  assert.deepEqual(windowedExplicit, { x: 108, y: 71, width: 1600, height: 900 });

  const windowedInferred = resolveViewportRect({
    x: 100,
    y: 40,
    width: 1616,
    height: 939,
    clientWidth: 1600,
    clientHeight: 900,
    visible: true,
    minimized: false,
    foreground: true,
    fullscreen: false,
  });
  assert.deepEqual(windowedInferred, { x: 108, y: 71, width: 1600, height: 900 });

  const full = resolveViewportRect({
    x: 0,
    y: 0,
    width: 2560,
    height: 1440,
    clientX: 0,
    clientY: 0,
    clientWidth: 2560,
    clientHeight: 1440,
    visible: true,
    minimized: false,
    foreground: true,
    fullscreen: true,
  });
  assert.deepEqual(full, { x: 0, y: 0, width: 2560, height: 1440 });
});
