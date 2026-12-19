import { Download, LogIn, LogOut, Monitor, Server, Smartphone } from 'lucide-react';
import { BrandLogo } from './BrandLogo';
import { NativeRuntimeInfo, UpdateCheckResult } from '../lib/bridge';

export type TabKey = 'devices' | 'platforms' | 'host';

export interface SidebarRailProps {
  tab: TabKey;
  onSelectTab: (tab: TabKey) => void;
  loggedIn: boolean;
  runtime: NativeRuntimeInfo | null;
  hotkeyConflictCount: number;
  autoUpdate: boolean;
  updateInfo: UpdateCheckResult | null;
  updateBusy: boolean;
  updateStatus: string;
  onToggleAutoUpdate: () => void;
  onCheckUpdate: () => void;
  onInstallUpdate: () => void;
  onLogout: () => void;
  onReturnToLogin: () => void;
}

export function SidebarRail({
  tab,
  onSelectTab,
  loggedIn,
  runtime,
  hotkeyConflictCount,
  autoUpdate,
  updateInfo,
  updateBusy,
  updateStatus,
  onToggleAutoUpdate,
  onCheckUpdate,
  onInstallUpdate,
  onLogout,
  onReturnToLogin,
}: SidebarRailProps) {
  const sess = runtime?.session;

  return (
    <aside className="sw-rail">
      <div>
        <div className="sw-brand">
          <BrandLogo size={36} />
          <div>
            <div className="sw-brand-title">SilkWarp v5</div>
            <div className="sw-brand-sub">公网原生极速远控</div>
          </div>
        </div>

        <nav className="sw-nav" aria-label="主导航">
          <button
            type="button"
            className={`sw-nav-btn ${tab === 'devices' ? 'active' : ''}`}
            onClick={() => onSelectTab('devices')}
          >
            <Monitor size={16} />
            我的设备
          </button>
          <button
            type="button"
            className={`sw-nav-btn ${tab === 'platforms' ? 'active' : ''}`}
            onClick={() => onSelectTab('platforms')}
          >
            <Smartphone size={16} />
            多端协同（4 大系统）
          </button>
          <button
            type="button"
            className={`sw-nav-btn ${tab === 'host' ? 'active' : ''}`}
            onClick={() => onSelectTab('host')}
          >
            <Server size={16} />
            <span>本机受控与公网</span>
            {hotkeyConflictCount > 0 && (
              <span
                className="sw-nav-badge warn"
                title={`检测到 ${hotkeyConflictCount} 个远控快捷键冲突`}
              >
                {hotkeyConflictCount}
              </span>
            )}
          </button>
        </nav>
      </div>

      <div className="sw-rail-footer">
        <div className="sw-status-card">
          <div className="sw-status-row">
            <span className="sw-status-label">当前账号</span>
            <span style={{ color: '#e0f2fe', fontWeight: 600 }}>
              {loggedIn ? sess?.displayName || sess?.username : '局域网访客'}
            </span>
          </div>
          <div className="sw-status-row">
            <span className="sw-status-label">公网中继</span>
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, color: '#6ee7b7' }}>
              <span className={`sw-dot ${sess?.relayEndpoints.length ? 'ok' : 'warn'}`} />
              {sess?.relayEndpoints.length ? `${sess.relayEndpoints.length} 节点就绪` : '仅局域网'}
            </span>
          </div>
          <div className="sw-status-row">
            <span className="sw-status-label">本机受控</span>
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
              <span className={`sw-dot ${runtime?.hostRunning ? 'ok' : 'off'}`} />
              {runtime?.hostServiceRunning
                ? '运行中 · 系统服务'
                : runtime?.hostRunning
                  ? '运行中'
                  : '未启动'}
            </span>
          </div>
        </div>

        <div className="sw-status-card" style={{ gap: 8 }}>
          <div className="sw-status-row">
            <span className="sw-status-label" style={{ whiteSpace: 'nowrap' }}>版本</span>
            <span className="sw-mono" style={{ fontSize: 11.5, color: '#cbd5e1', fontWeight: 600, whiteSpace: 'nowrap' }}>
              v{runtime?.appVersion || '5.0.0-beta.27'}
            </span>
          </div>
          <div className="sw-status-row" title="检测到新版本后自动从自建国内高带宽镜像静默下载、校验并重启安装，全程免人工干预">
            <span className="sw-status-label" style={{ fontSize: 11.5, whiteSpace: 'nowrap' }}>
              自动静默更新
            </span>
            <button
              type="button"
              role="switch"
              aria-checked={autoUpdate}
              aria-label="自动静默更新开关"
              className={`sw-switch ${autoUpdate ? 'on' : ''}`}
              onClick={onToggleAutoUpdate}
            >
              <span className="sw-switch-thumb" />
            </button>
          </div>
          <button
            type="button"
            className={updateInfo?.hasUpdate ? 'sw-btn-primary' : 'sw-btn-ghost'}
            disabled={updateBusy}
            onClick={() => (updateInfo?.hasUpdate ? onInstallUpdate() : onCheckUpdate())}
            style={{ width: '100%', padding: '6px 10px', fontSize: 12, whiteSpace: 'nowrap' }}
          >
            <Download size={13} />
            {updateBusy
              ? '正在更新...'
              : updateInfo?.hasUpdate
                ? `静默升级 v${updateInfo.latestVersion}`
                : '检查更新'}
          </button>
          {updateStatus && (
            <div style={{ fontSize: 11, color: updateInfo?.hasUpdate ? '#7dd3fc' : '#94a3b8', lineHeight: 1.4 }}>
              {updateStatus}
            </div>
          )}
        </div>

        {loggedIn ? (
          <button type="button" className="sw-btn-ghost" onClick={onLogout} style={{ width: '100%' }}>
            <LogOut size={14} />
            退出登录
          </button>
        ) : (
          <button type="button" className="sw-btn-primary" onClick={onReturnToLogin} style={{ width: '100%' }}>
            <LogIn size={14} />
            登录控制中心
          </button>
        )}
      </div>
    </aside>
  );
}
