import { app, BrowserWindow, screen } from "electron";
import path from "node:path";
import type { ActiveSessionState, FloatingBarMode, FloatingBubbleAnchor, WindowRect } from "../types";
import {
  BAR_SIZE,
  BUBBLE_SIZE,
  DEFAULT_BUBBLE_ANCHOR,
  EDGE_MARGIN,
  type Rect,
  clampBubbleFreeBounds,
  clampFloatingWindowPosition,
  computeFloatingWindowBounds,
  normalizeBubbleAnchor,
  normalizeBubbleMode,
  resolveFloatingBarHtmlPath,
  resolveViewportRect,
  snapBubbleToEdge,
} from "./floatingBubbleLayout";

export interface FloatingBarWindowOptions {
  mode?: FloatingBarMode;
  anchor?: FloatingBubbleAnchor;
  onPrefsChange?: (prefs: { mode: FloatingBarMode; anchor: FloatingBubbleAnchor }) => void;
  onReadyHwnd?: (hwndDecimal: string) => void;
}

/**
 * Floating remote-session tool bubble / top control bar.
 *
 * Tracks the Moonlight stream window in physical Win32 pixels, converts them
 * to DIPs via `screen.screenToDipRect`, uses full display bounds during
 * fullscreen sessions so the bubble stays accessible on every edge, and docks
 * smoothly after dragging.
 */
export class FloatingBarWindow {
  private win: BrowserWindow | null = null;
  private mode: FloatingBarMode;
  private anchor: FloatingBubbleAnchor;
  private expanded = false;
  private dragging = false;
  private dragGrab: { offsetX: number; offsetY: number; width: number; height: number } | null = null;
  private offsetX = 0;
  private offsetY = 0;
  private lastRect: WindowRect | null = null;
  private lastAppliedBounds: Rect | null = null;
  private lastState: ActiveSessionState | null = null;
  private ready = false;
  private loaded = false;
  private readyFallbackTimer: NodeJS.Timeout | null = null;
  private topmostBoostTimer: NodeJS.Timeout | null = null;
  private readonly onPrefsChange: ((prefs: { mode: FloatingBarMode; anchor: FloatingBubbleAnchor }) => void) | null;
  private readonly onReadyHwnd: ((hwndDecimal: string) => void) | null;

  constructor(options: FloatingBarWindowOptions = {}) {
    this.mode = normalizeBubbleMode(options.mode);
    this.anchor = normalizeBubbleAnchor(options.anchor ?? DEFAULT_BUBBLE_ANCHOR);
    this.onPrefsChange = options.onPrefsChange ?? null;
    this.onReadyHwnd = options.onReadyHwnd ?? null;
    this.create();
  }

  private create(): void {
    const initialSize = this.mode === "bubble" ? BUBBLE_SIZE : BAR_SIZE;
    this.win = new BrowserWindow({
      ...initialSize,
      frame: false,
      transparent: true,
      resizable: false,
      skipTaskbar: true,
      hasShadow: false,
      alwaysOnTop: true,
      backgroundColor: "#00000000",
      show: false,
      webPreferences: {
        preload: path.join(__dirname, "../preload.js"),
        contextIsolation: true,
        nodeIntegration: false,
      },
    });

    const win = this.win;
    win.setAlwaysOnTop(true, "screen-saver", 1);

    win.webContents.on("did-fail-load", (_evt, code, desc, url) => {
      console.error(`FloatingBarWindow failed to load (${code}) ${url}: ${desc}`);
    });

    if (process.env.VITE_DEV_SERVER_URL) {
      void win.loadURL(`${process.env.VITE_DEV_SERVER_URL}#session-bar`).catch((err) => {
        console.error("FloatingBarWindow dev load failed:", err);
      });
    } else {
      const htmlPath = resolveFloatingBarHtmlPath(__dirname, app.getAppPath());
      void win.loadFile(htmlPath, { hash: "session-bar" }).catch((err) => {
        console.error(`FloatingBarWindow failed loading ${htmlPath}:`, err);
      });
    }

    const markReady = () => {
      if (this.ready || win.isDestroyed()) return;
      this.ready = true;
      if (this.readyFallbackTimer) {
        clearTimeout(this.readyFallbackTimer);
        this.readyFallbackTimer = null;
      }
      const hwnd = this.getNativeHwndDecimal();
      if (hwnd) this.onReadyHwnd?.(hwnd);
      if (this.mode !== "hidden" || this.expanded) {
        const hiddenTarget = this.lastRect !== null && (this.lastRect.minimized || !this.lastRect.visible);
        if (!hiddenTarget) {
          this.positionFor(this.lastRect);
          win.showInactive();
          this.reassertTopmost(true);
        }
      }
      this.flushState();
    };

    win.once("ready-to-show", markReady);

    win.webContents.on("did-finish-load", () => {
      this.loaded = true;
      markReady();
      this.flushState();
    });

    // Transparent frameless Electron windows on Windows occasionally skip or
    // delay `ready-to-show`; guarantee visibility once content is ready.
    this.readyFallbackTimer = setTimeout(() => {
      this.readyFallbackTimer = null;
      markReady();
    }, 500);
    this.readyFallbackTimer.unref?.();

    win.on("closed", () => {
      if (this.readyFallbackTimer) {
        clearTimeout(this.readyFallbackTimer);
        this.readyFallbackTimer = null;
      }
      if (this.topmostBoostTimer) {
        clearTimeout(this.topmostBoostTimer);
        this.topmostBoostTimer = null;
      }
      this.win = null;
      this.ready = false;
      this.loaded = false;
      this.dragging = false;
      this.dragGrab = null;
      this.lastAppliedBounds = null;
    });
  }

  private reassertTopmost(scheduleFollowUp = false): void {
    const win = this.win;
    if (!win || win.isDestroyed()) return;
    try {
      win.setAlwaysOnTop(true, "screen-saver", 1);
      win.moveTop();
    } catch {
      // ignore if window is closing
    }
    if (scheduleFollowUp) {
      if (this.topmostBoostTimer) clearTimeout(this.topmostBoostTimer);
      this.topmostBoostTimer = setTimeout(() => {
        this.topmostBoostTimer = null;
        const cur = this.win;
        if (!cur || cur.isDestroyed() || !cur.isVisible()) return;
        try {
          cur.setAlwaysOnTop(true, "screen-saver", 1);
          cur.moveTop();
        } catch {
          // ignore
        }
      }, 380);
      this.topmostBoostTimer.unref?.();
    }
  }

  ensureVisibleOnTop(): void {
    const win = this.win;
    if (!win || win.isDestroyed()) return;
    if (this.mode === "hidden" && !this.expanded) return;
    const hiddenTarget = this.lastRect !== null && (this.lastRect.minimized || !this.lastRect.visible);
    if (hiddenTarget) return;
    this.positionFor(this.lastRect);
    if (!win.isVisible()) {
      win.showInactive();
    }
    this.reassertTopmost(true);
  }

  getNativeHwndDecimal(): string {
    const win = this.win;
    if (!win || win.isDestroyed()) return "";
    try {
      const buf = win.getNativeWindowHandle();
      if (buf.length >= 8) {
        return buf.readBigInt64LE(0).toString(10);
      }
      if (buf.length >= 4) {
        return String(buf.readInt32LE(0));
      }
    } catch {
      // ignore if window handle is unavailable
    }
    return "";
  }

  getMode(): FloatingBarMode {
    return this.mode;
  }

  getAnchor(): FloatingBubbleAnchor {
    return { ...this.anchor };
  }

  private resolveContainerAndBounds(winRect: WindowRect | null): { containerRect: Rect; boundsRect: Rect } {
    if (winRect === null) {
      const primary = screen.getPrimaryDisplay();
      return { containerRect: primary.workArea, boundsRect: primary.workArea };
    }
    const viewport = resolveViewportRect(winRect);
    const dipRect = screen.screenToDipRect(null, {
      x: viewport.x,
      y: viewport.y,
      width: Math.max(1, viewport.width),
      height: Math.max(1, viewport.height),
    });
    const display = screen.getDisplayMatching(dipRect);
    const boundsRect = winRect.fullscreen ? display.bounds : display.workArea;
    return { containerRect: dipRect, boundsRect };
  }

  private positionFor(winRect: WindowRect | null): void {
    const win = this.win;
    if (!win || win.isDestroyed() || this.dragging) return;

    const { containerRect, boundsRect } = this.resolveContainerAndBounds(winRect);
    const computed = computeFloatingWindowBounds({
      mode: this.mode,
      expanded: this.expanded,
      anchor: this.anchor,
      containerRect,
      boundsRect,
      barOffsetX: this.offsetX,
      barOffsetY: this.offsetY,
    });
    this.offsetX = computed.clampedBarOffsetX;
    this.offsetY = computed.clampedBarOffsetY;

    const prev = this.lastAppliedBounds;
    if (
      prev &&
      prev.x === computed.x &&
      prev.y === computed.y &&
      prev.width === computed.width &&
      prev.height === computed.height
    ) {
      return;
    }

    const sizeChanged = !prev || prev.width !== computed.width || prev.height !== computed.height;
    this.lastAppliedBounds = {
      x: computed.x,
      y: computed.y,
      width: computed.width,
      height: computed.height,
    };
    if (sizeChanged) {
      win.setBounds(this.lastAppliedBounds, false);
    } else {
      // Avoid Windows DPI resizable:false size drift during pure position updates.
      win.setPosition(computed.x, computed.y, false);
    }
  }

  updateAnchor(winRect: WindowRect | null): void {
    const win = this.win;
    if (!win || win.isDestroyed()) return;

    const prevFullscreen = Boolean(this.lastRect?.fullscreen);
    const prevForeground = Boolean(this.lastRect?.foreground);
    this.lastRect = winRect;

    // Zero-overlay mode: keep the transparent Electron window completely hidden
    // unless expanded via hotkey (Ctrl+Alt+B), so Windows DWM stays in
    // Independent Flip / Direct Flip over Moonlight's D3D11 swapchain.
    if (this.mode === "hidden" && !this.expanded) {
      if (win.isVisible()) win.hide();
      return;
    }

    if (winRect !== null && (winRect.minimized || !winRect.visible)) {
      if (win.isVisible()) win.hide();
      return;
    }

    this.positionFor(winRect);
    if (this.ready && !win.isVisible()) {
      win.showInactive();
      this.reassertTopmost(true);
    } else if (
      this.ready &&
      (Boolean(winRect?.fullscreen) !== prevFullscreen ||
        (Boolean(winRect?.foreground) && !prevForeground) ||
        (winRect !== null && prevFullscreen === false && !this.lastAppliedBounds))
    ) {
      this.reassertTopmost(Boolean(winRect?.fullscreen) !== prevFullscreen);
    }
  }

  setMode(mode: FloatingBarMode): void {
    const next = normalizeBubbleMode(mode);
    if (this.mode === next) return;
    this.mode = next;
    this.dragging = false;
    this.dragGrab = null;
    this.updateAnchor(this.lastRect);
    this.onPrefsChange?.({ mode: this.mode, anchor: this.getAnchor() });
  }

  setExpanded(expanded: boolean): void {
    if (this.expanded === expanded) return;
    this.expanded = expanded;
    this.dragging = false;
    this.dragGrab = null;
    if (!this.win || this.win.isDestroyed()) return;
    this.updateAnchor(this.lastRect);
    if (expanded) {
      this.flushState();
      if (this.win.isVisible()) {
        this.win.focus();
      }
    }
  }

  toggleExpanded(): boolean {
    const next = !this.expanded;
    this.setExpanded(next);
    return next;
  }

  isExpanded(): boolean {
    return this.expanded;
  }

  isFocused(): boolean {
    return Boolean(this.win && !this.win.isDestroyed() && this.win.isFocused());
  }

  beginDrag(): void {
    const win = this.win;
    if (!win || win.isDestroyed()) return;
    const cursor = screen.getCursorScreenPoint();
    const bounds = win.getBounds();
    const width = this.lastAppliedBounds?.width || bounds.width;
    const height = this.lastAppliedBounds?.height || bounds.height;
    this.dragging = true;
    this.dragGrab = {
      offsetX: cursor.x - bounds.x,
      offsetY: cursor.y - bounds.y,
      width,
      height,
    };
  }

  updateDrag(): void {
    const win = this.win;
    if (!win || win.isDestroyed()) return;
    if (!this.dragging || !this.dragGrab) {
      this.beginDrag();
    }
    const grab = this.dragGrab;
    if (!grab) return;
    const cursor = screen.getCursorScreenPoint();
    const rawX = cursor.x - grab.offsetX;
    const rawY = cursor.y - grab.offsetY;
    const display = screen.getDisplayNearestPoint(cursor);
    const boundsRect = this.lastRect?.fullscreen ? display.bounds : display.workArea;
    const clamped = clampFloatingWindowPosition({
      x: rawX,
      y: rawY,
      width: grab.width,
      height: grab.height,
      boundsRect,
    });
    const prev = this.lastAppliedBounds;
    if (prev && prev.x === clamped.x && prev.y === clamped.y) return;
    this.lastAppliedBounds = clamped;
    win.setPosition(clamped.x, clamped.y, false);
  }

  endDrag(): void {
    const win = this.win;
    const wasDragging = this.dragging;
    const grab = this.dragGrab;
    this.dragging = false;
    this.dragGrab = null;
    if (!win || win.isDestroyed() || !wasDragging) return;

    const curBounds = this.lastAppliedBounds ?? win.getBounds();
    const width = grab?.width || curBounds.width;
    const height = grab?.height || curBounds.height;
    const finalRect: Rect = { x: curBounds.x, y: curBounds.y, width, height };
    const { containerRect } = this.resolveContainerAndBounds(this.lastRect);

    if (this.mode === "bubble" && !this.expanded) {
      this.anchor = snapBubbleToEdge({ bubbleRect: finalRect, containerRect });
      this.positionFor(this.lastRect);
      this.onPrefsChange?.({ mode: this.mode, anchor: this.getAnchor() });
      return;
    }

    if (this.mode === "bar") {
      const baseX = Math.round(containerRect.x + (containerRect.width - width) / 2);
      const baseY = containerRect.y + EDGE_MARGIN;
      this.offsetX = Math.round(finalRect.x - baseX);
      this.offsetY = Math.round(finalRect.y - baseY);
      this.positionFor(this.lastRect);
    }
  }

  moveBubbleTo(screenX: number, screenY: number): void {
    const win = this.win;
    if (!win || win.isDestroyed() || this.expanded || this.mode !== "bubble") return;
    this.dragging = true;
    const display = screen.getDisplayMatching({
      x: Math.round(screenX),
      y: Math.round(screenY),
      width: BUBBLE_SIZE.width,
      height: BUBBLE_SIZE.height,
    });
    const boundsRect = this.lastRect?.fullscreen ? display.bounds : display.workArea;
    const clamped = clampBubbleFreeBounds({ x: screenX, y: screenY, boundsRect });
    this.lastAppliedBounds = clamped;
    win.setPosition(clamped.x, clamped.y, false);
  }

  finishBubbleDrag(): void {
    const win = this.win;
    const wasDragging = this.dragging;
    this.dragging = false;
    this.dragGrab = null;
    if (!win || win.isDestroyed() || !wasDragging || this.expanded || this.mode !== "bubble") return;

    const bubbleRect = this.lastAppliedBounds ?? win.getBounds();
    const { containerRect } = this.resolveContainerAndBounds(this.lastRect);
    this.anchor = snapBubbleToEdge({ bubbleRect, containerRect });
    this.positionFor(this.lastRect);
    this.onPrefsChange?.({ mode: this.mode, anchor: this.getAnchor() });
  }

  nudgeOffset(deltaX: number, deltaY = 0): void {
    this.offsetX += Math.round(deltaX);
    this.offsetY += Math.round(deltaY);
    this.updateAnchor(this.lastRect);
  }

  sendSessionState(state: ActiveSessionState | null): void {
    this.lastState = state;
    this.flushState();
  }

  private flushState(): void {
    if (!this.loaded) return;
    if (this.mode === "hidden" && !this.expanded) return;
    const win = this.win;
    if (!win || win.isDestroyed()) return;
    try {
      win.webContents.send("session:stateChanged", this.lastState);
    } catch {
      // window tearing down
    }
  }

  show(): void {
    const win = this.win;
    if (!win || win.isDestroyed()) return;
    this.positionFor(this.lastRect);
    win.showInactive();
    win.setAlwaysOnTop(true, "screen-saver", 1);
  }

  hide(): void {
    const win = this.win;
    if (!win || win.isDestroyed()) return;
    if (win.isVisible()) win.hide();
  }

  destroy(): void {
    if (this.readyFallbackTimer) {
      clearTimeout(this.readyFallbackTimer);
      this.readyFallbackTimer = null;
    }
    if (this.topmostBoostTimer) {
      clearTimeout(this.topmostBoostTimer);
      this.topmostBoostTimer = null;
    }
    const win = this.win;
    this.win = null;
    this.ready = false;
    this.loaded = false;
    this.dragging = false;
    this.dragGrab = null;
    this.lastAppliedBounds = null;
    this.lastState = null;
    if (!win) return;
    try {
      if (!win.isDestroyed()) win.destroy();
    } catch {
      // already gone
    }
  }
}
