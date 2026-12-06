import { ReactNode, useEffect, useLayoutEffect, useRef, useState } from 'react';

export interface ContextMenuItem {
  id: string;
  label?: string;
  hint?: string;
  icon?: ReactNode;
  disabled?: boolean;
  danger?: boolean;
  divider?: boolean;
  onSelect?: () => void;
}

export interface DesktopContextMenuProps {
  x: number;
  y: number;
  header?: string;
  subHeader?: string;
  items: ContextMenuItem[];
  onClose: () => void;
}

export function DesktopContextMenu({
  x,
  y,
  header,
  subHeader,
  items,
  onClose,
}: DesktopContextMenuProps) {
  const menuRef = useRef<HTMLDivElement | null>(null);
  const [pos, setPos] = useState<{ left: number; top: number }>({ left: x, top: y });
  const [activeIdx, setActiveIdx] = useState<number>(-1);

  useLayoutEffect(() => {
    const el = menuRef.current;
    if (!el) return;
    const rect = el.getBoundingClientRect();
    const pad = 8;
    const maxLeft = Math.max(pad, window.innerWidth - rect.width - pad);
    const maxTop = Math.max(pad, window.innerHeight - rect.height - pad);
    setPos({
      left: Math.min(Math.max(pad, x), maxLeft),
      top: Math.min(Math.max(pad, y), maxTop),
    });
  }, [x, y, items.length]);

  useEffect(() => {
    const handlePointerDown = (ev: MouseEvent) => {
      if (menuRef.current && !menuRef.current.contains(ev.target as Node)) {
        onClose();
      }
    };
    const handleKeyDown = (ev: KeyboardEvent) => {
      const selectableIndices = items
        .map((it, idx) => (!it.divider && !it.disabled ? idx : -1))
        .filter((idx) => idx >= 0);

      if (ev.key === 'Escape') {
        ev.preventDefault();
        onClose();
        return;
      }
      if (selectableIndices.length === 0) return;

      if (ev.key === 'ArrowDown') {
        ev.preventDefault();
        const curPos = selectableIndices.indexOf(activeIdx);
        const nextPos = curPos < 0 ? 0 : (curPos + 1) % selectableIndices.length;
        setActiveIdx(selectableIndices[nextPos]);
      } else if (ev.key === 'ArrowUp') {
        ev.preventDefault();
        const curPos = selectableIndices.indexOf(activeIdx);
        const prevPos =
          curPos <= 0 ? selectableIndices.length - 1 : curPos - 1;
        setActiveIdx(selectableIndices[prevPos]);
      } else if (ev.key === 'Enter' && activeIdx >= 0) {
        ev.preventDefault();
        const chosen = items[activeIdx];
        if (chosen && !chosen.disabled && !chosen.divider) {
          onClose();
          chosen.onSelect?.();
        }
      }
    };
    const handleBlurOrResize = () => onClose();

    window.addEventListener('mousedown', handlePointerDown, true);
    window.addEventListener('keydown', handleKeyDown, true);
    window.addEventListener('resize', handleBlurOrResize);
    window.addEventListener('blur', handleBlurOrResize);
    window.addEventListener('scroll', handleBlurOrResize, true);
    return () => {
      window.removeEventListener('mousedown', handlePointerDown, true);
      window.removeEventListener('keydown', handleKeyDown, true);
      window.removeEventListener('resize', handleBlurOrResize);
      window.removeEventListener('blur', handleBlurOrResize);
      window.removeEventListener('scroll', handleBlurOrResize, true);
    };
  }, [activeIdx, items, onClose]);

  return (
    <div
      ref={menuRef}
      role="menu"
      aria-label={header || '操作菜单'}
      className="sw-ctx-menu"
      style={{ left: pos.left, top: pos.top }}
      onContextMenu={(e) => {
        e.preventDefault();
        e.stopPropagation();
      }}
    >
      {header && (
        <div className="sw-ctx-header">
          <div className="sw-ctx-title">{header}</div>
          {subHeader && <div className="sw-ctx-sub sw-mono">{subHeader}</div>}
        </div>
      )}
      {items.map((item, idx) => {
        if (item.divider) {
          return <div key={item.id} role="separator" className="sw-ctx-sep" />;
        }
        const isFocused = activeIdx === idx;
        return (
          <button
            key={item.id}
            type="button"
            role="menuitem"
            disabled={item.disabled}
            className={`sw-ctx-item ${item.danger ? 'danger' : ''} ${isFocused ? 'focused' : ''}`}
            onMouseEnter={() => {
              if (!item.disabled) setActiveIdx(idx);
            }}
            onClick={() => {
              if (item.disabled) return;
              onClose();
              item.onSelect?.();
            }}
          >
            <span className="sw-ctx-item-left">
              {item.icon && <span className="sw-ctx-icon">{item.icon}</span>}
              <span>{item.label}</span>
            </span>
            {item.hint && <span className="sw-ctx-hint">{item.hint}</span>}
          </button>
        );
      })}
    </div>
  );
}
