//! Native zero-flicker UU-style floating HUD toolbar for SilkWarp v5 Windows viewer.
//!
//! Architecture:
//! - Dedicated owned layered popup window (`WS_POPUP | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED`)
//!   composited cleanly by DWM above the D3D11 Flip-Model SwapChain with zero flicker and zero focus stealing.
//! - Supports compact collapsed pill (`244x26`) docked at top edge, expanded action dock (`808x44`),
//!   expandable shortcut drawer (`808x124`), smooth horizontal drag positioning along the top edge,
//!   1-click local clipboard push, and inline 2.2s action confirmation toasts.

#[cfg(windows)]
mod win_hud {
    use anyhow::{Context, Result};
    use std::cell::RefCell;
    use std::sync::mpsc::Sender;
    use std::time::{Duration, Instant};
    use sw_proto::{DisplayInfo, RemoteSystemAction};
    use windows::{
        core::{w, HSTRING},
        Win32::{
            Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
            Graphics::{
                Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND},
                Gdi::{
                    BeginPaint, BitBlt, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC,
                    CreateFontW, CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW,
                    EndPaint, FillRect, InvalidateRect, RoundRect, ScreenToClient, SelectObject,
                    SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
                    DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_LEFT, DT_SINGLELINE, DT_VCENTER,
                    FF_SWISS, FW_MEDIUM, FW_SEMIBOLD, HFONT, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
                    PS_SOLID, SRCCOPY, TRANSPARENT,
                },
            },
            System::LibraryLoader::GetModuleHandleW,
            UI::{
                HiDpi::GetDpiForWindow,
                Input::KeyboardAndMouse::{GetAsyncKeyState, ReleaseCapture, SetCapture, VK_LBUTTON},
                WindowsAndMessaging::{
                    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos,
                    GetForegroundWindow, GetWindow, IsIconic, IsWindowVisible, LoadCursorW,
                    RegisterClassW, SetCursor, SetLayeredWindowAttributes, SetWindowPos,
                    ShowWindow, WindowFromPoint, CS_HREDRAW, CS_VREDRAW, GW_HWNDPREV, HWND_TOP,
                    IDC_ARROW, IDC_HAND, IDC_SIZEWE, LWA_ALPHA, SET_WINDOW_POS_FLAGS,
                    SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE,
                    WM_CANCELMODE, WM_CAPTURECHANGED, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
                    WM_PAINT, WM_RBUTTONDOWN, WM_SETCURSOR, WNDCLASSW, WS_EX_LAYERED,
                    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
                },
            },
        },
    };

    const PILL_W: i32 = 248;
    const PILL_W_WIDE: i32 = 288;
    const PILL_W_REL_MOUSE: i32 = 312;
    const PILL_H: i32 = 26;
    const BAR_W: i32 = 816;
    const BAR_H: i32 = 44;
    const BAR_WITH_SHORTCUTS_H: i32 = 220;
    const BAR_WITH_SHORTCUTS_CONFLICT_H: i32 = 244;
    const TRANSFER_STRIP_H: i32 = 34;

    /// Dynamic user-configured shortcut labels displayed across the floating HUD pill,
    /// drawer buttons, and bottom hint row (`None` = shortcut disabled -> toolbar-only hint).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct HudHotkeyHints {
        pub toggle_passthrough: Option<String>,
        pub toggle_relative_mouse: Option<String>,
        pub cycle_resolution: Option<String>,
        pub toggle_fullscreen: Option<String>,
    }

    impl HudHotkeyHints {
        pub fn from_resolved(resolved: &crate::hotkeys::ResolvedHotkeys) -> Self {
            Self {
                toggle_passthrough: resolved.combo_for("toggle_passthrough").map(str::to_string),
                toggle_relative_mouse: resolved
                    .combo_for("toggle_relative_mouse")
                    .map(str::to_string),
                cycle_resolution: resolved.combo_for("cycle_resolution").map(str::to_string),
                toggle_fullscreen: resolved.combo_for("toggle_fullscreen").map(str::to_string),
            }
        }
    }

    impl Default for HudHotkeyHints {
        fn default() -> Self {
            Self::from_resolved(&crate::hotkeys::ResolvedHotkeys::defaults())
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum HudAction {
        Expand,
        Collapse,
        ToggleFullscreen,
        CycleBitrate,
        SwitchNextMonitor,
        SelectMonitor(u8),
        ToggleHostMute,
        VolumeStep(i8),
        SetLocalVolume(u8),
        CycleAudioDevice,
        RestoreResolution,
        MatchLocalResolution,
        SetResolution(u16, u16),
        TogglePassthrough,
        ToggleRelativeMouse,
        ToggleMic,
        ToggleShortcuts,
        SendClipboard,
        TogglePrivacyCurtain,
        CancelFileTransfer,
        RemoteAction(RemoteSystemAction),
        Disconnect,
    }

    /// Compact active file-transfer progress state displayed in the HUD's dynamic progress strip.
    #[derive(Debug, Clone, PartialEq)]
    pub struct HudFileTransferProgress {
        pub file_name: String,
        pub is_upload: bool,
        pub progress_pct: u8,
        pub speed_mbps: f64,
    }

    /// Distinguishes why the live stream differs from native physical display dimensions or uses GDI capture
    /// so the HUD never misleads users with `ARS 50%` on healthy 1ms LAN or GDI fallback sessions.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum StreamScaleReason {
        #[default]
        None,
        /// Genuine weak-link Adaptive Resolution Scaling.
        NetworkArs,
        /// Host is running Tier-3 GDI fallback capture (100% native or >4K capped).
        GdiFallback,
        /// User explicitly selected a resolution degraded to GPU scaling.
        ManualGpuScale,
    }

    #[derive(Debug, Clone)]
    pub struct HudTelemetry {
        pub route_label: String,
        pub rtt_ms: f64,
        pub fps: f64,
        pub bitrate_kbps: u32,
        pub is_fullscreen: bool,
        pub host_muted: bool,
        pub local_volume_pct: u8,
        pub audio_device_label: String,
        pub stream_width: u16,
        pub stream_height: u16,
        pub ars_scale_pct: u8,
        pub scale_reason: StreamScaleReason,
        pub passthrough_active: bool,
        pub relative_mouse_active: bool,
        pub mic_active: bool,
        pub resolution_overridden: bool,
        pub loss_permille: u16,
        pub nack_recovered: u64,
        pub fec_recovered: u64,
        pub codec_name: String,
        pub capture_backend_tag: String,
        pub rx_bitrate_kbps: u32,
        pub privacy_curtain_active: bool,
        pub file_transfer: Option<HudFileTransferProgress>,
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
                local_volume_pct: 100,
                audio_device_label: "默认输出".to_string(),
                stream_width: 0,
                stream_height: 0,
                ars_scale_pct: 100,
                scale_reason: StreamScaleReason::None,
                passthrough_active: false,
                relative_mouse_active: false,
                mic_active: false,
                resolution_overridden: false,
                loss_permille: 0,
                nack_recovered: 0,
                fec_recovered: 0,
                codec_name: "HEVC".to_string(),
                capture_backend_tag: "DXGI零拷贝".to_string(),
                rx_bitrate_kbps: 0,
                privacy_curtain_active: false,
                file_transfer: None,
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
        displays: Vec<DisplayInfo>,
        active_display_index: u8,
        buttons: Vec<HudButton>,
        hover_idx: Option<usize>,
        drag_offset_x: i32,
        dragging: bool,
        drag_moved: bool,
        drag_start_screen_x: i32,
        drag_start_offset_x: i32,
        position_dirty: bool,
        toast_text: Option<String>,
        toast_until: Option<Instant>,
        hotkey_conflict_summary: Option<String>,
        hotkey_hints: HudHotkeyHints,
        dpi_scale: f32,
        font_regular: HFONT,
        font_small: HFONT,
    }

    #[inline]
    fn dp(scale: f32, px: i32) -> i32 {
        ((px as f32) * scale).round() as i32
    }

    pub(crate) fn is_scale_warning(telemetry: &HudTelemetry) -> bool {
        matches!(
            telemetry.scale_reason,
            StreamScaleReason::NetworkArs | StreamScaleReason::GdiFallback
        ) && telemetry.ars_scale_pct < 100
    }

    pub(crate) fn format_collapsed_telemetry_pill(telemetry: &HudTelemetry) -> String {
        match telemetry.scale_reason {
            StreamScaleReason::NetworkArs if telemetry.ars_scale_pct < 100 => {
                if telemetry.is_fullscreen {
                    format!(
                        "全屏 · ARS {}% · {:.0}fps ▾",
                        telemetry.ars_scale_pct, telemetry.fps
                    )
                } else {
                    format!(
                        "SilkWarp · ARS {}% · {:.0}ms ▾",
                        telemetry.ars_scale_pct, telemetry.rtt_ms
                    )
                }
            }
            StreamScaleReason::GdiFallback => {
                if telemetry.ars_scale_pct < 100 {
                    if telemetry.is_fullscreen {
                        format!(
                            "全屏 · GDI {}% · {:.0}fps ▾",
                            telemetry.ars_scale_pct, telemetry.fps
                        )
                    } else {
                        format!(
                            "SilkWarp · GDI {}% · {:.0}ms ▾",
                            telemetry.ars_scale_pct, telemetry.rtt_ms
                        )
                    }
                } else if telemetry.is_fullscreen {
                    format!("全屏 · GDI · {:.0}fps ▾", telemetry.fps)
                } else {
                    format!("SilkWarp · GDI · {:.0}ms ▾", telemetry.rtt_ms)
                }
            }
            StreamScaleReason::None | StreamScaleReason::ManualGpuScale | StreamScaleReason::NetworkArs => {
                if telemetry.is_fullscreen {
                    format!(
                        "全屏工具条 · {:.0}ms · {:.0}fps ▾",
                        telemetry.rtt_ms, telemetry.fps
                    )
                } else {
                    format!(
                        "SilkWarp · {} · {:.0}ms ▾",
                        telemetry.route_label, telemetry.rtt_ms
                    )
                }
            }
        }
    }

    pub(crate) fn format_expanded_telemetry_stat(telemetry: &HudTelemetry) -> String {
        match telemetry.scale_reason {
            StreamScaleReason::NetworkArs if telemetry.ars_scale_pct < 100 => {
                format!(
                    "ARS {}% · {:.0}ms · {:.0}fps",
                    telemetry.ars_scale_pct, telemetry.rtt_ms, telemetry.fps
                )
            }
            StreamScaleReason::GdiFallback => {
                if telemetry.ars_scale_pct < 100 {
                    format!(
                        "GDI {}% · {:.0}ms · {:.0}fps",
                        telemetry.ars_scale_pct, telemetry.rtt_ms, telemetry.fps
                    )
                } else {
                    format!(
                        "GDI原生 · {:.0}ms · {:.0}fps",
                        telemetry.rtt_ms, telemetry.fps
                    )
                }
            }
            StreamScaleReason::None | StreamScaleReason::ManualGpuScale | StreamScaleReason::NetworkArs => {
                format!(
                    "{} · {:.0}ms · {:.0}fps",
                    telemetry.route_label, telemetry.rtt_ms, telemetry.fps
                )
            }
        }
    }

    pub(crate) fn collapsed_pill_width(passthrough_active: bool, hints: &HudHotkeyHints) -> i32 {
        if passthrough_active
            && hints
                .toggle_passthrough
                .as_deref()
                .is_some_and(|c| c.len() > 14)
        {
            PILL_W_WIDE
        } else {
            PILL_W
        }
    }

    pub(crate) fn format_collapsed_passthrough_pill(hints: &HudHotkeyHints) -> String {
        match hints.toggle_passthrough.as_deref() {
            Some(combo) if !combo.trim().is_empty() && combo.len() <= 14 => {
                format!("⚡ 透传中 · {combo} 退出 ▾")
            }
            Some(combo) if !combo.trim().is_empty() => {
                format!("⚡ 透传 · {combo} ▾")
            }
            _ => "⚡ 透传中 · 点此展开退出 ▾".to_string(),
        }
    }

    pub(crate) fn format_drawer_passthrough_button(
        passthrough_active: bool,
        hints: &HudHotkeyHints,
    ) -> String {
        if passthrough_active {
            "⚡ 透传中 · 点此退出".to_string()
        } else if let Some(combo) = hints
            .toggle_passthrough
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            format!("⌨ 全键透传 ({})", truncate_hud_label(combo, 18))
        } else {
            "⌨ 全键透传 (仅工具条)".to_string()
        }
    }

    pub(crate) fn format_collapsed_relative_mouse_pill(hints: &HudHotkeyHints) -> String {
        match hints
            .toggle_relative_mouse
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            Some(combo) if combo.len() <= 14 => format!("🎯 相对锁定 · {combo} 释放 ▾"),
            Some(combo) => format!("🎯 相对锁定 · {} ▾", truncate_hud_label(combo, 14)),
            None => "🎯 相对锁定 · Alt+Tab 释放 ▾".to_string(),
        }
    }

    pub(crate) fn format_drawer_relative_mouse_button(
        active: bool,
        hints: &HudHotkeyHints,
    ) -> String {
        if active {
            "🎯 锁定中 · 释放".to_string()
        } else if let Some(combo) = hints
            .toggle_relative_mouse
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            format!("🎯 相对鼠标 ({})", truncate_hud_label(combo, 12))
        } else {
            "🎯 相对鼠标".to_string()
        }
    }

    pub(crate) fn format_drawer_hint_line(
        stream_w: u16,
        stream_h: u16,
        hints: &HudHotkeyHints,
    ) -> String {
        let res_part = match hints
            .cycle_resolution
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            Some(c) => format!("{c} 切分辨率"),
            None => "工具条切分辨率".to_string(),
        };
        let pt_part = match hints
            .toggle_passthrough
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            Some(c) => format!("{c} 全键透传"),
            None => "工具条切透传".to_string(),
        };
        if stream_w > 0 && stream_h > 0 {
            format!("当前 {stream_w}×{stream_h} · {res_part} · {pt_part} · 裸 F5-F9 已透传远端")
        } else {
            format!("{res_part} · {pt_part} · 裸 F5-F9 已透传远端")
        }
    }

    pub(crate) fn format_drawer_conflict_line(summary: &str) -> String {
        format!("⚠ 冲突键：{summary}（已被本机其他软件占用，可在控制台修改或用工具条）")
    }

    /// Formats the real-time diagnostic strip inside the HUD drawer (`Row 4`, y = 168..190).
    pub(crate) fn format_drawer_diag_line(t: &HudTelemetry) -> String {
        let codec = if t.codec_name.trim().is_empty() {
            "HEVC"
        } else {
            t.codec_name.trim()
        };
        let backend = if t.capture_backend_tag.trim().is_empty() {
            "DXGI零拷贝"
        } else {
            t.capture_backend_tag.trim()
        };
        let loss_pct = f64::from(t.loss_permille.min(1000)) / 10.0;
        let mbps = f64::from(t.rx_bitrate_kbps) / 1000.0;
        let curtain_tag = if t.privacy_curtain_active {
            " · 🛡防窥中"
        } else {
            ""
        };
        let mic_tag = if t.mic_active {
            " · 🎙开麦"
        } else {
            ""
        };
        format!(
            "{codec} · {backend} · 丢包 {loss_pct:.1}% · FEC/NACK自愈 {}/{} · 实收 {mbps:.1} Mbps{curtain_tag}{mic_tag}",
            t.fec_recovered, t.nack_recovered
        )
    }

    /// Computes exact logical HUD height for collapsed, expanded bar, expanded drawer, conflict, and transfer states.
    pub(crate) fn compute_hud_height(
        expanded: bool,
        shortcuts_open: bool,
        has_conflict: bool,
        has_transfer: bool,
    ) -> i32 {
        if !expanded {
            return PILL_H;
        }
        let base_h = if shortcuts_open {
            if has_conflict {
                BAR_WITH_SHORTCUTS_CONFLICT_H
            } else {
                BAR_WITH_SHORTCUTS_H
            }
        } else {
            BAR_H
        };
        if has_transfer {
            base_h + TRANSFER_STRIP_H
        } else {
            base_h
        }
    }

    /// Logical Y origin of the dynamic file-transfer strip when `expanded && has_transfer`.
    pub(crate) fn transfer_strip_top_logical(shortcuts_open: bool, has_conflict: bool) -> i32 {
        if shortcuts_open {
            if has_conflict {
                BAR_WITH_SHORTCUTS_CONFLICT_H
            } else {
                BAR_WITH_SHORTCUTS_H
            }
        } else {
            BAR_H
        }
    }

    fn effective_collapsed_pill_width(telemetry: &HudTelemetry, hints: &HudHotkeyHints) -> i32 {
        if telemetry.relative_mouse_active {
            PILL_W_REL_MOUSE
        } else if telemetry.file_transfer.is_some() {
            PILL_W_WIDE
        } else {
            collapsed_pill_width(telemetry.passthrough_active, hints)
        }
    }

    /// Truncates a UTF-8 device label by visual width units (CJK = 2, ASCII = 1) so it fits cleanly inside HUD buttons.
    pub(crate) fn truncate_hud_label(raw: &str, max_units: usize) -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return "默认输出".to_string();
        }
        let mut units = 0usize;
        let mut out = String::with_capacity(trimmed.len());
        for ch in trimmed.chars() {
            let w = if ch.is_ascii() { 1 } else { 2 };
            if units + w > max_units {
                out.push('…');
                return out;
            }
            units += w;
            out.push(ch);
        }
        out
    }

    pub(crate) fn switch_monitor_button_label(displays: &[DisplayInfo], active_index: u8) -> String {
        if displays.len() > 1 {
            let active_pos = displays
                .iter()
                .position(|d| d.index == active_index)
                .map(|i| i + 1)
                .unwrap_or(usize::from(active_index) + 1);
            format!("屏{}/{}", active_pos, displays.len())
        } else {
            "切屏".to_string()
        }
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

    fn active_toast(st: &HudRuntimeState) -> Option<&str> {
        if let (Some(txt), Some(until)) = (&st.toast_text, st.toast_until) {
            if Instant::now() < until {
                return Some(txt.as_str());
            }
        }
        None
    }

    fn rebuild_buttons(st: &mut HudRuntimeState) {
        st.buttons.clear();
        let sc = st.dpi_scale;
        if !st.expanded {
            let pill_w = effective_collapsed_pill_width(&st.telemetry, &st.hotkey_hints);
            st.buttons.push(HudButton {
                rect: RECT {
                    left: 0,
                    top: 0,
                    right: dp(sc, pill_w),
                    bottom: dp(sc, PILL_H),
                },
                label: String::new(),
                action: HudAction::Expand,
                accent: ButtonAccent::Normal,
            });
            return;
        }

        // Top action row aligned cleanly to the right of the draggable telemetry area (x = 248..808 logical)
        let top = dp(sc, 7);
        let bottom = dp(sc, 37);
        let mut x = dp(sc, 248);
        let gap = dp(sc, 6);
        let mut push_btn = |w_log: i32, label: String, action: HudAction, accent: ButtonAccent| {
            let w = dp(sc, w_log);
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
        push_btn(
            58,
            switch_monitor_button_label(&st.displays, st.active_display_index),
            HudAction::SwitchNextMonitor,
            ButtonAccent::Normal,
        );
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
            88,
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
            let row_top = dp(sc, 50);
            let row_bottom = dp(sc, 82);
            let curtain_label = if st.telemetry.privacy_curtain_active {
                "防窥中"
            } else {
                "防窥黑屏"
            };
            let curtain_accent = if st.telemetry.privacy_curtain_active {
                ButtonAccent::Warning
            } else {
                ButtonAccent::Normal
            };
            let items: [(&str, HudAction, ButtonAccent); 9] = [
                (
                    "显示桌面",
                    HudAction::RemoteAction(RemoteSystemAction::ShowDesktop),
                    ButtonAccent::Normal,
                ),
                (
                    "切换窗口",
                    HudAction::RemoteAction(RemoteSystemAction::AltTab),
                    ButtonAccent::Normal,
                ),
                (
                    "任务管理器",
                    HudAction::RemoteAction(RemoteSystemAction::TaskManager),
                    ButtonAccent::Normal,
                ),
                (
                    "资源管理器",
                    HudAction::RemoteAction(RemoteSystemAction::OpenExplorer),
                    ButtonAccent::Normal,
                ),
                ("发送剪贴板", HudAction::SendClipboard, ButtonAccent::Primary),
                (
                    "⬇ 拉取文件",
                    HudAction::RemoteAction(RemoteSystemAction::PullClipboardFiles),
                    ButtonAccent::Primary,
                ),
                (
                    curtain_label,
                    HudAction::TogglePrivacyCurtain,
                    curtain_accent,
                ),
                (
                    "锁定远程",
                    HudAction::RemoteAction(RemoteSystemAction::LockScreen),
                    ButtonAccent::Warning,
                ),
                (
                    "Ctrl+Alt+Del",
                    HudAction::RemoteAction(RemoteSystemAction::CtrlAltDel),
                    ButtonAccent::Warning,
                ),
            ];
            let pad_x = dp(sc, 12);
            let total_w = dp(sc, BAR_W) - pad_x * 2;
            let item_gap = dp(sc, 6);
            let item_w = (total_w - item_gap * 8) / 9;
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

            // Row 2 (y = 90..122): Left = numbered monitor buttons (屏1..屏4, 282px),
            // Gap = 16px, Right = local audio controls (音量- | 🔊100% | 音量+ | 🎧设备, 494px).
            let row2_top = dp(sc, 90);
            let row2_bottom = dp(sc, 122);
            let mon_w = dp(sc, 66);
            let mon_gap = dp(sc, 6);
            if st.displays.is_empty() {
                st.buttons.push(HudButton {
                    rect: RECT {
                        left: pad_x,
                        top: row2_top,
                        right: pad_x + mon_w,
                        bottom: row2_bottom,
                    },
                    label: "屏1".to_string(),
                    action: HudAction::SelectMonitor(0),
                    accent: ButtonAccent::Primary,
                });
            } else {
                for (slot, disp) in st.displays.iter().take(4).enumerate() {
                    let left = pad_x + (slot as i32) * (mon_w + mon_gap);
                    let is_active = disp.index == st.active_display_index;
                    st.buttons.push(HudButton {
                        rect: RECT {
                            left,
                            top: row2_top,
                            right: left + mon_w,
                            bottom: row2_bottom,
                        },
                        label: format!("屏{}", usize::from(disp.index) + 1),
                        action: HudAction::SelectMonitor(disp.index),
                        accent: if is_active {
                            ButtonAccent::Primary
                        } else {
                            ButtonAccent::Normal
                        },
                    });
                }
            }

            let mut ax = dp(sc, 12 + 282 + 16);
            let agap = dp(sc, 6);
            let mut push_audio_btn =
                |w_log: i32, label: String, action: HudAction, accent: ButtonAccent| {
                    let w = dp(sc, w_log);
                    st.buttons.push(HudButton {
                        rect: RECT {
                            left: ax,
                            top: row2_top,
                            right: ax + w,
                            bottom: row2_bottom,
                        },
                        label,
                        action,
                        accent,
                    });
                    ax += w + agap;
                };
            push_audio_btn(64, "音量 -".into(), HudAction::VolumeStep(-10), ButtonAccent::Normal);
            if st.telemetry.local_volume_pct == 0 {
                push_audio_btn(88, "🔇 0%".into(), HudAction::SetLocalVolume(100), ButtonAccent::Warning);
            } else {
                push_audio_btn(
                    88,
                    format!("🔊 {}%", st.telemetry.local_volume_pct),
                    HudAction::SetLocalVolume(0),
                    ButtonAccent::Normal,
                );
            }
            push_audio_btn(64, "音量 +".into(), HudAction::VolumeStep(10), ButtonAccent::Normal);
            let dev_short = truncate_hud_label(&st.telemetry.audio_device_label, 14);
            push_audio_btn(
                166,
                format!("🎧 {dev_short}"),
                HudAction::CycleAudioDevice,
                ButtonAccent::Normal,
            );
            let (mic_label, mic_accent) = if st.telemetry.mic_active {
                ("🎙 开麦中".to_string(), ButtonAccent::Primary)
            } else {
                ("🎙 闭麦".to_string(), ButtonAccent::Normal)
            };
            push_audio_btn(88, mic_label, HudAction::ToggleMic, mic_accent);

            // Row 3 (y = 130..162): Left = remote resolution controls (416px),
            // Gap = 12px, Middle = relative mouse toggle (164px), Gap = 6px,
            // Right = full-key passthrough toggle (194px). Total = 12 + 416 + 12 + 164 + 6 + 194 + 12 = 816 == BAR_W.
            let row3_top = dp(sc, 130);
            let row3_bottom = dp(sc, 162);
            let mut rx = pad_x;
            let rgap = dp(sc, 6);
            let mut push_res_btn =
                |w_log: i32, label: String, action: HudAction, accent: ButtonAccent| {
                    let w = dp(sc, w_log);
                    st.buttons.push(HudButton {
                        rect: RECT {
                            left: rx,
                            top: row3_top,
                            right: rx + w,
                            bottom: row3_bottom,
                        },
                        label,
                        action,
                        accent,
                    });
                    rx += w + rgap;
                };
            let res_overridden = st.telemetry.resolution_overridden;
            let sw = st.telemetry.stream_width;
            let sh = st.telemetry.stream_height;
            push_res_btn(
                62,
                "原屏".into(),
                HudAction::RestoreResolution,
                if !res_overridden {
                    ButtonAccent::Primary
                } else {
                    ButtonAccent::Normal
                },
            );
            push_res_btn(
                78,
                "匹配本机".into(),
                HudAction::MatchLocalResolution,
                ButtonAccent::Normal,
            );
            for (w_log, label, pw, ph) in [
                (54, "2K", 2560u16, 1440u16),
                (68, "1080P", 1920, 1080),
                (62, "900P", 1600, 900),
                (62, "720P", 1280, 720),
            ] {
                let active = res_overridden && sw == pw && sh == ph;
                push_res_btn(
                    w_log,
                    label.into(),
                    HudAction::SetResolution(pw, ph),
                    if active {
                        ButtonAccent::Primary
                    } else {
                        ButtonAccent::Normal
                    },
                );
            }
            let rel_left = dp(sc, 12 + 416 + 12);
            let rel_w = dp(sc, 164);
            st.buttons.push(HudButton {
                rect: RECT {
                    left: rel_left,
                    top: row3_top,
                    right: rel_left + rel_w,
                    bottom: row3_bottom,
                },
                label: format_drawer_relative_mouse_button(
                    st.telemetry.relative_mouse_active,
                    &st.hotkey_hints,
                ),
                action: HudAction::ToggleRelativeMouse,
                accent: if st.telemetry.relative_mouse_active {
                    ButtonAccent::Warning
                } else {
                    ButtonAccent::Normal
                },
            });
            let pt_left = dp(sc, 12 + 416 + 12 + 164 + 6);
            let pt_w = dp(sc, 194);
            st.buttons.push(HudButton {
                rect: RECT {
                    left: pt_left,
                    top: row3_top,
                    right: pt_left + pt_w,
                    bottom: row3_bottom,
                },
                label: format_drawer_passthrough_button(
                    st.telemetry.passthrough_active,
                    &st.hotkey_hints,
                ),
                action: HudAction::TogglePassthrough,
                accent: if st.telemetry.passthrough_active {
                    ButtonAccent::Warning
                } else {
                    ButtonAccent::Normal
                },
            });
        }

        if st.telemetry.file_transfer.is_some() {
            let strip_top = transfer_strip_top_logical(
                st.shortcuts_open,
                st.hotkey_conflict_summary.is_some(),
            );
            st.buttons.push(HudButton {
                rect: RECT {
                    left: dp(sc, 736),
                    top: dp(sc, strip_top + 3),
                    right: dp(sc, 804),
                    bottom: dp(sc, strip_top + 27),
                },
                label: "取消".to_string(),
                action: HudAction::CancelFileTransfer,
                accent: ButtonAccent::Danger,
            });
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

        render_hud_to_dc(mem_dc, w, h);

        let _ = BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(mem_bmp);
        let _ = DeleteDC(mem_dc);
        let _ = EndPaint(hwnd, &ps);
    }

    unsafe fn render_hud_to_dc(mem_dc: windows::Win32::Graphics::Gdi::HDC, w: i32, h: i32) {
        let rc = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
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
            let toast = active_toast(st);
            let sc = st.dpi_scale;

            if !st.expanded {
                let hovered = st.hover_idx.is_some() || st.dragging;
                let mode_alert =
                    st.telemetry.relative_mouse_active || st.telemetry.passthrough_active;
                if hovered || mode_alert {
                    let fill_col = if hovered {
                        rgb(30, 41, 59)
                    } else {
                        rgb(28, 25, 23)
                    };
                    let border_col = if mode_alert {
                        rgb(245, 158, 11)
                    } else {
                        rgb(56, 189, 248)
                    };
                    let hb = CreateSolidBrush(fill_col);
                    let hp = CreatePen(PS_SOLID, 1, border_col);
                    let op = SelectObject(mem_dc, hp);
                    let ob = SelectObject(mem_dc, hb);
                    let _ = RoundRect(mem_dc, 0, 0, w, h, dp(sc, 12), dp(sc, 12));
                    SelectObject(mem_dc, ob);
                    SelectObject(mem_dc, op);
                    let _ = DeleteObject(hb);
                    let _ = DeleteObject(hp);
                }

                let dot_color = if toast.is_some() || st.telemetry.file_transfer.is_some() {
                    rgb(56, 189, 248)
                } else if mode_alert
                    || is_scale_warning(&st.telemetry)
                    || st.telemetry.rtt_ms > 60.0
                {
                    rgb(245, 158, 11)
                } else {
                    rgb(16, 185, 129)
                };
                let db = CreateSolidBrush(dot_color);
                let dp_pen = CreatePen(PS_SOLID, 1, dot_color);
                let op = SelectObject(mem_dc, dp_pen);
                let ob = SelectObject(mem_dc, db);
                let _ = RoundRect(
                    mem_dc,
                    dp(sc, 12),
                    dp(sc, 9),
                    dp(sc, 20),
                    dp(sc, 17),
                    dp(sc, 8),
                    dp(sc, 8),
                );
                SelectObject(mem_dc, ob);
                SelectObject(mem_dc, op);
                let _ = DeleteObject(db);
                let _ = DeleteObject(dp_pen);

                let old_font = SelectObject(mem_dc, st.font_small);
                SetTextColor(
                    mem_dc,
                    if toast.is_some() {
                        rgb(125, 211, 252)
                    } else if mode_alert {
                        rgb(251, 191, 36)
                    } else {
                        rgb(226, 232, 240)
                    },
                );
                let pill_txt = if let Some(msg) = toast {
                    msg.to_string()
                } else if st.telemetry.relative_mouse_active {
                    format_collapsed_relative_mouse_pill(&st.hotkey_hints)
                } else if st.telemetry.passthrough_active {
                    format_collapsed_passthrough_pill(&st.hotkey_hints)
                } else if let Some(ft) = &st.telemetry.file_transfer {
                    let arrow = if ft.is_upload { "↑" } else { "↓" };
                    format!(
                        "{arrow} {}% · {:.1} MB/s · 展开 ▾",
                        ft.progress_pct.min(100),
                        ft.speed_mbps.max(0.0)
                    )
                } else {
                    format_collapsed_telemetry_pill(&st.telemetry)
                };
                let mut wide: Vec<u16> = HSTRING::from(&pill_txt).as_wide().to_vec();
                let mut tr = RECT {
                    left: dp(sc, 24),
                    top: 0,
                    right: w - dp(sc, 8),
                    bottom: h,
                };
                DrawTextW(mem_dc, &mut wide, &mut tr, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                SelectObject(mem_dc, old_font);
                return;
            }

            // Expanded bar: subtle 6-dot horizontal drag grip (x = 10..20 logical)
            let grip_brush = CreateSolidBrush(rgb(100, 116, 139));
            let grip_pen = CreatePen(PS_SOLID, 1, rgb(100, 116, 139));
            let op = SelectObject(mem_dc, grip_pen);
            let ob = SelectObject(mem_dc, grip_brush);
            for gy in [15, 21, 27] {
                for gx in [11, 16] {
                    let _ = RoundRect(
                        mem_dc,
                        dp(sc, gx),
                        dp(sc, gy),
                        dp(sc, gx + 2),
                        dp(sc, gy + 2),
                        dp(sc, 2),
                        dp(sc, 2),
                    );
                }
            }
            SelectObject(mem_dc, ob);
            SelectObject(mem_dc, op);
            let _ = DeleteObject(grip_brush);
            let _ = DeleteObject(grip_pen);

            // Live status dot + telemetry OR transient confirmation toast (x = 26..242 logical)
            let expanded_mode_alert =
                st.telemetry.relative_mouse_active || st.telemetry.passthrough_active;
            let dot_color = if toast.is_some() {
                rgb(56, 189, 248)
            } else if expanded_mode_alert
                || is_scale_warning(&st.telemetry)
                || st.telemetry.rtt_ms > 60.0
            {
                rgb(245, 158, 11)
            } else {
                rgb(16, 185, 129)
            };
            let db = CreateSolidBrush(dot_color);
            let dp_pen = CreatePen(PS_SOLID, 1, dot_color);
            let op2 = SelectObject(mem_dc, dp_pen);
            let ob2 = SelectObject(mem_dc, db);
            let _ = RoundRect(
                mem_dc,
                dp(sc, 26),
                dp(sc, 18),
                dp(sc, 34),
                dp(sc, 26),
                dp(sc, 8),
                dp(sc, 8),
            );
            SelectObject(mem_dc, ob2);
            SelectObject(mem_dc, op2);
            let _ = DeleteObject(db);
            let _ = DeleteObject(dp_pen);

            let old_font = SelectObject(mem_dc, st.font_small);
            SetTextColor(
                mem_dc,
                if toast.is_some() {
                    rgb(125, 211, 252)
                } else if expanded_mode_alert {
                    rgb(251, 191, 36)
                } else {
                    rgb(203, 213, 225)
                },
            );
            let stat_str = if let Some(msg) = toast {
                msg.to_string()
            } else if st.telemetry.relative_mouse_active {
                format!(
                    "🎯 相对锁定 · {:.0}ms · {:.0}fps",
                    st.telemetry.rtt_ms, st.telemetry.fps
                )
            } else if st.telemetry.passthrough_active {
                format!(
                    "⚡ 透传中 · {:.0}ms · {:.0}fps",
                    st.telemetry.rtt_ms, st.telemetry.fps
                )
            } else {
                format_expanded_telemetry_stat(&st.telemetry)
            };
            let mut stat_w: Vec<u16> = HSTRING::from(&stat_str).as_wide().to_vec();
            let mut stat_rc = RECT {
                left: dp(sc, 40),
                top: 0,
                right: dp(sc, 242),
                bottom: dp(sc, BAR_H),
            };
            DrawTextW(mem_dc, &mut stat_w, &mut stat_rc, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

            if st.shortcuts_open {
                SelectObject(mem_dc, st.font_small);
                // Row 4 (y = 168..190): Real-time link & pipeline diagnostic strip (dark inset tray)
                let tray_brush = CreateSolidBrush(rgb(9, 15, 28));
                let tray_pen = CreatePen(PS_SOLID, 1, rgb(30, 41, 59));
                let old_tp = SelectObject(mem_dc, tray_pen);
                let old_tb = SelectObject(mem_dc, tray_brush);
                let _ = RoundRect(
                    mem_dc,
                    dp(sc, 12),
                    dp(sc, 168),
                    w - dp(sc, 12),
                    dp(sc, 190),
                    dp(sc, 6),
                    dp(sc, 6),
                );
                SelectObject(mem_dc, old_tb);
                SelectObject(mem_dc, old_tp);
                let _ = DeleteObject(tray_brush);
                let _ = DeleteObject(tray_pen);

                SetTextColor(
                    mem_dc,
                    if st.telemetry.loss_permille >= 30 {
                        rgb(251, 191, 36)
                    } else {
                        rgb(125, 211, 252)
                    },
                );
                let diag = format_drawer_diag_line(&st.telemetry);
                let mut dw: Vec<u16> = HSTRING::from(&diag).as_wide().to_vec();
                let mut drc = RECT {
                    left: dp(sc, 16),
                    top: dp(sc, 168),
                    right: w - dp(sc, 16),
                    bottom: dp(sc, 190),
                };
                DrawTextW(mem_dc, &mut dw, &mut drc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                SetTextColor(mem_dc, rgb(148, 163, 184));
                let hint = format_drawer_hint_line(
                    st.telemetry.stream_width,
                    st.telemetry.stream_height,
                    &st.hotkey_hints,
                );
                let mut hw: Vec<u16> = HSTRING::from(&hint).as_wide().to_vec();
                let mut hrc = RECT {
                    left: dp(sc, 12),
                    top: dp(sc, 194),
                    right: w - dp(sc, 12),
                    bottom: dp(sc, 214),
                };
                DrawTextW(mem_dc, &mut hw, &mut hrc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                if let Some(summary) = st.hotkey_conflict_summary.as_deref() {
                    SetTextColor(mem_dc, rgb(251, 191, 36));
                    let warn_line = format_drawer_conflict_line(summary);
                    let mut ww: Vec<u16> = HSTRING::from(&warn_line).as_wide().to_vec();
                    let mut wrc = RECT {
                        left: dp(sc, 12),
                        top: dp(sc, 216),
                        right: w - dp(sc, 12),
                        bottom: dp(sc, 238),
                    };
                    DrawTextW(mem_dc, &mut ww, &mut wrc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
            }

            // Draw the bottom file-transfer inset tray & progress bar BEFORE interactive buttons
            // so the right-hand "取消" (CancelFileTransfer) button always renders cleanly on top!
            if let Some(ft) = &st.telemetry.file_transfer {
                let strip_top = transfer_strip_top_logical(
                    st.shortcuts_open,
                    st.hotkey_conflict_summary.is_some(),
                );
                // Subtle inset frame for dynamic bottom transfer bar (y = strip_top + 2 .. strip_top + 28)
                let frame_brush = CreateSolidBrush(rgb(9, 15, 28));
                let frame_pen = CreatePen(PS_SOLID, 1, rgb(30, 41, 59));
                let old_fp = SelectObject(mem_dc, frame_pen);
                let old_fb = SelectObject(mem_dc, frame_brush);
                let _ = RoundRect(
                    mem_dc,
                    dp(sc, 12),
                    dp(sc, strip_top + 2),
                    w - dp(sc, 12),
                    dp(sc, strip_top + 28),
                    dp(sc, 6),
                    dp(sc, 6),
                );
                SelectObject(mem_dc, old_fb);
                SelectObject(mem_dc, old_fp);
                let _ = DeleteObject(frame_brush);
                let _ = DeleteObject(frame_pen);

                SelectObject(mem_dc, st.font_small);
                SetTextColor(mem_dc, rgb(226, 232, 240));
                let dir_prefix = if ft.is_upload { "↑ 上传" } else { "↓ 下载" };
                let left_label = format!(
                    "{dir_prefix} {} · {}% · {:.1} MB/s",
                    truncate_hud_label(&ft.file_name, 16),
                    ft.progress_pct.min(100),
                    ft.speed_mbps.max(0.0)
                );
                let mut nw: Vec<u16> = HSTRING::from(&left_label).as_wide().to_vec();
                let mut nrc = RECT {
                    left: dp(sc, 16),
                    top: dp(sc, strip_top + 2),
                    right: dp(sc, 340),
                    bottom: dp(sc, strip_top + 28),
                };
                DrawTextW(mem_dc, &mut nw, &mut nrc, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

                // Center blue progress bar (x = 348..728 logical, height 10dp, vertically centered)
                let track_left = dp(sc, 348);
                let track_right = dp(sc, 728);
                let track_top = dp(sc, strip_top + 10);
                let track_bottom = dp(sc, strip_top + 20);
                let track_brush = CreateSolidBrush(rgb(30, 41, 59));
                let track_pen = CreatePen(PS_SOLID, 1, rgb(51, 65, 85));
                let old_p = SelectObject(mem_dc, track_pen);
                let old_b = SelectObject(mem_dc, track_brush);
                let _ = RoundRect(
                    mem_dc,
                    track_left,
                    track_top,
                    track_right,
                    track_bottom,
                    dp(sc, 5),
                    dp(sc, 5),
                );
                SelectObject(mem_dc, old_b);
                SelectObject(mem_dc, old_p);
                let _ = DeleteObject(track_brush);
                let _ = DeleteObject(track_pen);

                let pct = i32::from(ft.progress_pct.min(100));
                let fill_w = ((track_right - track_left) * pct) / 100;
                if fill_w > 0 {
                    let fill_col = rgb(14, 165, 233);
                    let fill_brush = CreateSolidBrush(fill_col);
                    let fill_pen = CreatePen(PS_SOLID, 1, fill_col);
                    let old_p2 = SelectObject(mem_dc, fill_pen);
                    let old_b2 = SelectObject(mem_dc, fill_brush);
                    let _ = RoundRect(
                        mem_dc,
                        track_left,
                        track_top,
                        (track_left + fill_w).min(track_right),
                        track_bottom,
                        dp(sc, 5),
                        dp(sc, 5),
                    );
                    SelectObject(mem_dc, old_b2);
                    SelectObject(mem_dc, old_p2);
                    let _ = DeleteObject(fill_brush);
                    let _ = DeleteObject(fill_pen);
                }
            }

            // Interactive buttons (painted LAST so every button & hover ring sits cleanly above inset trays)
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
                    dp(sc, 8),
                    dp(sc, 8),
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
            SelectObject(mem_dc, old_font);
        });
    }

    unsafe extern "system" fn hud_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_SETCURSOR => {
                let is_drag_zone = HUD_STATE.with(|cell| {
                    let b = cell.borrow();
                    let Some(st) = b.as_ref() else {
                        return false;
                    };
                    if st.dragging {
                        return true;
                    }
                    if st.expanded {
                        let mut pt = POINT::default();
                        if GetCursorPos(&mut pt).is_ok() {
                            let _ = ScreenToClient(hwnd, &mut pt);
                            return pt.x < dp(st.dpi_scale, 244) && pt.y < dp(st.dpi_scale, BAR_H);
                        }
                    }
                    false
                });
                let cur_id = if is_drag_zone { IDC_SIZEWE } else { IDC_HAND };
                if let Ok(cur) = LoadCursorW(None, cur_id) {
                    SetCursor(cur);
                    return LRESULT(1);
                }
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let mut screen_pt = POINT::default();
                let _ = GetCursorPos(&mut screen_pt);
                let mut repaint = false;
                let mut release_stuck_capture = false;
                HUD_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        if st.dragging {
                            // Guard against leaked capture on WS_EX_NOACTIVATE popup if LBUTTON was already released
                            if (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) == 0 {
                                st.dragging = false;
                                st.drag_moved = false;
                                release_stuck_capture = true;
                                return;
                            }
                            let dx = screen_pt.x - st.drag_start_screen_x;
                            if dx.abs() >= 6 {
                                st.drag_moved = true;
                            }
                            if st.drag_moved {
                                st.drag_offset_x = st.drag_start_offset_x + dx;
                                st.position_dirty = true;
                            }
                            return;
                        }
                        let next = hit_test(&st.buttons, x, y);
                        if st.hover_idx != next {
                            st.hover_idx = next;
                            repaint = true;
                        }
                    }
                });
                if release_stuck_capture {
                    let _ = ReleaseCapture();
                }
                if repaint {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                return LRESULT(0);
            }
            WM_LBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let mut screen_pt = POINT::default();
                let _ = GetCursorPos(&mut screen_pt);
                let mut capture = false;
                HUD_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        if !st.expanded {
                            // Collapsed pill supports BOTH click-to-expand AND horizontal drag!
                            st.dragging = true;
                            st.drag_moved = false;
                            st.drag_start_screen_x = screen_pt.x;
                            st.drag_start_offset_x = st.drag_offset_x;
                            capture = true;
                            return;
                        }
                        if let Some(idx) = hit_test(&st.buttons, x, y) {
                            let _ = st.tx.send(st.buttons[idx].action);
                        } else if x < dp(st.dpi_scale, 244) && y < dp(st.dpi_scale, BAR_H) {
                            // Left grip / telemetry strip drags the bar smoothly horizontally!
                            st.dragging = true;
                            st.drag_moved = true;
                            st.drag_start_screen_x = screen_pt.x;
                            st.drag_start_offset_x = st.drag_offset_x;
                            capture = true;
                        }
                    }
                });
                if capture {
                    SetCapture(hwnd);
                }
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                let mut was_dragging = false;
                HUD_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        if st.dragging {
                            was_dragging = true;
                            let trigger_expand = !st.expanded && !st.drag_moved;
                            st.dragging = false;
                            st.drag_moved = false;
                            if trigger_expand {
                                let _ = st.tx.send(HudAction::Expand);
                            }
                        }
                    }
                });
                if was_dragging {
                    let _ = ReleaseCapture();
                }
                return LRESULT(0);
            }
            WM_CAPTURECHANGED | WM_CANCELMODE | WM_RBUTTONDOWN => {
                let mut had_drag = false;
                HUD_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        if st.dragging {
                            had_drag = true;
                            st.dragging = false;
                            st.drag_moved = false;
                        }
                    }
                });
                if had_drag {
                    let _ = ReleaseCapture();
                }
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

    /// Computes pixel-accurate HUD placement anchored strictly inside the owner's client viewport
    /// (given by `ClientToScreen`), clamping user drag offset within horizontal margins so the
    /// floating toolbar never drifts onto unrelated desktop areas or clips off-edge on HiDPI/maximized windows.
    #[allow(clippy::too_many_arguments)]
    fn compute_hud_target_rect(
        client_origin_x: i32,
        client_origin_y: i32,
        client_w: i32,
        client_h: i32,
        hud_w: i32,
        hud_h: i32,
        y_offset: i32,
        drag_offset_x: i32,
        side_margin: i32,
    ) -> (RECT, i32) {
        let usable_w = client_w.max(1);
        let max_offset = ((usable_w - hud_w - side_margin * 2) / 2).max(0);
        let clamped_offset = drag_offset_x.clamp(-max_offset, max_offset);
        let x = client_origin_x + (usable_w - hud_w) / 2 + clamped_offset;
        let max_y_offset = (client_h - hud_h).max(0);
        let y = client_origin_y + y_offset.clamp(0, max_y_offset);
        (
            RECT {
                left: x,
                top: y,
                right: x + hud_w,
                bottom: y + hud_h,
            },
            clamped_offset,
        )
    }

    /// Computes non-topmost owned Z-order arguments for `SetWindowPos`.
    ///
    /// CRITICAL: NEVER passes `HWND_TOPMOST`, and NEVER lifts the HUD above any window covering `owner`!
    /// - When already visible, `SWP_NOZORDER | SWP_NOOWNERZORDER` leaves Z-order untouched so
    ///   periodic telemetry/toast updates NEVER yank the HUD above other apps covering the viewer.
    /// - When transitioning hidden -> visible:
    ///   - If `owner_prev` exists (some window sits above `owner`), insert strictly AFTER `owner_prev`
    ///     (i.e. underneath all covering windows, immediately above `owner` itself).
    ///   - Only when `owner_prev` is `None` (literally zero windows sit above `owner` on the desktop)
    ///     place at `HWND_TOP` so the HUD sits cleanly above `owner`.
    fn hud_z_order_plan(
        becoming_visible: bool,
        owner_prev: Option<HWND>,
    ) -> (Option<HWND>, SET_WINDOW_POS_FLAGS) {
        if !becoming_visible {
            (None, SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE)
        } else if let Some(prev) = owner_prev {
            (
                Some(prev),
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            )
        } else {
            (
                Some(HWND_TOP),
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            )
        }
    }

    /// Walks upward in the Win32 Z-order from `owner`, skipping `hud` itself, to find the window
    /// immediately above `owner` (if any).
    unsafe fn find_window_immediately_above_owner(owner: HWND, hud: HWND) -> Option<HWND> {
        let mut cur = owner;
        for _ in 0..8 {
            match GetWindow(cur, GW_HWNDPREV) {
                Ok(prev) if !prev.0.is_null() => {
                    if prev == hud {
                        cur = prev;
                        continue;
                    }
                    return Some(prev);
                }
                _ => return None,
            }
        }
        None
    }

    pub struct FloatingHudToolbar {
        hwnd: HWND,
        owner: HWND,
        last_rect: RECT,
        visible: bool,
        had_active_toast: bool,
    }

    impl FloatingHudToolbar {
        pub fn new(owner: HWND, tx: Sender<HudAction>, initial: HudTelemetry) -> Result<Self> {
            let dpi_scale = unsafe { (GetDpiForWindow(owner).max(96) as f32 / 96.0).clamp(1.0, 2.5) };
            let (font_regular, font_small) = unsafe {
                let f1 = CreateFontW(
                    -dp(dpi_scale, 14),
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
                    -dp(dpi_scale, 12),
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
                    displays: Vec::new(),
                    active_display_index: 0,
                    buttons: Vec::new(),
                    hover_idx: None,
                    drag_offset_x: 0,
                    dragging: false,
                    drag_moved: false,
                    drag_start_screen_x: 0,
                    drag_start_offset_x: 0,
                    position_dirty: false,
                    toast_text: None,
                    toast_until: None,
                    hotkey_conflict_summary: None,
                    hotkey_hints: HudHotkeyHints::default(),
                    dpi_scale,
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
                    dp(dpi_scale, PILL_W),
                    dp(dpi_scale, PILL_H),
                    owner,
                    None,
                    hinstance,
                    None,
                )
                .context("CreateWindowExW for floating HUD failed")?;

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
                had_active_toast: false,
            };
            hud.sync_to_owner(true);
            Ok(hud)
        }

        pub fn show_toast(&mut self, msg: &str) {
            self.show_toast_for(msg, Duration::from_millis(2200));
        }

        pub fn show_toast_for(&mut self, msg: &str, duration: Duration) {
            HUD_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.toast_text = Some(msg.to_string());
                    st.toast_until = Some(Instant::now() + duration);
                }
            });
            self.had_active_toast = true;
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, false);
            }
        }

        pub fn set_hotkey_conflicts(&mut self, summary: Option<String>) {
            HUD_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.hotkey_conflict_summary = summary.filter(|s| !s.trim().is_empty());
                }
            });
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, false);
            }
            self.sync_to_owner(true);
        }

        pub fn set_hotkey_hints(&mut self, hints: HudHotkeyHints) {
            HUD_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.hotkey_hints = hints;
                    rebuild_buttons(st);
                }
            });
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, false);
            }
            self.sync_to_owner(true);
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

        pub fn set_displays(&mut self, displays: &[DisplayInfo], active_index: u8) {
            HUD_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.displays = displays.to_vec();
                    st.active_display_index = active_index;
                    st.hover_idx = None;
                    rebuild_buttons(st);
                }
            });
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, false);
            }
            self.sync_to_owner(true);
        }

        pub fn update_telemetry(&mut self, telemetry: HudTelemetry) {
            let mut layout_changed = false;
            HUD_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    if st.telemetry.is_fullscreen != telemetry.is_fullscreen
                        || st.telemetry.host_muted != telemetry.host_muted
                        || st.telemetry.bitrate_kbps != telemetry.bitrate_kbps
                        || st.telemetry.local_volume_pct != telemetry.local_volume_pct
                        || st.telemetry.audio_device_label != telemetry.audio_device_label
                        || st.telemetry.passthrough_active != telemetry.passthrough_active
                        || st.telemetry.relative_mouse_active != telemetry.relative_mouse_active
                        || st.telemetry.mic_active != telemetry.mic_active
                        || st.telemetry.resolution_overridden != telemetry.resolution_overridden
                        || st.telemetry.stream_width != telemetry.stream_width
                        || st.telemetry.stream_height != telemetry.stream_height
                        || st.telemetry.privacy_curtain_active != telemetry.privacy_curtain_active
                        || st.telemetry.file_transfer.is_some() != telemetry.file_transfer.is_some()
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

        /// Keeps the floating HUD anchored cleanly along the top edge of the owner viewer window,
        /// honoring user horizontal drag offset and auto-expiring inline confirmation toasts.
        pub fn sync_to_owner(&mut self, force_repaint: bool) {
            unsafe {
                let mut release_stale = false;
                HUD_STATE.with(|c| {
                    if let Some(st) = c.borrow_mut().as_mut() {
                        if st.dragging && (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) == 0 {
                            st.dragging = false;
                            st.drag_moved = false;
                            release_stale = true;
                        }
                    }
                });
                if release_stale {
                    let _ = ReleaseCapture();
                }

                let minimized = IsIconic(self.owner).as_bool();
                let owner_vis = IsWindowVisible(self.owner).as_bool();
                let (is_fs, toast_now, pos_dirty) = HUD_STATE.with(|c| {
                    let mut b = c.borrow_mut();
                    let Some(st) = b.as_mut() else {
                        return (false, false, false);
                    };
                    let dirty = st.position_dirty;
                    st.position_dirty = false;
                    (st.telemetry.is_fullscreen, active_toast(st).is_some(), dirty)
                });
                let toast_expired = self.had_active_toast && !toast_now;
                self.had_active_toast = toast_now;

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
                let mut client_origin = POINT { x: 0, y: 0 };
                if GetClientRect(self.owner, &mut owner_client).is_err()
                    || !ClientToScreen(self.owner, &mut client_origin).as_bool()
                {
                    return;
                }

                let (w, h, y_offset, side_margin, drag_x) = HUD_STATE.with(|cell| {
                    let b = cell.borrow();
                    let Some(st) = b.as_ref() else {
                        return (PILL_W, PILL_H, 6, 8, 0);
                    };
                    let sc = st.dpi_scale;
                    let margin = dp(sc, 8);
                    if !st.expanded {
                        let pill_w =
                            effective_collapsed_pill_width(&st.telemetry, &st.hotkey_hints);
                        (
                            dp(sc, pill_w),
                            dp(sc, PILL_H),
                            if st.telemetry.is_fullscreen { 0 } else { dp(sc, 6) },
                            margin,
                            st.drag_offset_x,
                        )
                    } else {
                        let logical_h = compute_hud_height(
                            true,
                            st.shortcuts_open,
                            st.hotkey_conflict_summary.is_some(),
                            st.telemetry.file_transfer.is_some(),
                        );
                        (
                            dp(sc, BAR_W),
                            dp(sc, logical_h),
                            if st.telemetry.is_fullscreen { dp(sc, 6) } else { dp(sc, 10) },
                            margin,
                            st.drag_offset_x,
                        )
                    }
                });

                let (target, clamped_offset) = compute_hud_target_rect(
                    client_origin.x,
                    client_origin.y,
                    owner_client.right,
                    owner_client.bottom,
                    w,
                    h,
                    y_offset,
                    drag_x,
                    side_margin,
                );
                if clamped_offset != drag_x {
                    HUD_STATE.with(|c| {
                        if let Some(st) = c.borrow_mut().as_mut() {
                            st.drag_offset_x = clamped_offset;
                        }
                    });
                }

                let becoming_visible = !self.visible;
                if becoming_visible || target != self.last_rect || force_repaint || pos_dirty || toast_expired {
                    let owner_prev = if becoming_visible {
                        find_window_immediately_above_owner(self.owner, self.hwnd)
                    } else {
                        None
                    };
                    let (insert_after, swp_flags) = hud_z_order_plan(becoming_visible, owner_prev);
                    let res = SetWindowPos(
                        self.hwnd,
                        insert_after.unwrap_or_default(),
                        target.left,
                        target.top,
                        w,
                        h,
                        swp_flags,
                    );
                    if becoming_visible && res.is_err() {
                        // Guard against TOCTOU if `owner_prev` was destroyed by another process
                        // between `GetWindow` and `SetWindowPos`: re-query and retry once!
                        let retry_prev = find_window_immediately_above_owner(self.owner, self.hwnd);
                        let (retry_after, retry_flags) = hud_z_order_plan(true, retry_prev);
                        let _ = SetWindowPos(
                            self.hwnd,
                            retry_after.unwrap_or_default(),
                            target.left,
                            target.top,
                            w,
                            h,
                            retry_flags,
                        );
                    }
                    self.last_rect = target;
                    self.visible = IsWindowVisible(self.hwnd).as_bool();
                    let _ = InvalidateRect(self.hwnd, None, false);
                }

                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_ok() {
                    // Only treat cursor as hovering our HUD when our HUD is actually the top visible
                    // window under the pointer — never highlight behind another app covering the viewer!
                    let top_under_cursor = WindowFromPoint(pt);
                    let inside = top_under_cursor == self.hwnd
                        && pt.x >= target.left
                        && pt.x < target.right
                        && pt.y >= target.top
                        && pt.y < target.bottom;
                    if !inside {
                        let mut cleared = false;
                        HUD_STATE.with(|cell| {
                            if let Some(st) = cell.borrow_mut().as_mut() {
                                if !st.dragging && st.hover_idx.is_some() {
                                    st.hover_idx = None;
                                    cleared = true;
                                }
                            }
                        });
                        if cleared {
                            let _ = InvalidateRect(self.hwnd, None, false);
                        }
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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn truncate_hud_label_respects_cjk_and_ascii_visual_width() {
            assert_eq!(truncate_hud_label("", 20), "默认输出");
            assert_eq!(truncate_hud_label("   ", 20), "默认输出");
            assert_eq!(truncate_hud_label("Speakers", 20), "Speakers");
            assert_eq!(truncate_hud_label("扬声器 (Realtek)", 22), "扬声器 (Realtek)");
            let long = truncate_hud_label("扬声器 (Realtek High Definition Audio Device)", 18);
            assert!(long.ends_with('…'));
            assert!(long.chars().count() < 20);
        }

        #[test]
        fn hud_z_order_plan_never_lifts_above_covering_windows() {
            // While already visible, Z-order MUST stay untouched so telemetry/toast updates
            // never pull the toolbar above other apps covering the remote viewer.
            let (after_vis, flags_vis) = hud_z_order_plan(false, Some(HWND(0x1234 as _)));
            assert!(after_vis.is_none());
            assert!(flags_vis.contains(SWP_NOZORDER));
            assert!(flags_vis.contains(SWP_NOOWNERZORDER));
            assert!(flags_vis.contains(SWP_NOACTIVATE));
            assert!(!flags_vis.contains(SWP_SHOWWINDOW));

            // When becoming visible while another app (`prev`) covers the owner, insert strictly
            // BELOW `prev` (immediately above owner), NEVER HWND_TOP or HWND_TOPMOST!
            let covering = HWND(0x5678 as _);
            let (after_show, flags_show) = hud_z_order_plan(true, Some(covering));
            assert_eq!(after_show, Some(covering));
            assert!(!flags_show.contains(SWP_NOZORDER));
            assert!(flags_show.contains(SWP_NOOWNERZORDER));
            assert!(flags_show.contains(SWP_NOACTIVATE));
            assert!(flags_show.contains(SWP_SHOWWINDOW));

            // Only when NO window sits above owner (`owner_prev == None`), place cleanly at top of non-topmost band.
            let (after_top, flags_top) = hud_z_order_plan(true, None);
            assert_eq!(after_top, Some(HWND_TOP));
            assert!(flags_top.contains(SWP_SHOWWINDOW));
            assert!(flags_top.contains(SWP_NOACTIVATE));
        }

        #[test]
        fn hud_target_rect_anchors_inside_client_origin_and_clamps_drag() {
            let (r, off) = compute_hud_target_rect(100, 50, 1280, 720, 248, 26, 6, 0, 8);
            assert_eq!(off, 0);
            assert_eq!(r.left, 100 + (1280 - 248) / 2);
            assert_eq!(r.top, 56);
            assert_eq!(r.right - r.left, 248);
            assert_eq!(r.bottom - r.top, 26);

            // Excessive drag right clamps cleanly inside side_margin
            let (r_max, off_max) = compute_hud_target_rect(100, 50, 1280, 720, 248, 26, 6, 9999, 8);
            assert_eq!(r_max.right, 100 + 1280 - 8);
            assert!(off_max > 0);

            // Narrow viewport (< hud_w) never panics or produces reversed bounds
            let (r_narrow, off_narrow) = compute_hud_target_rect(20, 30, 200, 20, 248, 26, 10, 500, 8);
            assert_eq!(off_narrow, 0);
            assert_eq!(r_narrow.top, 30);
            assert_eq!(r_narrow.right - r_narrow.left, 248);

            // Multi-monitor negative-coordinate left secondary display (-1920, -200)
            let (r_neg, off_neg) = compute_hud_target_rect(-1920, -200, 1920, 1080, 816, 68, 0, 0, 8);
            assert_eq!(off_neg, 0);
            assert_eq!(r_neg.left, -1368);
            assert_eq!(r_neg.right, -552);
            assert_eq!(r_neg.top, -200);
            let (r_neg_l, _) = compute_hud_target_rect(-1920, -200, 1920, 1080, 816, 68, 0, -5000, 8);
            assert_eq!(r_neg_l.left, -1912);
            let (r_neg_r, _) = compute_hud_target_rect(-1920, -200, 1920, 1080, 816, 68, 0, 5000, 8);
            assert_eq!(r_neg_r.right, -8);
        }

        #[test]
        fn live_win32_hud_stays_below_covering_window_and_never_topmost() {
            use windows::Win32::UI::WindowsAndMessaging::{
                GetWindowLongW, GWL_EXSTYLE, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
            };
            unsafe extern "system" fn test_wnd_proc(
                hwnd: HWND,
                msg: u32,
                wparam: WPARAM,
                lparam: LPARAM,
            ) -> LRESULT {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            unsafe {
                let hinst = GetModuleHandleW(None).unwrap();
                let cls = w!("SilkWarpHudZOrderTestCls");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(test_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: cls,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let owner = CreateWindowExW(
                    Default::default(),
                    cls,
                    w!("SW Owner Test"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    80,
                    80,
                    640,
                    400,
                    None,
                    None,
                    hinst,
                    None,
                )
                .unwrap();

                let (tx, _rx) = std::sync::mpsc::channel();
                let mut hud = FloatingHudToolbar::new(owner, tx, HudTelemetry::default()).unwrap();

                // Place a foreign non-topmost application window directly ABOVE our remote viewer!
                let covering = CreateWindowExW(
                    Default::default(),
                    cls,
                    w!("Foreign Covering App"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    60,
                    60,
                    700,
                    450,
                    None,
                    None,
                    hinst,
                    None,
                )
                .unwrap();
                let _ = SetWindowPos(
                    covering,
                    HWND_TOP,
                    60,
                    60,
                    700,
                    450,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );

                // Trigger telemetry updates (including dynamic file transfer strip resize!), toast & forced sync while `covering` sits above `owner`
                hud.show_toast("测试提示");
                hud.update_telemetry(HudTelemetry {
                    bitrate_kbps: 8_000,
                    rtt_ms: 42.0,
                    fps: 60.0,
                    privacy_curtain_active: true,
                    file_transfer: Some(HudFileTransferProgress {
                        file_name: "test.zip".to_string(),
                        is_upload: true,
                        progress_pct: 50,
                        speed_mbps: 4.0,
                    }),
                    ..HudTelemetry::default()
                });
                hud.sync_to_owner(true);

                // 1. HUD must NEVER acquire WS_EX_TOPMOST!
                let ex_style = GetWindowLongW(hud.hwnd, GWL_EXSTYLE) as u32;
                assert_eq!(
                    ex_style & WS_EX_TOPMOST.0,
                    0,
                    "floating HUD must NEVER be WS_EX_TOPMOST"
                );

                // 2. Walking downward (GW_HWNDNEXT) from `covering`, we MUST reach `hud.hwnd`
                //    (proving `covering` sits strictly ABOVE `hud.hwnd` in real Win32 Z-order!).
                let mut cursor = covering;
                let mut hud_is_below_covering = false;
                for _ in 0..256 {
                    match GetWindow(cursor, windows::Win32::UI::WindowsAndMessaging::GW_HWNDNEXT) {
                        Ok(next) if !next.0.is_null() => {
                            if next == hud.hwnd {
                                hud_is_below_covering = true;
                                break;
                            }
                            cursor = next;
                        }
                        _ => break,
                    }
                }
                assert!(
                    hud_is_below_covering,
                    "HUD must remain strictly BELOW a covering window after sync_to_owner / telemetry refresh"
                );

                drop(hud);
                let _ = DestroyWindow(covering);
                let _ = DestroyWindow(owner);
            }
        }

        #[test]
        fn switch_monitor_button_label_formats_single_and_multi_displays() {
            assert_eq!(switch_monitor_button_label(&[], 0), "切屏");
            let single = vec![DisplayInfo {
                index: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 60,
                primary: true,
                name: "Primary".into(),
            }];
            assert_eq!(switch_monitor_button_label(&single, 0), "切屏");

            let multi = vec![
                single[0].clone(),
                DisplayInfo {
                    index: 1,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    primary: false,
                    name: "Secondary".into(),
                },
            ];
            assert_eq!(switch_monitor_button_label(&multi, 0), "屏1/2");
            assert_eq!(switch_monitor_button_label(&multi, 1), "屏2/2");
        }

        #[test]
        fn drawer_row1_9_button_geometry_fits_bar_width_without_overflow() {
            let pad_x = 12;
            let item_gap = 6;
            let total_w = BAR_W - pad_x * 2;
            let item_w = (total_w - item_gap * 8) / 9;
            assert_eq!(item_w, 82);
            let mut prev_right = pad_x - item_gap;
            for idx in 0..9 {
                let left = pad_x + idx * (item_w + item_gap);
                let right = left + item_w;
                assert_eq!(left, prev_right + item_gap, "button {idx} spacing mismatch");
                assert!(right <= BAR_W - pad_x, "button {idx} overflows BAR_W");
                prev_right = right;
            }
            assert_eq!(prev_right, 798);
        }

        #[test]
        fn drawer_row2_geometry_fits_bar_width_without_overflow() {
            let pad_x = 12;
            let mon_group = 4 * 66 + 3 * 6; // 282
            let gap = 16;
            let audio_group = 64 + 6 + 88 + 6 + 64 + 6 + 166 + 6 + 88; // 494
            assert_eq!(pad_x + mon_group + gap + audio_group + pad_x, BAR_W);
            assert_eq!(BAR_WITH_SHORTCUTS_H, 220);
            assert_eq!(BAR_WITH_SHORTCUTS_CONFLICT_H, 244);
        }

        #[test]
        fn drawer_row3_resolution_and_passthrough_geometry_fits_bar_width() {
            let pad_x = 12;
            let res_widths = [62, 78, 54, 68, 62, 62];
            let gap = 6;
            let res_group: i32 = res_widths.iter().sum::<i32>() + gap * (res_widths.len() as i32 - 1);
            assert_eq!(res_group, 416);
            let group_gap = 12;
            let rel_mouse_w = 164;
            let passthrough_w = 194;
            assert_eq!(
                pad_x + res_group + group_gap + rel_mouse_w + gap + passthrough_w + pad_x,
                BAR_W
            );
            assert_eq!(BAR_WITH_SHORTCUTS_H, 220);
            assert_eq!(BAR_WITH_SHORTCUTS_CONFLICT_H, 244);
        }

        #[test]
        fn t_hud_01_diagnostic_strip_and_transfer_progress_layout_no_overflow() {
            let t = HudTelemetry {
                route_label: "局域网直连".to_string(),
                codec_name: "HEVC".to_string(),
                capture_backend_tag: "DXGI零拷贝".to_string(),
                stream_width: 2560,
                stream_height: 1440,
                fps: 144.0,
                rx_bitrate_kbps: 18_400,
                loss_permille: 0,
                fec_recovered: 3,
                nack_recovered: 1,
                privacy_curtain_active: true,
                file_transfer: Some(HudFileTransferProgress {
                    file_name: "demo_build_v5.zip".to_string(),
                    is_upload: true,
                    progress_pct: 64,
                    speed_mbps: 12.8,
                }),
                ..HudTelemetry::default()
            };
            assert_eq!(
                format_drawer_diag_line(&t),
                "HEVC · DXGI零拷贝 · 丢包 0.0% · FEC/NACK自愈 3/1 · 实收 18.4 Mbps · 🛡防窥中"
            );

            // Dynamic height matrix across all states
            assert_eq!(compute_hud_height(false, false, false, false), 26);
            assert_eq!(compute_hud_height(true, false, false, false), 44);
            assert_eq!(compute_hud_height(true, false, false, true), 78);
            assert_eq!(compute_hud_height(true, true, false, false), 220);
            assert_eq!(compute_hud_height(true, true, false, true), 254);
            assert_eq!(compute_hud_height(true, true, true, false), 244);
            assert_eq!(compute_hud_height(true, true, true, true), 278);

            // Transfer strip horizontal coordinates sit strictly inside BAR_W (816) with 12dp margins
            const {
                assert!(340 < 348 && 728 < 736 && 804 == BAR_W - 12);
            }
            assert_eq!(transfer_strip_top_logical(false, false), 44);
            assert_eq!(transfer_strip_top_logical(true, false), 220);
            assert_eq!(transfer_strip_top_logical(true, true), 244);
        }

        #[test]
        fn t_rn_02_hud_hotkey_hints_dynamic_labels_and_pill_width() {
            use crate::hotkeys::{HotkeyOverrides, ResolvedHotkeys};

            // 1. Default hints
            let def = HudHotkeyHints::default();
            assert_eq!(collapsed_pill_width(false, &def), PILL_W);
            assert_eq!(collapsed_pill_width(true, &def), PILL_W);
            assert_eq!(
                format_collapsed_passthrough_pill(&def),
                "⚡ 透传中 · Ctrl+Alt+P 退出 ▾"
            );
            assert_eq!(
                format_drawer_passthrough_button(false, &def),
                "⌨ 全键透传 (Ctrl+Alt+P)"
            );
            assert_eq!(
                format_drawer_passthrough_button(true, &def),
                "⚡ 透传中 · 点此退出"
            );
            assert_eq!(
                format_drawer_hint_line(2560, 1440, &def),
                "当前 2560×1440 · Ctrl+Alt+R 切分辨率 · Ctrl+Alt+P 全键透传 · 裸 F5-F9 已透传远端"
            );
            assert_eq!(
                format_drawer_hint_line(0, 0, &def),
                "Ctrl+Alt+R 切分辨率 · Ctrl+Alt+P 全键透传 · 裸 F5-F9 已透传远端"
            );
            assert_eq!(
                format_drawer_conflict_line("Ctrl+Alt+P"),
                "⚠ 冲突键：Ctrl+Alt+P（已被本机其他软件占用，可在控制台修改或用工具条）"
            );

            // 2. Custom long combos -> collapsed pill widens to PILL_W_WIDE (288dp) cleanly
            let mut ov_custom = HotkeyOverrides::default();
            ov_custom
                .overrides
                .insert("toggle_passthrough".to_string(), "Ctrl+Alt+Shift+P".to_string());
            ov_custom
                .overrides
                .insert("cycle_resolution".to_string(), "Ctrl+Alt+Shift+R".to_string());
            let custom = HudHotkeyHints::from_resolved(&ResolvedHotkeys::from_overrides(&ov_custom));
            assert_eq!(collapsed_pill_width(false, &custom), PILL_W);
            assert_eq!(collapsed_pill_width(true, &custom), PILL_W_WIDE);
            assert_eq!(
                format_collapsed_passthrough_pill(&custom),
                "⚡ 透传 · Ctrl+Alt+Shift+P ▾"
            );
            assert_eq!(
                format_drawer_passthrough_button(false, &custom),
                "⌨ 全键透传 (Ctrl+Alt+Shift+P)"
            );
            assert_eq!(
                format_drawer_hint_line(1920, 1080, &custom),
                "当前 1920×1080 · Ctrl+Alt+Shift+R 切分辨率 · Ctrl+Alt+Shift+P 全键透传 · 裸 F5-F9 已透传远端"
            );

            // 3. Disabled shortcuts -> explicit toolbar-only prompts (zero lock-out)
            let mut ov_dis = HotkeyOverrides::default();
            ov_dis
                .overrides
                .insert("toggle_passthrough".to_string(), String::new());
            ov_dis
                .overrides
                .insert("cycle_resolution".to_string(), String::new());
            let dis = HudHotkeyHints::from_resolved(&ResolvedHotkeys::from_overrides(&ov_dis));
            assert_eq!(collapsed_pill_width(true, &dis), PILL_W);
            assert_eq!(
                format_collapsed_passthrough_pill(&dis),
                "⚡ 透传中 · 点此展开退出 ▾"
            );
            assert_eq!(
                format_drawer_passthrough_button(false, &dis),
                "⌨ 全键透传 (仅工具条)"
            );
            assert_eq!(
                format_drawer_hint_line(1920, 1080, &dis),
                "当前 1920×1080 · 工具条切分辨率 · 工具条切透传 · 裸 F5-F9 已透传远端"
            );

            // 4. Extra-long combo truncates cleanly inside button without overflow
            let very_long = HudHotkeyHints {
                toggle_passthrough: Some("Ctrl+Alt+Shift+Backspace".to_string()),
                toggle_relative_mouse: Some("Ctrl+Alt+Shift+G".to_string()),
                cycle_resolution: Some("Ctrl+Alt+R".to_string()),
                toggle_fullscreen: Some("Alt+Enter".to_string()),
            };
            let btn = format_drawer_passthrough_button(false, &very_long);
            assert!(btn.starts_with("⌨ 全键透传 ("));
            assert!(btn.contains('…'));
        }

        #[test]
        fn hud_scale_reason_formats_distinguish_ars_gdi_and_manual_gpu_scale() {
            // 1. None (100%)
            let t_none = HudTelemetry {
                route_label: "局域网直连".to_string(),
                rtt_ms: 1.0,
                fps: 60.0,
                ars_scale_pct: 100,
                scale_reason: StreamScaleReason::None,
                ..HudTelemetry::default()
            };
            assert!(!is_scale_warning(&t_none));
            assert_eq!(format_expanded_telemetry_stat(&t_none), "局域网直连 · 1ms · 60fps");
            assert_eq!(format_collapsed_telemetry_pill(&t_none), "SilkWarp · 局域网直连 · 1ms ▾");

            // 2. ManualGpuScale (<100%) must NEVER show ARS or warning dot
            let t_manual = HudTelemetry {
                route_label: "局域网直连".to_string(),
                rtt_ms: 2.0,
                fps: 60.0,
                ars_scale_pct: 75,
                scale_reason: StreamScaleReason::ManualGpuScale,
                ..HudTelemetry::default()
            };
            assert!(!is_scale_warning(&t_manual));
            assert_eq!(format_expanded_telemetry_stat(&t_manual), "局域网直连 · 2ms · 60fps");
            assert_eq!(format_collapsed_telemetry_pill(&t_manual), "SilkWarp · 局域网直连 · 2ms ▾");

            // 3. NetworkArs (<100%) shows ARS xx% + amber dot
            let t_ars = HudTelemetry {
                route_label: "公网中继".to_string(),
                rtt_ms: 85.0,
                fps: 45.0,
                ars_scale_pct: 75,
                scale_reason: StreamScaleReason::NetworkArs,
                ..HudTelemetry::default()
            };
            assert!(is_scale_warning(&t_ars));
            assert_eq!(format_expanded_telemetry_stat(&t_ars), "ARS 75% · 85ms · 45fps");
            assert_eq!(format_collapsed_telemetry_pill(&t_ars), "SilkWarp · ARS 75% · 85ms ▾");

            // 4. GdiFallback (100% native 4K) shows GDI原生 + green dot on LAN
            let t_gdi_native = HudTelemetry {
                route_label: "局域网直连".to_string(),
                rtt_ms: 1.0,
                fps: 30.0,
                ars_scale_pct: 100,
                scale_reason: StreamScaleReason::GdiFallback,
                ..HudTelemetry::default()
            };
            assert!(!is_scale_warning(&t_gdi_native));
            assert_eq!(format_expanded_telemetry_stat(&t_gdi_native), "GDI原生 · 1ms · 30fps");
            assert_eq!(format_collapsed_telemetry_pill(&t_gdi_native), "SilkWarp · GDI · 1ms ▾");

            // 5. GdiFallback (<100%, e.g. >4K screen capped to 4K) shows GDI xx% + amber dot (NEVER ARS!)
            let t_gdi_scaled = HudTelemetry {
                route_label: "局域网直连".to_string(),
                rtt_ms: 1.0,
                fps: 25.0,
                ars_scale_pct: 75,
                scale_reason: StreamScaleReason::GdiFallback,
                ..HudTelemetry::default()
            };
            assert!(is_scale_warning(&t_gdi_scaled));
            assert_eq!(format_expanded_telemetry_stat(&t_gdi_scaled), "GDI 75% · 1ms · 25fps");
            assert_eq!(format_collapsed_telemetry_pill(&t_gdi_scaled), "SilkWarp · GDI 75% · 1ms ▾");
        }

        #[test]
        fn file_transfer_cancel_button_paints_visibly_above_transfer_strip_background() {
            use windows::Win32::Graphics::Gdi::{GetPixel, ReleaseDC};
            use windows::Win32::UI::WindowsAndMessaging::{WS_OVERLAPPEDWINDOW, WS_VISIBLE};
            unsafe extern "system" fn test_wnd_proc(
                hwnd: HWND,
                msg: u32,
                wparam: WPARAM,
                lparam: LPARAM,
            ) -> LRESULT {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            unsafe {
                let hinst = GetModuleHandleW(None).unwrap();
                let cls = w!("SilkWarpHudTransferBtnPaintTestCls");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(test_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: cls,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let owner = CreateWindowExW(
                    Default::default(),
                    cls,
                    w!("SW Transfer Paint Test"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    40,
                    40,
                    960,
                    500,
                    None,
                    None,
                    hinst,
                    None,
                )
                .unwrap();

                let (tx, _rx) = std::sync::mpsc::channel();
                let mut hud = FloatingHudToolbar::new(owner, tx, HudTelemetry::default()).unwrap();
                hud.set_expanded(true);
                hud.update_telemetry(HudTelemetry {
                    file_transfer: Some(HudFileTransferProgress {
                        file_name: "demo.zip".to_string(),
                        is_upload: true,
                        progress_pct: 52,
                        speed_mbps: 18.4,
                    }),
                    ..HudTelemetry::default()
                });
                hud.sync_to_owner(true);

                // Render HUD directly into an offscreen memory DC so pixel verification is 100%
                // deterministic even on headless CI runners without a DWM desktop compositor!
                let cancel_rect = HUD_STATE.with(|cell| {
                    cell.borrow().as_ref().and_then(|st| {
                        st.buttons
                            .iter()
                            .find(|b| b.action == HudAction::CancelFileTransfer)
                            .map(|b| b.rect)
                    })
                });
                let rc = cancel_rect.expect("CancelFileTransfer button must be present");
                let sample_x = rc.left + 4;
                let sample_y = rc.top + 4;

                let screen_dc = windows::Win32::Graphics::Gdi::GetDC(HWND::default());
                let mem_dc = CreateCompatibleDC(screen_dc);
                let mut client_rc = RECT::default();
                let _ = GetClientRect(hud.hwnd, &mut client_rc);
                let bmp_w = (client_rc.right - client_rc.left).max(1);
                let bmp_h = (client_rc.bottom - client_rc.top).max(1);
                let mem_bmp = CreateCompatibleBitmap(screen_dc, bmp_w, bmp_h);
                let old_bmp = SelectObject(mem_dc, mem_bmp);
                render_hud_to_dc(mem_dc, bmp_w, bmp_h);
                let px_raw = GetPixel(mem_dc, sample_x, sample_y).0;
                SelectObject(mem_dc, old_bmp);
                let _ = DeleteObject(mem_bmp);
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(HWND::default(), screen_dc);
                assert_ne!(px_raw, u32::MAX, "offscreen GetPixel must succeed");
                let r = px_raw & 0xFF;
                let g = (px_raw >> 8) & 0xFF;
                let b = (px_raw >> 16) & 0xFF;
                // Background tray is rgb(9,15,28) (b > r); Danger button fill is rgb(127,29,29) (r >> b)!
                assert!(
                    r >= 90 && r > b.saturating_add(40),
                    "CancelFileTransfer button interior must render Danger red above transfer tray, got rgb({r},{g},{b})"
                );

                drop(hud);
                let _ = DestroyWindow(owner);
            }
        }

        #[test]
        fn hud_row2_row3_816dp_no_overlap_and_offscreen_button_layer_order() {
            use windows::Win32::Graphics::Gdi::{GetPixel, ReleaseDC};
            use windows::Win32::UI::WindowsAndMessaging::{WS_OVERLAPPEDWINDOW, WS_VISIBLE};
            unsafe extern "system" fn test_wnd_proc(
                hwnd: HWND,
                msg: u32,
                wparam: WPARAM,
                lparam: LPARAM,
            ) -> LRESULT {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            // Verify pill width & labels for relative mouse & mic diagnostic strip
            let hints = HudHotkeyHints::default();
            let t_rel = HudTelemetry {
                relative_mouse_active: true,
                mic_active: true,
                codec_name: "AV1 4:4:4".to_string(),
                ..HudTelemetry::default()
            };
            assert_eq!(effective_collapsed_pill_width(&t_rel, &hints), PILL_W_REL_MOUSE);
            assert!(format_collapsed_relative_mouse_pill(&hints).contains("Ctrl+Alt+G"));
            assert_eq!(format_drawer_relative_mouse_button(true, &hints), "🎯 锁定中 · 释放");
            assert!(format_drawer_relative_mouse_button(false, &hints).contains("Ctrl+Alt+G"));
            let diag = format_drawer_diag_line(&t_rel);
            assert!(diag.contains("AV1 4:4:4"));
            assert!(diag.contains("🎙开麦"));

            unsafe {
                let hinst = GetModuleHandleW(None).unwrap();
                let cls = w!("SilkWarpHudRow23LayerTestCls");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(test_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: cls,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let owner = CreateWindowExW(
                    Default::default(),
                    cls,
                    w!("SW HUD Row23 Test"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    40,
                    40,
                    960,
                    500,
                    None,
                    None,
                    hinst,
                    None,
                )
                .unwrap();

                let (tx, _rx) = std::sync::mpsc::channel();
                let mut hud = FloatingHudToolbar::new(owner, tx, HudTelemetry::default()).unwrap();
                hud.set_expanded(true);
                hud.toggle_shortcuts();
                hud.update_telemetry(HudTelemetry {
                    relative_mouse_active: true,
                    mic_active: true,
                    ..HudTelemetry::default()
                });
                hud.sync_to_owner(true);

                // Verify zero pairwise overlap across ALL drawer buttons and presence of ToggleMic & ToggleRelativeMouse
                let (buttons, bar_w_px) = HUD_STATE.with(|cell| {
                    let b = cell.borrow();
                    let st = b.as_ref().unwrap();
                    (
                        st.buttons
                            .iter()
                            .map(|btn| (btn.action, btn.rect, btn.label.clone()))
                            .collect::<Vec<_>>(),
                        dp(st.dpi_scale, BAR_W),
                    )
                });
                let mic_rc = buttons
                    .iter()
                    .find(|(a, _, _)| *a == HudAction::ToggleMic)
                    .expect("ToggleMic button must exist")
                    .1;
                let rel_rc = buttons
                    .iter()
                    .find(|(a, _, _)| *a == HudAction::ToggleRelativeMouse)
                    .expect("ToggleRelativeMouse button must exist")
                    .1;
                for (i, (a1, r1, _)) in buttons.iter().enumerate() {
                    assert!(
                        r1.left >= 0 && r1.right <= bar_w_px,
                        "button {a1:?} exceeds BAR_W: {r1:?} vs {bar_w_px}"
                    );
                    for (a2, r2, _) in &buttons[i + 1..] {
                        let overlaps = r1.left < r2.right
                            && r1.right > r2.left
                            && r1.top < r2.bottom
                            && r1.bottom > r2.top;
                        assert!(
                            !overlaps,
                            "HUD buttons {a1:?} ({r1:?}) and {a2:?} ({r2:?}) overlap!"
                        );
                    }
                }

                // Offscreen GDI pixel verification: active ToggleMic (Primary blue) & ToggleRelativeMouse (Warning amber)
                // render strictly above the dark panel background.
                let screen_dc = windows::Win32::Graphics::Gdi::GetDC(HWND::default());
                let mem_dc = CreateCompatibleDC(screen_dc);
                let mut client_rc = RECT::default();
                let _ = GetClientRect(hud.hwnd, &mut client_rc);
                let bmp_w = (client_rc.right - client_rc.left).max(1);
                let bmp_h = (client_rc.bottom - client_rc.top).max(1);
                let mem_bmp = CreateCompatibleBitmap(screen_dc, bmp_w, bmp_h);
                let old_bmp = SelectObject(mem_dc, mem_bmp);
                render_hud_to_dc(mem_dc, bmp_w, bmp_h);
                let mic_px = GetPixel(mem_dc, mic_rc.left + 4, mic_rc.top + 4).0;
                let rel_px = GetPixel(mem_dc, rel_rc.left + 4, rel_rc.top + 4).0;
                SelectObject(mem_dc, old_bmp);
                let _ = DeleteObject(mem_bmp);
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(HWND::default(), screen_dc);

                // Mic active = Primary accent rgb(2, 132, 199) (b > 140)
                let mic_b = (mic_px >> 16) & 0xFF;
                assert!(
                    mic_b >= 140,
                    "active ToggleMic button must paint Primary blue above background, got b={mic_b}"
                );
                // RelativeMouse active = Warning accent rgb(120, 53, 15) (r >= 100 && r > b)
                let rel_r = rel_px & 0xFF;
                let rel_b = (rel_px >> 16) & 0xFF;
                assert!(
                    rel_r >= 100 && rel_r > rel_b.saturating_add(50),
                    "active ToggleRelativeMouse button must paint Warning amber above background, got r={rel_r}, b={rel_b}"
                );

                drop(hud);
                let _ = DestroyWindow(owner);
            }
        }
    }
}

#[cfg(windows)]
pub use win_hud::{
    FloatingHudToolbar, HudAction, HudFileTransferProgress, HudHotkeyHints, HudTelemetry,
    StreamScaleReason,
};
