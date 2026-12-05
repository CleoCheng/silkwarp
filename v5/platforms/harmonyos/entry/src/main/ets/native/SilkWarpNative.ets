import silkwarpNapi, { SwStats } from 'libsilkwarp_napi.so';

export const SW_CODEC_H264 = 1;
export const SW_CODEC_HEVC = 2;

export const SW_TOUCH_DOWN = 1;
export const SW_TOUCH_MOVE = 2;
export const SW_TOUCH_UP = 3;
export const SW_TOUCH_CANCEL = 4;

export const SW_ACTION_LOCK_SCREEN = 1;
export const SW_ACTION_SHOW_DESKTOP = 2;
export const SW_ACTION_TASK_MANAGER = 3;
export const SW_ACTION_TOGGLE_MUTE = 5;
export const SW_ACTION_NEXT_MONITOR = 6;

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

  static setHostMute(muted: boolean): number {
    return silkwarpNapi.setHostMute(muted);
  }

  static sendSystemAction(code: number): number {
    return silkwarpNapi.sendSystemAction(code);
  }

  static getStats(): SwStats {
    return silkwarpNapi.getStats();
  }
}
