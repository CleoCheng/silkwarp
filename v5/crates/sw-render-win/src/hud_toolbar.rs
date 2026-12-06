//! Native zero-flicker UU-style floating HUD toolbar for SilkWarp v5 Windows viewer.
//!
//! Architecture:
//! - Dedicated owned layered popup window (`WS_POPUP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED`)
//!   composited cleanly by DWM above the D3D11 Flip-Model SwapChain with zero flicker and zero focus stealing.
//! - Supports compact collapsed pill (`220x26`) docked at top-center, expanded action dock (`768x44`),
//!   and expandable shortcut drawer (`768x124`) so fullscreen exit & common shortcuts always remain
//!   1-click accessible via mouse even if a remote app intercepts keyboard shortcuts.

#[cfg(windows)]
mod win_hud {
    use anyhow::{Context, Result};
    use std::cell::RefCell;
    use std::sync::mpsc::Sender;
    use sw_proto::RemoteSystemAction;
    use windows::{
        core::{w, HSTRING},
        Win32::{
            Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
            Graphics::{
                Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND},
                Gdi::{
                    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
                    CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint,
                    FillRect, InvalidateRect, RoundRect, ScreenToClient, SelectObject, SetBkMode,
                    SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
                    DEFAULT_PITCH, DT_CENTER, DT_LEFT, DT_SINGLELINE, DT_VCENTER, FF_SWISS,
                    FW_MEDIUM, FW_SEMIBOLD, HFONT, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID,
                    SRCCOPY, TRANSPARENT,
                },
            },
            System::LibraryLoader::GetModuleHandleW,
            UI::WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos,
                GetForegroundWindow, GetWindowRect, IsIconic, IsWindowVisible, LoadCursorW,
                RegisterClassW, SetCursor, SetLayeredWindowAttributes, SetWindowPos, ShowWindow,
                CS_HREDRAW, CS_VREDRAW, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IDC_ARROW,
                IDC_HAND, LWA_ALPHA, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, WM_LBUTTONDOWN,
                WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    };

    const PILL_W: i32 = 236;
    const PILL_H: i32 = 26;
    const BAR_W: i32 = 772;
    const BAR_H: i32 = 44;
    const BAR_WITH_SHORTCUTS_H: i32 = 124;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum HudAction {
        Expand,
        Collapse,
        ToggleFullscreen,
        CycleBitrate,
        SwitchNextMonitor,
        ToggleHostMute,
        ToggleShortcuts,
        RemoteAction(RemoteSystemAction),
        Disconnect,
    }

    #[derive(Debug, Clone)]
    pub struct HudTelemetry {
        pub route_label: String,
        pub rtt_ms: f64,
        pub fps: f64,
        pub bitrate_kbps: u32,
        pub is_fullscreen: bool,
        pub host_muted: bool,
    }

    impl Default for HudTelemetry {
        fn default() -> Self {
            Self {
                route_label: "公网连接".to_string(),
                rtt_ms: 0.0,
                fps: 0.0,
                bitrate_kbps: 20_000,
                is_fullscreen: false,
                host_muted: false,
            }
        }
    }

    #[derive(Clone)]
    struct HudButton {
        rect: RECT,
        label: String,
        action: HudAction,
        accent: ButtonAccent,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ButtonAccent {
        Normal,
        Primary,
        Warning,
        Danger,
    }

    struct HudRuntimeState {
        tx: Sender<HudAction>,
        expanded: bool,
        shortcuts_open: bool,
        telemetry: HudTelemetry,
        buttons: Vec<HudButton>,
        hover_idx: Option<usize>,
        font_regular: HFONT,
        font_small: HFONT,
    }

    impl Drop for HudRuntimeState {
        fn drop(&mut self) {
            unsafe {
                if !self.font_regular.is_invalid() {
                    let _ = DeleteObject(self.font_regular);
                }
                if !self.font_small.is_invalid() {
                    let _ = DeleteObject(self.font_small);
                }
            }
        }
    }

    thread_local! {
        static HUD_STATE: RefCell<Option<HudRuntimeState>> = const { RefCell::new(None) };
    }

    #[inline]
    fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
        COLORREF(u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16))
    }

    fn bitrate_short_label(kbps: u32) -> &'static str {
        if kbps <= 6_000 {
            "画质 5M"
        } else if kbps <= 14_000 {
            "画质 10M"
        } else if kbps <= 26_000 {
            "画质 20M"
        } else {
            "画质 35M"
        }
    }

    fn rebuild_buttons(st: &mut HudRuntimeState) {
        st.buttons.clear();
        if !st.expanded {
            st.buttons.push(HudButton {
                rect: RECT {
                    left: 0,
                    top: 0,
                    right: PILL_W,
                    bottom: PILL_H,
                },
                label: String::new(),
                action: HudAction::Expand,
                accent: ButtonAccent::Normal,
            });
            return;
        }

        // Top action row aligned cleanly to the right of the telemetry badge (x = 208..764)
        let top = 7;
        let bottom = 37;
        let mut x = 208;
        let gap = 6;
        let mut push_btn = |w: i32, label: String, action: HudAction, accent: ButtonAccent| {
            st.buttons.push(HudButton {
                rect: RECT {
                    left: x,
                    top,
                    right: x + w,
                    bottom,
                },
                label,
                action,
                accent,
            });
            x += w + gap;
        };

        push_btn(
            82,
            if st.telemetry.is_fullscreen {
                "退出全屏".into()
            } else {
                "全屏显示".into()
            },
            HudAction::ToggleFullscreen,
            if st.telemetry.is_fullscreen {
                ButtonAccent::Primary
            } else {
                ButtonAccent::Normal
            },
        );
        push_btn(
            84,
            bitrate_short_label(st.telemetry.bitrate_kbps).into(),
            HudAction::CycleBitrate,
            ButtonAccent::Normal,
        );
        push_btn(58, "切屏".into(), HudAction::SwitchNextMonitor, ButtonAccent::Normal);
        push_btn(
            68,
            if st.telemetry.host_muted {
                "已静音".into()
            } else {
                "静音".into()
            },
            HudAction::ToggleHostMute,
            if st.telemetry.host_muted {
                ButtonAccent::Warning
            } else {
                ButtonAccent::Normal
            },
        );
        push_btn(
            86,
            if st.shortcuts_open {
                "快捷键 ▲".into()
            } else {
                "快捷键 ▾".into()
            },
            HudAction::ToggleShortcuts,
            if st.shortcuts_open {
                ButtonAccent::Primary
            } else {
                ButtonAccent::Normal
            },
        );
        push_btn(68, "收起 ▲".into(), HudAction::Collapse, ButtonAccent::Normal);
        push_btn(74, "断开 ×".into(), HudAction::Disconnect, ButtonAccent::Danger);

        if st.shortcuts_open {
            let row_top = 50;
            let row_bottom = 82;
            let items: [(&str, HudAction, ButtonAccent); 6] = [
                (
                    "显示桌面 (Win+D)",
                    HudAction::RemoteAction(RemoteSystemAction::ShowDesktop),
                    ButtonAccent::Normal,
                ),
                (
                    "切换窗口 (Alt+Tab)",
                    HudAction::RemoteAction(RemoteSystemAction::AltTab),
                    ButtonAccent::Normal,
                ),
                (
                    "任务管理器",
                    HudAction::RemoteAction(RemoteSystemAction::TaskManager),
                    ButtonAccent::Normal,
                ),
                (
                    "资源管理器 (Win+E)",
                    HudAction::RemoteAction(RemoteSystemAction::OpenExplorer),
                    ButtonAccent::Normal,
                ),
                (
                    "锁定远程电脑",
                    HudAction::RemoteAction(RemoteSystemAction::LockScreen),
                    ButtonAccent::Warning,
                ),
                (
                    if st.telemetry.is_fullscreen {
                        "退出全屏 (Alt+Enter)"
                    } else {
                        "进入全屏 (Alt+Enter)"
                    },
                    HudAction::ToggleFullscreen,
                    ButtonAccent::Primary,
                ),
            ];
            let pad_x = 12;
            let total_w = BAR_W - pad_x * 2;
            let item_gap = 6;
            let item_w = (total_w - item_gap * 5) / 6;
            for (idx, (lbl, act, acc)) in items.into_iter().enumerate() {
                let left = pad_x + (idx as i32) * (item_w + item_gap);
                st.buttons.push(HudButton {
                    rect: RECT {
                        left,
                        top: row_top,
                        right: left + item_w,
                        bottom: row_bottom,
                    },
                    label: lbl.to_string(),
                    action: act,
                    accent: acc,
                });
            }
        }
    }

    fn hit_test(buttons: &[HudButton], x: i32, y: i32) -> Option<usize> {
        buttons.iter().position(|b| {
            x >= b.rect.left && x < b.rect.right && y >= b.rect.top && y < b.rect.bottom
        })
    }

    unsafe fn paint_hud(hwnd: HWND) {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_invalid() {
            return;
        }
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);

        let mem_dc = CreateCompatibleDC(hdc);
        let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem_dc, mem_bmp);

        // Background canvas (#0B1220) + subtle crisp border (#334155)
        let bg_brush = CreateSolidBrush(rgb(11, 18, 32));
        FillRect(mem_dc, &rc, bg_brush);
        let _ = DeleteObject(bg_brush);

        let panel_brush = CreateSolidBrush(rgb(15, 23, 42));
        let border_pen = CreatePen(PS_SOLID, 1, rgb(51, 65, 85));
        let old_pen = SelectObject(mem_dc, border_pen);
        let old_brush = SelectObject(mem_dc, panel_brush);
        let _ = RoundRect(mem_dc, 0, 0, w, h, 14, 14);
        SelectObject(mem_dc, old_brush);
        SelectObject(mem_dc, old_pen);
        let _ = DeleteObject(panel_brush);
        let _ = DeleteObject(border_pen);

        let _ = SetBkMode(mem_dc, TRANSPARENT);

        HUD_STATE.with(|cell| {
            let borrow = cell.borrow();
            let Some(st) = borrow.as_ref() else {
                return;
            };

            if !st.expanded {
                // Compact top-center pill: status dot + SilkWarp · RTT · FPS + expand chevron
                let hovered = st.hover_idx.is_some();
                if hovered {
                    let hb = CreateSolidBrush(rgb(30, 41, 59));
                    let hp = CreatePen(PS_SOLID, 1, rgb(56, 189, 248));
                    let op = SelectObject(mem_dc, hp);
                    let ob = SelectObject(mem_dc, hb);
                    let _ = RoundRect(mem_dc, 0, 0, w, h, 12, 12);
                    SelectObject(mem_dc, ob);
                    SelectObject(mem_dc, op);
                    let _ = DeleteObject(hb);
                    let _ = DeleteObject(hp);
                }

                // Live status dot
                let dot_color = if st.telemetry.rtt_ms <= 60.0 {
                    rgb(16, 185, 129)
                } else {
                    rgb(245, 158, 11)
                };
                let db = CreateSolidBrush(dot_color);
                let dp = CreatePen(PS_SOLID, 1, dot_color);
                let op = SelectObject(mem_dc, dp);
                let ob = SelectObject(mem_dc, db);
                let _ = RoundRect(mem_dc, 12, 9, 20, 17, 8, 8);
                SelectObject(mem_dc, ob);
                SelectObject(mem_dc, op);
                let _ = DeleteObject(db);
                let _ = DeleteObject(dp);

                let old_font = SelectObject(mem_dc, st.font_small);
                SetTextColor(mem_dc, rgb(226, 232, 240));
                let pill_txt = if st.telemetry.is_fullscreen {
                    format!(
                        "全屏工具条 · {:.0}ms · {:.0}fps ▾",
                        st.telemetry.rtt_ms, st.telemetry.fps
                    )
                } else {
                    format!(
                        "SilkWarp · {:.0}ms · {:.0}fps ▾",
                        st.telemetry.rtt_ms, st.telemetry.fps
                    )
                };
                let mut wide: Vec<u16> = HSTRING::from(&pill_txt).as_wide().to_vec();
                let mut tr = RECT {
                    left: 24,
                    top: 0,
                    right: w - 8,
                    bottom: h,
                };
                DrawTextW(mem_dc, &mut wide, &mut tr, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                SelectObject(mem_dc, old_font);
                return;
            }

            // Expanded dock bar: left telemetry pill (x = 12..198)
            let dot_color = if st.telemetry.rtt_ms <= 60.0 {
                rgb(16, 185, 129)
            } else {
                rgb(245, 158, 11)
            };
            let db = CreateSolidBrush(dot_color);
            let dp = CreatePen(PS_SOLID, 1, dot_color);
            let op = SelectObject(mem_dc, dp);
            let ob = SelectObject(mem_dc, db);
            let _ = RoundRect(mem_dc, 14, 18, 22, 26, 8, 8);
            SelectObject(mem_dc, ob);
            SelectObject(mem_dc, op);
            let _ = DeleteObject(db);
            let _ = DeleteObject(dp);

            let old_font = SelectObject(mem_dc, st.font_small);
            SetTextColor(mem_dc, rgb(203, 213, 225));
            let stat_str = format!(
                "{} · {:.0}ms · {:.0}fps",
                st.telemetry.route_label, st.telemetry.rtt_ms, st.telemetry.fps
            );
            let mut stat_w: Vec<u16> = HSTRING::from(&stat_str).as_wide().to_vec();
            let mut stat_rc = RECT {
                left: 28,
                top: 0,
                right: 202,
                bottom: BAR_H,
            };
            DrawTextW(mem_dc, &mut stat_w, &mut stat_rc, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

            // Render every interactive button with crisp hover & accent colors
            SelectObject(mem_dc, st.font_regular);
            for (idx, btn) in st.buttons.iter().enumerate() {
                let is_hover = st.hover_idx == Some(idx);
                let (fill, stroke, text_col) = match (btn.accent, is_hover) {
                    (ButtonAccent::Primary, true) => (rgb(37, 99, 235), rgb(96, 165, 250), rgb(255, 255, 255)),
                    (ButtonAccent::Primary, false) => (rgb(29, 78, 216), rgb(59, 130, 246), rgb(248, 250, 252)),
                    (ButtonAccent::Warning, true) => (rgb(180, 83, 9), rgb(251, 191, 36), rgb(255, 251, 235)),
                    (ButtonAccent::Warning, false) => (rgb(120, 53, 15), rgb(217, 119, 6), rgb(254, 243, 199)),
                    (ButtonAccent::Danger, true) => (rgb(220, 38, 38), rgb(248, 113, 113), rgb(255, 255, 255)),
                    (ButtonAccent::Danger, false) => (rgb(127, 29, 29), rgb(185, 28, 28), rgb(254, 202, 202)),
                    (ButtonAccent::Normal, true) => (rgb(51, 65, 85), rgb(100, 116, 139), rgb(255, 255, 255)),
                    (ButtonAccent::Normal, false) => (rgb(30, 41, 59), rgb(51, 65, 85), rgb(226, 232, 240)),
                };
                let bb = CreateSolidBrush(fill);
                let bp = CreatePen(PS_SOLID, 1, stroke);
                let p_old = SelectObject(mem_dc, bp);
                let b_old = SelectObject(mem_dc, bb);
                let _ = RoundRect(
                    mem_dc,
                    btn.rect.left,
                    btn.rect.top,
                    btn.rect.right,
                    btn.rect.bottom,
                    8,
                    8,
                );
                SelectObject(mem_dc, b_old);
                SelectObject(mem_dc, p_old);
                let _ = DeleteObject(bb);
                let _ = DeleteObject(bp);

                SetTextColor(mem_dc, text_col);
                let mut lbl_w: Vec<u16> = HSTRING::from(&btn.label).as_wide().to_vec();
                let mut brc = btn.rect;
                DrawTextW(mem_dc, &mut lbl_w, &mut brc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }

            // Shortcut cheat-sheet footer when drawer is expanded
            if st.shortcuts_open {
                SelectObject(mem_dc, st.font_small);
                SetTextColor(mem_dc, rgb(148, 163, 184));
                let hint = "屏幕内防拦截热键：Ctrl+Alt+F / Alt+Enter 切换全屏  ·  Ctrl+Alt+T 收起/展开工具条  ·  Ctrl+Alt+1~4 实时切画质  ·  Ctrl+Alt+M 静音";
                let mut hw: Vec<u16> = HSTRING::from(hint).as_wide().to_vec();
                let mut hrc = RECT {
                    left: 12,
                    top: 90,
                    right: w - 12,
                    bottom: h - 6,
                };
                DrawTextW(mem_dc, &mut hw, &mut hrc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
            SelectObject(mem_dc, old_font);
        });

        let _ = BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(mem_bmp);
        let _ = DeleteDC(mem_dc);
        let _ = EndPaint(hwnd, &ps);
    }

    unsafe extern "system" fn hud_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_SETCURSOR => {
                if let Ok(cur) = LoadCursorW(None, IDC_HAND) {
                    SetCursor(cur);
                    return LRESULT(1);
                }
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let mut changed = false;
                HUD_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        let next = hit_test(&st.buttons, x, y);
                        if st.hover_idx != next {
                            st.hover_idx = next;
                            changed = true;
                        }
                    }
                });
                if changed {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                return LRESULT(0);
            }
            WM_LBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                HUD_STATE.with(|cell| {
                    if let Some(st) = cell.borrow().as_ref() {
                        if let Some(idx) = hit_test(&st.buttons, x, y) {
                            let _ = st.tx.send(st.buttons[idx].action);
                        }
                    }
                });
                return LRESULT(0);
            }
            WM_PAINT => {
                paint_hud(hwnd);
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub struct FloatingHudToolbar {
        hwnd: HWND,
        owner: HWND,
        last_rect: RECT,
        visible: bool,
    }

    impl FloatingHudToolbar {
        pub fn new(owner: HWND, tx: Sender<HudAction>, initial: HudTelemetry) -> Result<Self> {
            let (font_regular, font_small) = unsafe {
                let f1 = CreateFontW(
                    -14,
                    0,
                    0,
                    0,
                    FW_SEMIBOLD.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.0 as u32,
                    OUT_DEFAULT_PRECIS.0 as u32,
                    CLIP_DEFAULT_PRECIS.0 as u32,
                    CLEARTYPE_QUALITY.0 as u32,
                    (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                    w!("Microsoft YaHei UI"),
                );
                let f2 = CreateFontW(
                    -12,
                    0,
                    0,
                    0,
                    FW_MEDIUM.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.0 as u32,
                    OUT_DEFAULT_PRECIS.0 as u32,
                    CLIP_DEFAULT_PRECIS.0 as u32,
                    CLEARTYPE_QUALITY.0 as u32,
                    (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                    w!("Microsoft YaHei UI"),
                );
                (f1, f2)
            };

            HUD_STATE.with(|cell| {
                let mut st = HudRuntimeState {
                    tx,
                    expanded: false,
                    shortcuts_open: false,
                    telemetry: initial,
                    buttons: Vec::new(),
                    hover_idx: None,
                    font_regular,
                    font_small,
                };
                rebuild_buttons(&mut st);
                *cell.borrow_mut() = Some(st);
            });

            let hwnd = unsafe {
                let hinstance = GetModuleHandleW(None)?;
                let class_name = w!("SilkWarpV5FloatingHud");
                let wc = WNDCLASSW {
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(hud_wnd_proc),
                    hInstance: hinstance.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    lpszClassName: class_name,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let hwnd = CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                    class_name,
                    w!("SilkWarp HUD"),
                    WS_POPUP,
                    0,
                    0,
                    PILL_W,
                    PILL_H,
                    owner,
                    None,
                    hinstance,
                    None,
                )
                .context("CreateWindowExW for floating HUD failed")?;

                // Slight translucency (242/255) & native Windows 11 rounded corners
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 242, LWA_ALPHA);
                let corner_pref = DWMWCP_ROUND.0 as u32;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    (&corner_pref as *const u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
                hwnd
            };

            let mut hud = Self {
                hwnd,
                owner,
                last_rect: RECT::default(),
                visible: false,
            };
            hud.sync_to_owner(true);
            Ok(hud)
        }

        pub fn set_expanded(&mut self, expanded: bool) {
            HUD_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.expanded = expanded;
                    if !expanded {
                        st.shortcuts_open = false;
                    }
                    st.hover_idx = None;
                    rebuild_buttons(st);
                }
            });
            self.sync_to_owner(true);
        }

        pub fn toggle_expanded(&mut self) {
            let cur = HUD_STATE.with(|c| c.borrow().as_ref().is_some_and(|s| s.expanded));
            self.set_expanded(!cur);
        }

        pub fn toggle_shortcuts(&mut self) {
            HUD_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.expanded = true;
                    st.shortcuts_open = !st.shortcuts_open;
                    st.hover_idx = None;
                    rebuild_buttons(st);
                }
            });
            self.sync_to_owner(true);
        }

        pub fn update_telemetry(&mut self, telemetry: HudTelemetry) {
            let mut layout_changed = false;
            HUD_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    if st.telemetry.is_fullscreen != telemetry.is_fullscreen
                        || st.telemetry.host_muted != telemetry.host_muted
                        || st.telemetry.bitrate_kbps != telemetry.bitrate_kbps
                    {
                        layout_changed = true;
                    }
                    st.telemetry = telemetry;
                    if layout_changed {
                        rebuild_buttons(st);
                    }
                }
            });
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, false);
            }
            if layout_changed {
                self.sync_to_owner(true);
            }
        }

        /// Keeps the floating HUD anchored cleanly at top-center of the owner viewer window:
        /// - Windowed mode: owned `HWND_TOP` (always visible on top of viewer, never covering other foreground apps).
        /// - Fullscreen mode: promoted to `HWND_TOPMOST` while viewer is active, auto-hidden if user Alt+Tabs away.
        pub fn sync_to_owner(&mut self, force_repaint: bool) {
            unsafe {
                let minimized = IsIconic(self.owner).as_bool();
                let owner_vis = IsWindowVisible(self.owner).as_bool();
                let is_fs = HUD_STATE.with(|c| {
                    c.borrow()
                        .as_ref()
                        .is_some_and(|s| s.telemetry.is_fullscreen)
                });
                let fg = GetForegroundWindow();
                let owner_active = fg == self.owner || fg == self.hwnd;

                if minimized || !owner_vis || (is_fs && !owner_active) {
                    if self.visible {
                        let _ = ShowWindow(self.hwnd, SW_HIDE);
                        self.visible = false;
                    }
                    return;
                }

                let mut owner_client = RECT::default();
                let mut owner_win = RECT::default();
                if GetClientRect(self.owner, &mut owner_client).is_err()
                    || GetWindowRect(self.owner, &mut owner_win).is_err()
                {
                    return;
                }

                let (w, h, y_offset) = HUD_STATE.with(|cell| {
                    let b = cell.borrow();
                    let Some(st) = b.as_ref() else {
                        return (PILL_W, PILL_H, 2);
                    };
                    if !st.expanded {
                        (PILL_W, PILL_H, if st.telemetry.is_fullscreen { 0 } else { 2 })
                    } else if st.shortcuts_open {
                        (BAR_W, BAR_WITH_SHORTCUTS_H, 10)
                    } else {
                        (BAR_W, BAR_H, 10)
                    }
                });

                // Compute client top-left in screen space so windowed titlebar isn't overlapped
                let border_x = ((owner_win.right - owner_win.left) - owner_client.right).max(0) / 2;
                let title_h = ((owner_win.bottom - owner_win.top) - owner_client.bottom - border_x).max(0);
                let client_left = owner_win.left + border_x;
                let client_top = owner_win.top + title_h;
                let client_w = owner_client.right.max(w);

                let x = client_left + (client_w - w) / 2;
                let y = client_top + y_offset;
                let target = RECT {
                    left: x,
                    top: y,
                    right: x + w,
                    bottom: y + h,
                };

                let z_order = if is_fs {
                    HWND_TOPMOST
                } else if self.visible {
                    HWND_TOP
                } else {
                    HWND_NOTOPMOST
                };

                if !self.visible || target != self.last_rect || force_repaint {
                    let _ = SetWindowPos(
                        self.hwnd,
                        z_order,
                        x,
                        y,
                        w,
                        h,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    self.last_rect = target;
                    self.visible = true;
                    let _ = InvalidateRect(self.hwnd, None, false);
                }

                // Clear stale hover state when cursor moves off the HUD window
                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_ok() {
                    let inside = pt.x >= target.left
                        && pt.x < target.right
                        && pt.y >= target.top
                        && pt.y < target.bottom;
                    if !inside {
                        let mut cleared = false;
                        HUD_STATE.with(|cell| {
                            if let Some(st) = cell.borrow_mut().as_mut() {
                                if st.hover_idx.is_some() {
                                    st.hover_idx = None;
                                    cleared = true;
                                }
                            }
                        });
                        if cleared {
                            let _ = InvalidateRect(self.hwnd, None, false);
                        }
                    } else {
                        let _ = ScreenToClient(self.hwnd, &mut pt);
                    }
                }
            }
        }
    }

    impl Drop for FloatingHudToolbar {
        fn drop(&mut self) {
            unsafe {
                if !self.hwnd.is_invalid() {
                    let _ = DestroyWindow(self.hwnd);
                }
            }
            HUD_STATE.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }
}

#[cfg(windows)]
pub use win_hud::{FloatingHudToolbar, HudAction, HudTelemetry};
