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
export const setHostMute: (muted: boolean) => number;
export const sendSystemAction: (actionCode: number) => number;
export const getStats: () => SwStats;
