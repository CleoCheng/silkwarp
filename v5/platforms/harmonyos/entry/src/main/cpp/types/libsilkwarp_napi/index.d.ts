export interface SwStats {
  rttMs: number;
  rxBitrateMbps: number;
  videoFrames: number;
  audioFrames: number;
  fecRecovered: number;
  droppedFrames: number;
  width: number;
  height: number;
  codec: number;
  routeMode: number;
  connected: boolean;
}

export interface SwConnectConfig {
  directHost?: string;
  directPort?: number;
  relayCsv?: string;
  hostId?: string;
  secret?: string;
  forceRelayOnly?: boolean;
  preferredCodec?: number;
  maxWidth?: number;
  maxHeight?: number;
  targetFps?: number;
  targetBitrateKbps?: number;
  clarityLock?: boolean;
  preferYuv444?: boolean;
  enableAutoReconnect?: boolean;
  enableRelayUpgrade?: boolean;
  connectTimeoutMs?: number;
}

export interface SwDiagnostics {
  rttUs: number;
  rttMs: number;
  rxBitrateKbps: number;
  rxBitrateMbps: number;
  reconnectAttempts: number;
  relayUpgradeCount: number;
  lossPermille: number;
  actualFpsX10: number;
  actualFps: number;
  videoFrames: number;
  audioFrames: number;
  nackRecoveredFrames: number;
  fecRecoveredShards: number;
  droppedFrames: number;
  width: number;
  height: number;
  codec: number;
  isYuv444: boolean;
  privacyCurtainActive: boolean;
  captureBackend: number;
  connectionState: number;
  routeMode: number;
}

export const connect: (
  hostIp: string,
  port: number,
  codec: number,
  fps: number,
  bitrateKbps: number
) => number;

export const connectPublic: (
  directHost: string,
  directPort: number,
  relayCsv: string,
  hostId: string,
  secret: string,
  forceRelay: boolean,
  codec: number,
  fps: number,
  bitrateKbps: number
) => number;

export const connectEx: (config: SwConnectConfig) => number;
export const reconnect: () => number;
export const disconnect: () => void;

export const sendTouch: (
  pointerId: number,
  phase: number,
  normX: number,
  normY: number,
  pressure: number
) => number;

export const sendMouseRel: (dx: number, dy: number) => number;
export const sendMouseButton: (button: number, down: boolean) => number;
export const setBitrateLive: (bitrateKbps: number, forceKeyframe: boolean) => number;
export const reconfigStream: (
  width: number,
  height: number,
  targetFps: number,
  bitrateKbps: number,
  clarityLock: boolean,
  chromaMode: number,
  forceKeyframe: boolean
) => number;
export const setHostMute: (muted: boolean) => number;
export const sendSystemAction: (actionCode: number) => number;
export const sendClipboardImagePng: (pngData: ArrayBuffer | Uint8Array) => number;
export const setDownloadDir: (dirUtf8: string) => number;
export const sendFile: (localPathUtf8: string) => number;
export const pullClipboardFiles: () => number;
export const cancelFileTransfer: () => number;
export const sendMicPcm: (
  sampleRate: number,
  channels: number,
  pcmData: ArrayBuffer | Int16Array
) => number;
export const getStats: () => SwStats;
export const getDiagnostics: () => SwDiagnostics;
