import React, { useEffect, useRef, useState } from 'react';
import {
  GripVertical,
  Monitor,
  Volume2,
  VolumeX,
  SlidersHorizontal,
  Wifi,
  Power,
  MousePointer2,
  ShieldCheck,
  AlertTriangle,
  Keyboard,
} from 'lucide-react';

export interface ActiveSessionTarget {
  name: string;
  address: string;
  port: number;
  os: string;
  codec: 'hevc' | 'h264';
  resolution: string;
  bitrateKbps: number;
  rttMs: number;
}

interface SessionOverlayProps {
  target: ActiveSessionTarget;
  onClose: () => void;
}

const QUALITY_TIERS = [
  { id: 'ultra', label: '超清', kbps: 35000, desc: '35M' },
  { id: 'high', label: '高清', kbps: 20000, desc: '20M' },
  { id: 'smooth', label: '流畅', kbps: 10000, desc: '10M' },
  { id: 'saver', label: '省流', kbps: 5000, desc: '5M' },
] as const;

export const SessionOverlay: React.FC<SessionOverlayProps> = ({ target, onClose }) => {
  const [bitrateKbps, setBitrateKbps] = useState(target.bitrateKbps);
  const [monitorIdx, setMonitorIdx] = useState(0);
  const [hostMuted, setHostMuted] = useState(false);
  const [resPreset, setResPreset] = useState<'orig' | '2560×1440' | '1920×1080' | '1600×900' | '1280×720'>('orig');
  const [passthroughActive, setPassthroughActive] = useState(false);
  const [panelOpen, setPanelOpen] = useState(true);
  const [simulateWeakNet, setSimulateWeakNet] = useState(false);
  const [lastActionNote, setLastActionNote] = useState<string>('0ms 独立原生光标已启用 · 裸 F5-F9 默认透传远端');
  const [dockOffsetX, setDockOffsetX] = useState(0);

  const draggingRef = useRef<{ active: boolean; startX: number; baseX: number }>({
    active: false,
    startX: 0,
    baseX: 0,
  });

  useEffect(() => {
    const onMove = (e: PointerEvent) => {
      if (!draggingRef.current.active) return;
      const dx = e.clientX - draggingRef.current.startX;
      setDockOffsetX(Math.max(-360, Math.min(360, draggingRef.current.baseX + dx)));
    };
    const onUp = () => {
      draggingRef.current.active = false;
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    return () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
    };
  }, []);

  const applyLiveBitrate = (kbps: number, label?: string) => {
    setBitrateKbps(kbps);
    setLastActionNote(
      `已热切换码率至 ${(kbps / 1000).toFixed(1)} Mbps${label ? ` (${label})` : ''} · 零黑屏、零重建解码器`
    );
  };

  const triggerShortcut = (name: string) => {
    setLastActionNote(`已通过加密通道发送指令：${name}`);
  };

  const displayRtt = simulateWeakNet ? Math.max(88, target.rttMs + 84) : target.rttMs;
  const displayFec = simulateWeakNet ? '24% 条带 FEC 护航' : '8% 条带 FEC';
  const displayBitrate = simulateWeakNet ? Math.min(bitrateKbps, 8500) : bitrateKbps;
  const activeResolution =
    resPreset === 'orig' ? (monitorIdx === 0 ? target.resolution : '1920×1080') : resPreset;

  return (
    <div className="sw-overlay-backdrop" role="dialog" aria-label="SilkWarp v5 原生远程会话">
      <div className="sw-session-stage">
        {/* Draggable UU-Remote dark glass floating toolbar */}
        <div
          className="sw-float-dock"
          style={{ left: `calc(50% + ${dockOffsetX}px)`, transform: 'translateX(-50%)' }}
        >
          <div className={`sw-float-pill ${passthroughActive ? 'passthrough' : ''}`}>
            <span
              className="sw-drag-handle"
              title="按住拖动悬浮栏"
              onPointerDown={(e) => {
                draggingRef.current = { active: true, startX: e.clientX, baseX: dockOffsetX };
              }}
            >
              <GripVertical size={15} />
            </span>

            <span className={`sw-dot ${passthroughActive || simulateWeakNet ? 'warn' : 'ok'}`} />
            <span className="sw-mono" style={{ fontWeight: 600 }}>
              {target.name}
            </span>
            {passthroughActive ? (
              <span className="sw-mono" style={{ color: '#fbbf24', fontWeight: 600 }}>
                ⚡ 透传中 · Ctrl+Alt+P 退出
              </span>
            ) : (
              <span className="sw-mono" style={{ color: '#94a3b8' }}>
                {displayRtt.toFixed(1)} ms · {target.codec.toUpperCase()} · {(displayBitrate / 1000).toFixed(1)}M · 60fps
              </span>
            )}

            <button
              type="button"
              className="sw-btn-ghost"
              style={{ padding: '4px 9px', fontSize: 11.5 }}
              onClick={() => setPanelOpen((v) => !v)}
            >
              <SlidersHorizontal size={13} />
              {panelOpen ? '收起菜单' : '远控工具'}
            </button>

            <button
              type="button"
              className="sw-btn-ghost"
              style={{
                padding: '4px 9px',
                fontSize: 11.5,
                color: '#fca5a5',
                borderColor: 'rgba(239, 68, 68, 0.35)',
              }}
              onClick={onClose}
            >
              <Power size={13} />
              断开
            </button>
          </div>

          {panelOpen && (
            <div className="sw-popover">
              <div>
                <div className="sw-popover-sec-title">
                  <span>实时无重启画质 / 码率（GCC-ABR）</span>
                  <span className="sw-mono" style={{ color: '#38bdf8' }}>
                    {(bitrateKbps / 1000).toFixed(1)} Mbps
                  </span>
                </div>
                <div className="sw-seg" style={{ width: '100%', display: 'grid', gridTemplateColumns: 'repeat(4, 1fr)' }}>
                  {QUALITY_TIERS.map((tier) => (
                    <button
                      key={tier.id}
                      type="button"
                      className={`sw-seg-btn ${bitrateKbps === tier.kbps ? 'active' : ''}`}
                      onClick={() => applyLiveBitrate(tier.kbps, tier.label)}
                    >
                      {tier.label} {tier.desc}
                    </button>
                  ))}
                </div>
                <input
                  type="range"
                  min={2500}
                  max={60000}
                  step={500}
                  value={bitrateKbps}
                  aria-label="实时码率微调"
                  onChange={(e) => applyLiveBitrate(Number(e.target.value))}
                  style={{ width: '100%', marginTop: 8, accentColor: '#38bdf8' }}
                />
              </div>

              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
                <button
                  type="button"
                  className="sw-btn-ghost"
                  onClick={() => {
                    const next = monitorIdx === 0 ? 1 : 0;
                    setMonitorIdx(next);
                    setResPreset('orig');
                    setLastActionNote(`已热切换至显示器 #${next + 1} (${next === 0 ? target.resolution : '1920×1080'})`);
                  }}
                >
                  <Monitor size={14} />
                  屏幕 #{monitorIdx + 1} (Ctrl+Alt+S)
                </button>

                <button
                  type="button"
                  className="sw-btn-ghost"
                  onClick={() => {
                    setHostMuted((m) => {
                      const next = !m;
                      setLastActionNote(next ? '已开启被控端防打扰静音（断开自动恢复）' : '已恢复被控端本地声音');
                      return next;
                    });
                  }}
                >
                  {hostMuted ? <VolumeX size={14} /> : <Volume2 size={14} />}
                  {hostMuted ? '已静音被控端' : '被控端静音 (Ctrl+Alt+M)'}
                </button>
              </div>

              <div>
                <div className="sw-popover-sec-title">
                  <span>远程分辨率（Ctrl+Alt+R · 断开自动恢复原屏）</span>
                  <span className="sw-mono" style={{ color: '#38bdf8' }}>
                    {activeResolution}
                  </span>
                </div>
                <div className="sw-seg" style={{ width: '100%', display: 'grid', gridTemplateColumns: 'repeat(5, 1fr)' }}>
                  {(
                    [
                      { id: 'orig', label: '原屏' },
                      { id: '2560×1440', label: '2K' },
                      { id: '1920×1080', label: '1080P' },
                      { id: '1600×900', label: '900P' },
                      { id: '1280×720', label: '720P' },
                    ] as const
                  ).map((item) => (
                    <button
                      key={item.id}
                      type="button"
                      className={`sw-seg-btn ${resPreset === item.id ? 'active' : ''}`}
                      onClick={() => {
                        setResPreset(item.id);
                        setLastActionNote(
                          item.id === 'orig'
                            ? `✓ 已恢复远端原始分辨率 ${monitorIdx === 0 ? target.resolution : '1920×1080'}`
                            : `✓ 远程分辨率已切换至 ${item.id}（会话临时模式，断开自动恢复）`
                        );
                      }}
                    >
                      {item.label}
                    </button>
                  ))}
                </div>
                <button
                  type="button"
                  className={`sw-btn-ghost ${passthroughActive ? 'warn-chip' : ''}`}
                  style={{ width: '100%', marginTop: 8, padding: '6px 10px', fontSize: 12 }}
                  onClick={() => {
                    setPassthroughActive((prev) => {
                      const next = !prev;
                      setLastActionNote(
                        next
                          ? '⚡ 已开启全键透传（除 Ctrl+Alt+P 外全部组合键透传远端）'
                          : '✓ 已退出全键透传，恢复本地快捷键（裸 F5-F9 仍默认透传远端）'
                      );
                      return next;
                    });
                  }}
                >
                  <Keyboard size={13} />
                  {passthroughActive ? '⚡ 全键透传中 · 点此退出 (Ctrl+Alt+P)' : '开启全键透传模式 (Ctrl+Alt+P)'}
                </button>
              </div>

              <div>
                <div className="sw-popover-sec-title">
                  <span>系统快捷键</span>
                  <button
                    type="button"
                    style={{
                      background: 'transparent',
                      border: 'none',
                      color: simulateWeakNet ? '#fbbf24' : '#94a3b8',
                      cursor: 'pointer',
                      fontSize: 11.5,
                      padding: 0,
                    }}
                    onClick={() => setSimulateWeakNet((v) => !v)}
                  >
                    {simulateWeakNet ? '恢复正常网络' : '模拟弱网护航'}
                  </button>
                </div>
                <div className="sw-shortcut-grid">
                  <button type="button" className="sw-shortcut-btn" onClick={() => triggerShortcut('显示桌面 (Win+D)')}>
                    显示桌面
                  </button>
                  <button type="button" className="sw-shortcut-btn" onClick={() => triggerShortcut('任务管理器')}>
                    任务管理器
                  </button>
                  <button type="button" className="sw-shortcut-btn" onClick={() => triggerShortcut('锁屏 (Win+L)')}>
                    一键锁屏
                  </button>
                  <button type="button" className="sw-shortcut-btn" onClick={() => triggerShortcut('Ctrl+Alt+Del')}>
                    Ctrl+Alt+Del
                  </button>
                  <button type="button" className="sw-shortcut-btn" onClick={() => triggerShortcut('同步双向剪贴板')}>
                    同步剪贴板
                  </button>
                  <button type="button" className="sw-shortcut-btn" onClick={() => triggerShortcut('强制刷新关键帧 (PLI)')}>
                    刷新关键帧
                  </button>
                </div>
              </div>
            </div>
          )}
        </div>

        {/* Simulated native zero-copy remote desktop viewport */}
        <div className="sw-mock-desktop">
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
              <span className="sw-badge online">
                <ShieldCheck size={12} /> 1-RTT X25519 AEAD 加密通道
              </span>
              <span className="sw-badge proto">
                <MousePointer2 size={12} /> 0ms 独立硬件光标通道
              </span>
              <span className="sw-badge">
                <Wifi size={12} /> {displayFec}
              </span>
            </div>
            <span className="sw-mono" style={{ fontSize: 12, color: '#94a3b8' }}>
              {target.address}:{target.port} · {activeResolution} · 48kHz 立体声
            </span>
          </div>

          <div style={{ textAlign: 'center', padding: '26px 12px' }}>
            <div style={{ fontSize: 22, fontWeight: 700, letterSpacing: '-0.02em' }}>
              {target.name}（{target.os}）· SilkWarp v5 原生渲染画布
            </div>
            <p style={{ color: '#94a3b8', fontSize: 13.5, maxWidth: 560, margin: '10px auto 0', lineHeight: 1.6 }}>
              单进程 D3D11 Flip-Model / Metal / MediaCodec / AVCodec 零拷贝直出。鼠标光标始终由本地系统硬件以 0ms
              独立渲染，弱网波动时指针依然丝滑不冻结。
            </p>
          </div>

          <div
            style={{
              display: 'flex',
              justifyContent: 'space-between',
              alignItems: 'center',
              borderTop: '1px solid rgba(148,163,184,0.12)',
              paddingTop: 12,
              fontSize: 12,
              color: '#7dd3fc',
            }}
          >
            <span>{lastActionNote}</span>
            <span className="sw-mono" style={{ color: '#94a3b8' }}>
              解码耗时 0.61 ms · 丢帧 0
            </span>
          </div>
        </div>

        {/* Friendly non-blocking weak-network pill (never freezes mouse!) */}
        {simulateWeakNet && (
          <div className="sw-net-toast" role="status">
            <AlertTriangle size={14} />
            <span>网络轻微波动（{displayRtt.toFixed(0)} ms）· GCC-ABR 已平滑降至 8.5M 并增强 FEC，鼠标保持 0ms 流畅</span>
          </div>
        )}
      </div>
    </div>
  );
};
