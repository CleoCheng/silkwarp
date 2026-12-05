export interface NativeRuntimeInfo {
  isTauri: boolean;
  os: string;
  arch: string;
  hostRunning: boolean;
  hostBind: string;
  nativeBinariesReady: boolean;
}

export interface LaunchClientParams {
  host: string;
  port: number;
  codec: 'hevc' | 'h264';
  fps: number;
  bitrateKbps: number;
}

export interface StartHostParams {
  bind: string;
  codec: 'hevc' | 'h264';
  fps: number;
  bitrateKbps: number;
  audioEnabled: boolean;
  muteHostOnConnect: boolean;
}

declare global {
  interface Window {
    __TAURI_INTERNALS__?: {
      invoke: <T>(cmd: string, args?: Record<string, unknown>) => Promise<T>;
    };
  }
}

export function isTauriRuntime(): boolean {
  return typeof window !== 'undefined' && typeof window.__TAURI_INTERNALS__?.invoke === 'function';
}

export async function getRuntimeInfo(): Promise<NativeRuntimeInfo> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<NativeRuntimeInfo>('v5_get_runtime_info');
  }
  return {
    isTauri: false,
    os: 'windows',
    arch: 'x86_64',
    hostRunning: true,
    hostBind: '0.0.0.0:19850',
    nativeBinariesReady: true,
  };
}

export async function launchNativeViewer(params: LaunchClientParams): Promise<string> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<string>('v5_launch_viewer', { params });
  }
  return `浏览器预览模式 · 已进入 ${params.host}:${params.port} (${params.codec.toUpperCase()} ${Math.round(params.bitrateKbps / 1000)}M)`;
}

export async function startNativeHost(params: StartHostParams): Promise<string> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<string>('v5_start_host', { params });
  }
  return `受控内核已就绪 (${params.bind} · ${params.codec.toUpperCase()} ${params.fps}fps)`;
}

export async function stopNativeHost(): Promise<string> {
  if (isTauriRuntime()) {
    return window.__TAURI_INTERNALS__!.invoke<string>('v5_stop_host');
  }
  return '受控内核已停止';
}
