import React from 'react';
import {
  AlertTriangle,
  ArrowRight,
  Keyboard,
  Maximize2,
  Monitor,
  RefreshCw,
  ShieldCheck,
  X,
} from 'lucide-react';
import { HotkeyCategory, HotkeyConflictReport } from '../lib/bridge';

const CATEGORY_LABELS: Record<HotkeyCategory, string> = {
  view: '视图',
  display: '显示',
  quality: '画质',
  audio: '音频',
  remote: '远端',
  session: '会话',
};

function formatCheckedAt(ts: number): string {
  if (!Number.isFinite(ts) || ts <= 0) return '--:--:--';
  const d = new Date(ts);
  if (Number.isNaN(d.getTime())) return '--:--:--';
  const hh = String(d.getHours()).padStart(2, '0');
  const mm = String(d.getMinutes()).padStart(2, '0');
  const ss = String(d.getSeconds()).padStart(2, '0');
  return `${hh}:${mm}:${ss}`;
}

export interface HotkeyConflictBannerProps {
  report: HotkeyConflictReport;
  onViewDetails: () => void;
  onDismiss: () => void;
}

export const HotkeyConflictBanner: React.FC<HotkeyConflictBannerProps> = ({
  report,
  onViewDetails,
  onDismiss,
}) => {
  if (report.conflictCount <= 0) return null;
  const conflictedItems = report.items.filter((item) => item.conflicted);
  const previewItems = conflictedItems.slice(0, 4);
  const extraCount = Math.max(0, conflictedItems.length - previewItems.length);

  return (
    <div className="sw-hotkey-banner" role="alert" aria-live="polite">
      <div className="sw-hotkey-banner-main">
        <span className="sw-hotkey-banner-icon" aria-hidden="true">
          <AlertTriangle size={16} />
        </span>
        <div className="sw-hotkey-banner-copy">
          <div className="sw-hotkey-banner-headline">
            <span>
              检测到 <strong>{report.conflictCount}</strong> 个远控快捷键已被本机其他软件全局占用
              {previewItems.length > 0 ? '：' : ''}
            </span>
            {previewItems.length > 0 && (
              <span className="sw-hotkey-banner-keys">
                {previewItems.map((item) => (
                  <kbd key={item.id} className="sw-kbd sw-hotkey-kbd warn">
                    {item.combo}
                  </kbd>
                ))}
                {extraCount > 0 && (
                  <span className="sw-hotkey-banner-more">等共 {conflictedItems.length} 项</span>
                )}
              </span>
            )}
          </div>
          <div className="sw-hotkey-banner-hint">
            远控会话中建议使用顶部悬浮工具条操作，或查看详情与替代方案。
          </div>
        </div>
      </div>

      <div className="sw-hotkey-banner-actions">
        <button
          type="button"
          className="sw-btn-ghost sw-hotkey-banner-detail-btn"
          onClick={onViewDetails}
        >
          查看详情
          <ArrowRight size={13} />
        </button>
        <button
          type="button"
          className="sw-icon-btn sw-icon-btn-sm sw-hotkey-banner-close"
          title="本次会话收起提醒"
          aria-label="收起快捷键冲突提醒"
          onClick={onDismiss}
        >
          <X size={14} />
        </button>
      </div>
    </div>
  );
};

export interface HotkeyConflictPanelProps {
  report: HotkeyConflictReport | null;
  checking: boolean;
  error: string;
  isDesktopTauri: boolean;
  onRecheck: () => void;
}

export const HotkeyConflictPanel: React.FC<HotkeyConflictPanelProps> = ({
  report,
  checking,
  error,
  isDesktopTauri,
  onRecheck,
}) => {
  const hasConflicts = Boolean(report && report.conflictCount > 0);
  const sortedItems = report
    ? [
        ...report.items.filter((item) => item.conflicted),
        ...report.items.filter((item) => !item.conflicted),
      ]
    : [];

  return (
    <section
      id="sw-hotkey-conflict-card"
      className={`sw-card sw-hotkey-card ${hasConflicts ? 'has-conflict' : ''}`}
      aria-label="快捷键冲突监测与透传说明"
    >
      <div className="sw-hotkey-head">
        <div className="sw-hotkey-title-group">
          <div className="sw-device-name">
            <Keyboard size={16} color={hasConflicts ? '#fbbf24' : '#38bdf8'} />
            <span>快捷键冲突监测与透传说明</span>
            {report ? (
              hasConflicts ? (
                <span className="sw-badge warn">
                  <span className="sw-dot warn" />
                  发现 {report.conflictCount} 项冲突
                </span>
              ) : (
                <span className="sw-badge online">
                  <span className="sw-dot ok" />
                  全部正常 · {report.totalCount} 项无冲突
                </span>
              )
            ) : (
              <span className="sw-badge">
                <span className="sw-dot off" />
                {checking ? '检测中...' : '等待检测'}
              </span>
            )}
          </div>
          <div className="sw-hotkey-sub">
            实时检测本机第三方软件（微信 / QQ / 截图 / 显卡驱动等）是否全局占用了 SilkWarp 查看器热键，冲突项自动置顶并给出替代方案。
          </div>
        </div>

        <div className="sw-hotkey-controls">
          {report && (
            <span className="sw-hotkey-time sw-mono" title="最近一次冲突检测时间">
              最近检测 {formatCheckedAt(report.checkedAt)}
            </span>
          )}
          <button
            type="button"
            className="sw-btn-ghost sw-hotkey-recheck-btn"
            disabled={checking}
            onClick={onRecheck}
          >
            <RefreshCw size={13} className={checking ? 'sw-spin' : ''} />
            {checking ? '检测中...' : '重新检测冲突'}
          </button>
        </div>
      </div>

      {error && <div className="sw-inline-note err">快捷键冲突检测失败：{error}</div>}

      <div className="sw-hotkey-highlights">
        <div className="sw-hotkey-highlight">
          <div className="sw-hotkey-highlight-title">
            <ShieldCheck size={14} color="#10b981" />
            <span>
              裸 <kbd className="sw-kbd">F5–F9</kbd> 默认透传远端
            </span>
          </div>
          <p className="sw-hotkey-highlight-desc">
            不再拦截裸功能键，远端浏览器刷新、IDE 单步调试与游戏热键全部原样直达，避免误触切屏或静音。
          </p>
        </div>

        <div className="sw-hotkey-highlight">
          <div className="sw-hotkey-highlight-title">
            <Monitor size={14} color="#38bdf8" />
            <span>
              <kbd className="sw-kbd">Ctrl+Alt+R</kbd> 远程切换分辨率
            </span>
          </div>
          <p className="sw-hotkey-highlight-desc">
            支持原屏 / 匹配本机 / 2K / 1080P / 900P / 720P 动态切换（会话临时模式，断开或切屏自动恢复远端原屏）。
          </p>
        </div>

        <div className="sw-hotkey-highlight">
          <div className="sw-hotkey-highlight-title">
            <Maximize2 size={14} color="#fbbf24" />
            <span>
              <kbd className="sw-kbd">Ctrl+Alt+P</kbd> 一键全键透传模式
            </span>
          </div>
          <p className="sw-hotkey-highlight-desc">
            开启后除退出键外所有组合键全部透传给远端应用，顶部悬浮工具条同步琥珀高亮「透传中」，再次按下立即退出。
          </p>
        </div>
      </div>

      <div className="sw-hotkey-table-wrap">
        <table className="sw-hotkey-table">
          <thead>
            <tr>
              <th style={{ width: 176 }}>组合键</th>
              <th style={{ width: 220 }}>功能</th>
              <th style={{ width: 132 }}>当前状态</th>
              <th>建议处理方式</th>
            </tr>
          </thead>
          <tbody>
            {sortedItems.length > 0 ? (
              sortedItems.map((item) => (
                <tr key={item.id} className={item.conflicted ? 'is-conflicted' : undefined}>
                  <td>
                    <kbd className={`sw-kbd sw-hotkey-kbd ${item.conflicted ? 'warn' : ''}`}>
                      {item.combo}
                    </kbd>
                  </td>
                  <td>
                    <div className="sw-hotkey-action-cell">
                      <span className="sw-hotkey-action">{item.action}</span>
                      <span className="sw-hotkey-cat">
                        {CATEGORY_LABELS[item.category] ?? item.category}
                      </span>
                    </div>
                  </td>
                  <td>
                    {item.conflicted ? (
                      <span className="sw-badge warn">
                        <span className="sw-dot warn" />
                        已被本机占用
                      </span>
                    ) : (
                      <span className="sw-badge online">
                        <span className="sw-dot ok" />
                        正常
                      </span>
                    )}
                  </td>
                  <td>
                    {item.conflicted ? (
                      <span className="sw-hotkey-suggestion warn">
                        {item.suggestion || '已被本机其他软件全局占用，建议改用顶部悬浮工具条操作'}
                      </span>
                    ) : (
                      <span className="sw-hotkey-suggestion">可用 · 远控窗口聚焦时直接生效</span>
                    )}
                  </td>
                </tr>
              ))
            ) : (
              <tr>
                <td colSpan={4} className="sw-hotkey-empty">
                  {checking ? '正在检测本机热键冲突，请稍候...' : '暂无快捷键检测数据，请点击右上角「重新检测冲突」。'}
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>

      <div className="sw-hotkey-footnote">
        {isDesktopTauri
          ? '检测机制：通过 Win32 全局热键瞬时探测并立即释放（零残留），已自动排除 Ctrl+Alt+Del / Win+L / F12 系统保留键。'
          : '当前处于 Web 预览模式（展示全部 20 项默认无冲突列表）；Windows 桌面客户端将实时调用本机 Win32 全局热键零残留探测。'}
      </div>
    </section>
  );
};
