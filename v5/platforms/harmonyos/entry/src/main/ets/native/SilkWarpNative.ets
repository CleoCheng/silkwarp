import silkwarpNapi, {
  SwConnectConfig,
  SwDiagnostics,
  SwStats,
} from 'libsilkwarp_napi.so';

export const SW_CODEC_H264 = 1;
export const SW_CODEC_HEVC = 2;
export const SW_CODEC_AV1 = 3;

export const SW_TOUCH_DOWN = 1;
export const SW_TOUCH_MOVE = 2;
export const SW_TOUCH_UP = 3;
export const SW_TOUCH_CANCEL = 4;

export const SW_ACTION_LOCK_SCREEN = 1;
export const SW_ACTION_SHOW_DESKTOP = 2;
export const SW_ACTION_TASK_MANAGER = 3;
export const SW_ACTION_CTRL_ALT_DEL = 4;
export const SW_ACTION_TOGGLE_MUTE = 5;
export const SW_ACTION_NEXT_MONITOR = 6;
export const SW_ACTION_ALT_TAB = 7;
export const SW_ACTION_OPEN_EXPLORER = 8;
export const SW_ACTION_PULL_CLIPBOARD_FILES = 9;
export const SW_ACTION_TOGGLE_PRIVACY_CURTAIN = 10;
export const SW_ACTION_ENABLE_PRIVACY_CURTAIN = 11;
export const SW_ACTION_DISABLE_PRIVACY_CURTAIN = 12;

export const SW_CONN_DISCONNECTED = 0;
export const SW_CONN_CONNECTING = 1;
export const SW_CONN_CONNECTED = 2;
export const SW_CONN_RECONNECTING = 3;

export const SW_CHROMA_UNCHANGED = 0;
export const SW_CHROMA_YUV420 = 1;
export const SW_CHROMA_YUV444 = 2;

export const SW_CAPTURE_BACKEND_DXGI = 0;
export const SW_CAPTURE_BACKEND_WGC = 1;
export const SW_CAPTURE_BACKEND_GDI = 2;

export const SW_FT_DIR_UPLOAD = 0;
export const SW_FT_DIR_DOWNLOAD = 1;

export const SW_FT_STATE_PREPARING = 0;
export const SW_FT_STATE_OFFERING = 1;
export const SW_FT_STATE_ACTIVE = 2;
export const SW_FT_STATE_COMPLETED = 3;
export const SW_FT_STATE_CANCELLED = 4;
export const SW_FT_STATE_FAILED = 5;
export const SW_FT_STATE_NO_FILES = 6;

export { SwConnectConfig, SwDiagnostics, SwStats };

export class SilkWarpNative {
  static connect(hostIp: string, port: number = 19850, bitrateKbps: number = 16000): number {
    return silkwarpNapi.connect(hostIp, port, SW_CODEC_HEVC, 60, bitrateKbps);
  }

  static connectPublic(
    directHost: string,
    relayCsv: string,
    hostId: string,
    secret: string,
    bitrateKbps: number = 16000
  ): number {
    return silkwarpNapi.connectPublic(directHost, 19850, relayCsv, hostId, secret, false, SW_CODEC_HEVC, 60, bitrateKbps);
  }

  static connectEx(config: SwConnectConfig): number {
    return silkwarpNapi.connectEx(config);
  }

  static reconnect(): number {
    return silkwarpNapi.reconnect();
  }

  static disconnect(): void {
    silkwarpNapi.disconnect();
  }

  static sendTouch(pointerId: number, phase: number, normX: number, normY: number, pressure: number = 65535): number {
    return silkwarpNapi.sendTouch(pointerId, phase, normX, normY, pressure);
  }

  static sendMouseRel(dx: number, dy: number): number {
    return silkwarpNapi.sendMouseRel(dx, dy);
  }

  static sendMouseClick(button: number): void {
    silkwarpNapi.sendMouseButton(button, true);
    silkwarpNapi.sendMouseButton(button, false);
  }

  static setBitrateLive(bitrateKbps: number, forceKeyframe: boolean = false): number {
    return silkwarpNapi.setBitrateLive(bitrateKbps, forceKeyframe);
  }

  static reconfigStream(
    width: number = 0,
    height: number = 0,
    targetFps: number = 0,
    bitrateKbps: number = 0,
    clarityLock: boolean = false,
    chromaMode: number = SW_CHROMA_UNCHANGED,
    forceKeyframe: boolean = false
  ): number {
    return silkwarpNapi.reconfigStream(
      width,
      height,
      targetFps,
      bitrateKbps,
      clarityLock,
      chromaMode,
      forceKeyframe
    );
  }

  static setHostMute(muted: boolean): number {
    return silkwarpNapi.setHostMute(muted);
  }

  static sendSystemAction(code: number): number {
    return silkwarpNapi.sendSystemAction(code);
  }

  static sendClipboardImagePng(pngData: ArrayBuffer | Uint8Array): number {
    return silkwarpNapi.sendClipboardImagePng(pngData);
  }

  static setDownloadDir(dirUtf8: string): number {
    return silkwarpNapi.setDownloadDir(dirUtf8);
  }

  static sendFile(localPathUtf8: string): number {
    return silkwarpNapi.sendFile(localPathUtf8);
  }

  static pullClipboardFiles(): number {
    return silkwarpNapi.pullClipboardFiles();
  }

  static cancelFileTransfer(): number {
    return silkwarpNapi.cancelFileTransfer();
  }

  static sendMicPcm(
    pcmData: ArrayBuffer | Int16Array,
    sampleRate: number = 48000,
    channels: number = 1
  ): number {
    return silkwarpNapi.sendMicPcm(sampleRate, channels, pcmData);
  }

  static getStats(): SwStats {
    return silkwarpNapi.getStats();
  }

  static getDiagnostics(): SwDiagnostics {
    return silkwarpNapi.getDiagnostics();
  }
}
