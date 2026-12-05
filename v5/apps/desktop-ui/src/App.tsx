import { useEffect, useState } from 'react';
import {
  Monitor,
  Smartphone,
  Server,
  Zap,
  Shield,
  Copy,
  Check,
  Cpu,
  Volume2,
  Play,
  Square,
  Sliders,
} from 'lucide-react';
import { BrandLogo } from './components/BrandLogo';
import { ActiveSessionTarget, SessionOverlay } from './components/SessionOverlay';
import {
  getRuntimeInfo,
  launchNativeViewer,
  NativeRuntimeInfo,
  startNativeHost,
  stopNativeHost,
} from './lib/bridge';

type TabKey = 'devices' | 'platforms' | 'host';

interface DemoDevice {
  id: string;
  name: string;
  os: 'Windows 11' | 'macOS 15' | 'Android 15' | 'HarmonyOS NEXT';
  role: string;
  address: string;
  port: number;
  gpu: string;
  resolution: string;
  codec: 'hevc' | 'h264';
  rttMs: number;
  online: boolean;
  isLocal?: boolean;
}

const SAMPLE_DEVICES: DemoDevice[] = [
  {
    id: 'win-workstation',
    name: 'Workstation-Win',
    os: 'Windows 11',
    role: 'DXGI + Media Foundation 硬件内核',
    address: '127.0.0.1',
    port: 19850,
    gpu: 'Intel Arc / NVENC / AMF 硬件直通',
    resolution: '2560×1440',
    codec: 'hevc',
    rttMs: 2.4,
    online: true,
    isLocal: true,
  },
  {
    id: 'mac-studio',
    name: 'MacBook-Pro',
    os: 'macOS 15',
    role: 'ScreenCaptureKit + VideoToolbox + Metal',
    address: '10.144.0.11',
    port: 19850,
    gpu: 'Apple Silicon VideoToolbox 硬件引擎',
    resolution: '2560×1600',
    codec: 'hevc',
    rttMs: 3.1,
    online: true,
  },
  {
    id: 'android-pad',
    name: 'Android-Tablet',
    os: 'Android 15',
    role: 'JNI + MediaCodec Surface + 触控/手写笔',
    address: '10.144.0.12',
    port: 19850,
    gpu: 'MediaCodec 低延迟硬件 Surface',
    resolution: '2560×1600',
    codec: 'hevc',
    rttMs: 8.6,
    online: true,
  },
  {
    id: 'harmony-mate',
    name: 'HarmonyOS-Pad',
    os: 'HarmonyOS NEXT',
    role: 'C++ NAPI + OH_VideoDecoder + XComponent',
    address: '10.144.0.13',
    port: 19850,
    gpu: '鸿蒙 AVCodec + OHAudio 极速模式',
    resolution: '2800×1840',
    codec: 'hevc',
    rttMs: 7.4,
    online: true,
  },
];

const PLATFORM_STACKS = [
  {
    name: 'Windows x64 / ARM64',
    role: '主控 + 被控全功能原生内核',
    engine: 'Rust sw-host / sw-client + Tauri v2',
    video: 'DXGI Desktop Duplication + Media Foundation 零拷贝 D3D11',
    audio: 'WASAPI 48kHz 立体声环回 + 防打扰静音自动恢复',
    cursor: '0ms 原生 Win32 HCURSOR（独立无损光标通道）',
    artifact: 'sw-host.exe (1.9 MB) · sw-client.exe (1.8 MB) · sw_ffi.dll',
  },
  {
    name: 'macOS 13+ (Apple Silicon & Intel)',
    role: '主控 + 被控双原生 Swift 引擎',
    engine: 'SwiftPM + CSilkWarp (libsw_ffi.a)',
    video: 'VideoToolbox 硬件编解码 + Metal NV12 零拷贝渲染 + ScreenCaptureKit',
    audio: 'AVAudioEngine 48kHz 低延迟立体声输出',
    cursor: '0ms 原生 Quartz NSCursor（BGRA 热点自动映射）',
    artifact: 'v5/platforms/macos/Package.swift (SilkWarpMacApp)',
  },
  {
    name: 'Android 10+ (arm64-v8a / x86_64)',
    role: '手机 / 平板原生态低延迟主控端',
    engine: 'Kotlin + NDK CMake JNI + libsw_ffi.so',
    video: 'MediaCodec KEY_LOW_LATENCY=1 直出 GPU SurfaceView',
    audio: 'AudioTrack PERFORMANCE_MODE_LOW_LATENCY 48kHz',
    cursor: '直触多点压感手写笔 + 虚拟触控板（双指右键/滚轮）',
    artifact: 'v5/platforms/android/ (Gradle KTS + silkwarp_jni.cpp)',
  },
  {
    name: '鸿蒙 HarmonyOS NEXT (API 12+)',
    role: '手机 / 平板 / 2in1 原生 ArkTS 主控端',
    engine: 'ArkTS + C++ NAPI + libsw_ffi.so (ohos-aarch64)',
    video: 'OH_VideoDecoder AVCodec 零拷贝直出 XComponent OHNativeWindow',
    audio: 'OHAudioRenderer AUDIOSTREAM_LATENCY_MODE_FAST 48kHz',
    cursor: 'ArkUI 原生触控事件直传 TouchEvent + 虚拟触控板切换',
    artifact: 'v5/platforms/harmonyos/ (DevEco Studio HAP + napi_silkwarp.cpp)',
  },
];

export default function App() {
  const [tab, setTab] = useState<TabKey>('devices');
  const [runtime, setRuntime] = useState<NativeRuntimeInfo>({
    isTauri: false,
    os: 'windows',
    arch: 'x86_64',
    hostRunning: true,
    hostBind: '0.0.0.0:19850',
    nativeBinariesReady: true,
  });

  // Quick direct connect form
  const [directIp, setDirectIp] = useState('127.0.0.1');
  const [directPort, setDirectPort] = useState('19850');
  const [directCodec, setDirectCodec] = useState<'hevc' | 'h264'>('hevc');
  const [defaultBitrate, setDefaultBitrate] = useState(20000);

  // Host control state
  const [hostBind, setHostBind] = useState('0.0.0.0:19850');
  const [hostCodec, setHostCodec] = useState<'hevc' | 'h264'>('hevc');
  const [hostFps, setHostFps] = useState(60);
  const [hostBitrate, setHostBitrate] = useState(20000);
  const [hostAudio, setHostAudio] = useState(true);
  const [hostAutoMute, setHostAutoMute] = useState(false);

  const [bannerMsg, setBannerMsg] = useState<string>('');
  const [copiedId, setCopiedId] = useState<string | null>(null);
  const [activeSession, setActiveSession] = useState<ActiveSessionTarget | null>(null);

  useEffect(() => {
    getRuntimeInfo().then(setRuntime).catch(() => {});
  }, []);

  const connectTarget = async (target: ActiveSessionTarget) => {
    const msg = await launchNativeViewer({
      host: target.address,
      port: target.port,
      codec: target.codec,
      fps: 60,
      bitrateKbps: target.bitrateKbps,
    });
    setBannerMsg(msg);
    setActiveSession(target);
  };

  const handleCopy = (id: string, text: string) => {
    navigator.clipboard?.writeText(text).catch(() => {});
    setCopiedId(id);
    window.setTimeout(() => setCopiedId(null), 1600);
  };

  const handleToggleHost = async () => {
    if (runtime.hostRunning) {
      const msg = await stopNativeHost();
      setRuntime((prev) => ({ ...prev, hostRunning: false }));
      setBannerMsg(msg);
    } else {
      const msg = await startNativeHost({
        bind: hostBind,
        codec: hostCodec,
        fps: hostFps,
        bitrateKbps: hostBitrate,
        audioEnabled: hostAudio,
        muteHostOnConnect: hostAutoMute,
      });
      setRuntime((prev) => ({ ...prev, hostRunning: true, hostBind }));
      setBannerMsg(msg);
    }
  };

  return (
    <div className="sw-shell">
      <aside className="sw-rail">
        <div>
          <div className="sw-brand">
            <BrandLogo size={36} />
            <div>
              <div className="sw-brand-title">SilkWarp v5</div>
              <div className="sw-brand-sub">原生极速全平台内核</div>
            </div>
          </div>

          <nav className="sw-nav" aria-label="主导航">
            <button
              type="button"
              className={`sw-nav-btn ${tab === 'devices' ? 'active' : ''}`}
              onClick={() => setTab('devices')}
            >
              <Monitor size={16} />
              我的设备
            </button>
            <button
              type="button"
              className={`sw-nav-btn ${tab === 'platforms' ? 'active' : ''}`}
              onClick={() => setTab('platforms')}
            >
              <Smartphone size={16} />
              多端协同（4 大系统）
            </button>
            <button
              type="button"
              className={`sw-nav-btn ${tab === 'host' ? 'active' : ''}`}
              onClick={() => setTab('host')}
            >
              <Server size={16} />
              本机受控与内核
            </button>
          </nav>
        </div>

        <div className="sw-rail-footer">
          <div className="sw-status-card">
            <div className="sw-status-row">
              <span className="sw-status-label">协议内核</span>
              <span className="sw-mono" style={{ color: '#7dd3fc' }}>
                SW5 · 1-RTT AEAD
              </span>
            </div>
            <div className="sw-status-row">
              <span className="sw-status-label">本机受控</span>
              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                <span className={`sw-dot ${runtime.hostRunning ? 'ok' : 'off'}`} />
                {runtime.hostRunning ? '已就绪' : '已暂停'}
              </span>
            </div>
            <div className="sw-status-row">
              <span className="sw-status-label">监听端口</span>
              <span className="sw-mono" style={{ color: '#94a3b8' }}>
                {runtime.hostBind}
              </span>
            </div>
          </div>

          <div style={{ fontSize: 11, color: '#64748b', padding: '0 4px', display: 'flex', justifyContent: 'space-between' }}>
            <span>v5.0.0-alpha.1</span>
            <span>{runtime.isTauri ? 'Tauri 原生模式' : 'Web 控制台'}</span>
          </div>
        </div>
      </aside>

      <main className="sw-main">
        {tab === 'devices' && (
          <>
            <header className="sw-topbar">
              <div>
                <h1 className="sw-page-title">极速远控工作台</h1>
                <p className="sw-page-sub">
                  1-RTT X25519 秒连 · 无重启实时 ABR · 0ms 独立原生光标 · 跨平台通用协议
                </p>
              </div>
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
            </header>

            <section className="sw-quick-bar" aria-label="局域网或 Mesh 极速直连">
              <Zap size={16} color="#38bdf8" />
              <input
                className="sw-input sw-mono"
                value={directIp}
                onChange={(e) => setDirectIp(e.target.value)}
                placeholder="目标 IP（局域网 / Mesh）"
                aria-label="目标主机 IP"
              />
              <input
                className="sw-input sw-input-sm sw-mono"
                value={directPort}
                onChange={(e) => setDirectPort(e.target.value)}
                placeholder="端口"
                aria-label="UDP 端口"
              />
              <div className="sw-seg">
                <button
                  type="button"
                  className={`sw-seg-btn ${directCodec === 'hevc' ? 'active' : ''}`}
                  onClick={() => setDirectCodec('hevc')}
                >
                  HEVC
                </button>
                <button
                  type="button"
                  className={`sw-seg-btn ${directCodec === 'h264' ? 'active' : ''}`}
                  onClick={() => setDirectCodec('h264')}
                >
                  H.264
                </button>
              </div>
              <button
                type="button"
                className="sw-btn-primary"
                onClick={() =>
                  connectTarget({
                    name: `直连主机 (${directIp})`,
                    address: directIp.trim() || '127.0.0.1',
                    port: Number(directPort) || 19850,
                    os: 'SilkWarp v5 Host',
                    codec: directCodec,
                    resolution: '2560×1440',
                    bitrateKbps: defaultBitrate,
                    rttMs: 2.4,
                  })
                }
              >
                <Zap size={14} />
                极速直连
              </button>
              {bannerMsg && (
                <span style={{ fontSize: 12, color: '#7dd3fc', marginLeft: 'auto' }}>{bannerMsg}</span>
              )}
            </section>

            <section className="sw-grid-2" aria-label="已发现的跨平台设备">
              {SAMPLE_DEVICES.map((dev) => (
                <article key={dev.id} className="sw-card">
                  <div className="sw-card-head">
                    <div>
                      <div className="sw-device-name">
                        {dev.name}
                        {dev.isLocal && <span className="sw-badge">本机</span>}
                      </div>
                      <div className="sw-mono" style={{ fontSize: 12, color: '#94a3b8', marginTop: 3 }}>
                        {dev.os} · {dev.address}:{dev.port}
                      </div>
                    </div>
                    <span className="sw-badge online">
                      <span className="sw-dot ok" />
                      极速直连 · {dev.rttMs} ms
                    </span>
                  </div>

                  <div className="sw-spec-box">
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>硬件管线</span>
                      <span>{dev.gpu}</span>
                    </div>
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>原生能力</span>
                      <span style={{ color: '#cbd5e1' }}>{dev.role}</span>
                    </div>
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>画面规格</span>
                      <span className="sw-mono" style={{ color: '#7dd3fc' }}>
                        {dev.resolution} · {dev.codec.toUpperCase()} · 0ms 光标
                      </span>
                    </div>
                  </div>

                  <div className="sw-card-actions">
                    <button
                      type="button"
                      className="sw-btn-primary"
                      onClick={() =>
                        connectTarget({
                          name: dev.name,
                          address: dev.address,
                          port: dev.port,
                          os: dev.os,
                          codec: dev.codec,
                          resolution: dev.resolution,
                          bitrateKbps: defaultBitrate,
                          rttMs: dev.rttMs,
                        })
                      }
                    >
                      <Monitor size={14} />
                      立即远控
                    </button>
                    <button
                      type="button"
                      className="sw-btn-ghost"
                      onClick={() => handleCopy(dev.id, `${dev.address}:${dev.port}`)}
                    >
                      {copiedId === dev.id ? <Check size={14} color="#10b981" /> : <Copy size={14} />}
                      {copiedId === dev.id ? '已复制' : '地址'}
                    </button>
                  </div>
                </article>
              ))}
            </section>
          </>
        )}

        {tab === 'platforms' && (
          <>
            <header className="sw-topbar">
              <div>
                <h1 className="sw-page-title">全平台原生协同中心</h1>
                <p className="sw-page-sub">
                  一套 Rust 通用传输与加密内核（sw-ffi C99 ABI），原生驱动 Windows、macOS、Android 与鸿蒙 HarmonyOS NEXT
                </p>
              </div>
              <span className="sw-badge proto">
                <Shield size={13} /> 4 大系统同源协议 · X25519 + ChaCha20-Poly1305
              </span>
            </header>

            <section className="sw-kpi-strip">
              <div className="sw-kpi">
                <div className="sw-kpi-label">1-RTT 加密握手</div>
                <div className="sw-kpi-val sw-mono">2.40 ms</div>
                <div className="sw-kpi-sub">Intel Arc 130T 实测</div>
              </div>
              <div className="sw-kpi">
                <div className="sw-kpi-label">2K HEVC 硬解耗时</div>
                <div className="sw-kpi-val sw-mono">0.61 ms</div>
                <div className="sw-kpi-sub">零丢帧 · D3D11 零拷贝</div>
              </div>
              <div className="sw-kpi">
                <div className="sw-kpi-label">通用引擎库体积</div>
                <div className="sw-kpi-val sw-mono">1.60 MB</div>
                <div className="sw-kpi-sub">sw_ffi.dll / .so / .a</div>
              </div>
              <div className="sw-kpi">
                <div className="sw-kpi-label">音频压缩管线</div>
                <div className="sw-kpi-val sw-mono">48 kHz 4:1</div>
                <div className="sw-kpi-sub">纯 Rust 无 C 依赖</div>
              </div>
            </section>

            <section className="sw-grid-2">
              {PLATFORM_STACKS.map((plat) => (
                <article key={plat.name} className="sw-card">
                  <div className="sw-card-head">
                    <div>
                      <div className="sw-device-name">{plat.name}</div>
                      <div style={{ fontSize: 12, color: '#38bdf8', marginTop: 3 }}>{plat.role}</div>
                    </div>
                    <span className="sw-badge online">已就绪</span>
                  </div>
                  <div className="sw-spec-box">
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>桥接层</span>
                      <span className="sw-mono">{plat.engine}</span>
                    </div>
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>视频渲染</span>
                      <span style={{ textAlign: 'right' }}>{plat.video}</span>
                    </div>
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>低延迟音频</span>
                      <span style={{ textAlign: 'right' }}>{plat.audio}</span>
                    </div>
                    <div className="sw-spec-row">
                      <span style={{ color: '#94a3b8' }}>输入与光标</span>
                      <span style={{ textAlign: 'right' }}>{plat.cursor}</span>
                    </div>
                  </div>
                  <div className="sw-mono" style={{ fontSize: 11.5, color: '#64748b' }}>
                    工程路径：{plat.artifact}
                  </div>
                </article>
              ))}
            </section>
          </>
        )}

        {tab === 'host' && (
          <>
            <header className="sw-topbar">
              <div>
                <h1 className="sw-page-title">本机受控服务与内核参数</h1>
                <p className="sw-page-sub">
                  直接驱动原生 Rust sw-host 进程（1.93 MB），开启后支持 Windows / macOS / Android / 鸿蒙毫秒级接入
                </p>
              </div>
              <button type="button" className="sw-btn-primary" onClick={handleToggleHost}>
                {runtime.hostRunning ? <Square size={14} /> : <Play size={14} />}
                {runtime.hostRunning ? '停止受控内核' : '启动受控内核'}
              </button>
            </header>

            <section className="sw-grid-2">
              <div className="sw-card">
                <div className="sw-device-name">
                  <Sliders size={16} color="#38bdf8" />
                  编码与网络参数
                </div>
                <div className="sw-spec-box" style={{ gap: 11 }}>
                  <label className="sw-spec-row">
                    <span style={{ color: '#94a3b8' }}>UDP 监听地址</span>
                    <input
                      className="sw-input sw-mono"
                      style={{ minWidth: 160 }}
                      value={hostBind}
                      onChange={(e) => setHostBind(e.target.value)}
                    />
                  </label>
                  <div className="sw-spec-row">
                    <span style={{ color: '#94a3b8' }}>硬件视频编码器</span>
                    <div className="sw-seg">
                      <button
                        type="button"
                        className={`sw-seg-btn ${hostCodec === 'hevc' ? 'active' : ''}`}
                        onClick={() => setHostCodec('hevc')}
                      >
                        HEVC (优先)
                      </button>
                      <button
                        type="button"
                        className={`sw-seg-btn ${hostCodec === 'h264' ? 'active' : ''}`}
                        onClick={() => setHostCodec('h264')}
                      >
                        H.264
                      </button>
                    </div>
                  </div>
                  <div className="sw-spec-row">
                    <span style={{ color: '#94a3b8' }}>目标帧率上限</span>
                    <div className="sw-seg">
                      {[60, 120].map((fps) => (
                        <button
                          key={fps}
                          type="button"
                          className={`sw-seg-btn ${hostFps === fps ? 'active' : ''}`}
                          onClick={() => setHostFps(fps)}
                        >
                          {fps} FPS
                        </button>
                      ))}
                    </div>
                  </div>
                  <div>
                    <div className="sw-spec-row" style={{ marginBottom: 6 }}>
                      <span style={{ color: '#94a3b8' }}>初始目标码率（会话中支持 ABR 热调整）</span>
                      <span className="sw-mono" style={{ color: '#38bdf8' }}>
                        {(hostBitrate / 1000).toFixed(0)} Mbps
                      </span>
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
                </div>
              </div>

              <div className="sw-card">
                <div className="sw-device-name">
                  <Cpu size={16} color="#10b981" />
                  音频、防打扰与硬件特性
                </div>
                <div className="sw-spec-box" style={{ gap: 12 }}>
                  <div className="sw-spec-row">
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                      <Volume2 size={14} color="#38bdf8" />
                      WASAPI 48kHz 立体声回环推流
                    </span>
                    <button
                      type="button"
                      className={`sw-seg-btn ${hostAudio ? 'active' : ''}`}
                      style={{ border: '1px solid rgba(148,163,184,0.2)' }}
                      onClick={() => setHostAudio((v) => !v)}
                    >
                      {hostAudio ? '已开启' : '已关闭'}
                    </button>
                  </div>
                  <div className="sw-spec-row">
                    <span>被控时自动静音本机扬声器（断开恢复）</span>
                    <button
                      type="button"
                      className={`sw-seg-btn ${hostAutoMute ? 'active' : ''}`}
                      style={{ border: '1px solid rgba(148,163,184,0.2)' }}
                      onClick={() => setHostAutoMute((v) => !v)}
                    >
                      {hostAutoMute ? '已开启' : '已关闭'}
                    </button>
                  </div>
                  <div className="sw-spec-row">
                    <span style={{ color: '#94a3b8' }}>独立光标与多屏切换</span>
                    <span style={{ color: '#6ee7b7' }}>F9 切屏 · F5 静音 · 零拖影</span>
                  </div>
                  <div className="sw-spec-row">
                    <span style={{ color: '#94a3b8' }}>移动端多点触控翻译</span>
                    <span style={{ color: '#6ee7b7' }}>已兼容 Android / 鸿蒙 TouchEvent</span>
                  </div>
                </div>
                <div style={{ fontSize: 12, color: '#94a3b8' }}>
                  提示：当前稳定版 v4.0.0 完整保留于 <span className="sw-mono">main</span> 分支；本界面隶属{' '}
                  <span className="sw-mono">v5-native</span> 独立架构分支。
                </div>
              </div>
            </section>
          </>
        )}
      </main>

      {activeSession && <SessionOverlay target={activeSession} onClose={() => setActiveSession(null)} />}
    </div>
  );
}
