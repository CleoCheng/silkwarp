import { Dispatch, SetStateAction, useCallback, useEffect, useRef, useState } from 'react';
import { Check, Download, ExternalLink, FolderUp, Monitor, RefreshCw, ShieldCheck } from 'lucide-react';
import {
  autoDeployVirtualDisplayDriver,
  checkVirtualDisplayDriver,
  importVirtualDisplayDriverPackage,
  isTauriRuntime,
  NativeRuntimeInfo,
  onVirtualDisplayDeployProgress,
  openVirtualDisplayGuide,
  pickVirtualDisplayDriverPackage,
  VirtualDisplayActionResult,
  VirtualDisplayDeployProgress,
  VirtualDisplayDeployStage,
  VirtualDisplayDriverInfo,
} from '../lib/bridge';

const VDA_STAGE_LABELS: Record<VirtualDisplayDeployStage, string> = {
  probing: '探测环境',
  downloading: '下载中',
  verifying: '安全校验',
  installing: '驱动注册',
  rechecking: '复检状态',
  done: '已完成',
  fallback: '引导兜底',
};

const VDA_DEPLOY_STEPS: ReadonlyArray<{
  key: 'probing' | 'downloading' | 'verifying' | 'installing' | 'rechecking';
  label: string;
}> = [
  { key: 'probing', label: '探测' },
  { key: 'downloading', label: '下载' },
  { key: 'verifying', label: '安全校验' },
  { key: 'installing', label: '驱动注册' },
  { key: 'rechecking', label: '复检' },
];

function getVdaStageIndex(stage: VirtualDisplayDeployStage): number {
  switch (stage) {
    case 'probing':
      return 0;
    case 'downloading':
      return 1;
    case 'verifying':
      return 2;
    case 'installing':
      return 3;
    case 'rechecking':
      return 4;
    case 'done':
      return 5;
    case 'fallback':
      return -1;
  }
}

function formatVdaBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
  if (bytes < 1024) return `${Math.round(bytes)} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function formatVdaByteSummary(downloaded: number, total: number): string {
  if (total > 0) return `${formatVdaBytes(downloaded)} / ${formatVdaBytes(total)}`;
  if (downloaded > 0) return `已下载 ${formatVdaBytes(downloaded)}`;
  return '';
}

function normalizeVdaStage(raw: unknown): VirtualDisplayDeployStage {
  switch (raw) {
    case 'probing':
    case 'downloading':
    case 'verifying':
    case 'installing':
    case 'rechecking':
    case 'done':
    case 'fallback':
      return raw;
    default:
      return 'probing';
  }
}

export interface VdaFeedback {
  kind: 'info' | 'ok' | 'warn' | 'err';
  text: string;
}

export interface UseVirtualDisplayDeployResult {
  vdaInfo: VirtualDisplayDriverInfo | null;
  vdaBusy: boolean;
  vdaActionMode: 'auto' | 'import' | 'guide' | null;
  vdaRefreshing: boolean;
  vdaProgress: VirtualDisplayDeployProgress | null;
  vdaFeedback: VdaFeedback | null;
  vdaLastStageIdx: number;
  refreshVirtualDisplayStatus: (showFeedback?: boolean) => Promise<void>;
  handleAutoDeployVda: () => Promise<void>;
  handleImportVdaPackage: () => Promise<void>;
  handleOpenVdaGuide: () => Promise<void>;
}

/**
 * Root-mounted SudoVDA deploy hook.
 * Must be called unconditionally at App root so switching away from the Host tab
 * never unmounts the v5://vda-deploy-progress event listener or drops active progress.
 */
export function useVirtualDisplayDeploy(
  setRuntime: Dispatch<SetStateAction<NativeRuntimeInfo | null>>,
  setBannerMsg: Dispatch<SetStateAction<string>>
): UseVirtualDisplayDeployResult {
  const [vdaInfo, setVdaInfo] = useState<VirtualDisplayDriverInfo | null>(null);
  const [vdaBusy, setVdaBusy] = useState(false);
  const [vdaActionMode, setVdaActionMode] = useState<'auto' | 'import' | 'guide' | null>(null);
  const [vdaRefreshing, setVdaRefreshing] = useState(false);
  const [vdaProgress, setVdaProgress] = useState<VirtualDisplayDeployProgress | null>(null);
  const [vdaFeedback, setVdaFeedback] = useState<VdaFeedback | null>(null);
  const vdaMountedRef = useRef(true);
  const vdaUnlistenRef = useRef<(() => void) | null>(null);
  const vdaBusyRef = useRef(false);
  const vdaLastStageIdxRef = useRef(0);

  useEffect(() => {
    vdaMountedRef.current = true;
    return () => {
      vdaMountedRef.current = false;
      vdaUnlistenRef.current?.();
      vdaUnlistenRef.current = null;
    };
  }, []);

  const attachVdaProgressListener = useCallback(async () => {
    vdaUnlistenRef.current?.();
    vdaUnlistenRef.current = null;
    const unlisten = await onVirtualDisplayDeployProgress((progress) => {
      if (!vdaMountedRef.current) return;
      const stage = normalizeVdaStage(progress.stage);
      const stageIdx = getVdaStageIndex(stage);
      if (stageIdx >= 0 && stageIdx <= 4) {
        vdaLastStageIdxRef.current = stageIdx;
      }
      setVdaProgress({
        stage,
        percent: Math.max(0, Math.min(100, Math.round(Number(progress.percent) || 0))),
        bytesDownloaded: Math.max(0, Number(progress.bytesDownloaded) || 0),
        bytesTotal: Math.max(0, Number(progress.bytesTotal) || 0),
        message: typeof progress.message === 'string' ? progress.message : '',
      });
    });
    if (!vdaMountedRef.current) {
      unlisten();
      return () => {};
    }
    vdaUnlistenRef.current = unlisten;
    return () => {
      if (vdaUnlistenRef.current === unlisten) {
        vdaUnlistenRef.current = null;
      }
      unlisten();
    };
  }, []);

  const syncVdaActionResult = useCallback(
    async (res: VirtualDisplayActionResult) => {
      if (!vdaMountedRef.current) return;
      setRuntime((prev) =>
        prev
          ? {
              ...prev,
              virtualDisplayDriverInstalled: res.installed,
              virtualDisplayDriverVersion: res.version,
            }
          : prev
      );
      setVdaInfo((prev) => ({
        installed: res.installed,
        version: res.version,
        localPackageFound: prev?.localPackageFound ?? false,
        localPackagePath: prev?.localPackagePath ?? '',
        guideUrl: res.guideUrl || prev?.guideUrl || '',
      }));
      if (isTauriRuntime()) {
        try {
          const latest = await checkVirtualDisplayDriver();
          if (!vdaMountedRef.current) return;
          setVdaInfo(latest);
          setRuntime((prev) =>
            prev
              ? {
                  ...prev,
                  virtualDisplayDriverInstalled: latest.installed,
                  virtualDisplayDriverVersion: latest.version,
                }
              : prev
          );
        } catch {
          // keep action result snapshot already applied above
        }
      }
    },
    [setRuntime]
  );

  const finalizeVdaActionUi = useCallback(
    (res: VirtualDisplayActionResult) => {
      if (!vdaMountedRef.current) return;
      const succeeded =
        res.installed ||
        res.action === 'already_installed' ||
        res.action === 'installed_local' ||
        res.action === 'installed_online' ||
        res.action === 'installed_imported';
      const isRebootRequired = res.action === 'reboot_required';
      const isFallback = res.action === 'opened_guide';

      if (succeeded || isRebootRequired) {
        setVdaProgress((prev) => ({
          stage: 'done',
          percent: 100,
          bytesDownloaded: prev?.bytesDownloaded ?? 0,
          bytesTotal: prev?.bytesTotal ?? 0,
          message: '',
        }));
      } else if (isFallback) {
        setVdaProgress((prev) => ({
          stage: 'fallback',
          percent: 100,
          bytesDownloaded: prev?.bytesDownloaded ?? 0,
          bytesTotal: prev?.bytesTotal ?? 0,
          message: '',
        }));
      } else {
        setVdaProgress(null);
      }

      const kind: 'info' | 'ok' | 'warn' = succeeded
        ? 'ok'
        : isRebootRequired
          ? 'warn'
          : isFallback && isTauriRuntime()
            ? 'warn'
            : 'info';
      setVdaFeedback({
        kind,
        text: res.message,
      });
      setBannerMsg('');
    },
    [setBannerMsg]
  );

  const refreshVirtualDisplayStatus = useCallback(
    async (showFeedback = false) => {
      setVdaRefreshing(true);
      if (showFeedback && !vdaBusyRef.current) {
        setVdaProgress(null);
      }
      try {
        const info = await checkVirtualDisplayDriver();
        if (!vdaMountedRef.current) return;
        setVdaInfo(info);
        setRuntime((prev) =>
          prev
            ? {
                ...prev,
                virtualDisplayDriverInstalled: info.installed,
                virtualDisplayDriverVersion: info.version,
              }
            : prev
        );
        if (showFeedback) {
          setVdaFeedback({
            kind: info.installed ? 'ok' : 'info',
            text: info.installed
              ? `复检通过：SudoVDA IddCx 虚拟屏驱动已就绪${info.version ? `（协议 v${info.version}）` : ''}。`
              : info.localPackageFound
                ? '仍未检测到已启用的 SudoVDA 驱动，已发现本机预置驱动包，可点击「一键自动部署驱动」完成校验与注册。'
                : '未检测到 SudoVDA 虚拟屏驱动（无头/合盖主机建议点击「一键自动部署驱动」，或点击「导入本地包（.zip/.inf）」离线部署）。',
          });
        }
      } catch (err) {
        if (showFeedback && vdaMountedRef.current) {
          setVdaFeedback({
            kind: 'err',
            text: `检测虚拟屏驱动状态失败：${err instanceof Error ? err.message : String(err)}`,
          });
        }
      } finally {
        if (vdaMountedRef.current) {
          setVdaRefreshing(false);
        }
      }
    },
    [setRuntime]
  );

  const handleAutoDeployVda = useCallback(async () => {
    if (vdaBusyRef.current) return;
    vdaBusyRef.current = true;
    setVdaBusy(true);
    setVdaActionMode('auto');
    setVdaFeedback(null);
    vdaLastStageIdxRef.current = 0;
    setVdaProgress({
      stage: 'probing',
      percent: 5,
      bytesDownloaded: 0,
      bytesTotal: 0,
      message: '正在探测本机驱动环境与官方签名驱动包...',
    });

    let detach = () => {};
    try {
      detach = await attachVdaProgressListener();
      const res = await autoDeployVirtualDisplayDriver();
      await syncVdaActionResult(res);
      finalizeVdaActionUi(res);
    } catch (err) {
      if (vdaMountedRef.current) {
        const msg = err instanceof Error ? err.message : String(err);
        setVdaProgress(null);
        setVdaFeedback({ kind: 'err', text: msg });
        setBannerMsg('');
      }
    } finally {
      detach();
      if (vdaMountedRef.current) {
        setVdaBusy(false);
        setVdaActionMode(null);
      }
      vdaBusyRef.current = false;
    }
  }, [attachVdaProgressListener, finalizeVdaActionUi, setBannerMsg, syncVdaActionResult]);

  const handleImportVdaPackage = useCallback(async () => {
    if (vdaBusyRef.current) return;
    vdaBusyRef.current = true;
    setVdaBusy(true);
    setVdaActionMode('import');

    let detach = () => {};
    try {
      const pickedPath = await pickVirtualDisplayDriverPackage();
      if (!vdaMountedRef.current) return;
      if (!pickedPath) {
        setVdaProgress(null);
        setVdaFeedback({
          kind: 'info',
          text: isTauriRuntime()
            ? '已取消选择本地驱动包。如需离线安装，请再次点击并选择 SudoVDA .zip 压缩包或 SudoVDA.inf 文件。'
            : '预览模式：浏览器无法调用系统文件选择框。请在 Windows 桌面客户端中选择离线下载的 SudoVDA .zip 或 SudoVDA.inf 文件进行校验与安装。',
        });
        return;
      }

      setVdaFeedback(null);
      vdaLastStageIdxRef.current = 2;
      setVdaProgress({
        stage: 'verifying',
        percent: 15,
        bytesDownloaded: 0,
        bytesTotal: 0,
        message: '正在校验所选本地驱动包的完整性与数字签名...',
      });
      detach = await attachVdaProgressListener();
      const res = await importVirtualDisplayDriverPackage(pickedPath);
      await syncVdaActionResult(res);
      finalizeVdaActionUi(res);
    } catch (err) {
      if (vdaMountedRef.current) {
        const msg = err instanceof Error ? err.message : String(err);
        setVdaProgress(null);
        setVdaFeedback({ kind: 'err', text: msg });
        setBannerMsg('');
      }
    } finally {
      detach();
      if (vdaMountedRef.current) {
        setVdaBusy(false);
        setVdaActionMode(null);
      }
      vdaBusyRef.current = false;
    }
  }, [attachVdaProgressListener, finalizeVdaActionUi, setBannerMsg, syncVdaActionResult]);

  const handleOpenVdaGuide = useCallback(async () => {
    if (vdaBusyRef.current) return;
    vdaBusyRef.current = true;
    setVdaBusy(true);
    setVdaActionMode('guide');
    setVdaProgress(null);
    try {
      const res = await openVirtualDisplayGuide();
      if (!vdaMountedRef.current) return;
      setVdaFeedback({
        kind: 'info',
        text:
          res.message ||
          '已打开官方 SudoVDA（Apollo）发布页，下载官方驱动包后可使用「导入本地包（.zip/.inf）」完成安装。',
      });
      setBannerMsg('');
    } catch (err) {
      if (vdaMountedRef.current) {
        const msg = err instanceof Error ? err.message : String(err);
        setVdaFeedback({ kind: 'err', text: msg });
        setBannerMsg('');
      }
    } finally {
      if (vdaMountedRef.current) {
        setVdaBusy(false);
        setVdaActionMode(null);
      }
      vdaBusyRef.current = false;
    }
  }, [setBannerMsg]);

  return {
    vdaInfo,
    vdaBusy,
    vdaActionMode,
    vdaRefreshing,
    vdaProgress,
    vdaFeedback,
    vdaLastStageIdx: vdaLastStageIdxRef.current,
    refreshVirtualDisplayStatus,
    handleAutoDeployVda,
    handleImportVdaPackage,
    handleOpenVdaGuide,
  };
}

export interface VirtualDisplayCardProps {
  runtime: NativeRuntimeInfo | null;
  vda: UseVirtualDisplayDeployResult;
}

export function VirtualDisplayCard({ runtime, vda }: VirtualDisplayCardProps) {
  if (runtime?.os !== 'windows') return null;

  const {
    vdaInfo,
    vdaBusy,
    vdaActionMode,
    vdaRefreshing,
    vdaProgress,
    vdaFeedback,
    vdaLastStageIdx,
    refreshVirtualDisplayStatus,
    handleAutoDeployVda,
    handleImportVdaPackage,
    handleOpenVdaGuide,
  } = vda;

  const vdaReady = Boolean(vdaInfo?.installed ?? runtime.virtualDisplayDriverInstalled);
  const vdaVer = vdaInfo?.version || runtime.virtualDisplayDriverVersion || '';
  const vdaLocalReady = !vdaReady && Boolean(vdaInfo?.localPackageFound);
  const vdaStageIdx = vdaProgress ? getVdaStageIndex(vdaProgress.stage) : -1;
  const vdaByteSummary = vdaProgress
    ? formatVdaByteSummary(vdaProgress.bytesDownloaded, vdaProgress.bytesTotal)
    : '';

  return (
    <section
      className={`sw-vda-bar ${vdaReady ? 'ready' : vdaLocalReady ? 'local-ready' : ''} ${vdaBusy ? 'deploying' : ''}`}
      aria-label="无头虚拟屏驱动状态"
    >
      <div className="sw-service-row">
        <div className="sw-service-meta">
          <div className="sw-service-title" style={{ fontSize: 13 }}>
            <Monitor size={15} color={vdaReady ? '#10b981' : vdaLocalReady ? '#38bdf8' : '#f59e0b'} />
            <span>无头虚拟屏驱动（SudoVDA IddCx）</span>
            {vdaReady ? (
              <span className="sw-badge online">
                <span className="sw-dot ok" />
                {`已就绪${vdaVer ? ` v${vdaVer}` : ''}`}
              </span>
            ) : vdaLocalReady ? (
              <span className="sw-badge proto">
                <span className="sw-dot info" />
                本机包就绪
              </span>
            ) : (
              <span className="sw-badge warn">
                <span className="sw-dot warn" />
                未安装（建议部署）
              </span>
            )}
          </div>
          <div className="sw-service-desc">
            {vdaReady
              ? '无显示器、拔掉 HDMI 或合盖息屏时，远控会话将自动按需拉起硬件加速虚拟屏，断开即卸载不留幽灵屏。'
              : vdaLocalReady
                ? '已检测到本机预置 SudoVDA 驱动包 — 点击「一键自动部署驱动」完成完整性与签名校验后提权注册，或导入其他离线包。'
                : '无显示器或合盖主机建议部署签名版 SudoVDA 驱动 — 支持自动拉取官方签名包校验安装，无网/内网主机可直接导入本地 .zip / .inf 驱动包。'}
          </div>
        </div>

        <div className="sw-vda-actions">
          {!vdaReady && (
            <>
              <button type="button" className="sw-btn-primary sw-vda-action-btn" disabled={vdaBusy} onClick={handleAutoDeployVda}>
                {vdaActionMode === 'auto' ? <RefreshCw size={13} className="sw-spin" /> : <Download size={13} />}
                {vdaActionMode === 'auto' ? '自动部署中...' : '一键自动部署驱动'}
              </button>
              <button
                type="button"
                className="sw-btn-ghost sw-vda-action-btn"
                disabled={vdaBusy}
                title="适配无网或内网无头主机，支持导入官方 SudoVDA .zip 压缩包或 SudoVDA.inf 驱动文件"
                onClick={handleImportVdaPackage}
              >
                {vdaActionMode === 'import' ? <RefreshCw size={13} className="sw-spin" /> : <FolderUp size={13} />}
                {vdaActionMode === 'import' ? '正在导入...' : '导入本地包 (.zip/.inf)'}
              </button>
            </>
          )}
          <button type="button" className="sw-btn-ghost sw-vda-action-btn" disabled={vdaBusy} onClick={handleOpenVdaGuide}>
            <ExternalLink size={13} />
            {vdaActionMode === 'guide' ? '正在打开...' : '打开官方页'}
          </button>
          <button
            type="button"
            className="sw-btn-ghost sw-vda-action-btn"
            disabled={vdaBusy || vdaRefreshing}
            onClick={() => refreshVirtualDisplayStatus(true)}
          >
            <RefreshCw size={13} className={vdaRefreshing ? 'sw-spin' : ''} />
            {vdaRefreshing ? '复检中...' : '复检状态'}
          </button>
        </div>
      </div>

      {vdaProgress && (
        <div
          className={`sw-vda-progress ${vdaProgress.stage === 'done' ? 'is-done' : vdaProgress.stage === 'fallback' ? 'is-fallback' : ''}`}
          role="status"
          aria-live="polite"
        >
          <div className="sw-vda-progress-head">
            <span className="sw-vda-stage-pill">
              {vdaProgress.stage === 'done' ? (
                <Check size={12} />
              ) : vdaProgress.stage === 'verifying' ? (
                <ShieldCheck size={12} />
              ) : vdaProgress.stage === 'fallback' ? (
                <ExternalLink size={12} />
              ) : (
                <RefreshCw size={12} className={vdaBusy ? 'sw-spin' : ''} />
              )}
              <span>{VDA_STAGE_LABELS[vdaProgress.stage]}</span>
            </span>
            <div className="sw-vda-progress-metrics">
              {vdaByteSummary && <span className="sw-mono">{vdaByteSummary}</span>}
              <span className="sw-mono sw-vda-progress-pct">{vdaProgress.percent}%</span>
            </div>
          </div>
          <div
            className="sw-vda-progress-track"
            role="progressbar"
            aria-label="SudoVDA 驱动部署进度"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={vdaProgress.percent}
          >
            <div className="sw-vda-progress-fill" style={{ width: `${vdaProgress.percent}%` }} />
          </div>
          <div className="sw-vda-steps" aria-hidden="true">
            {VDA_DEPLOY_STEPS.map((step, idx) => {
              const stepState =
                vdaProgress.stage === 'done'
                  ? 'completed'
                  : vdaProgress.stage === 'fallback'
                    ? idx < vdaLastStageIdx
                      ? 'completed'
                      : idx === vdaLastStageIdx
                        ? 'fallback'
                        : ''
                    : idx < vdaStageIdx
                      ? 'completed'
                      : idx === vdaStageIdx
                        ? 'active'
                        : '';
              return (
                <span key={step.key} className={`sw-vda-step ${stepState}`}>
                  <span className="sw-vda-step-dot" />
                  <span>{step.label}</span>
                </span>
              );
            })}
          </div>
          {vdaProgress.message && <div className="sw-vda-progress-msg">{vdaProgress.message}</div>}
        </div>
      )}

      {vdaFeedback && <div className={`sw-inline-note ${vdaFeedback.kind}`}>{vdaFeedback.text}</div>}
    </section>
  );
}
