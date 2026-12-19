import { Dispatch, SetStateAction, useCallback, useEffect, useState } from 'react';
import {
  CheckSquare,
  ClipboardPaste,
  Copy,
  Download,
  Globe,
  Monitor,
  Pencil,
  Play,
  RefreshCw,
  Scissors,
  Server,
  Square,
  Trash2,
  Zap,
} from 'lucide-react';
import { ContextMenuItem } from './DesktopContextMenu';
import { TabKey } from './SidebarRail';
import { ControlPlaneDevice, NativeRuntimeInfo, UpdateCheckResult } from '../lib/bridge';

export interface ContextMenuState {
  x: number;
  y: number;
  header?: string;
  subHeader?: string;
  items: ContextMenuItem[];
}

export interface UseGlobalContextMenuParams {
  runtime: NativeRuntimeInfo | null;
  loggedIn: boolean;
  guestMode: boolean;
  tab: TabKey;
  setTab: Dispatch<SetStateAction<TabKey>>;
  updateInfo: UpdateCheckResult | null;
  updateBusy: boolean;
  connectDevice: (dev: ControlPlaneDevice, forceRelayOverride?: boolean) => void | Promise<void>;
  openEditDeviceModal: (dev: ControlPlaneDevice) => void;
  openDeleteDeviceModal: (dev: ControlPlaneDevice) => void;
  handleCopy: (id: string, text: string) => void;
  setBannerKind: Dispatch<SetStateAction<'info' | 'ok' | 'err'>>;
  setBannerMsg: Dispatch<SetStateAction<string>>;
  refreshDevices: () => void | Promise<void>;
  handleToggleHost: () => void | Promise<void>;
  triggerSilentInstall: (info: UpdateCheckResult, isAuto: boolean) => void | Promise<void>;
  runUpdateCheck: (overrideUrl?: string, silent?: boolean, autoPrefOverride?: boolean) => void | Promise<void>;
}

export function useGlobalContextMenu(params: UseGlobalContextMenuParams) {
  const {
    runtime, loggedIn, guestMode, tab, setTab, updateInfo, updateBusy,
    connectDevice, openEditDeviceModal, openDeleteDeviceModal, handleCopy,
    setBannerKind, setBannerMsg, refreshDevices, handleToggleHost,
    triggerSilentInstall, runUpdateCheck,
  } = params;
  const [ctxMenu, setCtxMenu] = useState<ContextMenuState | null>(null);

  const openDeviceContextMenu = useCallback(
    (x: number, y: number, dev: ControlPlaneDevice) => {
      const isSelf = dev.id === runtime?.session?.deviceId;
      const isV5 = dev.id.startsWith('sw5-');
      const canConnect = dev.online && isV5 && !isSelf;

      const items: ContextMenuItem[] = [
        {
          id: 'connect',
          label: isSelf
            ? '当前本机（无需远控自己）'
            : !isV5
              ? '旧版 v4 设备（不支持原生直连）'
              : dev.online
                ? '立即远控连接'
                : '设备离线（暂不可连接）',
          hint: canConnect ? '默认择优' : undefined,
          icon: <Monitor size={14} />,
          disabled: !canConnect,
          onSelect: () => connectDevice(dev, false),
        },
        ...(canConnect
          ? [{
              id: 'connect-relay',
              label: '强制加密中继连接',
              hint: '绕过 P2P',
              icon: <Globe size={14} />,
              onSelect: () => connectDevice(dev, true),
            }]
          : []),
        { id: 'sep-1', divider: true },
        {
          id: 'edit',
          label: '编辑设备信息...',
          hint: '名称 / 权限',
          icon: <Pencil size={14} />,
          onSelect: () => openEditDeviceModal(dev),
        },
        {
          id: 'copy-id',
          label: '复制设备 ID',
          icon: <Copy size={14} />,
          onSelect: () => {
            handleCopy(dev.id, dev.id);
            setBannerKind('info');
            setBannerMsg(`已复制 ${dev.name} 的设备 ID`);
          },
        },
        ...(dev.meshIp
          ? [{
              id: 'copy-ip',
              label: '复制节点地址',
              hint: dev.meshIp,
              icon: <Zap size={14} />,
              onSelect: () => {
                handleCopy(`${dev.id}-ip`, dev.meshIp);
                setBannerKind('info');
                setBannerMsg(`已复制节点地址：${dev.meshIp}`);
              },
            }]
          : []),
        {
          id: 'refresh',
          label: '刷新设备列表',
          icon: <RefreshCw size={14} />,
          onSelect: () => refreshDevices(),
        },
        { id: 'sep-2', divider: true },
        {
          id: 'delete',
          label: isSelf ? '删除设备（当前本机不可删）' : '删除设备...',
          icon: <Trash2 size={14} />,
          danger: true,
          disabled: isSelf,
          onSelect: () => openDeleteDeviceModal(dev),
        },
      ];

      setCtxMenu({
        x,
        y,
        header: dev.name,
        subHeader: `${isV5 ? 'v5 原生' : 'v4 旧版'} · ${dev.online ? '在线' : '离线'}${dev.meshIp ? ` · ${dev.meshIp}` : ''}`,
        items,
      });
    },
    [
      connectDevice, handleCopy, openDeleteDeviceModal, openEditDeviceModal,
      refreshDevices, runtime?.session?.deviceId, setBannerKind, setBannerMsg,
    ]
  );

  // Globally suppress browser default right-click menu everywhere in the desktop app
  // and display native desktop-style context menus for inputs, cards, and workspace!
  useEffect(() => {
    const handleGlobalContextMenu = (ev: MouseEvent) => {
      ev.preventDefault();
      const target = ev.target as HTMLElement | null;

      // 1. Native desktop text edit menu for inputs & textareas (no DevTools/Inspect/Save!)
      const inputEl = target?.closest('input, textarea') as HTMLInputElement | HTMLTextAreaElement | null;
      if (inputEl && inputEl.type !== 'range' && inputEl.type !== 'checkbox') {
        const start = inputEl.selectionStart ?? 0;
        const end = inputEl.selectionEnd ?? 0;
        const hasSelection = end > start;
        const isReadonly = inputEl.readOnly || inputEl.disabled;

        const replaceSelection = (replacement: string) => {
          const setter = Object.getOwnPropertyDescriptor(
            inputEl.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype,
            'value'
          )?.set;
          const nextVal = inputEl.value.slice(0, start) + replacement + inputEl.value.slice(end);
          if (setter) setter.call(inputEl, nextVal);
          else inputEl.value = nextVal;
          inputEl.dispatchEvent(new Event('input', { bubbles: true }));
          const caret = start + replacement.length;
          inputEl.focus();
          try {
            inputEl.setSelectionRange(caret, caret);
          } catch {
            // ignore unsupported input types
          }
        };

        setCtxMenu({
          x: ev.clientX,
          y: ev.clientY,
          items: [
            {
              id: 'cut',
              label: '剪切',
              hint: 'Ctrl+X',
              icon: <Scissors size={14} />,
              disabled: !hasSelection || isReadonly,
              onSelect: () => {
                const selected = inputEl.value.slice(start, end);
                navigator.clipboard?.writeText(selected).catch(() => {});
                replaceSelection('');
              },
            },
            {
              id: 'copy',
              label: '复制',
              hint: 'Ctrl+C',
              icon: <Copy size={14} />,
              disabled: !hasSelection,
              onSelect: () => {
                const selected = inputEl.value.slice(start, end);
                navigator.clipboard?.writeText(selected).catch(() => {});
              },
            },
            {
              id: 'paste',
              label: '粘贴',
              hint: 'Ctrl+V',
              icon: <ClipboardPaste size={14} />,
              disabled: isReadonly,
              onSelect: () => {
                navigator.clipboard?.readText().then((txt) => replaceSelection(txt)).catch(() => {});
              },
            },
            { id: 'sep-edit', divider: true },
            {
              id: 'select-all',
              label: '全选',
              hint: 'Ctrl+A',
              icon: <CheckSquare size={14} />,
              disabled: inputEl.value.length === 0,
              onSelect: () => {
                inputEl.focus();
                inputEl.select();
              },
            },
          ],
        });
        return;
      }

      // 2. Desktop workspace quick actions menu (for empty area / sidebar / topbar / login)
      const items: ContextMenuItem[] = [];
      if (loggedIn) {
        items.push({
          id: 'ws-refresh',
          label: '刷新设备列表',
          icon: <RefreshCw size={14} />,
          onSelect: () => refreshDevices(),
        });
      }
      if (loggedIn || guestMode) {
        items.push(
          {
            id: 'ws-tab-devices',
            label: '切换到「我的设备」',
            icon: <Monitor size={14} />,
            disabled: tab === 'devices',
            onSelect: () => setTab('devices'),
          },
          {
            id: 'ws-tab-host',
            label: '切换到「本机受控与公网」',
            icon: <Server size={14} />,
            disabled: tab === 'host',
            onSelect: () => setTab('host'),
          },
          {
            id: 'ws-toggle-host',
            label: runtime?.hostServiceRunning
              ? '同步当前配置到系统服务'
              : runtime?.hostRunning
                ? '停止本机受控内核'
                : '启动本机受控内核',
            icon: runtime?.hostServiceRunning ? (
              <RefreshCw size={14} />
            ) : runtime?.hostRunning ? (
              <Square size={14} />
            ) : (
              <Play size={14} />
            ),
            onSelect: () => handleToggleHost(),
          },
          { id: 'ws-sep', divider: true }
        );
      }
      items.push({
        id: 'ws-update',
        label: updateInfo?.hasUpdate ? `静默升级 v${updateInfo.latestVersion}` : '检查应用更新',
        icon: <Download size={14} />,
        disabled: updateBusy,
        onSelect: () => {
          if (updateInfo?.hasUpdate) triggerSilentInstall(updateInfo, false);
          else runUpdateCheck(runtime?.session?.apiUrl || runtime?.suggestedApiUrl || undefined, false);
        },
      });

      setCtxMenu({ x: ev.clientX, y: ev.clientY, header: 'SilkWarp v5 桌面工作台', items });
    };

    document.addEventListener('contextmenu', handleGlobalContextMenu);
    return () => document.removeEventListener('contextmenu', handleGlobalContextMenu);
  }, [
    guestMode, handleToggleHost, loggedIn, refreshDevices, runUpdateCheck,
    runtime?.hostRunning, runtime?.hostServiceRunning, runtime?.session?.apiUrl,
    runtime?.suggestedApiUrl, setTab, tab, triggerSilentInstall, updateBusy, updateInfo,
  ]);

  return { ctxMenu, setCtxMenu, openDeviceContextMenu };
}
