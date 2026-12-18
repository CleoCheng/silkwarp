import React, { Fragment, useCallback, useEffect, useRef, useState } from 'react';
import {
  AlertCircle,
  AlertTriangle,
  ArrowRight,
  Ban,
  CheckCircle2,
  Crosshair,
  EyeOff,
  Keyboard,
  Maximize2,
  Monitor,
  Pencil,
  RefreshCw,
  RotateCcw,
  ShieldCheck,
  X,
} from 'lucide-react';
import {
  CODE_TO_CANONICAL_KEY,
  getDefaultHotkeyCombo,
  HotkeyCategory,
  HotkeyConflictReport,
} from '../lib/bridge';

const CATEGORY_LABELS: Record<HotkeyCategory, string> = {
  view: '视图',
  display: '显示',
  quality: '画质',
  audio: '音频',
  remote: '远端',
  session: '会话',
};

const PURE_MODIFIER_CODES = new Set([
  'ControlLeft',
  'ControlRight',
  'AltLeft',
  'AltRight',
  'ShiftLeft',
  'ShiftRight',
]);

const META_KEY_CODES = new Set(['MetaLeft', 'MetaRight', 'OSLeft', 'OSRight']);

function formatCheckedAt(ts: number): string {
  if (!Number.isFinite(ts) || ts <= 0) return '--:--:--';
  const d = new Date(ts);
  if (Number.isNaN(d.getTime())) return '--:--:--';
  const hh = String(d.getHours()).padStart(2, '0');
  const mm = String(d.getMinutes()).padStart(2, '0');
  const ss = String(d.getSeconds()).padStart(2, '0');
  return `${hh}:${mm}:${ss}`;
}

function formatHeldModifiers(ev: KeyboardEvent, isKeyUp: boolean): string {
  const mods: string[] = [];
  const ctrl = isKeyUp
    ? ev.ctrlKey
    : ev.ctrlKey || ev.code === 'ControlLeft' || ev.code === 'ControlRight';
  const alt = isKeyUp
    ? ev.altKey
    : ev.altKey || ev.code === 'AltLeft' || ev.code === 'AltRight';
  const shift = isKeyUp
    ? ev.shiftKey
    : ev.shiftKey || ev.code === 'ShiftLeft' || ev.code === 'ShiftRight';
  if (ctrl) mods.push('Ctrl');
  if (alt) mods.push('Alt');
  if (shift) mods.push('Shift');
  return mods.length > 0 ? `${mods.join('+')}+...` : '';
}

function mapCodeToCanonicalKey(code: string): { key?: string; error?: string } {
  if (code === 'F12') {
    return { error: 'F12 为 Windows 系统调试保留键，不支持绑定' };
  }
  const letterMatch = /^Key([A-Z])$/.exec(code);
  if (letterMatch) {
    return { key: letterMatch[1] };
  }
  const digitMatch = /^Digit([0-9])$/.exec(code);
  if (digitMatch) {
    return { key: digitMatch[1] };
  }
  const fnMatch = /^F([1-9]|1[01])$/.exec(code);
  if (fnMatch) {
    return { key: `F${fnMatch[1]}` };
  }
  const mapped = CODE_TO_CANONICAL_KEY[code];
  if (mapped) {
    return { key: mapped };
  }
  return {
    error: '不支持录制该按键，请使用主键盘字母/数字、F1–F11 或方向/编辑键',
  };
}

function formatErrorMessage(err: unknown): string {
  if (typeof err === 'string') return err;
  if (err instanceof Error) return err.message;
  if (
    err &&
    typeof err === 'object' &&
    'message' in err &&
    typeof (err as { message: unknown }).message === 'string'
  ) {
    return (err as { message: string }).message;
  }
  return String(err);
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
  const conflictedItems = report.items.filter(
    (item) => item.conflicted && !item.disabled && item.combo.length > 0
  );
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
            可前往设置页直接修改冲突快捷键或禁用透传，或在远控会话中使用顶部悬浮工具条。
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
  mutatingId: string | null;
  error: string;
  isDesktopTauri: boolean;
  onRecheck: () => void;
  onSaveOverride: (id: string, combo: string) => Promise<void>;
  onResetOverrides: (id?: string) => Promise<void>;
}

export const HotkeyConflictPanel: React.FC<HotkeyConflictPanelProps> = ({
  report,
  checking,
  mutatingId,
  error,
  isDesktopTauri,
  onRecheck,
  onSaveOverride,
  onResetOverrides,
}) => {
  const [recordingId, setRecordingId] = useState<string | null>(null);
  const [recordPreview, setRecordPreview] = useState('');
  const [recordError, setRecordError] = useState('');
  const [actionError, setActionError] = useState('');
  const [actionNotice, setActionNotice] = useState('');
  const [mutatingOp, setMutatingOp] = useState<'save' | 'disable' | 'reset' | null>(null);

  const mutatingIdRef = useRef<string | null>(mutatingId);
  mutatingIdRef.current = mutatingId;

  const onSaveOverrideRef = useRef(onSaveOverride);
  onSaveOverrideRef.current = onSaveOverride;

  const reportRef = useRef<HotkeyConflictReport | null>(report);
  reportRef.current = report;

  const recordAttemptSeqRef = useRef(0);
  const savingRecordingRef = useRef(false);
  const noticeTimerRef = useRef<number | null>(null);

  const showActionNotice = useCallback((text: string) => {
    if (noticeTimerRef.current !== null) {
      window.clearTimeout(noticeTimerRef.current);
      noticeTimerRef.current = null;
    }
    setActionNotice(text);
    noticeTimerRef.current = window.setTimeout(() => {
      noticeTimerRef.current = null;
      setActionNotice('');
    }, 5500);
  }, []);

  const clearActionNotice = useCallback(() => {
    if (noticeTimerRef.current !== null) {
      window.clearTimeout(noticeTimerRef.current);
      noticeTimerRef.current = null;
    }
    setActionNotice('');
  }, []);

  useEffect(() => {
    return () => {
      if (noticeTimerRef.current !== null) {
        window.clearTimeout(noticeTimerRef.current);
      }
    };
  }, []);

  const cancelRecording = useCallback(() => {
    recordAttemptSeqRef.current += 1;
    savingRecordingRef.current = false;
    setRecordingId(null);
    setRecordPreview('');
    setRecordError('');
    setMutatingOp(null);
  }, []);

  const startRecording = useCallback(
    (id: string) => {
      recordAttemptSeqRef.current += 1;
      savingRecordingRef.current = false;
      setActionError('');
      clearActionNotice();
      setRecordPreview('');
      setRecordError('');
      setRecordingId(id);
      if (document.activeElement instanceof HTMLElement) {
        document.activeElement.blur();
      }
    },
    [clearActionNotice]
  );

  useEffect(() => {
    if (!recordingId) return;

    const handleKeyDown = (ev: KeyboardEvent) => {
      if (mutatingIdRef.current !== null || savingRecordingRef.current) {
        ev.preventDefault();
        ev.stopPropagation();
        return;
      }
      if (ev.repeat) {
        ev.preventDefault();
        ev.stopPropagation();
        return;
      }
      if (ev.code === 'Escape' || ev.key === 'Escape') {
        ev.preventDefault();
        ev.stopPropagation();
        cancelRecording();
        return;
      }

      ev.preventDefault();
      ev.stopPropagation();

      if (META_KEY_CODES.has(ev.code) || ev.metaKey) {
        setRecordPreview('');
        setRecordError('不支持使用 Win / Meta 系统键作为远控快捷键');
        return;
      }

      if (PURE_MODIFIER_CODES.has(ev.code)) {
        setRecordPreview(formatHeldModifiers(ev, false));
        setRecordError('');
        return;
      }

      if (!ev.ctrlKey && !ev.altKey) {
        setRecordPreview('');
        setRecordError('快捷键必须包含 Ctrl 或 Alt 修饰键，禁止裸单键或仅 Shift 组合（按 Esc 取消）');
        return;
      }

      const mapped = mapCodeToCanonicalKey(ev.code);
      if (mapped.error || !mapped.key) {
        setRecordPreview('');
        setRecordError(
          mapped.error || '不支持录制该按键，请使用主键盘字母/数字、F1–F11 或方向/编辑键'
        );
        return;
      }

      const key = mapped.key;
      if (ev.ctrlKey && ev.altKey && !ev.shiftKey && key === 'Delete') {
        setRecordPreview('');
        setRecordError('Ctrl+Alt+Delete 为 Windows 系统安全保留键，不支持绑定');
        return;
      }
      if (!ev.ctrlKey && ev.altKey && key === 'Tab') {
        setRecordPreview('');
        setRecordError('Alt+Tab 为系统窗口切换保留键，不支持绑定');
        return;
      }
      if (!ev.ctrlKey && ev.altKey && !ev.shiftKey && key === 'F4') {
        setRecordPreview('');
        setRecordError('Alt+F4 为系统关闭窗口保留键，不支持绑定');
        return;
      }

      const parts: string[] = [];
      if (ev.ctrlKey) parts.push('Ctrl');
      if (ev.altKey) parts.push('Alt');
      if (ev.shiftKey) parts.push('Shift');
      parts.push(key);
      const combo = parts.join('+');

      const attemptSeq = ++recordAttemptSeqRef.current;
      const targetId = recordingId;
      savingRecordingRef.current = true;
      setRecordPreview(combo);
      setRecordError('');
      setActionError('');
      setMutatingOp('save');

      onSaveOverrideRef
        .current(targetId, combo)
        .then(() => {
          if (recordAttemptSeqRef.current !== attemptSeq) return;
          const actionLabel = reportRef.current?.items.find((item) => item.id === targetId)?.action;
          setRecordingId(null);
          setRecordPreview('');
          setRecordError('');
          showActionNotice(
            actionLabel
              ? `已将「${actionLabel}」快捷键更新为 ${combo}；修改后已打开的远控会话将在 1.5 秒内自动热生效，无需重连。`
              : `已保存快捷键 ${combo}；修改后已打开的远控会话将在 1.5 秒内自动热生效，无需重连。`
          );
        })
        .catch((err) => {
          if (recordAttemptSeqRef.current !== attemptSeq) return;
          setRecordPreview('');
          setRecordError(formatErrorMessage(err));
        })
        .finally(() => {
          if (recordAttemptSeqRef.current === attemptSeq) {
            savingRecordingRef.current = false;
            setMutatingOp(null);
          }
        });
    };

    const handleKeyUp = (ev: KeyboardEvent) => {
      ev.preventDefault();
      ev.stopPropagation();
      if (mutatingIdRef.current !== null || savingRecordingRef.current) return;
      if (PURE_MODIFIER_CODES.has(ev.code)) {
        setRecordPreview(formatHeldModifiers(ev, true));
      }
    };

    const handleBlur = () => {
      if (mutatingIdRef.current === null && !savingRecordingRef.current) {
        setRecordPreview('');
      }
    };

    window.addEventListener('keydown', handleKeyDown, true);
    window.addEventListener('keyup', handleKeyUp, true);
    window.addEventListener('blur', handleBlur);
    return () => {
      window.removeEventListener('keydown', handleKeyDown, true);
      window.removeEventListener('keyup', handleKeyUp, true);
      window.removeEventListener('blur', handleBlur);
    };
  }, [recordingId, cancelRecording, showActionNotice]);

  const handleDisable = async (id: string) => {
    cancelRecording();
    setActionError('');
    clearActionNotice();
    setMutatingOp('disable');
    const actionLabel = report?.items.find((item) => item.id === id)?.action;
    try {
      await onSaveOverride(id, '');
      showActionNotice(
        actionLabel
          ? `已禁用「${actionLabel}」本地热键并透传远端；修改后已打开的远控会话将在 1.5 秒内自动热生效，无需重连。`
          : '已禁用该本地热键并透传远端；修改后已打开的远控会话将在 1.5 秒内自动热生效，无需重连。'
      );
    } catch (err) {
      setActionError(formatErrorMessage(err));
    } finally {
      setMutatingOp(null);
    }
  };

  const handleResetOne = async (id: string) => {
    cancelRecording();
    setActionError('');
    clearActionNotice();
    setMutatingOp('reset');
    const actionLabel = report?.items.find((item) => item.id === id)?.action;
    try {
      await onResetOverrides(id);
      showActionNotice(
        actionLabel
          ? `已恢复「${actionLabel}」为默认快捷键；修改后已打开的远控会话将在 1.5 秒内自动热生效，无需重连。`
          : '已恢复默认快捷键；修改后已打开的远控会话将在 1.5 秒内自动热生效，无需重连。'
      );
    } catch (err) {
      setActionError(formatErrorMessage(err));
    } finally {
      setMutatingOp(null);
    }
  };

  const handleResetAll = async () => {
    cancelRecording();
    setActionError('');
    clearActionNotice();
    setMutatingOp('reset');
    try {
      await onResetOverrides();
      const totalCount = report?.totalCount ?? 21;
      showActionNotice(
        `已恢复全部 ${totalCount} 项默认快捷键；修改后已打开的远控会话将在 1.5 秒内自动热生效，无需重连。`
      );
    } catch (err) {
      setActionError(formatErrorMessage(err));
    } finally {
      setMutatingOp(null);
    }
  };

  const handleRecheck = () => {
    cancelRecording();
    setActionError('');
    clearActionNotice();
    onRecheck();
  };

  const hasConflicts = Boolean(report && report.conflictCount > 0);
  const isGlobalBusy = checking || mutatingId !== null;

  // 三层稳定排序：冲突项置顶 -> 正常启用项居中 -> 已禁用项置底（组内保持 21 项注册表原序）
  const sortedItems = report
    ? [
        ...report.items.filter((item) => item.conflicted),
        ...report.items.filter((item) => !item.conflicted && !item.disabled),
        ...report.items.filter((item) => !item.conflicted && item.disabled),
      ]
    : [];

  const cycleResItem = report?.items.find((item) => item.id === 'cycle_resolution') ?? null;
  const cycleResCombo = cycleResItem
    ? cycleResItem.disabled || !cycleResItem.combo
      ? null
      : cycleResItem.combo
    : getDefaultHotkeyCombo('cycle_resolution');

  const passthroughItem = report?.items.find((item) => item.id === 'toggle_passthrough') ?? null;
  const passthroughCombo = passthroughItem
    ? passthroughItem.disabled || !passthroughItem.combo
      ? null
      : passthroughItem.combo
    : getDefaultHotkeyCombo('toggle_passthrough');

  const relativeMouseItem =
    report?.items.find((item) => item.id === 'toggle_relative_mouse') ?? null;
  const relativeMouseCombo = relativeMouseItem
    ? relativeMouseItem.disabled || !relativeMouseItem.combo
      ? null
      : relativeMouseItem.combo
    : getDefaultHotkeyCombo('toggle_relative_mouse');

  const privacyCurtainItem =
    report?.items.find((item) => item.id === 'toggle_privacy_curtain') ?? null;
  const privacyCurtainCombo = privacyCurtainItem
    ? privacyCurtainItem.disabled || !privacyCurtainItem.combo
      ? null
      : privacyCurtainItem.combo
    : getDefaultHotkeyCombo('toggle_privacy_curtain');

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
            <span>快捷键冲突监测与自定义</span>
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
            {report && report.customizedCount > 0 && (
              <span className="sw-badge proto">已自定义 {report.customizedCount} 项</span>
            )}
          </div>
          <div className="sw-hotkey-sub">
            实时检测本机第三方软件（微信 / QQ / 截图 / 显卡驱动等）是否全局占用了 SilkWarp 查看器热键；支持可视化录制修改组合键、一键禁用透传远端或恢复默认，修改后已打开的远控会话将在 1.5 秒内自动热生效，无需重连。
          </div>
        </div>

        <div className="sw-hotkey-controls">
          {report && (
            <span className="sw-hotkey-time sw-mono" title="最近一次冲突检测时间">
              最近检测 {formatCheckedAt(report.checkedAt)}
            </span>
          )}
          {report && report.customizedCount > 0 && (
            <button
              type="button"
              className="sw-btn-ghost sw-hotkey-reset-all-btn"
              disabled={isGlobalBusy}
              onClick={handleResetAll}
            >
              <RotateCcw size={13} className={mutatingId === '__all__' ? 'sw-spin' : ''} />
              {mutatingId === '__all__' ? '恢复中...' : '恢复全部默认'}
            </button>
          )}
          <button
            type="button"
            className="sw-btn-ghost sw-hotkey-recheck-btn"
            disabled={isGlobalBusy}
            onClick={handleRecheck}
          >
            <RefreshCw size={13} className={checking ? 'sw-spin' : ''} />
            {checking ? '检测中...' : '重新检测冲突'}
          </button>
        </div>
      </div>

      {error && <div className="sw-inline-note err">快捷键冲突检测失败：{error}</div>}
      {actionNotice && (
        <div className="sw-inline-note ok sw-hotkey-action-ok" role="status" aria-live="polite">
          <span className="sw-hotkey-action-ok-text">
            <CheckCircle2 size={14} />
            <span>{actionNotice}</span>
          </span>
          <button
            type="button"
            className="sw-icon-btn sw-icon-btn-sm sw-hotkey-ok-dismiss"
            aria-label="关闭成功提示"
            onClick={clearActionNotice}
          >
            <X size={13} />
          </button>
        </div>
      )}
      {actionError && (
        <div className="sw-inline-note err sw-hotkey-action-err" role="alert">
          <span className="sw-hotkey-action-err-text">
            <AlertCircle size={14} />
            <span>{actionError}</span>
          </span>
          <button
            type="button"
            className="sw-icon-btn sw-icon-btn-sm sw-hotkey-err-dismiss"
            aria-label="关闭提示"
            onClick={() => setActionError('')}
          >
            <X size={13} />
          </button>
        </div>
      )}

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
              {cycleResCombo ? (
                <kbd className={`sw-kbd ${cycleResItem?.conflicted ? 'warn' : ''}`}>
                  {cycleResCombo}
                </kbd>
              ) : (
                <span className="sw-hotkey-disabled-pill sm">悬浮工具条</span>
              )}{' '}
              远程切换分辨率
            </span>
          </div>
          <p className="sw-hotkey-highlight-desc">
            {cycleResCombo
              ? '支持原屏 / 匹配本机 / 2K / 1080P / 900P / 720P 动态切换（会话临时模式，断开或切屏自动恢复远端原屏）。'
              : '快捷键已禁用并透传远端，可在远控会话顶部悬浮工具条抽屉内随时切换分辨率（断开或切屏自动恢复原屏）。'}
          </p>
        </div>

        <div className="sw-hotkey-highlight">
          <div className="sw-hotkey-highlight-title">
            <Maximize2 size={14} color="#fbbf24" />
            <span>
              {passthroughCombo ? (
                <kbd className={`sw-kbd ${passthroughItem?.conflicted ? 'warn' : ''}`}>
                  {passthroughCombo}
                </kbd>
              ) : (
                <span className="sw-hotkey-disabled-pill sm">悬浮工具条</span>
              )}{' '}
              一键全键透传模式
            </span>
          </div>
          <p className="sw-hotkey-highlight-desc">
            {passthroughCombo
              ? `开启后除退出键（${passthroughCombo}）外所有组合键全部透传给远端应用，顶部悬浮工具条同步琥珀高亮「透传中」，再次按下立即退出。`
              : '透传快捷键已禁用并交还远端，仍可在顶部悬浮工具条中一键开启或退出全键透传模式，绝不锁死。'}
          </p>
        </div>

        <div className="sw-hotkey-highlight">
          <div className="sw-hotkey-highlight-title">
            <EyeOff size={14} color="#a78bfa" />
            <span>
              {privacyCurtainCombo ? (
                <kbd className={`sw-kbd ${privacyCurtainItem?.conflicted ? 'warn' : ''}`}>
                  {privacyCurtainCombo}
                </kbd>
              ) : (
                <span className="sw-hotkey-disabled-pill sm">悬浮工具条</span>
              )}{' '}
              远端防窥黑屏保护
            </span>
          </div>
          <p className="sw-hotkey-highlight-desc">
            {privacyCurtainCombo
              ? '一键遮蔽被控物理显示器防旁观（WDA 排除采集，主控画面正常显示）；断开连接、锁屏或切入安全桌面时 100% 自动恢复显示。'
              : '防窥黑屏快捷键已禁用并交还远端，仍可在顶部悬浮工具条中随时开关；断开或切入安全桌面时自动恢复显示。'}
          </p>
        </div>

        <div className="sw-hotkey-highlight sw-hotkey-highlight-wide">
          <div className="sw-hotkey-highlight-title">
            <Crosshair size={14} color="#38bdf8" />
            <span>
              {relativeMouseCombo ? (
                <kbd className={`sw-kbd ${relativeMouseItem?.conflicted ? 'warn' : ''}`}>
                  {relativeMouseCombo}
                </kbd>
              ) : (
                <span className="sw-hotkey-disabled-pill sm">悬浮工具条</span>
              )}{' '}
              3D / 游戏相对鼠标模式（全路径防锁死）
            </span>
          </div>
          <p className="sw-hotkey-highlight-desc">
            {relativeMouseCombo
              ? `基于 Win32 Raw Input 捕获原生相对位移，3D 视角与游戏操控零边缘阻挡；即使开启全键透传仍强制拦截 ${relativeMouseCombo} 一键逃生，切窗失焦 / Alt+Tab / 最小化 100% 自动释放鼠标锁定。`
              : '相对鼠标快捷键已禁用并交还远端，仍可在顶部悬浮工具条中一键开关；切窗失焦 / Alt+Tab / 最小化时 100% 自动释放鼠标锁定，绝不锁死。'}
          </p>
        </div>
      </div>

      <div className="sw-hotkey-table-wrap">
        <table className="sw-hotkey-table">
          <thead>
            <tr>
              <th style={{ width: 214 }}>组合键</th>
              <th style={{ width: 226 }}>功能</th>
              <th style={{ width: 146 }}>当前状态</th>
              <th style={{ minWidth: 196 }}>建议处理方式</th>
              <th style={{ width: 234 }}>操作</th>
            </tr>
          </thead>
          <tbody>
            {sortedItems.length > 0 ? (
              sortedItems.map((item) => {
                const isRecording = recordingId === item.id;
                const isRowMutating = mutatingId === item.id;
                const rowClass = [
                  item.conflicted ? 'is-conflicted' : '',
                  item.disabled ? 'is-disabled' : '',
                  isRecording ? 'is-recording' : '',
                ]
                  .filter(Boolean)
                  .join(' ');

                return (
                  <Fragment key={item.id}>
                    <tr className={rowClass || undefined}>
                      <td>
                        {isRecording ? (
                          <div
                            className={`sw-hotkey-recorder ${recordError ? 'has-error' : ''}`}
                            role="status"
                            aria-live="polite"
                          >
                            {isRowMutating ? (
                              <span className="sw-hotkey-recorder-saving">正在保存并重检...</span>
                            ) : recordPreview ? (
                              <kbd className="sw-kbd sw-hotkey-kbd recording">{recordPreview}</kbd>
                            ) : (
                              <span className="sw-hotkey-recorder-placeholder">
                                按下新组合键（含 Ctrl/Alt）
                              </span>
                            )}
                          </div>
                        ) : (
                          <div className="sw-hotkey-combo-cell">
                            <div className="sw-hotkey-combo-main">
                              {item.disabled ? (
                                <span className="sw-hotkey-disabled-pill">已禁用</span>
                              ) : (
                                <kbd
                                  className={`sw-kbd sw-hotkey-kbd ${
                                    item.conflicted
                                      ? 'warn'
                                      : item.customized
                                        ? 'custom'
                                        : ''
                                  }`}
                                >
                                  {item.combo}
                                </kbd>
                              )}
                              {item.customized && (
                                <span className="sw-hotkey-modified-tag">已修改</span>
                              )}
                            </div>
                            {item.customized && (
                              <div className="sw-hotkey-default-hint">
                                默认 <span className="sw-mono">{item.defaultCombo}</span>
                              </div>
                            )}
                          </div>
                        )}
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
                        ) : item.disabled ? (
                          <span className="sw-badge disabled">
                            <span className="sw-dot off" />
                            已禁用 · 透传远端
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
                            {item.suggestion ||
                              '已被本机其他软件全局占用，可点击右侧「修改」换键或「禁用」透传'}
                          </span>
                        ) : item.disabled ? (
                          <span className="sw-hotkey-suggestion disabled">
                            已交还远端应用 · 本地不拦截该快捷键，仍可通过悬浮工具条操作
                          </span>
                        ) : item.customized ? (
                          <span className="sw-hotkey-suggestion">
                            已自定义生效 · 远控窗口聚焦时按{' '}
                            <span className="sw-mono">{item.combo}</span> 触发
                          </span>
                        ) : (
                          <span className="sw-hotkey-suggestion">可用 · 远控窗口聚焦时直接生效</span>
                        )}
                      </td>
                      <td>
                        <div className="sw-hotkey-op-group">
                          {isRecording ? (
                            <button
                              type="button"
                              className="sw-btn-ghost sw-hotkey-op-btn cancel"
                              disabled={isRowMutating}
                              onClick={cancelRecording}
                            >
                              <X size={12} />
                              取消
                            </button>
                          ) : (
                            <>
                              <button
                                type="button"
                                className="sw-btn-ghost sw-hotkey-op-btn edit"
                                disabled={isGlobalBusy}
                                title="录制新的快捷键组合"
                                onClick={() => startRecording(item.id)}
                              >
                                <Pencil size={12} />
                                修改
                              </button>
                              {!item.disabled && (
                                <button
                                  type="button"
                                  className="sw-btn-ghost sw-hotkey-op-btn disable"
                                  disabled={isGlobalBusy}
                                  title="禁用该本地热键并透传给远端应用"
                                  onClick={() => handleDisable(item.id)}
                                >
                                  <Ban size={12} />
                                  {isRowMutating && mutatingOp === 'disable' ? '禁用中' : '禁用'}
                                </button>
                              )}
                              {item.customized && (
                                <button
                                  type="button"
                                  className="sw-btn-ghost sw-hotkey-op-btn reset"
                                  disabled={isGlobalBusy}
                                  title={`恢复默认快捷键 ${item.defaultCombo}`}
                                  onClick={() => handleResetOne(item.id)}
                                >
                                  <RotateCcw size={12} />
                                  {isRowMutating && mutatingOp === 'reset' ? '恢复中' : '恢复默认'}
                                </button>
                              )}
                            </>
                          )}
                        </div>
                      </td>
                    </tr>
                    {isRecording && (
                      <tr className="sw-hotkey-record-subrow">
                        <td colSpan={5}>
                          {recordError ? (
                            <div className="sw-hotkey-record-feedback err" role="alert">
                              <AlertCircle size={14} />
                              <span>{recordError}</span>
                            </div>
                          ) : (
                            <div className="sw-hotkey-record-feedback hint">
                              <Keyboard size={14} />
                              <span>
                                请按下新组合键（需含 Ctrl 或 Alt，支持主键盘字母/数字、F1–F11、方向与编辑键或常用符号），按{' '}
                                <kbd className="sw-kbd">Esc</kbd> 取消
                              </span>
                            </div>
                          )}
                        </td>
                      </tr>
                    )}
                  </Fragment>
                );
              })
            ) : (
              <tr>
                <td colSpan={5} className="sw-hotkey-empty">
                  {checking
                    ? '正在检测本机热键冲突，请稍候...'
                    : '暂无快捷键检测数据，请点击右上角「重新检测冲突」。'}
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>

      <div className="sw-hotkey-footnote">
        {isDesktopTauri
          ? '检测与生效机制：通过 Win32 全局热键瞬时探测并立即释放（零残留），已自动排除 Ctrl+Alt+Del / Alt+Tab / Alt+F4 / Win / F12 系统保留键；自定义快捷键自动持久化，修改后已打开的远控会话将在 1.5 秒内自动热生效，无需重连。'
          : `当前处于 Web 预览模式（展示全部 ${report?.totalCount ?? 21} 项去重快捷键并支持本地模拟录制、校验、禁用与恢复默认）；Windows 桌面客户端将实时调用本机 Win32 全局热键零残留探测并持久化配置，修改后已打开的远控会话将在 1.5 秒内自动热生效，无需重连。`}
      </div>
    </section>
  );
};
