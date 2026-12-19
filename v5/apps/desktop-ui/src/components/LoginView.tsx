import { Dispatch, FormEvent, SetStateAction } from 'react';
import { Download, LogIn } from 'lucide-react';
import { BrandLogo } from './BrandLogo';
import { DesktopContextMenu } from './DesktopContextMenu';
import { ContextMenuState } from './useGlobalContextMenu';
import { UpdateCheckResult } from '../lib/bridge';

export function normalizeControlPlaneUrl(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return '';
  try {
    const u = new URL(trimmed);
    const cleanPath = u.pathname.replace(/\/index\.html$/i, '').replace(/\/+$/, '');
    return `${u.origin}${cleanPath}`;
  } catch {
    return trimmed.replace(/\/+$/, '');
  }
}

export interface LoginViewProps {
  appVersion: string;
  suggestedApiUrl?: string;
  hostServiceRunning?: boolean;
  loginApiUrl: string;
  setLoginApiUrl: Dispatch<SetStateAction<string>>;
  loginUser: string;
  setLoginUser: Dispatch<SetStateAction<string>>;
  loginPass: string;
  setLoginPass: Dispatch<SetStateAction<string>>;
  loginLoading: boolean;
  loginError: string;
  updateInfo: UpdateCheckResult | null;
  updateBusy: boolean;
  updateStatus: string;
  onSubmit: (e: FormEvent) => void;
  onEnterGuestMode: () => void;
  onCheckUpdate: () => void;
  onInstallUpdate: () => void;
  ctxMenu: ContextMenuState | null;
  onCloseCtxMenu: () => void;
}

export function LoginView({
  appVersion,
  suggestedApiUrl,
  hostServiceRunning,
  loginApiUrl,
  setLoginApiUrl,
  loginUser,
  setLoginUser,
  loginPass,
  setLoginPass,
  loginLoading,
  loginError,
  updateInfo,
  updateBusy,
  updateStatus,
  onSubmit,
  onEnterGuestMode,
  onCheckUpdate,
  onInstallUpdate,
  ctxMenu,
  onCloseCtxMenu,
}: LoginViewProps) {
  return (
    <div className="sw-login-page">
      <div className="sw-login-card">
        <div style={{ display: 'flex', alignItems: 'center', gap: 12, marginBottom: 6 }}>
          <BrandLogo size={42} />
          <div>
            <div style={{ fontSize: 20, fontWeight: 700 }}>SilkWarp v5 Native</div>
            <div style={{ fontSize: 12, color: '#94a3b8', marginTop: 2 }}>
              公网极速远控 · 自研 Rust 硬件内核 · 四大系统协同
            </div>
          </div>
        </div>

        <form onSubmit={onSubmit} style={{ display: 'flex', flexDirection: 'column', gap: 12, marginTop: 14 }}>
          <label className="sw-field">
            <span style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
              <span>控制中心地址（支持直接粘贴团队邀请链接）</span>
              {suggestedApiUrl && loginApiUrl === suggestedApiUrl && (
                <span style={{ color: '#6ee7b7', fontSize: 11 }}>已自动识别本机配置</span>
              )}
            </span>
            <input
              className="sw-input sw-mono"
              type="url"
              required
              placeholder="https://your-server.example.com/silkwarp"
              value={loginApiUrl}
              onChange={(e) => setLoginApiUrl(e.target.value)}
              onBlur={() => setLoginApiUrl((v) => normalizeControlPlaneUrl(v))}
            />
          </label>
          <label className="sw-field">
            <span>账号</span>
            <input
              className="sw-input"
              type="text"
              required
              placeholder="admin"
              value={loginUser}
              onChange={(e) => setLoginUser(e.target.value)}
            />
          </label>
          <label className="sw-field">
            <span>密码</span>
            <input
              className="sw-input"
              type="password"
              required
              placeholder="请输入控制中心登录密码"
              value={loginPass}
              onChange={(e) => setLoginPass(e.target.value)}
            />
          </label>

          {loginError && (
            <div style={{ fontSize: 12.5, color: '#fca5a5', background: 'rgba(239,68,68,0.12)', padding: '8px 10px', borderRadius: 8 }}>
              {loginError}
            </div>
          )}

          <button type="submit" className="sw-btn-primary" disabled={loginLoading} style={{ marginTop: 4, padding: '11px 16px' }}>
            <LogIn size={15} />
            {loginLoading ? '正在登录并同步公网中继节点...' : '登录控制中心'}
          </button>
        </form>

        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginTop: 14, paddingTop: 12, borderTop: '1px solid rgba(148,163,184,0.12)', gap: 8, flexWrap: 'wrap' }}>
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
            <span className="sw-mono" style={{ fontSize: 11.5, color: '#64748b' }}>
              v{appVersion}
            </span>
            <button
              type="button"
              className="sw-btn-ghost"
              disabled={updateBusy}
              onClick={() => (updateInfo?.hasUpdate ? onInstallUpdate() : onCheckUpdate())}
              style={{ padding: '4px 9px', fontSize: 11.5 }}
            >
              <Download size={12} />
              {updateBusy
                ? '更新中...'
                : updateInfo?.hasUpdate
                  ? `静默升级 v${updateInfo.latestVersion}`
                  : '检查更新'}
            </button>
          </div>
          <button
            type="button"
            style={{ background: 'transparent', border: 'none', color: '#7dd3fc', fontSize: 12, cursor: 'pointer' }}
            onClick={onEnterGuestMode}
          >
            跳过登录，仅局域网直连 →
          </button>
        </div>
        {updateStatus && (
          <div style={{ marginTop: 8, fontSize: 11.5, color: '#7dd3fc' }}>{updateStatus}</div>
        )}
        {hostServiceRunning && (
          <div style={{ marginTop: 8, fontSize: 11.5, color: '#7dd3fc', lineHeight: 1.45 }}>
            系统服务（SilkWarpV5HostSvc）正在后台运行；登录或切换账号后，请在「本机受控」页点击「同步当前配置到服务」更新服务凭据。
          </div>
        )}
      </div>
      {ctxMenu && (
        <DesktopContextMenu
          x={ctxMenu.x}
          y={ctxMenu.y}
          header={ctxMenu.header}
          subHeader={ctxMenu.subHeader}
          items={ctxMenu.items}
          onClose={onCloseCtxMenu}
        />
      )}
    </div>
  );
}
