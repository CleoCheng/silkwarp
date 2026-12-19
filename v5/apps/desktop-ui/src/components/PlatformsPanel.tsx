import { Shield } from 'lucide-react';

const PLATFORM_STACKS = [
  {
    name: 'Windows x64 / ARM64',
    role: '主控 + 被控全功能原生内核',
    engine: 'Rust sw-host / sw-client + Tauri v2',
    video: 'DXGI + Media Foundation 硬件 AV1 / HEVC / H.264 零拷贝 · 4:4:4 真彩无损',
    audio: 'WASAPI 48kHz 立体声环回 + 双向 DTX 语音回传 + 防打扰静音恢复',
    cursor: '0ms 原生 Win32 HCURSOR + 3D/游戏 Raw Input 相对鼠标（全路径防锁死）',
    network: 'IPv4/IPv6 双栈竞速：局域网直连 → 公网打洞 → 加密中继（后台自动无感升直连）',
  },
  {
    name: 'macOS 13+ (Apple Silicon & Intel)',
    role: '主控 + 被控双原生 Swift 引擎',
    engine: 'SwiftPM + CSilkWarp (libsw_ffi.a)',
    video: 'VideoToolbox 硬件编解码 + Metal NV12 零拷贝渲染 + ScreenCaptureKit',
    audio: 'AVAudioEngine 48kHz 低延迟立体声输出',
    cursor: '0ms 原生 Quartz NSCursor（BGRA 热点自动映射）',
    network: '内置 sw_client_connect_public，公网免 VPN 权限秒连',
  },
  {
    name: 'Android 10+ (arm64-v8a / x86_64)',
    role: '手机 / 平板原生态低延迟主控端',
    engine: 'Kotlin + NDK CMake JNI + libsw_ffi.so',
    video: 'MediaCodec KEY_LOW_LATENCY=1 直出 GPU SurfaceView',
    audio: 'AudioTrack PERFORMANCE_MODE_LOW_LATENCY 48kHz',
    cursor: '直触多点压感手写笔 + 虚拟触控板（双指右键/滚轮）',
    network: '4G/5G 运营商级 NAT 下自动走公网高速加密中继，免 VpnService',
  },
  {
    name: '鸿蒙 HarmonyOS NEXT (API 12+)',
    role: '手机 / 平板 / 2in1 原生 ArkTS 主控端',
    engine: 'ArkTS + C++ NAPI + libsw_ffi.so (ohos-aarch64)',
    video: 'OH_VideoDecoder AVCodec 零拷贝直出 XComponent OHNativeWindow',
    audio: 'OHAudioRenderer AUDIOSTREAM_LATENCY_MODE_FAST 48kHz',
    cursor: 'ArkUI 原生触控事件直传 TouchEvent + 虚拟触控板切换',
    network: '原生支持控制中心登录与公网 P2P/中继穿透',
  },
];

export function PlatformsPanel() {
  return (
    <>
      <header className="sw-topbar">
        <div>
          <h1 className="sw-page-title">全平台公网原生协同中心</h1>
          <p className="sw-page-sub">
            一套 Rust 通用传输与公网打洞/中继内核（sw-ffi C99 ABI），原生驱动 Windows、macOS、Android 与鸿蒙 HarmonyOS NEXT
          </p>
        </div>
        <span className="sw-badge proto">
          <Shield size={13} /> 4 大系统同源公网协议 · 端到端零知识加密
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
          <div className="sw-kpi-label">公网穿透引擎</div>
          <div className="sw-kpi-val sw-mono">SWR5 UDP</div>
          <div className="sw-kpi-sub">打洞 P2P + 零知识中继</div>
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
              <span className="sw-badge online">公网就绪</span>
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
              <div className="sw-spec-row">
                <span style={{ color: '#94a3b8' }}>公网穿透</span>
                <span style={{ textAlign: 'right', color: '#6ee7b7' }}>{plat.network}</span>
              </div>
            </div>
          </article>
        ))}
      </section>
    </>
  );
}
