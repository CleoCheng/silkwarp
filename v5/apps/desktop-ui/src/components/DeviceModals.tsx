import { Dispatch, FormEvent, SetStateAction, useCallback, useEffect, useState } from 'react';
import { Check, Pencil, Trash2, X } from 'lucide-react';
import { ControlPlaneDevice, deleteControlPlaneDevice, NativeRuntimeInfo, updateControlPlaneDevice } from '../lib/bridge';

export interface DeviceModalsProps {
  editingDevice: ControlPlaneDevice | null;
  editName: string;
  setEditName: Dispatch<SetStateAction<string>>;
  editVisibility: 'team' | 'private';
  setEditVisibility: Dispatch<SetStateAction<'team' | 'private'>>;
  editMac: string;
  setEditMac: Dispatch<SetStateAction<string>>;
  editBroadcast: string;
  setEditBroadcast: Dispatch<SetStateAction<string>>;
  editBusy: boolean;
  editError: string;
  onCloseEdit: () => void;
  onSubmitEdit: (e: FormEvent) => void;
  deletingDevice: ControlPlaneDevice | null;
  deleteBusy: boolean;
  deleteError: string;
  onCloseDelete: () => void;
  onConfirmDelete: () => void;
}

export interface UseDeviceModalsParams {
  runtime: NativeRuntimeInfo | null;
  setRuntime: Dispatch<SetStateAction<NativeRuntimeInfo | null>>;
  setDevices: Dispatch<SetStateAction<ControlPlaneDevice[]>>;
  setBannerKind: Dispatch<SetStateAction<'info' | 'ok' | 'err'>>;
  setBannerMsg: Dispatch<SetStateAction<string>>;
}

export function useDeviceModals(params: UseDeviceModalsParams) {
  const { runtime, setRuntime, setDevices, setBannerKind, setBannerMsg } = params;
  const [editingDevice, setEditingDevice] = useState<ControlPlaneDevice | null>(null);
  const [editName, setEditName] = useState('');
  const [editVisibility, setEditVisibility] = useState<'team' | 'private'>('team');
  const [editMac, setEditMac] = useState('');
  const [editBroadcast, setEditBroadcast] = useState('255.255.255.255');
  const [editBusy, setEditBusy] = useState(false);
  const [editError, setEditError] = useState('');

  const [deletingDevice, setDeletingDevice] = useState<ControlPlaneDevice | null>(null);
  const [deleteBusy, setDeleteBusy] = useState(false);
  const [deleteError, setDeleteError] = useState('');

  const openEditDeviceModal = useCallback((dev: ControlPlaneDevice) => {
    setEditingDevice(dev);
    setEditName(dev.name);
    setEditVisibility(dev.visibility === 'private' ? 'private' : 'team');
    setEditMac(dev.macAddress || '');
    setEditBroadcast(dev.broadcastIp || '255.255.255.255');
    setEditError('');
  }, []);

  const openDeleteDeviceModal = useCallback((dev: ControlPlaneDevice) => {
    setDeletingDevice(dev);
    setDeleteError('');
  }, []);

  const onCloseEdit = useCallback(() => setEditingDevice(null), []);
  const onCloseDelete = useCallback(() => setDeletingDevice(null), []);

  const handleSaveDeviceEdit = async (e: FormEvent) => {
    e.preventDefault();
    if (!editingDevice) return;
    const cleanName = editName.trim();
    if (!cleanName) {
      setEditError('设备名称不能为空');
      return;
    }
    setEditBusy(true);
    setEditError('');
    try {
      const updated = await updateControlPlaneDevice(
        {
          deviceId: editingDevice.id,
          name: cleanName,
          visibility: editVisibility,
          macAddress: editMac.trim(),
          broadcastIp: editBroadcast.trim() || '255.255.255.255',
        },
        runtime?.session
      );
      setDevices((prev) => prev.map((d) => (d.id === updated.id ? { ...d, ...updated } : d)));
      if (runtime?.session && runtime.session.deviceId === updated.id) {
        setRuntime((prev) => (prev ? { ...prev, session: { ...prev.session, deviceName: updated.name } } : prev));
      }
      setEditingDevice(null);
      setBannerKind('ok');
      setBannerMsg(`已更新设备「${updated.name}」的配置信息`);
    } catch (err) {
      setEditError(err instanceof Error ? err.message : String(err));
    } finally {
      setEditBusy(false);
    }
  };

  const handleConfirmDeleteDevice = async () => {
    if (!deletingDevice) return;
    setDeleteBusy(true);
    setDeleteError('');
    try {
      const msg = await deleteControlPlaneDevice(deletingDevice.id, runtime?.session);
      setDevices((prev) => prev.filter((d) => d.id !== deletingDevice.id));
      setBannerKind('ok');
      setBannerMsg(`已删除设备「${deletingDevice.name}」：${msg}`);
      setDeletingDevice(null);
    } catch (err) {
      setDeleteError(err instanceof Error ? err.message : String(err));
    } finally {
      setDeleteBusy(false);
    }
  };

  const modalProps: DeviceModalsProps = {
    editingDevice, editName, setEditName, editVisibility, setEditVisibility,
    editMac, setEditMac, editBroadcast, setEditBroadcast, editBusy, editError,
    onCloseEdit, onSubmitEdit: handleSaveDeviceEdit,
    deletingDevice, deleteBusy, deleteError, onCloseDelete, onConfirmDelete: handleConfirmDeleteDevice,
  };

  return { openEditDeviceModal, openDeleteDeviceModal, modalProps };
}

export function DeviceModals(props: DeviceModalsProps) {
  const {
    editingDevice, editName, setEditName, editVisibility, setEditVisibility,
    editMac, setEditMac, editBroadcast, setEditBroadcast, editBusy, editError,
    onCloseEdit, onSubmitEdit, deletingDevice, deleteBusy, deleteError,
    onCloseDelete, onConfirmDelete,
  } = props;

  // Close Edit/Delete dialogs cleanly on Escape
  useEffect(() => {
    if (!editingDevice && !deletingDevice) return;
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key === 'Escape') {
        if (!editBusy) onCloseEdit();
        if (!deleteBusy) onCloseDelete();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [deleteBusy, deletingDevice, editBusy, editingDevice, onCloseDelete, onCloseEdit]);

  return (
    <>
      {editingDevice && (
        <div className="sw-modal-backdrop" role="dialog" aria-modal="true" aria-label="编辑设备信息" onClick={() => { if (!editBusy) onCloseEdit(); }}>
          <div className="sw-modal" onClick={(e) => e.stopPropagation()}>
            <div className="sw-modal-head">
              <div className="sw-modal-title">
                <Pencil size={16} color="#38bdf8" />
                编辑设备信息
              </div>
              <button type="button" className="sw-icon-btn" aria-label="关闭弹窗" onClick={() => { if (!editBusy) onCloseEdit(); }}>
                <X size={15} />
              </button>
            </div>
            <form onSubmit={onSubmitEdit} style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
              <label className="sw-field">
                <span>设备名称</span>
                <input className="sw-input" type="text" maxLength={64} autoFocus required value={editName} onChange={(e) => setEditName(e.target.value)} placeholder="例如：办公室主机 / DreamPC" />
              </label>

              <div className="sw-field">
                <span>可见范围</span>
                <div className="sw-seg" style={{ width: 'fit-content' }}>
                  <button type="button" className={`sw-seg-btn ${editVisibility === 'team' ? 'active' : ''}`} onClick={() => setEditVisibility('team')}>团队共享</button>
                  <button type="button" className={`sw-seg-btn ${editVisibility === 'private' ? 'active' : ''}`} onClick={() => setEditVisibility('private')}>仅自己可见</button>
                </div>
              </div>

              <label className="sw-field">
                <span>远程唤醒 MAC 地址（可选）</span>
                <input className="sw-input sw-mono" type="text" maxLength={32} value={editMac} onChange={(e) => setEditMac(e.target.value)} placeholder="AA:BB:CC:DD:EE:FF" />
              </label>

              <label className="sw-field">
                <span>广播地址（可选）</span>
                <input className="sw-input sw-mono" type="text" maxLength={45} value={editBroadcast} onChange={(e) => setEditBroadcast(e.target.value)} placeholder="255.255.255.255" />
              </label>

              {editError && (
                <div style={{ fontSize: 12.5, color: '#fca5a5', background: 'rgba(239,68,68,0.12)', padding: '8px 10px', borderRadius: 8 }}>
                  {editError}
                </div>
              )}

              <div className="sw-modal-actions">
                <button type="button" className="sw-btn-ghost" disabled={editBusy} onClick={onCloseEdit}>取消</button>
                <button type="submit" className="sw-btn-primary" disabled={editBusy}>
                  <Check size={14} />
                  {editBusy ? '保存中...' : '保存修改'}
                </button>
              </div>
            </form>
          </div>
        </div>
      )}

      {deletingDevice && (
        <div className="sw-modal-backdrop" role="dialog" aria-modal="true" aria-label="确认删除设备" onClick={() => { if (!deleteBusy) onCloseDelete(); }}>
          <div className="sw-modal" onClick={(e) => e.stopPropagation()}>
            <div className="sw-modal-head">
              <div className="sw-modal-title" style={{ color: '#fca5a5' }}>
                <Trash2 size={16} color="#f87171" />
                删除设备
              </div>
              <button type="button" className="sw-icon-btn" aria-label="关闭弹窗" onClick={() => { if (!deleteBusy) onCloseDelete(); }}>
                <X size={15} />
              </button>
            </div>
            <div style={{ fontSize: 13, color: '#cbd5e1', lineHeight: 1.6 }}>
              确定要从控制中心删除设备 <strong style={{ color: '#f8fafc' }}>{deletingDevice.name}</strong> 吗？
              <div className="sw-mono" style={{ fontSize: 11.5, color: '#94a3b8', marginTop: 6 }}>
                设备 ID：{deletingDevice.id}
              </div>
              <div style={{ fontSize: 12, color: '#94a3b8', marginTop: 6 }}>
                适用于清理离线旧机或重复的旧版 v4 记录；若该设备仍在运行，下次上线心跳时会自动重新登记。
              </div>
            </div>

            {deleteError && (
              <div style={{ fontSize: 12.5, color: '#fca5a5', background: 'rgba(239,68,68,0.12)', padding: '8px 10px', borderRadius: 8 }}>
                {deleteError}
              </div>
            )}

            <div className="sw-modal-actions">
              <button type="button" className="sw-btn-ghost" disabled={deleteBusy} onClick={onCloseDelete}>取消</button>
              <button type="button" className="sw-btn-danger" disabled={deleteBusy} onClick={onConfirmDelete}>
                <Trash2 size={14} />
                {deleteBusy ? '删除中...' : '确认删除'}
              </button>
            </div>
          </div>
        </div>
      )}
    </>
  );
}
