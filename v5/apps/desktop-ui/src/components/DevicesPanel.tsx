import { Dispatch, MouseEvent as ReactMouseEvent, SetStateAction } from 'react';
import {
  Check,
  Copy,
  Crosshair,
  Download,
  EyeOff,
  FolderUp,
  Globe,
  Headphones,
  Lock,
  LockOpen,
  Mic,
  Monitor,
  MoreHorizontal,
  Palette,
  RefreshCw,
  Sparkles,
  Volume2,
  VolumeX,
  Zap,
} from 'lucide-react';
import { HotkeyConflictBanner } from './HotkeyConflictPanel';
import {
  AudioOutputDevice,
  ControlPlaneDevice,
  HotkeyConflictReport,
  NativeRuntimeInfo,
  TargetFpsOption,
  UpdateCheckResult,
  VideoCodecOption,
} from '../lib/bridge';

export interface EffectiveHotkeys {
  pullFilesCombo: string | null;
  switchMonitorCombo: string | null;
  cycleResCombo: string | null;
  passthroughCombo: string | null;
  relativeMouseCombo: string | null;
  privacyCurtainCombo: string | null;
}

export interface DevicesPanelProps {
  loggedIn: boolean;
  runtime: NativeRuntimeInfo | null;
  devices: ControlPlaneDevice[];
  devicesLoading: boolean;
  devicesError: string;
  connectingId: string | null;
  copiedId: string | null;
  bannerMsg: string;
  bannerKind: 'info' | 'ok' | 'err';
  hotkeyReport: HotkeyConflictReport | null;
  hotkeyBannerDismissed: boolean;
  onDismissHotkeyBanner: () => void;
  onJumpToHotkeySettings: () => void;
  updateInfo: UpdateCheckResult | null;
  updateBusy: boolean;
  onCheckUpdate: () => void;
  onInstallUpdate: () => void;
  directIp: string;
  setDirectIp: Dispatch<SetStateAction<string>>;
  directPort: string;
  setDirectPort: Dispatch<SetStateAction<string>>;
  directCodec: VideoCodecOption;
  setDirectCodec: Dispatch<SetStateAction<VideoCodecOption>>;
  defaultBitrate: number;
  setDefaultBitrate: Dispatch<SetStateAction<number>>;
  targetFps: TargetFpsOption;
  setTargetFps: Dispatch<SetStateAction<TargetFpsOption>>;
  clarityLock: boolean;
  setClarityLock: Dispatch<SetStateAction<boolean>>;
  preferYuv444: boolean;
  setPreferYuv444: Dispatch<SetStateAction<boolean>>;
  forceRelayMode: boolean;
  setForceRelayMode: Dispatch<SetStateAction<boolean>>;
  audioDevices: AudioOutputDevice[];
  audioDevicesLoading: boolean;
  audioDeviceId: string;
  audioVolume: number;
  onRefreshAudioDevices: () => void;
  onAudioDeviceChange: (deviceId: string) => void;
  onAudioVolumeChange: (rawVolume: number) => void;
  onToggleAudioMute: () => void;
  onResetAudioVolume: () => void;
  onRefreshDevices: () => void;
  onConnectDevice: (dev: ControlPlaneDevice) => void;
  onConnectDirect: () => void;
  onOpenPreviewSession: () => void;
  onCopy: (id: string, text: string) => void;
  onOpenDeviceContextMenu: (x: number, y: number, dev: ControlPlaneDevice) => void;
  effectiveHotkeys: EffectiveHotkeys;
}

const BANNER_STYLE_MAP = {
  err: {
    color: '#fca5a5',
    background: 'rgba(239,68,68,0.12)',
    border: '1px solid rgba(239,68,68,0.34)',
  },
  ok: {
    color: '#6ee7b7',
    background: 'rgba(16,185,129,0.1)',
    border: '1px solid rgba(16,185,129,0.32)',
  },
  info: {
    color: '#7dd3fc',
    background: 'rgba(56,189,248,0.08)',
    border: '1px solid rgba(56,189,248,0.2)',
  },
} as const;

export function DevicesPanel(props: DevicesPanelProps) {
  const {
    loggedIn, runtime, devices, devicesLoading, devicesError, connectingId, copiedId,
    bannerMsg, bannerKind, hotkeyReport, hotkeyBannerDismissed, onDismissHotkeyBanner,
    onJumpToHotkeySettings, updateInfo, updateBusy, onCheckUpdate, onInstallUpdate,
    directIp, setDirectIp, directPort, setDirectPort, directCodec, setDirectCodec,
    defaultBitrate, setDefaultBitrate, targetFps, setTargetFps, clarityLock, setClarityLock,
    preferYuv444, setPreferYuv444, forceRelayMode, setForceRelayMode,
    audioDevices, audioDevicesLoading, audioDeviceId, audioVolume,
    onRefreshAudioDevices, onAudioDeviceChange, onAudioVolumeChange, onToggleAudioMute,
    onResetAudioVolume, onRefreshDevices, onConnectDevice, onConnectDirect,
    onOpenPreviewSession, onCopy, onOpenDeviceContextMenu, effectiveHotkeys,
  } = props;
  const sess = runtime?.session;
  const {
    pullFilesCombo, switchMonitorCombo, cycleResCombo,
    passthroughCombo, relativeMouseCombo, privacyCurtainCombo,
  } = effectiveHotkeys;

  return (
    <>
      <header className="sw-topbar">
        <div>
          <h1 className="sw-page-title">我的设备（公网 / 局域网自动择优）</h1>
          <p className="sw-page-sub">
            IPv4/IPv6 双栈竞速：局域网直连（&lt;2ms）→ 公网 P2P 打洞 → 加密中继（会话中后台无感升直连）· AV1 / 4:4:4 真彩 · 相对鼠标 &amp; 双向语音
          </p>
        </div>
        <div className="sw-topbar-controls">
          <div className="sw-seg" aria-label="默认画质档位">
            {[
              { label: '超清 35M', kbps: 35000 },
              { label: '高清 20M', kbps: 20000 },
              { label: '流畅 10M', kbps: 10000 },
              { label: '省流 5M', kbps: 5000 },
            ].map((item) => (
              <button
                key={item.kbps}
                type="button"
                className={`sw-seg-btn ${defaultBitrate === item.kbps ? 'active' : ''}`}
                onClick={() => setDefaultBitrate(item.kbps)}
              >
                {item.label}
              </button>
            ))}
          </div>
          <div
            className="sw-seg sw-fps-seg"
            role="group"
            aria-label="默认目标帧率"
            title="选择远控目标帧率（60Hz 省电均衡 / 120Hz 高刷丝滑 / 144Hz 电竞旗舰，发起连接时生效并自动记忆）"
          >
            {([60, 120, 144] as const).map((fps) => (
              <button
                key={fps}
                type="button"
                aria-pressed={targetFps === fps}
                className={`sw-seg-btn sw-fps-btn ${targetFps === fps ? 'active' : ''}`}
                onClick={() => setTargetFps(fps)}
              >
                {fps}Hz
              </button>
            ))}
          </div>
          <button
            type="button"
            aria-pressed={clarityLock}
            aria-label={
              clarityLock
                ? '原画锁定已开启：禁止远端 ARS 自动降分辨率，恒定原生清晰度'
                : '原画锁定已关闭：允许持续弱网 ARS 平滑降分辨率保流畅'
            }
            title={
              clarityLock
                ? '原画锁定已开启：禁止远端 ARS 自动降分辨率，恒定 100% 原生清晰度；关闭后则允许持续弱网平滑降分辨率保流畅（发起连接时生效并自动记忆）'
                : '开启原画锁定后锁定 100% 原生分辨率，不触发弱网 ARS 自动降清；关闭则允许持续弱网（<1.4 Mbps）平滑降分辨率保流畅，1ms 局域网永不降糊'
            }
            className={`sw-clarity-lock-btn ${clarityLock ? 'active' : ''}`}
            onClick={() => setClarityLock((v) => !v)}
          >
            {clarityLock ? <Lock size={13} /> : <LockOpen size={13} />}
            <span>原画锁定</span>
            <span className={`sw-clarity-lock-dot ${clarityLock ? 'on' : ''}`} aria-hidden="true" />
          </button>
          <button
            type="button"
            aria-pressed={preferYuv444}
            aria-label={
              preferYuv444
                ? '4:4:4 真彩已开启：YUV 4:4:4 无损色度采样，写代码与深色界面红蓝小字零晕染'
                : '4:4:4 真彩已关闭：默认使用高精度 BT.709 4:2:0 色度采样'
            }
            title={
              preferYuv444
                ? '4:4:4 真彩已开启：YUV 4:4:4 无损色度采样，写代码/深色界面红蓝小字零晕染；显卡不支持自动安全降级 BT.709 4:2:0（发起连接时生效并自动记忆）'
                : 'YUV 4:4:4 无损色度采样，写代码/深色界面红蓝小字零晕染；显卡不支持自动安全降级 BT.709 4:2:0'
            }
            className={`sw-yuv444-btn ${preferYuv444 ? 'active' : ''}`}
            onClick={() => setPreferYuv444((v) => !v)}
          >
            <Palette size={13} />
            <span>4:4:4 真彩</span>
            <span className={`sw-yuv444-dot ${preferYuv444 ? 'on' : ''}`} aria-hidden="true" />
          </button>
          <button
            type="button"
            className={updateInfo?.hasUpdate ? 'sw-btn-primary' : 'sw-btn-ghost'}
            disabled={updateBusy}
            onClick={() => (updateInfo?.hasUpdate ? onInstallUpdate() : onCheckUpdate())}
          >
            <Download size={14} />
            {updateBusy ? '更新中...' : updateInfo?.hasUpdate ? `静默升级 v${updateInfo.latestVersion}` : '检查更新'}
          </button>
          {loggedIn && (
            <button type="button" className="sw-btn-ghost" onClick={onRefreshDevices} disabled={devicesLoading}>
              <RefreshCw size={14} />
              {devicesLoading ? '刷新中...' : '刷新'}
            </button>
          )}
        </div>
      </header>

      <section className="sw-quick-bar" aria-label="快速直连与编码选择">
        <Zap size={16} color="#38bdf8" />
        <input
          className="sw-input sw-input-host sw-mono"
          value={directIp}
          onChange={(e) => setDirectIp(e.target.value)}
          placeholder="IPv4 / [IPv6] / 域名（双栈直连竞速）"
          title="支持 IPv4（如 192.168.1.10）、IPv6（如 [2001:db8::1] 或 2001:db8::1）及域名，自动按双栈竞速直连"
          aria-label="目标主机 IPv4、IPv6 或域名"
        />
        <input
          className="sw-input sw-input-sm sw-mono"
          value={directPort}
          onChange={(e) => setDirectPort(e.target.value)}
          placeholder="端口"
          aria-label="UDP 端口"
        />
        <div className="sw-seg" role="group" aria-label="视频编码格式">
          <button
            type="button"
            aria-pressed={directCodec === 'av1'}
            className={`sw-seg-btn sw-codec-av1-btn ${directCodec === 'av1' ? 'active' : ''}`}
            title="AV1 硬编需 RTX 40 / Intel Arc / RX 7000（同码率画质与弱网清晰度再升 30%），不支持自动优雅降级 HEVC/H.264"
            onClick={() => setDirectCodec('av1')}
          >
            AV1
          </button>
          <button
            type="button"
            aria-pressed={directCodec === 'hevc'}
            className={`sw-seg-btn ${directCodec === 'hevc' ? 'active' : ''}`}
            title="HEVC (H.265) 硬件编解码，兼顾高画质与广泛硬件兼容（不支持自动降级 H.264）"
            onClick={() => setDirectCodec('hevc')}
          >
            HEVC
          </button>
          <button
            type="button"
            aria-pressed={directCodec === 'h264'}
            className={`sw-seg-btn ${directCodec === 'h264' ? 'active' : ''}`}
            title="H.264 (AVC) 通用硬件编解码，极低解码延迟与最高设备兼容性"
            onClick={() => setDirectCodec('h264')}
          >
            H.264
          </button>
        </div>
        <button
          type="button"
          className={`sw-btn-ghost ${forceRelayMode ? 'active-chip' : ''}`}
          title="默认优先 IPv4/IPv6 双栈直连与公网打洞；若回落加密中继，会话中每 30–120 秒后台自动无感探测并升级直连。遇到极严苛对称 NAT 时可切换强制中继"
          onClick={() => setForceRelayMode((v) => !v)}
        >
          <Globe size={14} />
          {forceRelayMode ? '强制中继模式' : '智能穿透优先'}
        </button>
        <button type="button" className="sw-btn-primary" onClick={onConnectDirect}>
          <Zap size={14} />
          IP 直连
        </button>
        <button type="button" className="sw-btn-ghost" onClick={onOpenPreviewSession}>
          悬浮舱预览
        </button>
      </section>

      <section className="sw-audio-bar" aria-label="音频输出设备与本地音量设置">
        <div className="sw-audio-group device">
          <span className="sw-audio-label">
            <Headphones size={14} color="#38bdf8" />
            音频输出
          </span>
          <select
            className="sw-select"
            aria-label="音频输出设备"
            value={audioDeviceId}
            onChange={(e) => onAudioDeviceChange(e.target.value)}
          >
            <option value="">跟随系统默认输出</option>
            {audioDevices.map((dev) => (
              <option key={dev.id} value={dev.id}>
                {dev.name}
                {dev.isDefault ? '（系统默认）' : ''}
              </option>
            ))}
            {audioDeviceId && !audioDevices.some((d) => d.id === audioDeviceId) && (
              <option value={audioDeviceId}>已保存设备（未连接，将自动回退默认）</option>
            )}
          </select>
          <button
            type="button"
            className="sw-icon-btn sw-icon-btn-sm"
            title="刷新音频输出设备列表"
            aria-label="刷新音频输出设备"
            disabled={audioDevicesLoading}
            onClick={onRefreshAudioDevices}
          >
            <RefreshCw size={13} className={audioDevicesLoading ? 'sw-spin' : ''} />
          </button>
        </div>

        <div className="sw-audio-group volume">
          <button
            type="button"
            className={`sw-btn-ghost sw-audio-mute-btn ${audioVolume === 0 ? 'muted' : ''}`}
            title={audioVolume === 0 ? '点击恢复 100% 音量' : '点击一键静音'}
            aria-label={audioVolume === 0 ? '恢复 100% 音量' : '一键静音'}
            onClick={onToggleAudioMute}
          >
            {audioVolume === 0 ? <VolumeX size={14} /> : <Volume2 size={14} />}
            {audioVolume === 0 ? '已静音' : '音量'}
          </button>
          <input
            type="range"
            className="sw-volume-slider"
            min={0}
            max={150}
            step={5}
            list="sw-vol-ticks"
            value={audioVolume}
            title="远控播放音量 0%–150%（100% 为原生音量，100%–150% 支持增益放大）"
            aria-label="远控播放音量"
            onChange={(e) => onAudioVolumeChange(Number(e.target.value))}
          />
          <datalist id="sw-vol-ticks">
            <option value="100" />
          </datalist>
          <button
            type="button"
            className="sw-audio-pct sw-mono"
            style={{ color: audioVolume === 0 ? '#f87171' : audioVolume > 100 ? '#fbbf24' : '#38bdf8' }}
            title={audioVolume === 100 ? '点击一键静音' : '点击一键恢复 100%'}
            aria-label={`当前播放音量 ${audioVolume}%`}
            onClick={onResetAudioVolume}
          >
            {audioVolume}%
          </button>
        </div>
      </section>

      <div className="sw-session-tips" aria-label="远控会话操作提示">
        {directCodec === 'av1' && (
          <span className="sw-tip-item sw-tip-av1">
            <Sparkles size={12} />
            AV1 硬编优先：同码率画质再升 30%，任一端不支持自动优雅降级 HEVC/H.264
          </span>
        )}
        {preferYuv444 && (
          <span className="sw-tip-item sw-tip-yuv444">
            <Palette size={12} />
            4:4:4 真彩已开启：代码/暗色小字零色度发虚，不支持自动安全降级 BT.709 4:2:0
          </span>
        )}
        {clarityLock && (
          <span className="sw-tip-item sw-tip-clarity-lock">
            <Lock size={12} />
            原画锁定已开启：禁止远端 ARS 自动降分辨率，恒定原生清晰度
          </span>
        )}
        {targetFps > 60 && (
          <span className="sw-tip-item sw-tip-fps-high">
            <Zap size={12} />
            {targetFps}Hz 高刷模式：发起连接后自动协商高帧率（零 VSync 零拷贝渲染）
          </span>
        )}
        <span className="sw-tip-item">
          <Globe size={13} color="#38bdf8" />
          IPv4/IPv6 双栈直连竞速 · 中继会话后台自动无感升直连
        </span>
        <span className="sw-tip-item">
          <Crosshair size={13} color="#38bdf8" />
          {relativeMouseCombo ? (
            <>
              <kbd className="sw-kbd">{relativeMouseCombo}</kbd>
              相对鼠标（失焦自动释放）
            </>
          ) : (
            '悬浮条开启相对鼠标（失焦自动释放）'
          )}
        </span>
        <span className="sw-tip-item">
          <Mic size={13} color="#10b981" />
          默认闭麦 · 悬浮条按需开麦语音回传（静音零带宽）
        </span>
        <span className="sw-tip-item">
          <FolderUp size={13} color="#38bdf8" />
          拖入文件或文件夹直传桌面（悬浮条实时进度与取消）
        </span>
        <span className="sw-tip-item">
          <Download size={13} color="#38bdf8" />
          双向图文剪贴板同步 ·{' '}
          {pullFilesCombo ? (
            <>
              <kbd className="sw-kbd">{pullFilesCombo}</kbd>
              拉取远端文件
            </>
          ) : (
            '悬浮条拉取远端文件'
          )}
        </span>
        <span className="sw-tip-item">
          <EyeOff size={13} color="#a78bfa" />
          {privacyCurtainCombo ? (
            <>
              <kbd className="sw-kbd">{privacyCurtainCombo}</kbd>
              远端防窥黑屏
            </>
          ) : (
            '悬浮工具条开启防窥黑屏'
          )}
        </span>
        <span className="sw-tip-item">
          <Monitor size={13} color="#38bdf8" />
          {switchMonitorCombo ? (
            <>
              <kbd className="sw-kbd">{switchMonitorCombo}</kbd>
              切屏
            </>
          ) : (
            '悬浮工具条切屏'
          )}
          {' · '}
          {cycleResCombo ? (
            <>
              <kbd className="sw-kbd">{cycleResCombo}</kbd>
              切分辨率
            </>
          ) : (
            '悬浮工具条切分辨率'
          )}
        </span>
        <span className="sw-tip-item">
          <Zap size={13} color="#38bdf8" />
          {passthroughCombo ? (
            <>
              <kbd className="sw-kbd">{passthroughCombo}</kbd>
              全键透传
            </>
          ) : (
            '悬浮工具条全键透传'
          )}
          {' · 裸 '}
          <kbd className="sw-kbd">F5–F9</kbd>
          默认透传远端
        </span>
      </div>

      {hotkeyReport && hotkeyReport.conflictCount > 0 && !hotkeyBannerDismissed && (
        <HotkeyConflictBanner
          report={hotkeyReport}
          onViewDetails={onJumpToHotkeySettings}
          onDismiss={onDismissHotkeyBanner}
        />
      )}

      {bannerMsg && (
        <div style={{ fontSize: 12.5, padding: '9px 13px', borderRadius: 10, ...BANNER_STYLE_MAP[bannerKind] }}>
          {bannerMsg}
        </div>
      )}

      {devicesError && (
        <div style={{ fontSize: 12.5, color: '#fca5a5', padding: '10px 12px', background: 'rgba(239,68,68,0.1)', borderRadius: 10 }}>
          {devicesError}
        </div>
      )}

      {loggedIn ? (
        devices.length > 0 ? (
          <section className="sw-grid-2" aria-label="控制中心真实设备列表">
            {devices.map((dev) => {
              const isSelf = dev.id === sess?.deviceId;
              const isV5 = dev.id.startsWith('sw5-');
              const v5HostReady = isV5 && dev.online && dev.isHost;
              const isConnecting = connectingId === dev.id;
              return (
                <article
                  key={dev.id}
                  className="sw-card"
                  style={{ opacity: dev.online && isV5 ? 1 : 0.64 }}
                  onContextMenu={(e: ReactMouseEvent<HTMLElement>) => {
                    e.preventDefault();
                    e.stopPropagation();
                    onOpenDeviceContextMenu(e.clientX, e.clientY, dev);
                  }}
                >
                  <div className="sw-card-head">
                    <div>
                      <div className="sw-device-name">
                        {dev.name}
                        {isSelf && <span className="sw-badge">本机</span>}
                        {isV5 ? <span className="sw-badge proto">v5 原生</span> : <span className="sw-badge">v4 旧版</span>}
                      </div>
                      <div className="sw-mono" style={{ fontSize: 12, color: '#94a3b8', marginTop: 3 }}>
                        {dev.ownerUsername || 'team'} · {dev.os} · {dev.meshIp || '公网中继'}
                      </div>
                    </div>
                    <span className={`sw-badge ${v5HostReady ? 'online' : ''}`}>
                      <span className={`sw-dot ${v5HostReady ? 'ok' : dev.online && isV5 ? 'warn' : 'off'}`} />
                      {!dev.online
                        ? '离线'
                        : !isV5
                          ? '仅 v4 在线'
                          : dev.isHost
                            ? dev.latencyMs != null
                              ? `v5 受控在线 · ${dev.latencyMs.toFixed(1)} ms`
                              : 'v5 公网受控在线'
                            : '仅主控在线（未启受控）'}
                    </span>
                  </div>

                  <div className="sw-spec-box">
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>硬件信息</span>
                      <span>{dev.gpu || '等待上报硬件编码能力'}</span>
                    </div>
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>公网路由</span>
                      <span style={{ color: v5HostReady ? '#6ee7b7' : '#94a3b8' }}>
                        {!isV5
                          ? '需在对方安装并登录 SilkWarp v5 后方可原生直连'
                          : v5HostReady
                            ? '直连 / P2P 打洞 / 高速中继自动择优'
                            : '请在对方升级至最新 v5 并登录，将自动静默启动受控'}
                      </span>
                    </div>
                  </div>

                  <div className="sw-card-actions">
                    <button
                      type="button"
                      className="sw-btn-primary"
                      disabled={!dev.online || isSelf || !isV5 || isConnecting}
                      onClick={() => onConnectDevice(dev)}
                      style={{ opacity: !dev.online || isSelf || !isV5 ? 0.45 : 1 }}
                    >
                      <Monitor size={14} />
                      {isSelf
                        ? '当前本机'
                        : isConnecting
                          ? '正在建立公网通道...'
                          : !isV5
                            ? '旧版 v4 设备'
                            : dev.online
                              ? '公网极速远控'
                              : '设备离线'}
                    </button>
                    <button type="button" className="sw-btn-ghost" onClick={() => onCopy(dev.id, dev.id)}>
                      {copiedId === dev.id ? <Check size={14} color="#10b981" /> : <Copy size={14} />}
                      {copiedId === dev.id ? '已复制' : '设备 ID'}
                    </button>
                    <button
                      type="button"
                      className="sw-icon-btn"
                      title="更多操作：编辑设备 / 删除设备（也可右键卡片）"
                      aria-label={`更多操作 ${dev.name}`}
                      onClick={(e) => {
                        const r = e.currentTarget.getBoundingClientRect();
                        onOpenDeviceContextMenu(r.left, r.bottom + 6, dev);
                      }}
                    >
                      <MoreHorizontal size={15} />
                    </button>
                  </div>
                </article>
              );
            })}
          </section>
        ) : (
          <div className="sw-card" style={{ alignItems: 'center', padding: 36, textAlign: 'center' }}>
            <div style={{ fontSize: 15, fontWeight: 600 }}>暂无其他在线设备</div>
            <p style={{ fontSize: 12.5, color: '#94a3b8', maxWidth: 460 }}>
              在另一台 Windows / macOS 电脑安装 SilkWarp v5 并登录同一账号、启动「本机受控」后，设备会自动出现在这里并支持跨公网一键秒连。
            </p>
          </div>
        )
      ) : (
        <div className="sw-card" style={{ alignItems: 'center', padding: 32, textAlign: 'center' }}>
          <div style={{ fontSize: 15, fontWeight: 600 }}>当前处于局域网访客模式</div>
          <p style={{ fontSize: 12.5, color: '#94a3b8', maxWidth: 500 }}>
            如需跨公网免配置远程家里或公司的电脑，请点击左下角「登录控制中心」，自动获取设备列表与公网高速加密中继节点。
          </p>
        </div>
      )}
    </>
  );
}
