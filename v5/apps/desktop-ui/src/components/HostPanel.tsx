import { Dispatch, SetStateAction, useCallback, useState } from 'react';
import { Check, Copy, Cpu, Play, RefreshCw, Shield, ShieldCheck, Sliders, Square, Trash2, Volume2 } from 'lucide-react';
import { HotkeyConflictPanel } from './HotkeyConflictPanel';
import { UseVirtualDisplayDeployResult, VirtualDisplayCard } from './VirtualDisplayCard';
import {
  getHostServiceStatus,
  getRuntimeInfo,
  HotkeyConflictReport,
  installHostService,
  isTauriRuntime,
  NativeRuntimeInfo,
  sendControlPlaneHeartbeat,
  uninstallHostService,
  VideoCodecOption,
} from '../lib/bridge';

export interface ServiceFeedback {
  kind: 'info' | 'ok' | 'err';
  text: string;
}

export interface UseHostServiceParams {
  runtime: NativeRuntimeInfo | null;
  hostBind: string;
  hostCodec: VideoCodecOption;
  hostFps: number;
  hostBitrate: number;
  hostAudio: boolean;
  hostAutoMute: boolean;
  hostArsEnabled: boolean;
  setRuntime: Dispatch<SetStateAction<NativeRuntimeInfo | null>>;
  setBannerMsg: Dispatch<SetStateAction<string>>;
}

export interface UseHostServiceResult {
  serviceBusy: boolean;
  serviceRefreshing: boolean;
  serviceFeedback: ServiceFeedback | null;
  refreshHostServiceStatus: (showFeedback?: boolean) => Promise<void>;
  handleInstallOrSyncHostService: (isSync?: boolean) => Promise<void>;
  handleUninstallHostService: () => Promise<void>;
}

const BANNER_STYLE_MAP = {
  err: { color: '#fca5a5', background: 'rgba(239,68,68,0.12)', border: '1px solid rgba(239,68,68,0.34)' },
  ok: { color: '#6ee7b7', background: 'rgba(16,185,129,0.1)', border: '1px solid rgba(16,185,129,0.32)' },
  info: { color: '#7dd3fc', background: 'rgba(56,189,248,0.08)', border: '1px solid rgba(56,189,248,0.2)' },
} as const;

/**
 * Root-mounted Windows SYSTEM host service hook.
 * Mounted unconditionally at App root so service actions remain available to
 * the global context menu and survive tab switches cleanly.
 */
export function useHostService(params: UseHostServiceParams): UseHostServiceResult {
  const {
    runtime, hostBind, hostCodec, hostFps, hostBitrate,
    hostAudio, hostAutoMute, hostArsEnabled, setRuntime, setBannerMsg,
  } = params;
  const [serviceBusy, setServiceBusy] = useState(false);
  const [serviceRefreshing, setServiceRefreshing] = useState(false);
  const [serviceFeedback, setServiceFeedback] = useState<ServiceFeedback | null>(null);

  const refreshHostServiceStatus = useCallback(
    async (showFeedback = false) => {
      setServiceRefreshing(true);
      try {
        const status = await getHostServiceStatus();
        const refreshed = await getRuntimeInfo().catch(() => null);
        if (refreshed) {
          setRuntime({
            ...refreshed,
            hostServiceInstalled: status.installed,
            hostServiceRunning: status.running,
            hostServiceState: status.state,
            hostRunning: status.running || refreshed.hostRunning,
          });
        } else {
          setRuntime((prev) =>
            prev
              ? {
                  ...prev,
                  hostServiceInstalled: status.installed,
                  hostServiceRunning: status.running,
                  hostServiceState: status.state,
                  hostRunning: status.running ? true : prev.hostServiceRunning ? false : prev.hostRunning,
                }
              : prev
          );
        }
        if (showFeedback) {
          const text = status.running
            ? '系统服务 SilkWarpV5HostSvc 正在以 SYSTEM 权限运行（支持锁屏 / UAC 穿透与真 Ctrl+Alt+Del）'
            : status.installed
              ? `系统服务已安装，当前状态：${status.state}`
              : '当前未安装 Windows 系统服务（运行于普通用户态）';
          setServiceFeedback({ kind: status.running ? 'ok' : 'info', text });
        }
      } catch (err) {
        if (showFeedback) {
          setServiceFeedback({
            kind: 'err',
            text: `查询系统服务状态失败：${err instanceof Error ? err.message : String(err)}`,
          });
        }
      } finally {
        setServiceRefreshing(false);
      }
    },
    [setRuntime]
  );

  const handleInstallOrSyncHostService = useCallback(
    async (isSync = false) => {
      if (!runtime) return;
      setServiceBusy(true);
      setServiceFeedback({
        kind: 'info',
        text: isSync
          ? '正在将当前配置安全写入服务配置并同步重启系统服务（如需授权请在 UAC 弹窗点「是」）...'
          : '正在安装并启用 Windows 系统服务（请在弹出的 Windows UAC 窗口点击「是」）...',
      });
      try {
        const status = await installHostService({
          bind: hostBind, codec: hostCodec, fps: hostFps, bitrateKbps: hostBitrate,
          audioEnabled: hostAudio, muteHostOnConnect: hostAutoMute, arsEnabled: hostArsEnabled,
        });
        const refreshed = await getRuntimeInfo().catch(() => null);
        if (refreshed) {
          setRuntime(refreshed);
        } else {
          setRuntime((prev) =>
            prev
              ? {
                  ...prev,
                  hostRunning: status.running || prev.hostRunning,
                  hostBind,
                  hostServiceInstalled: status.installed,
                  hostServiceRunning: status.running,
                  hostServiceState: status.state,
                  session: { ...prev.session, arsEnabled: hostArsEnabled },
                }
              : prev
          );
        }
        const okText = status.running
          ? isSync
            ? '已将最新凭据、编码/ARS 配置与核心二进制同步至系统服务，SYSTEM 受控内核运行中。'
            : 'Windows 系统服务已安装并启动（SYSTEM 运行中），现已支持锁屏 / UAC 穿透与真 Ctrl+Alt+Del。'
          : `系统服务已安装（当前状态：${status.state}），请稍候点击刷新确认运行状态。`;
        setServiceFeedback({ kind: status.running ? 'ok' : 'info', text: okText });
        setBannerMsg('');
        if (status.running) sendControlPlaneHeartbeat(true).catch(() => {});
      } catch (err) {
        setServiceFeedback({ kind: 'err', text: err instanceof Error ? err.message : String(err) });
        setBannerMsg('');
      } finally {
        setServiceBusy(false);
      }
    },
    [hostArsEnabled, hostAudio, hostAutoMute, hostBind, hostBitrate, hostCodec, hostFps, runtime, setBannerMsg, setRuntime]
  );

  const handleUninstallHostService = useCallback(async () => {
    setServiceBusy(true);
    setServiceFeedback({
      kind: 'info',
      text: '正在卸载 Windows 系统服务并切回用户态受控（请在 UAC 弹窗点击「是」）...',
    });
    try {
      const status = await uninstallHostService();
      const refreshed = await getRuntimeInfo().catch(() => null);
      if (refreshed) {
        setRuntime(refreshed);
      } else {
        setRuntime((prev) =>
          prev
            ? {
                ...prev,
                hostServiceInstalled: status.installed,
                hostServiceRunning: status.running,
                hostServiceState: status.state,
              }
            : prev
        );
      }
      setServiceFeedback({
        kind: 'ok',
        text: '已卸载 Windows 系统服务并清理服务配置，已自动切换回普通用户态受控模式。',
      });
      setBannerMsg('');
      sendControlPlaneHeartbeat(Boolean(refreshed?.hostRunning ?? true)).catch(() => {});
    } catch (err) {
      setServiceFeedback({ kind: 'err', text: err instanceof Error ? err.message : String(err) });
      setBannerMsg('');
    } finally {
      setServiceBusy(false);
    }
  }, [setBannerMsg, setRuntime]);

  return {
    serviceBusy,
    serviceRefreshing,
    serviceFeedback,
    refreshHostServiceStatus,
    handleInstallOrSyncHostService,
    handleUninstallHostService,
  };
}

export interface HostPanelProps {
  runtime: NativeRuntimeInfo | null;
  bannerMsg: string;
  bannerKind: 'info' | 'ok' | 'err';
  hostBind: string;
  setHostBind: Dispatch<SetStateAction<string>>;
  hostCodec: VideoCodecOption;
  setHostCodec: Dispatch<SetStateAction<VideoCodecOption>>;
  hostFps: number;
  setHostFps: Dispatch<SetStateAction<number>>;
  hostBitrate: number;
  setHostBitrate: Dispatch<SetStateAction<number>>;
  hostAudio: boolean;
  setHostAudio: Dispatch<SetStateAction<boolean>>;
  hostAutoMute: boolean;
  setHostAutoMute: Dispatch<SetStateAction<boolean>>;
  hostArsEnabled: boolean;
  setHostArsEnabled: Dispatch<SetStateAction<boolean>>;
  copiedId: string | null;
  onCopy: (id: string, text: string) => void;
  onStartHostWithCurrentConfig: () => void;
  onToggleHost: () => void;
  onRestartElevated: () => void;
  onStopLegacyApollo: () => void;
  service: UseHostServiceResult;
  vda: UseVirtualDisplayDeployResult;
  hotkeyReport: HotkeyConflictReport | null;
  hotkeyChecking: boolean;
  hotkeyMutatingId: string | null;
  hotkeyError: string;
  onRecheckHotkeys: () => void;
  onSaveHotkeyOverride: (id: string, combo: string) => Promise<void>;
  onResetHotkeyOverrides: (id?: string) => Promise<void>;
}

export function HostPanel(props: HostPanelProps) {
  const {
    runtime, bannerMsg, bannerKind, hostBind, setHostBind, hostCodec, setHostCodec,
    hostFps, setHostFps, hostBitrate, setHostBitrate, hostAudio, setHostAudio,
    hostAutoMute, setHostAutoMute, hostArsEnabled, setHostArsEnabled,
    copiedId, onCopy, onStartHostWithCurrentConfig, onToggleHost, onRestartElevated,
    onStopLegacyApollo, service, vda, hotkeyReport, hotkeyChecking, hotkeyMutatingId,
    hotkeyError, onRecheckHotkeys, onSaveHotkeyOverride, onResetHotkeyOverrides,
  } = props;
  const sess = runtime?.session;
  const {
    serviceBusy, serviceRefreshing, serviceFeedback,
    refreshHostServiceStatus, handleInstallOrSyncHostService, handleUninstallHostService,
  } = service;

  return (
    <>
      <header className="sw-topbar">
        <div>
          <h1 className="sw-page-title">本机受控服务与公网中继注册</h1>
          <p className="sw-page-sub">
            静默无窗托管原生 Rust sw-host（1.93 MB），零多余托盘图标；关闭主窗口自动缩进唯一 SilkWarp 蓝标托盘
          </p>
        </div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
          {runtime?.hostServiceRunning ? (
            <span className="sw-badge online" style={{ padding: '6px 12px', fontSize: 12 }}>
              <span className="sw-dot ok" />
              SYSTEM 服务托管中
            </span>
          ) : (
            <>
              {runtime?.hostRunning && (
                <button
                  type="button"
                  className={`sw-btn-ghost ${hostArsEnabled !== (sess?.arsEnabled !== false) ? 'active-chip' : ''}`}
                  title="将当前编码、音频与 ARS 配置应用并平滑重启受控内核"
                  onClick={onStartHostWithCurrentConfig}
                >
                  <RefreshCw size={14} />
                  应用并重启受控
                </button>
              )}
              <button type="button" className="sw-btn-primary" onClick={onToggleHost}>
                {runtime?.hostRunning ? <Square size={14} /> : <Play size={14} />}
                {runtime?.hostRunning ? '停止本机受控' : '启动本机受控'}
              </button>
            </>
          )}
        </div>
      </header>

      {bannerMsg && (
        <div style={{ fontSize: 12.5, padding: '9px 13px', borderRadius: 10, ...BANNER_STYLE_MAP[bannerKind] }}>
          {bannerMsg}
        </div>
      )}

      {runtime?.os === 'windows' && (
        <section className={`sw-service-card ${runtime.hostServiceRunning ? 'active' : ''}`} aria-label="Windows 系统服务模式">
          <div className="sw-service-row">
            <div className="sw-service-meta">
              <div className="sw-service-title">
                <ShieldCheck size={16} color={runtime.hostServiceRunning ? '#10b981' : '#38bdf8'} />
                <span>Windows 系统服务模式</span>
                <span className={`sw-badge ${runtime.hostServiceRunning ? 'online' : runtime.hostServiceInstalled ? 'warn' : ''}`}>
                  <span className={`sw-dot ${runtime.hostServiceRunning ? 'ok' : runtime.hostServiceInstalled ? 'warn' : 'off'}`} />
                  {runtime.hostServiceRunning
                    ? 'SYSTEM 运行中'
                    : runtime.hostServiceState === 'start_pending'
                      ? '正在启动'
                      : runtime.hostServiceState === 'stop_pending'
                        ? '正在停止'
                        : runtime.hostServiceInstalled
                          ? '已停止'
                          : '未安装'}
                </span>
              </div>
              <div className="sw-service-desc">
                {runtime.hostServiceRunning
                  ? 'LocalSystem 服务（SilkWarpV5HostSvc）后台托管 — 支持锁屏、UAC 穿透与真 Ctrl+Alt+Del；内核与密钥隔离于 ProgramData 受保护目录，静默更新无阻。'
                  : runtime.hostServiceInstalled
                    ? '系统服务已注册但当前未运行：可点击启用恢复锁屏与 UAC 穿透，或卸载并切换回普通用户态受控。'
                    : '无人值守推荐：以 SYSTEM 系统服务托管受控内核，支持锁屏与 UAC 弹窗穿透、真 Ctrl+Alt+Del 及开机未登录即可远控（需一次 UAC 授权）。'}
              </div>
              {runtime.hostServiceRunning && (
                <div className="sw-service-sync-tip">
                  修改登录账号或更新版本后，点击「同步当前配置到服务」即可同步最新凭据与核心二进制。
                </div>
              )}
            </div>

            <div className="sw-service-actions">
              {runtime.hostServiceRunning ? (
                <>
                  <button
                    type="button"
                    className={`sw-btn-ghost ${hostArsEnabled !== (sess?.arsEnabled !== false) ? 'active-chip' : ''}`}
                    disabled={serviceBusy}
                    onClick={() => handleInstallOrSyncHostService(true)}
                  >
                    <RefreshCw size={13} className={serviceBusy ? 'sw-spin' : ''} />
                    同步当前配置到服务
                  </button>
                  <button
                    type="button"
                    className="sw-btn-ghost"
                    disabled={serviceBusy}
                    style={{ color: '#fca5a5', borderColor: 'rgba(239, 68, 68, 0.34)' }}
                    onClick={handleUninstallHostService}
                  >
                    <Trash2 size={13} />
                    {serviceBusy ? '处理中...' : '卸载并切回用户态'}
                  </button>
                </>
              ) : runtime.hostServiceInstalled ? (
                <>
                  <button type="button" className="sw-btn-primary" disabled={serviceBusy} onClick={() => handleInstallOrSyncHostService(false)}>
                    <ShieldCheck size={14} />
                    {serviceBusy ? '正在启动服务...' : '启用系统服务'}
                  </button>
                  <button type="button" className="sw-btn-ghost" disabled={serviceBusy} onClick={handleUninstallHostService}>
                    <Trash2 size={13} />
                    卸载并切回用户态
                  </button>
                </>
              ) : (
                <button type="button" className="sw-btn-primary" disabled={serviceBusy} onClick={() => handleInstallOrSyncHostService(false)}>
                  <ShieldCheck size={14} />
                  {serviceBusy ? '正在安装启用...' : '启用系统服务模式（推荐无人值守）'}
                </button>
              )}
              <button
                type="button"
                className="sw-icon-btn sw-icon-btn-sm"
                title="刷新 Windows 系统服务状态"
                aria-label="刷新系统服务状态"
                disabled={serviceBusy || serviceRefreshing}
                onClick={() => refreshHostServiceStatus(true)}
              >
                <RefreshCw size={13} className={serviceRefreshing ? 'sw-spin' : ''} />
              </button>
            </div>
          </div>

          {serviceFeedback && <div className={`sw-inline-note ${serviceFeedback.kind}`}>{serviceFeedback.text}</div>}
        </section>
      )}

      {runtime?.os === 'windows' && !runtime.hostServiceRunning && (
        <div
          className="sw-quick-bar"
          style={{
            borderColor: runtime.hostElevated ? 'rgba(16, 185, 129, 0.35)' : 'rgba(56, 189, 248, 0.32)',
            background: runtime.hostElevated ? 'rgba(16, 185, 129, 0.08)' : 'rgba(56, 189, 248, 0.08)',
            justifyContent: 'space-between',
          }}
        >
          <span style={{ fontSize: 12.5, color: runtime.hostElevated ? '#6ee7b7' : '#bae6fd', display: 'inline-flex', alignItems: 'center', gap: 8 }}>
            <Shield size={15} />
            {runtime.hostElevated
              ? '当前已以管理员权限运行受控内核 — 支持远程操控任务管理器、UU 远程及所有管理员权限窗口。'
              : '当前为标准用户权限受控：若远端打开了管理员权限窗口（如 UU 远程、任务管理器、安装程序），Windows UIPI 会拦截鼠标点击。'}
          </span>
          {!runtime.hostElevated && (
            <button type="button" className="sw-btn-primary" onClick={onRestartElevated}>
              <Shield size={14} />
              管理员权限受控
            </button>
          )}
        </div>
      )}

      <VirtualDisplayCard runtime={runtime} vda={vda} />

      {runtime?.legacyApolloRunning && (
        <div
          className="sw-quick-bar"
          style={{ borderColor: 'rgba(245, 158, 11, 0.35)', background: 'rgba(245, 158, 11, 0.08)', justifyContent: 'space-between' }}
        >
          <span style={{ fontSize: 12.5, color: '#fde68a' }}>
            检测到旧版 v4 残留的 Apollo 托盘进程正在运行 — SilkWarp v5 已内置自研受控内核，停止后托盘将仅保留唯一 SilkWarp 蓝标。
          </span>
          <button type="button" className="sw-btn-ghost" onClick={onStopLegacyApollo}>
            <Trash2 size={14} />
            停止旧版 Apollo 托盘
          </button>
        </div>
      )}

      <section className="sw-grid-2">
        <div className="sw-card">
          <div className="sw-device-name">
            <Sliders size={16} color="#38bdf8" />
            编码与网络参数
          </div>
          <div className="sw-spec-box" style={{ gap: 11 }}>
            <label className="sw-spec-row">
              <span style={{ color: '#94a3b8' }}>本地监听地址</span>
              <input
                className="sw-input sw-mono"
                style={{ minWidth: 160 }}
                value={hostBind}
                title="默认 0.0.0.0:19850，系统支持 IPv6 时将自动伴随监听 [::]:19850 双栈共存"
                onChange={(e) => setHostBind(e.target.value)}
              />
            </label>
            <div className="sw-spec-row">
              <span style={{ color: '#94a3b8' }}>硬件视频编码器</span>
              <div className="sw-seg" role="group" aria-label="被控端硬件视频编码器">
                <button
                  type="button"
                  aria-pressed={hostCodec === 'av1'}
                  className={`sw-seg-btn sw-codec-av1-btn ${hostCodec === 'av1' ? 'active' : ''}`}
                  title="AV1 硬编需 RTX 40 / Intel Arc / RX 7000（同码率画质再升 30%），本机或主控端不支持时自动优雅降级 HEVC/H.264"
                  onClick={() => setHostCodec('av1')}
                >
                  AV1
                </button>
                <button
                  type="button"
                  aria-pressed={hostCodec === 'hevc'}
                  className={`sw-seg-btn ${hostCodec === 'hevc' ? 'active' : ''}`}
                  title="HEVC (H.265) 硬件编码优先，不支持自动降级 H.264"
                  onClick={() => setHostCodec('hevc')}
                >
                  HEVC (优先)
                </button>
                <button
                  type="button"
                  aria-pressed={hostCodec === 'h264'}
                  className={`sw-seg-btn ${hostCodec === 'h264' ? 'active' : ''}`}
                  title="H.264 (AVC) 通用硬件编码，全设备最高兼容性"
                  onClick={() => setHostCodec('h264')}
                >
                  H.264
                </button>
              </div>
            </div>
            <div className="sw-spec-row">
              <span style={{ color: '#94a3b8' }}>目标帧率上限</span>
              <div className="sw-seg" role="group" aria-label="被控端目标帧率上限">
                {[60, 120, 144].map((fps) => (
                  <button key={fps} type="button" aria-pressed={hostFps === fps} className={`sw-seg-btn ${hostFps === fps ? 'active' : ''}`} onClick={() => setHostFps(fps)}>
                    {fps} FPS
                  </button>
                ))}
              </div>
            </div>
            <div>
              <div className="sw-spec-row" style={{ marginBottom: 6 }}>
                <span style={{ color: '#94a3b8' }}>初始目标码率（会话中支持 ABR 热切）</span>
                <span className="sw-mono" style={{ color: '#38bdf8' }}>{(hostBitrate / 1000).toFixed(0)} Mbps</span>
              </div>
              <input
                type="range"
                min={5000}
                max={60000}
                step={1000}
                value={hostBitrate}
                aria-label="被控端初始码率"
                onChange={(e) => setHostBitrate(Number(e.target.value))}
                style={{ width: '100%', accentColor: '#38bdf8' }}
              />
            </div>
            <div className="sw-ars-row">
              <div className="sw-ars-meta">
                <span className="sw-ars-title">
                  弱网动态分辨率保流畅 (ARS)
                  <span className={`sw-badge ${hostArsEnabled ? 'online' : ''}`}>
                    {hostArsEnabled ? '已开启' : '已关闭'}
                  </span>
                </span>
                <span className="sw-ars-desc">
                  仅在非局域网持续弱网（&lt;1.4 Mbps 且伴随丢包/拥塞）时自动硬件降档保流畅，1ms 局域网永不降糊；网络恢复后秒级升回原生。若主控端在「我的设备」顶栏开启「原画锁定」，本次会话将始终锁定 100% 原生分辨率不降档。
                  {runtime?.hostRunning && hostArsEnabled !== (sess?.arsEnabled !== false) && (
                    <span style={{ color: '#fbbf24', marginLeft: 6 }}>
                      （已变更，点击上方「{runtime.hostServiceRunning ? '同步当前配置到服务' : '应用并重启受控'}」立即生效）
                    </span>
                  )}
                </span>
              </div>
              <button
                type="button"
                role="switch"
                aria-checked={hostArsEnabled}
                aria-label="弱网动态分辨率保流畅 (ARS) 开关"
                className={`sw-switch ${hostArsEnabled ? 'on' : ''}`}
                onClick={() => setHostArsEnabled((v) => !v)}
              >
                <span className="sw-switch-thumb" />
              </button>
            </div>
          </div>
        </div>

        <div className="sw-card">
          <div className="sw-device-name">
            <Cpu size={16} color="#10b981" />
            本机公网身份与音频防打扰
          </div>
          <div className="sw-spec-box" style={{ gap: 11 }}>
            <div className="sw-spec-row">
              <span style={{ color: '#94a3b8' }}>本机公网 Host ID</span>
              <button type="button" className="sw-btn-ghost sw-mono" style={{ padding: '4px 8px', fontSize: 11.5 }} onClick={() => onCopy('self-id', sess?.deviceId || '')}>
                {sess?.deviceId || '未生成'}
                {copiedId === 'self-id' ? <Check size={12} color="#10b981" /> : <Copy size={12} />}
              </button>
            </div>
            <div className="sw-spec-row">
              <span style={{ color: '#94a3b8' }}>公网中继节点</span>
              <span className="sw-mono" style={{ color: '#6ee7b7', fontSize: 11.5 }}>
                {sess?.relayEndpoints.length ? sess.relayEndpoints.join(' , ') : '登录控制中心后自动获取'}
              </span>
            </div>
            <div className="sw-spec-row">
              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                <Volume2 size={14} color="#38bdf8" />
                WASAPI 48kHz 立体声回环推流
              </span>
              <button type="button" className={`sw-seg-btn ${hostAudio ? 'active' : ''}`} style={{ border: '1px solid rgba(148,163,184,0.2)' }} onClick={() => setHostAudio((v) => !v)}>
                {hostAudio ? '已开启' : '已关闭'}
              </button>
            </div>
            <div className="sw-spec-row">
              <span>被控时自动静音本机扬声器（断开恢复）</span>
              <button type="button" className={`sw-seg-btn ${hostAutoMute ? 'active' : ''}`} style={{ border: '1px solid rgba(148,163,184,0.2)' }} onClick={() => setHostAutoMute((v) => !v)}>
                {hostAutoMute ? '已开启' : '已关闭'}
              </button>
            </div>
          </div>
        </div>
      </section>

      <HotkeyConflictPanel
        report={hotkeyReport}
        checking={hotkeyChecking}
        mutatingId={hotkeyMutatingId}
        error={hotkeyError}
        isDesktopTauri={isTauriRuntime()}
        onRecheck={onRecheckHotkeys}
        onSaveOverride={onSaveHotkeyOverride}
        onResetOverrides={onResetHotkeyOverrides}
      />
    </>
  );
}
