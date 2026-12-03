import fs from "node:fs";
import path from "node:path";
import type { BubbleDockEdge, FloatingBarMode, FloatingBubbleAnchor, WindowRect } from "../types";

/**
 * Pure floating tool bubble & session bar positioning and resource helpers.
 *
 * IMPORTANT: this module must not import `electron` so Node unit tests can
 * load the compiled CommonJS module directly.
 */

export const BUBBLE_SIZE = { width: 68, height: 68 } as const;
export const BAR_SIZE = { width: 616, height: 54 } as const;
export const PANEL_MAX_SIZE = { width: 644, height: 616 } as const;
export const EDGE_MARGIN = 6;

export interface Rect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export const DEFAULT_BUBBLE_ANCHOR: FloatingBubbleAnchor = {
  edge: "right",
  ratio: 0.28,
};

const ALLOWED_EDGES: BubbleDockEdge[] = ["left", "right", "top"];

function clamp(value: number, min: number, max: number): number {
  return Math.max(min, Math.min(max, value));
}

export function normalizeBubbleMode(raw: unknown): FloatingBarMode {
  if (raw === "bubble") return "bubble";
  if (raw === "hidden") return "hidden";
  return "bar";
}

/**
 * Resolves the built renderer `dist/index.html` from compiled
 * `dist-electron/services/`, falling back to `app.getAppPath()/dist/index.html`.
 */
export function resolveFloatingBarHtmlPath(
  serviceDir: string,
  appPath?: string,
  existsFn: (candidate: string) => boolean = fs.existsSync,
): string {
  const primary = path.resolve(serviceDir, "../../dist/index.html");
  if (existsFn(primary) || !appPath) {
    return primary;
  }
  const fallback = path.join(appPath, "dist", "index.html");
  return existsFn(fallback) ? fallback : primary;
}

/**
 * Returns the inner desktop stream viewport in physical Win32 pixels so the
 * floating toolbar/bubble stays inside the remote screen instead of covering the
 * windowed caption bar.
 */
export function resolveViewportRect(winRect: WindowRect): Rect {
  const outerW = Math.max(1, winRect.width);
  const outerH = Math.max(1, winRect.height);
  if (winRect.fullscreen) {
    return { x: winRect.x, y: winRect.y, width: outerW, height: outerH };
  }
  const cw = winRect.clientWidth > 0 ? winRect.clientWidth : outerW;
  const ch = winRect.clientHeight > 0 ? winRect.clientHeight : outerH;
  const hasExplicitOrigin =
    typeof winRect.clientX === "number" &&
    Number.isFinite(winRect.clientX) &&
    typeof winRect.clientY === "number" &&
    Number.isFinite(winRect.clientY);
  if (hasExplicitOrigin) {
    return {
      x: winRect.clientX as number,
      y: winRect.clientY as number,
      width: cw,
      height: ch,
    };
  }
  const border = Math.max(0, Math.round((outerW - cw) / 2));
  const topChrome = Math.max(0, outerH - ch - border);
  return {
    x: winRect.x + border,
    y: winRect.y + topChrome,
    width: cw,
    height: ch,
  };
}

export function normalizeBubbleAnchor(raw?: Partial<FloatingBubbleAnchor> | null): FloatingBubbleAnchor {
  const edge = ALLOWED_EDGES.includes(raw?.edge as BubbleDockEdge)
    ? (raw?.edge as BubbleDockEdge)
    : DEFAULT_BUBBLE_ANCHOR.edge;
  const ratio =
    typeof raw?.ratio === "number" && Number.isFinite(raw.ratio)
      ? clamp(raw.ratio, 0.04, 0.96)
      : DEFAULT_BUBBLE_ANCHOR.ratio;
  return { edge, ratio };
}

function clampToBounds(
  rawX: number,
  rawY: number,
  width: number,
  height: number,
  boundsRect: Rect,
): { x: number; y: number } {
  const minX = boundsRect.x + EDGE_MARGIN;
  const maxX = Math.max(minX, boundsRect.x + boundsRect.width - width - EDGE_MARGIN);
  const minY = boundsRect.y + EDGE_MARGIN;
  const maxY = Math.max(minY, boundsRect.y + boundsRect.height - height - EDGE_MARGIN);
  return {
    x: Math.round(clamp(rawX, minX, maxX)),
    y: Math.round(clamp(rawY, minY, maxY)),
  };
}

function computeCollapsedBubbleOrigin(
  anchor: FloatingBubbleAnchor,
  containerRect: Rect,
  boundsRect: Rect,
): { x: number; y: number } {
  let rawX: number;
  let rawY: number;
  if (anchor.edge === "left") {
    rawX = containerRect.x + EDGE_MARGIN;
    rawY = containerRect.y + Math.round((containerRect.height - BUBBLE_SIZE.height) * anchor.ratio);
  } else if (anchor.edge === "top") {
    rawX = containerRect.x + Math.round((containerRect.width - BUBBLE_SIZE.width) * anchor.ratio);
    rawY = containerRect.y + EDGE_MARGIN;
  } else {
    rawX = containerRect.x + containerRect.width - BUBBLE_SIZE.width - EDGE_MARGIN;
    rawY = containerRect.y + Math.round((containerRect.height - BUBBLE_SIZE.height) * anchor.ratio);
  }
  return clampToBounds(rawX, rawY, BUBBLE_SIZE.width, BUBBLE_SIZE.height, boundsRect);
}

/**
 * Clamps arbitrary floating-window coordinates (`bar`, `bubble`, or expanded
 * drawer) inside `boundsRect` during an active 2D drag so the window stays
 * fully visible and reachable on any display.
 */
export function clampFloatingWindowPosition(input: {
  x: number;
  y: number;
  width: number;
  height: number;
  boundsRect: Rect;
}): Rect {
  const pos = clampToBounds(input.x, input.y, input.width, input.height, input.boundsRect);
  return { x: pos.x, y: pos.y, width: input.width, height: input.height };
}

/**
 * Clamps free bubble coordinates inside `boundsRect` during an active drag so
 * the bubble stays fully reachable on any display.
 */
export function clampBubbleFreeBounds(input: { x: number; y: number; boundsRect: Rect }): Rect {
  return clampFloatingWindowPosition({
    x: input.x,
    y: input.y,
    width: BUBBLE_SIZE.width,
    height: BUBBLE_SIZE.height,
    boundsRect: input.boundsRect,
  });
}

/**
 * Computes the Electron BrowserWindow bounds for either the collapsed floating
 * bubble/bar or the expanded tool drawer, keeping panels inside `boundsRect`
 * and opening away from the docked edge.
 */
export function computeFloatingWindowBounds(input: {
  mode: FloatingBarMode;
  expanded: boolean;
  anchor: FloatingBubbleAnchor;
  containerRect: Rect;
  boundsRect: Rect;
  barOffsetX: number;
  barOffsetY?: number;
}): {
  x: number;
  y: number;
  width: number;
  height: number;
  clampedBarOffsetX: number;
  clampedBarOffsetY: number;
} {
  const mode = normalizeBubbleMode(input.mode);
  const anchor = normalizeBubbleAnchor(input.anchor);
  const { containerRect, boundsRect } = input;
  const barOffsetY = typeof input.barOffsetY === "number" && Number.isFinite(input.barOffsetY) ? input.barOffsetY : 0;

  if (!input.expanded) {
    if (mode === "bubble") {
      const pos = computeCollapsedBubbleOrigin(anchor, containerRect, boundsRect);
      return {
        x: pos.x,
        y: pos.y,
        width: BUBBLE_SIZE.width,
        height: BUBBLE_SIZE.height,
        clampedBarOffsetX: input.barOffsetX,
        clampedBarOffsetY: barOffsetY,
      };
    }

    const width = Math.min(BAR_SIZE.width, Math.max(280, boundsRect.width - EDGE_MARGIN * 2));
    const height = BAR_SIZE.height;
    const baseX = Math.round(containerRect.x + (containerRect.width - width) / 2);
    const baseY = containerRect.y + EDGE_MARGIN;
    const pos = clampToBounds(
      baseX + Math.round(input.barOffsetX),
      baseY + Math.round(barOffsetY),
      width,
      height,
      boundsRect,
    );
    return {
      x: pos.x,
      y: pos.y,
      width,
      height,
      clampedBarOffsetX: pos.x - baseX,
      clampedBarOffsetY: pos.y - baseY,
    };
  }

  const panelWidth = Math.min(PANEL_MAX_SIZE.width, Math.max(360, boundsRect.width - EDGE_MARGIN * 2));
  const panelHeight = Math.min(PANEL_MAX_SIZE.height, Math.max(380, boundsRect.height - EDGE_MARGIN * 2));

  if (mode === "bubble") {
    const bubble = computeCollapsedBubbleOrigin(anchor, containerRect, boundsRect);
    let rawX: number;
    let rawY: number;

    if (anchor.edge === "right") {
      rawX = bubble.x + BUBBLE_SIZE.width - panelWidth;
      rawY = bubble.y;
    } else if (anchor.edge === "left") {
      rawX = bubble.x;
      rawY = bubble.y;
    } else {
      rawX = Math.round(bubble.x + BUBBLE_SIZE.width / 2 - panelWidth / 2);
      rawY = bubble.y;
    }

    const pos = clampToBounds(rawX, rawY, panelWidth, panelHeight, boundsRect);
    return {
      x: pos.x,
      y: pos.y,
      width: panelWidth,
      height: panelHeight,
      clampedBarOffsetX: input.barOffsetX,
      clampedBarOffsetY: barOffsetY,
    };
  }

  const baseX = Math.round(containerRect.x + (containerRect.width - panelWidth) / 2);
  const baseY = containerRect.y + EDGE_MARGIN;
  const pos = clampToBounds(
    baseX + Math.round(input.barOffsetX),
    baseY + Math.round(barOffsetY),
    panelWidth,
    panelHeight,
    boundsRect,
  );
  return {
    x: pos.x,
    y: pos.y,
    width: panelWidth,
    height: panelHeight,
    clampedBarOffsetX: pos.x - baseX,
    clampedBarOffsetY: pos.y - baseY,
  };
}

/**
 * Snaps a dragged bubble to the nearest left/right/top edge of `containerRect`.
 * Top docking requires the bubble center to be within 44 px of the top edge and
 * noticeably closer to top than either side so normal upper-corner drags dock
 * cleanly to left/right without blocking browser tabs.
 */
export function snapBubbleToEdge(input: {
  bubbleRect: Rect;
  containerRect: Rect;
}): FloatingBubbleAnchor {
  const { bubbleRect, containerRect } = input;
  const cx = bubbleRect.x + bubbleRect.width / 2;
  const cy = bubbleRect.y + bubbleRect.height / 2;

  const dLeft = Math.max(0, cx - containerRect.x);
  const dRight = Math.max(0, containerRect.x + containerRect.width - cx);
  const dTop = Math.max(0, cy - containerRect.y);

  if (dTop <= 44 && dTop + 20 < Math.min(dLeft, dRight)) {
    const availW = Math.max(1, containerRect.width - bubbleRect.width);
    const ratio = clamp((bubbleRect.x - containerRect.x) / availW, 0.04, 0.96);
    return { edge: "top", ratio: Math.round(ratio * 10000) / 10000 };
  }

  const edge: BubbleDockEdge = dLeft <= dRight ? "left" : "right";
  const availH = Math.max(1, containerRect.height - bubbleRect.height);
  const ratio = clamp((bubbleRect.y - containerRect.y) / availH, 0.04, 0.96);
  return { edge, ratio: Math.round(ratio * 10000) / 10000 };
}
