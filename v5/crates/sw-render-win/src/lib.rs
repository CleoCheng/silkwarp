//! Single-process Windows Direct3D11 Flip-Model native viewer window with
//! 0ms hardware `HCURSOR`, live no-restart bitrate hotkeys, and zero-overhead
//! D3D11 VideoProcessor NV12 -> BGRA presentation.

pub mod hotkeys;
pub mod hud_toolbar;
pub mod native_cursor;

#[cfg(windows)]
mod win_impl {
    use crate::hotkeys::{
        HotkeyAction, ResolvedHotkeys, HK_MOD_ALT, HK_MOD_CONTROL, HK_MOD_SHIFT,
    };
    use crate::hud_toolbar::{FloatingHudToolbar, HudAction, HudHotkeyHints, HudTelemetry};
    use crate::native_cursor::NativeCursorManager;
    use anyhow::{anyhow, Context, Result};
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::Duration;
    use sw_codec_win::{
        create_gpu_texture, upload_ayuv_to_texture_cached, upload_nv12_to_texture_cached,
        ChromaFormat, ColorConversionDirection, DecodedNv12Frame, GpuColorConverter,
    };
    use sw_proto::{cursor::CursorShape, DisplayInfo, InputEvent, RemoteSystemAction};
    use windows::{
        core::{w, Interface, HSTRING},
        Win32::{
            Devices::HumanInterfaceDevice::{HID_USAGE_GENERIC_MOUSE, HID_USAGE_PAGE_GENERIC},
            Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
            Graphics::{
                Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
                Direct3D11::{
                    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
                    ID3D11Texture2D, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                },
                Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE},
                Dxgi::{
                    Common::{
                        DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_FORMAT_NV12, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
                    },
                    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, IDXGISwapChain2,
                    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
                    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
                },
                Gdi::{
                    ClientToScreen, GetMonitorInfoW, MonitorFromWindow, ScreenToClient,
                    MONITORINFO, MONITOR_DEFAULTTONEAREST,
                },
            },
            System::{LibraryLoader::GetModuleHandleW, Threading::WaitForSingleObject},
            UI::{
                HiDpi::{
                    GetDpiForSystem, SetProcessDpiAwarenessContext,
                    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                },
                Input::{
                    GetRawInputData, RegisterRawInputDevices,
                    KeyboardAndMouse::{GetKeyState, SetFocus, VK_CONTROL, VK_MENU, VK_SHIFT},
                    HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
                    RAWMOUSE, RIDEV_REMOVE, RID_INPUT, RIM_TYPEMOUSE,
                },
                Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP},
                WindowsAndMessaging::{
                    ChangeWindowMessageFilterEx, ClipCursor, CreateIconFromResourceEx,
                    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetCursorPos,
                    GetForegroundWindow, GetSystemMetrics, GetWindowLongW, GetWindowPlacement,
                    IsIconic, LoadCursorW, PeekMessageW, PostQuitMessage, RegisterClassW,
                    SendMessageW, SetCursor, SetCursorPos, SetForegroundWindow, SetWindowLongW,
                    SetWindowPlacement, SetWindowPos, SetWindowTextW, ShowCursor, ShowWindow,
                    TranslateMessage, WindowFromPoint, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT,
                    GWL_STYLE, HCURSOR, HICON, HTCLIENT, HWND_TOP, ICON_BIG, ICON_SMALL, IDC_ARROW,
                    LR_DEFAULTCOLOR, MSG, MSGFLT_ALLOW, PM_REMOVE, SC_KEYMENU, SIZE_MINIMIZED,
                    SM_CXSCREEN, SM_CYSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
                    SWP_NOSIZE, SWP_NOZORDER, SW_SHOW, WA_INACTIVE, WINDOWPLACEMENT, WM_ACTIVATE,
                    WM_CANCELMODE, WM_CAPTURECHANGED, WM_CLOSE, WM_CONTEXTMENU, WM_COPYDATA,
                    WM_DESTROY, WM_DPICHANGED, WM_DROPFILES, WM_INPUT, WM_KEYDOWN, WM_KEYUP,
                    WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
                    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP,
                    WM_SETCURSOR, WM_SETICON, WM_SIZE, WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_SYSKEYUP,
                    WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
                },
            },
        },
    };

    /// Undocumented Win32 Shell message needed alongside `WM_DROPFILES` & `WM_COPYDATA`
    /// so an elevated viewer still accepts Explorer drag-and-drop across UIPI boundaries.
    const WM_COPYGLOBALDATA: u32 = 0x0049;

    #[derive(Debug, Clone)]
    pub enum ViewerEvent {
        Input(InputEvent),
        /// Live no-restart bitrate switch triggered by Ctrl+Alt+1..4 or floating HUD.
        LiveBitrateKbps(u32),
        /// Toggle host speaker mute (Ctrl+Alt+M / HUD).
        ToggleHostMute,
        /// Switch next remote monitor (Ctrl+Alt+S / HUD).
        SwitchNextMonitor,
        /// Switch directly to numbered remote monitor `0..=3` (Ctrl+Alt+F1..F4).
        SelectMonitor(u8),
        /// Cycle remote display resolution presets (Ctrl+Alt+R).
        CycleResolutionPreset,
        /// Toggle full-key passthrough mode (Ctrl+Alt+P / HUD).
        TogglePassthrough,
        /// Toggle 3D/game relative mouse mode (Ctrl+Alt+G / HUD).
        ToggleRelativeMouse,
        /// Emitted automatically whenever Windows forces relative mouse release
        /// (`WM_KILLFOCUS` / `WA_INACTIVE` / `SIZE_MINIMIZED` / `WM_CAPTURECHANGED` / `WM_CANCELMODE`).
        RelativeMouseReleasedByOs,
        /// Toggle UU-style borderless fullscreen (default Alt+Enter / HUD, customizable).
        ToggleFullscreen,
        /// Toggle floating HUD toolbar expansion (Ctrl+Alt+T).
        ToggleHud,
        /// Send a remote system shortcut (Win+D, Alt+Tab, TaskManager, Win+E, LockScreen).
        RemoteAction(RemoteSystemAction),
        /// Files dropped onto the viewer window via Windows Explorer drag-and-drop.
        DropFiles(Vec<PathBuf>),
        Closed,
    }

    struct WindowState {
        tx: Sender<ViewerEvent>,
        cursor: NativeCursorManager,
        video_rect: Option<RECT>,
        passthrough_mode: bool,
        relative_mouse_mode: bool,
        cursor_hidden_by_rel: bool,
        hotkeys: ResolvedHotkeys,
    }

    /// Emergency global cursor unclip callable from panic hooks and drop guards on any thread.
    pub fn emergency_release_cursor_clip() {
        unsafe {
            let _ = ClipCursor(None);
        }
    }

    /// Extracts relative `(dx, dy)` mouse deltas from a Win64 ABI-aligned `RAWINPUT` struct,
    /// rejecting non-mouse devices, absolute tablet/touch flags (`MOUSE_MOVE_ABSOLUTE`), and zero-delta events.
    pub(crate) fn extract_raw_mouse_delta(raw: &RAWINPUT) -> Option<(i16, i16)> {
        if raw.header.dwType != RIM_TYPEMOUSE.0 {
            return None;
        }
        let mouse = unsafe { raw.data.mouse };
        if (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0) != 0 {
            return None;
        }
        if mouse.lLastX == 0 && mouse.lLastY == 0 {
            return None;
        }
        let dx = mouse
            .lLastX
            .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let dy = mouse
            .lLastY
            .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        Some((dx, dy))
    }

    /// Pure-Rust anti-lockout state machine modeling every relative-mouse transition and verifying
    /// balanced `ShowCursor(false)` / `ShowCursor(true)` counts and unconditional `ClipCursor(None)`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[allow(dead_code)]
    pub(crate) enum RelativeMouseReleaseReason {
        HotkeyToggle,
        HudButtonToggle,
        WmKillFocus,
        WmActivateInactive,
        WmSizeMinimized,
        WmCaptureChanged,
        WmCancelMode,
        WmClose,
        WmDestroy,
        ExitFullscreen,
        WindowDrop,
        PanicHook,
    }

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    #[allow(dead_code)]
    pub(crate) struct RelativeMouseStateMachine {
        pub active: bool,
        pub clip_active: bool,
        pub cursor_hidden: bool,
        pub show_cursor_balance: i32,
        pub unclip_calls: u32,
    }

    #[allow(dead_code)]
    impl RelativeMouseStateMachine {
        /// Models foreground + iconic guard before `RegisterRawInputDevices` / `ClipCursor` / `ShowCursor(false)`.
        /// A minimized or non-foreground window MUST be rejected with zero clip/cursor side effects
        /// so `WM_KILLFOCUS` / `WA_INACTIVE` / `Ctrl+Alt+G` escape guarantees always hold.
        pub fn enter_checked(&mut self, is_iconic: bool, is_foreground: bool, clip_ok: bool) -> bool {
            if is_iconic || !is_foreground {
                return false;
            }
            if !clip_ok {
                self.unclip_calls += 1;
                return false;
            }
            self.active = true;
            self.clip_active = true;
            if !self.cursor_hidden {
                self.cursor_hidden = true;
                self.show_cursor_balance -= 1;
            }
            true
        }

        pub fn enter(&mut self, clip_ok: bool) -> bool {
            self.enter_checked(false, true, clip_ok)
        }

        pub fn force_release(&mut self, _reason: RelativeMouseReleaseReason) -> bool {
            // Unconditionally invoke ClipCursor(None) on EVERY release trigger
            self.unclip_calls += 1;
            self.clip_active = false;
            let was_active = self.active;
            self.active = false;
            if self.cursor_hidden {
                self.cursor_hidden = false;
                self.show_cursor_balance += 1;
            }
            was_active
        }
    }

    fn hotkey_action_to_viewer_event(action: HotkeyAction) -> ViewerEvent {
        match action {
            HotkeyAction::ToggleFullscreen => ViewerEvent::ToggleFullscreen,
            HotkeyAction::ToggleHud => ViewerEvent::ToggleHud,
            HotkeyAction::TogglePassthrough => ViewerEvent::TogglePassthrough,
            HotkeyAction::ToggleRelativeMouse => ViewerEvent::ToggleRelativeMouse,
            HotkeyAction::CycleResolutionPreset => ViewerEvent::CycleResolutionPreset,
            HotkeyAction::SwitchNextMonitor => ViewerEvent::SwitchNextMonitor,
            HotkeyAction::SelectMonitor(idx) => ViewerEvent::SelectMonitor(idx),
            HotkeyAction::LiveBitrateKbps(kbps) => ViewerEvent::LiveBitrateKbps(kbps),
            HotkeyAction::ToggleHostMute => ViewerEvent::ToggleHostMute,
            HotkeyAction::RemoteShowDesktop => {
                ViewerEvent::RemoteAction(RemoteSystemAction::ShowDesktop)
            }
            HotkeyAction::RemoteLockScreen => {
                ViewerEvent::RemoteAction(RemoteSystemAction::LockScreen)
            }
            HotkeyAction::RemoteTaskManager => {
                ViewerEvent::RemoteAction(RemoteSystemAction::TaskManager)
            }
            HotkeyAction::PullClipboardFiles => {
                ViewerEvent::RemoteAction(RemoteSystemAction::PullClipboardFiles)
            }
            HotkeyAction::TogglePrivacyCurtain => {
                ViewerEvent::RemoteAction(RemoteSystemAction::TogglePrivacyCurtain)
            }
            HotkeyAction::DisconnectSession => ViewerEvent::Closed,
        }
    }

    /// Computes whether Alt is genuinely held for a Win32 keyboard message.
    ///
    /// Windows dispatches bare `F10` via `WM_SYSKEYDOWN`/`WM_SYSKEYUP` with `lParam` bit 29
    /// (the Alt context code) set to `0`. Checking bit 29 prevents bare `F10` from being
    /// misclassified as `Alt+F10` when a user binds a shortcut to `Alt+F10`.
    pub(crate) fn effective_alt_down(vk_menu_down: bool, msg: u32, lparam: isize) -> bool {
        let alt_context = ((lparam >> 29) & 1) != 0;
        vk_menu_down || ((msg == WM_SYSKEYDOWN || msg == WM_SYSKEYUP) && alt_context)
    }

    /// Pure data-driven local-hotkey classifier backed by `ResolvedHotkeys`:
    /// 1. The effective `toggle_passthrough` combo ALWAYS intercepts locally (even in passthrough mode)
    ///    when enabled so users can exit passthrough seamlessly.
    /// 2. When `passthrough_mode == true`, every other key passes straight through to the remote host.
    /// 3. Disabled shortcuts (`""`) and bare `F5`..`F9` pass straight through to the remote host.
    #[cfg(test)]
    pub(crate) fn classify_local_hotkey(
        hotkeys: &ResolvedHotkeys,
        vk: u16,
        ctrl_down: bool,
        alt_down: bool,
        shift_down: bool,
        passthrough_mode: bool,
    ) -> Option<ViewerEvent> {
        classify_local_hotkey_with_modes(
            hotkeys,
            vk,
            ctrl_down,
            alt_down,
            shift_down,
            passthrough_mode,
            false,
        )
    }

    pub(crate) fn classify_local_hotkey_with_modes(
        hotkeys: &ResolvedHotkeys,
        vk: u16,
        ctrl_down: bool,
        alt_down: bool,
        shift_down: bool,
        passthrough_mode: bool,
        relative_mouse_mode: bool,
    ) -> Option<ViewerEvent> {
        let mut mods = 0u32;
        if ctrl_down {
            mods |= HK_MOD_CONTROL;
        }
        if alt_down {
            mods |= HK_MOD_ALT;
        }
        if shift_down {
            mods |= HK_MOD_SHIFT;
        }
        hotkeys
            .lookup_with_modes(mods, u32::from(vk), passthrough_mode, relative_mouse_mode)
            .map(hotkey_action_to_viewer_event)
    }

    /// Computes an aspect-ratio-preserving centered destination rect (letterbox/pillarbox) inside `(dst_w, dst_h)`.
    pub(crate) fn compute_aspect_fit_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> RECT {
        let dw = dst_w.max(1) as f64;
        let dh = dst_h.max(1) as f64;
        if src_w == 0 || src_h == 0 {
            return RECT {
                left: 0,
                top: 0,
                right: dst_w.max(1) as i32,
                bottom: dst_h.max(1) as i32,
            };
        }
        let sw = src_w as f64;
        let sh = src_h as f64;
        let src_ar = sw / sh;
        let dst_ar = dw / dh;
        // Within 0.5% aspect difference, fill cleanly to avoid 1px subpixel border slivers.
        if ((src_ar - dst_ar) / dst_ar).abs() < 0.005 {
            return RECT {
                left: 0,
                top: 0,
                right: dst_w.max(1) as i32,
                bottom: dst_h.max(1) as i32,
            };
        }
        let scale = (dw / sw).min(dh / sh);
        let fit_w = (sw * scale).round().clamp(1.0, dw) as i32;
        let fit_h = (sh * scale).round().clamp(1.0, dh) as i32;
        let left = ((dst_w as i32 - fit_w) / 2).max(0);
        let top = ((dst_h as i32 - fit_h) / 2).max(0);
        RECT {
            left,
            top,
            right: (left + fit_w).min(dst_w as i32),
            bottom: (top + fit_h).min(dst_h as i32),
        }
    }

    /// Determines whether the NV12 upload/fallback GPU surface must be recreated to match
    /// incoming frame dimensions (strict equality so D3D11 `CopyResource` works on ARS downscale!).
    pub(crate) fn nv12_surface_plan(
        cur_dims: Option<(u32, u32)>,
        frame_w: u32,
        frame_h: u32,
        gpu_tex_dims: Option<(u32, u32)>,
    ) -> (bool, u32, u32) {
        let (alloc_w, alloc_h) = match gpu_tex_dims {
            Some((gw, gh)) => (frame_w.max(gw), frame_h.max(gh)),
            None => (frame_w, frame_h),
        };
        let need = cur_dims != Some((alloc_w, alloc_h));
        (need, alloc_w, alloc_h)
    }

    thread_local! {
        static ACTIVE_STATE: RefCell<Option<WindowState>> = const { RefCell::new(None) };
    }

    fn is_relative_mouse_active() -> bool {
        ACTIVE_STATE.with(|cell| cell.borrow().as_ref().is_some_and(|st| st.relative_mouse_mode))
    }

    unsafe fn enable_relative_mouse(hwnd: HWND) -> bool {
        // Anti-lockout foreground guard: NEVER lock/clip/hide cursor on a minimized or non-foreground
        // window (e.g., clicked via WS_EX_NOACTIVATE HUD toolbar while another app holds focus),
        // otherwise WM_KILLFOCUS / WA_INACTIVE / Ctrl+Alt+G would not reach `hwnd`!
        if IsIconic(hwnd).as_bool() {
            return false;
        }
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(hwnd);
        if GetForegroundWindow() != hwnd {
            return false;
        }
        let mut rc = RECT::default();
        if GetClientRect(hwnd, &mut rc).is_err() {
            return false;
        }
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        if cw < 4 || ch < 4 {
            return false;
        }
        let rid = RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: Default::default(),
            hwndTarget: hwnd,
        };
        if RegisterRawInputDevices(&[rid], std::mem::size_of::<RAWINPUTDEVICE>() as u32).is_err() {
            return false;
        }
        let mut center = POINT {
            x: rc.left + cw / 2,
            y: rc.top + ch / 2,
        };
        if !ClientToScreen(hwnd, &mut center).as_bool() {
            let rid_remove = RAWINPUTDEVICE {
                usUsagePage: HID_USAGE_PAGE_GENERIC,
                usUsage: HID_USAGE_GENERIC_MOUSE,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: HWND::default(),
            };
            let _ = RegisterRawInputDevices(
                &[rid_remove],
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            );
            return false;
        }
        let clip_rc = RECT {
            left: center.x,
            top: center.y,
            right: center.x + 2,
            bottom: center.y + 2,
        };
        let _ = SetCursorPos(center.x, center.y);
        if ClipCursor(Some(&clip_rc)).is_err() {
            let rid_remove = RAWINPUTDEVICE {
                usUsagePage: HID_USAGE_PAGE_GENERIC,
                usUsage: HID_USAGE_GENERIC_MOUSE,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: HWND::default(),
            };
            let _ = RegisterRawInputDevices(
                &[rid_remove],
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            );
            return false;
        }
        ACTIVE_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                st.relative_mouse_mode = true;
                if !st.cursor_hidden_by_rel {
                    ShowCursor(false);
                    st.cursor_hidden_by_rel = true;
                }
                SetCursor(HCURSOR::default());
            }
        });
        true
    }

    /// Unconditionally releases OS cursor clipping (`ClipCursor(None)`), unregisters Raw Input,
    /// balances `ShowCursor(true)`, restores cursor shape, and optionally notifies `sw-client`.
    unsafe fn force_release_relative_mouse(_hwnd: HWND, emit_os_release_event: bool) {
        let _ = ClipCursor(None);
        let mut was_active = false;
        let mut need_show_cursor = false;
        ACTIVE_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                was_active = st.relative_mouse_mode;
                st.relative_mouse_mode = false;
                if st.cursor_hidden_by_rel {
                    st.cursor_hidden_by_rel = false;
                    need_show_cursor = true;
                }
            }
        });
        if was_active {
            let rid_remove = RAWINPUTDEVICE {
                usUsagePage: HID_USAGE_PAGE_GENERIC,
                usUsage: HID_USAGE_GENERIC_MOUSE,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: HWND::default(),
            };
            let _ = RegisterRawInputDevices(
                &[rid_remove],
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            );
        }
        if need_show_cursor {
            ShowCursor(true);
        }
        if was_active || need_show_cursor {
            if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                SetCursor(arrow);
            }
            ACTIVE_STATE.with(|cell| {
                if let Some(st) = cell.borrow().as_ref() {
                    st.cursor.apply_to_os();
                }
            });
            if emit_os_release_event {
                emit_event(ViewerEvent::RelativeMouseReleasedByOs);
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_INPUT => {
                if is_relative_mouse_active() {
                    let hraw = HRAWINPUT(lparam.0 as *mut core::ffi::c_void);
                    let header_sz = std::mem::size_of::<RAWINPUTHEADER>() as u32;
                    let min_mouse_sz =
                        (std::mem::size_of::<RAWINPUTHEADER>() + std::mem::size_of::<RAWMOUSE>())
                            as u32;
                    let mut needed: u32 = 0;
                    if GetRawInputData(hraw, RID_INPUT, None, &mut needed, header_sz) == 0
                        && needed >= min_mouse_sz
                        && needed <= 4096
                    {
                        let mut stack_buf = [0u64; 16];
                        if (needed as usize) <= std::mem::size_of_val(&stack_buf) {
                            let mut cap = std::mem::size_of_val(&stack_buf) as u32;
                            let read = GetRawInputData(
                                hraw,
                                RID_INPUT,
                                Some(stack_buf.as_mut_ptr().cast()),
                                &mut cap,
                                header_sz,
                            );
                            if read != u32::MAX && read >= min_mouse_sz {
                                let raw_ref = &*(stack_buf.as_ptr() as *const RAWINPUT);
                                if let Some((dx, dy)) = extract_raw_mouse_delta(raw_ref) {
                                    emit_event(ViewerEvent::Input(InputEvent::MouseMoveRel { dx, dy }));
                                }
                            }
                        } else {
                            let words = (needed as usize).div_ceil(8);
                            let mut heap_buf = vec![0u64; words];
                            let mut cap = (words * 8) as u32;
                            let read = GetRawInputData(
                                hraw,
                                RID_INPUT,
                                Some(heap_buf.as_mut_ptr().cast()),
                                &mut cap,
                                header_sz,
                            );
                            if read != u32::MAX && read >= min_mouse_sz {
                                let raw_ref = &*(heap_buf.as_ptr() as *const RAWINPUT);
                                if let Some((dx, dy)) = extract_raw_mouse_delta(raw_ref) {
                                    emit_event(ViewerEvent::Input(InputEvent::MouseMoveRel { dx, dy }));
                                }
                            }
                        }
                    }
                }
                // MUST ALWAYS call DefWindowProcW so Windows cleans up the HRAWINPUT handle (zero leaks)!
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            WM_KILLFOCUS => {
                force_release_relative_mouse(hwnd, true);
            }
            WM_ACTIVATE => {
                if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                    force_release_relative_mouse(hwnd, true);
                }
            }
            WM_SIZE => {
                if wparam.0 as u32 == SIZE_MINIMIZED {
                    force_release_relative_mouse(hwnd, true);
                }
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => {
                force_release_relative_mouse(hwnd, true);
            }
            WM_SETCURSOR => {
                let hit = (lparam.0 & 0xFFFF) as u32;
                if hit == HTCLIENT {
                    let rel_active = ACTIVE_STATE.with(|cell| {
                        if let Some(st) = cell.borrow().as_ref() {
                            if st.relative_mouse_mode {
                                SetCursor(HCURSOR::default());
                                return true;
                            }
                            st.cursor.apply_to_os();
                        }
                        false
                    });
                    let _ = rel_active;
                    return LRESULT(1);
                }
            }
            WM_MOUSEMOVE => {
                if is_relative_mouse_active() {
                    return LRESULT(0);
                }
                emit_mouse_abs_from_lparam(hwnd, lparam);
                return LRESULT(0);
            }
            WM_LBUTTONDOWN => {
                let _ = SetFocus(hwnd);
                if !is_relative_mouse_active() {
                    emit_mouse_abs_from_lparam(hwnd, lparam);
                }
                emit_event(ViewerEvent::Input(InputEvent::MouseButton { button: 0, down: true }));
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                if !is_relative_mouse_active() {
                    emit_mouse_abs_from_lparam(hwnd, lparam);
                }
                emit_event(ViewerEvent::Input(InputEvent::MouseButton { button: 0, down: false }));
                return LRESULT(0);
            }
            WM_RBUTTONDOWN => {
                let _ = SetFocus(hwnd);
                if !is_relative_mouse_active() {
                    emit_mouse_abs_from_lparam(hwnd, lparam);
                }
                emit_event(ViewerEvent::Input(InputEvent::MouseButton { button: 1, down: true }));
                return LRESULT(0);
            }
            WM_RBUTTONUP => {
                if !is_relative_mouse_active() {
                    emit_mouse_abs_from_lparam(hwnd, lparam);
                }
                emit_event(ViewerEvent::Input(InputEvent::MouseButton { button: 1, down: false }));
                return LRESULT(0);
            }
            WM_CONTEXTMENU => {
                // Suppress local Windows context menu on right-click inside remote desktop viewer
                return LRESULT(0);
            }
            WM_MBUTTONDOWN => {
                let _ = SetFocus(hwnd);
                if !is_relative_mouse_active() {
                    emit_mouse_abs_from_lparam(hwnd, lparam);
                }
                emit_event(ViewerEvent::Input(InputEvent::MouseButton { button: 2, down: true }));
                return LRESULT(0);
            }
            WM_MBUTTONUP => {
                if !is_relative_mouse_active() {
                    emit_mouse_abs_from_lparam(hwnd, lparam);
                }
                emit_event(ViewerEvent::Input(InputEvent::MouseButton { button: 2, down: false }));
                return LRESULT(0);
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
                emit_event(ViewerEvent::Input(InputEvent::MouseWheel { dx: 0, dy: delta }));
                return LRESULT(0);
            }
            WM_SYSCOMMAND => {
                // Suppress Alt-activated native window menu beep so Alt shortcuts work seamlessly
                if (wparam.0 & 0xFFF0) == SC_KEYMENU as usize {
                    return LRESULT(0);
                }
            }
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let is_repeat = down && ((lparam.0 >> 30) & 1) != 0;
                let vk = wparam.0 as u16;
                let ctrl_down = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                let alt_down = effective_alt_down(
                    (GetKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0,
                    msg,
                    lparam.0,
                );
                let shift_down = (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                let matched = ACTIVE_STATE.with(|cell| {
                    cell.borrow().as_ref().and_then(|st| {
                        classify_local_hotkey_with_modes(
                            &st.hotkeys,
                            vk,
                            ctrl_down,
                            alt_down,
                            shift_down,
                            st.passthrough_mode,
                            st.relative_mouse_mode,
                        )
                    })
                });

                if let Some(ev) = matched {
                    if down && !is_repeat {
                        emit_event(ev);
                    }
                    return LRESULT(0);
                }

                let scancode = ((lparam.0 >> 16) & 0xFF) as u16;
                let extended = ((lparam.0 >> 24) & 1) != 0;
                emit_event(ViewerEvent::Input(InputEvent::Key {
                    scancode,
                    extended,
                    down,
                }));
                return LRESULT(0);
            }
            WM_DROPFILES => {
                let hdrop = HDROP(wparam.0 as *mut core::ffi::c_void);
                let count = DragQueryFileW(hdrop, u32::MAX, None).min(64);
                let mut paths = Vec::with_capacity(count as usize);
                for i in 0..count {
                    let needed = DragQueryFileW(hdrop, i, None);
                    if needed == 0 || needed > 4096 {
                        continue;
                    }
                    let mut buf = vec![0u16; (needed as usize) + 1];
                    let copied = DragQueryFileW(hdrop, i, Some(&mut buf));
                    if copied > 0 {
                        let os_str = OsString::from_wide(&buf[..copied as usize]);
                        paths.push(PathBuf::from(os_str));
                    }
                }
                DragFinish(hdrop);
                if !paths.is_empty() {
                    emit_event(ViewerEvent::DropFiles(paths));
                }
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                // Keep window dimensions aligned with Windows' Per-Monitor V2 DPI suggestion so dragging
                // between 100% and 150%/200% 4K monitors never triggers blurry DWM bitmap upscaling.
                if lparam.0 != 0 {
                    let suggested = &*(lparam.0 as *const RECT);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        (suggested.right - suggested.left).max(64),
                        (suggested.bottom - suggested.top).max(64),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                force_release_relative_mouse(hwnd, false);
                emit_event(ViewerEvent::Closed);
                PostQuitMessage(0);
                return LRESULT(0);
            }
            WM_DESTROY => {
                force_release_relative_mouse(hwnd, false);
                PostQuitMessage(0);
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    unsafe fn emit_mouse_abs_from_lparam(hwnd: HWND, lparam: LPARAM) {
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let active_rc = ACTIVE_STATE.with(|cell| {
            cell.borrow()
                .as_ref()
                .and_then(|st| st.video_rect)
                .filter(|r| (r.right - r.left) >= 16 && (r.bottom - r.top) >= 16)
        }).unwrap_or(rc);
        let cw = (active_rc.right - active_rc.left).max(1) as f32;
        let ch = (active_rc.bottom - active_rc.top).max(1) as f32;
        let px = ((lparam.0 & 0xFFFF) as i16 as f32) - (active_rc.left as f32);
        let py = (((lparam.0 >> 16) & 0xFFFF) as i16 as f32) - (active_rc.top as f32);
        let nx = ((px / cw).clamp(0.0, 1.0) * 65535.0).round() as u16;
        let ny = ((py / ch).clamp(0.0, 1.0) * 65535.0).round() as u16;
        emit_event(ViewerEvent::Input(InputEvent::MouseMoveAbs { x: nx, y: ny }));
    }

    fn emit_event(ev: ViewerEvent) {
        ACTIVE_STATE.with(|cell| {
            if let Some(st) = cell.borrow().as_ref() {
                let _ = st.tx.send(ev);
            }
        });
    }

    pub struct NativeViewerWindow {
        hwnd: HWND,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        swap_chain: IDXGISwapChain1,
        waitable: HANDLE,
        converter: Option<GpuColorConverter>,
        nv12_upload: Option<ID3D11Texture2D>,
        nv12_staging: Option<ID3D11Texture2D>,
        active_chroma: ChromaFormat,
        video_w: u32,
        video_h: u32,
        bb_w: u32,
        bb_h: u32,
        events_rx: Receiver<ViewerEvent>,
        hud_rx: Receiver<HudAction>,
        hud: Option<FloatingHudToolbar>,
        is_fullscreen: bool,
        passthrough_mode: bool,
        relative_mouse_mode: bool,
        saved_style: i32,
        saved_placement: WINDOWPLACEMENT,
        closed: bool,
    }

    const BRAND_ICON_ICO: &[u8] =
        include_bytes!("../../../apps/desktop-tauri/src-tauri/icons/icon.ico");

    /// Loads a crisp native Win32 `HICON` from the embedded multi-DPI SilkWarp brand `.ico`.
    pub(crate) fn load_brand_hicon(desired_px: i32) -> Option<HICON> {
        if BRAND_ICON_ICO.len() < 6 {
            return None;
        }
        let count = u16::from_le_bytes([BRAND_ICON_ICO[4], BRAND_ICON_ICO[5]]) as usize;
        if count == 0 || BRAND_ICON_ICO.len() < 6 + count * 16 {
            return None;
        }
        let mut best: Option<(i32, usize, usize)> = None;
        for idx in 0..count {
            let off = 6 + idx * 16;
            let w_raw = BRAND_ICON_ICO[off];
            let w = if w_raw == 0 { 256 } else { i32::from(w_raw) };
            let bytes_len = u32::from_le_bytes(BRAND_ICON_ICO[off + 8..off + 12].try_into().ok()?) as usize;
            let data_off = u32::from_le_bytes(BRAND_ICON_ICO[off + 12..off + 16].try_into().ok()?) as usize;
            if data_off + bytes_len > BRAND_ICON_ICO.len() || bytes_len == 0 {
                continue;
            }
            let diff = (w - desired_px).abs();
            if best.is_none_or(|(bdiff, _, _)| diff < bdiff) {
                best = Some((diff, data_off, bytes_len));
            }
        }
        let (_, data_off, bytes_len) = best?;
        let slice = &BRAND_ICON_ICO[data_off..data_off + bytes_len];
        unsafe {
            CreateIconFromResourceEx(
                slice,
                true,
                0x00030000,
                desired_px,
                desired_px,
                LR_DEFAULTCOLOR,
            )
            .ok()
        }
    }

    impl NativeViewerWindow {
        pub fn new(title: &str, width: u32, height: u32) -> Result<Self> {
            Self::new_with_hotkeys(title, width, height, ResolvedHotkeys::defaults())
        }

        pub fn new_with_hotkeys(
            title: &str,
            width: u32,
            height: u32,
            hotkeys: ResolvedHotkeys,
        ) -> Result<Self> {
            // Enable Per-Monitor V2 DPI awareness so 4K/HiDPI displays render crisp physical pixels
            // and GetCursorPos / WindowFromPoint / GetClientRect coordinates stay 100% unified!
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            let hud_hints = HudHotkeyHints::from_resolved(&hotkeys);
            let (tx, rx) = mpsc::channel();
            ACTIVE_STATE.with(|cell| {
                *cell.borrow_mut() = Some(WindowState {
                    tx,
                    cursor: NativeCursorManager::new(),
                    video_rect: None,
                    passthrough_mode: false,
                    relative_mouse_mode: false,
                    cursor_hidden_by_rel: false,
                    hotkeys,
                });
            });

            let (hwnd, init_w, init_h) = unsafe {
                let hinstance = GetModuleHandleW(None)?;
                let class_name = w!("SilkWarpV5NativeViewer");
                let wc = WNDCLASSW {
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: class_name,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);
                let dpi_scale = (GetDpiForSystem().max(96) as f64 / 96.0).clamp(1.0, 2.5);
                let scr_w = GetSystemMetrics(SM_CXSCREEN).max(1280) as f64;
                let scr_h = GetSystemMetrics(SM_CYSCREEN).max(720) as f64;
                let max_w = (scr_w * 0.86).round() as u32;
                let max_h = (scr_h * 0.86).round() as u32;
                let scaled_w = ((f64::from(width.clamp(640, 1920)) * dpi_scale).round() as u32).clamp(640, max_w.max(640));
                let scaled_h = ((f64::from(height.clamp(400, 1080)) * dpi_scale).round() as u32).clamp(400, max_h.max(400));
                let title_h = HSTRING::from(title);
                let hwnd = CreateWindowExW(
                    Default::default(),
                    class_name,
                    &title_h,
                    WS_OVERLAPPEDWINDOW,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    scaled_w as i32,
                    scaled_h as i32,
                    None,
                    None,
                    hinstance,
                    None,
                )
                .context("CreateWindowExW failed")?;

                // Match SilkWarp dark titlebar & crisp brand blue icon (no default white icon!)
                let dark: u32 = 1;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE,
                    (&dark as *const u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
                if let Some(ico_sm) = load_brand_hicon(16) {
                    let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(ico_sm.0 as isize));
                }
                if let Some(ico_big) = load_brand_hicon(32) {
                    let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(ico_big.0 as isize));
                }
                // Enable drag-and-drop file transfer onto the viewer window (including across UIPI when elevated).
                DragAcceptFiles(hwnd, true);
                let _ = ChangeWindowMessageFilterEx(hwnd, WM_DROPFILES, MSGFLT_ALLOW, None);
                let _ = ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, None);
                let _ = ChangeWindowMessageFilterEx(hwnd, WM_COPYGLOBALDATA, MSGFLT_ALLOW, None);
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
                let _ = SetFocus(hwnd);
                // Measure exact physical client area (excluding borders/titlebar) so the initial
                // SwapChain backbuffer matches 1:1 physical pixels without first-frame DXGI stretch.
                let mut init_rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut init_rc);
                let bb_init_w = (init_rc.right - init_rc.left).max(64) as u32;
                let bb_init_h = (init_rc.bottom - init_rc.top).max(64) as u32;
                (hwnd, bb_init_w, bb_init_h)
            };

            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device = None;
            let mut context = None;
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .context("viewer D3D11CreateDevice failed")?;
            }
            let device = device.ok_or_else(|| anyhow!("null viewer D3D11 device"))?;
            let context = context.ok_or_else(|| anyhow!("null viewer D3D11 context"))?;
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                unsafe {
                    let _ = mt.SetMultithreadProtected(true);
                }
            }

            let (swap_chain, waitable) = unsafe {
                let dxgi_dev: IDXGIDevice = device.cast()?;
                let adapter = dxgi_dev.GetAdapter()?;
                let factory: IDXGIFactory2 = adapter.GetParent()?;
                let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: init_w.max(64),
                    Height: init_h.max(64),
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    Stereo: false.into(),
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
                };
                let sc = factory
                    .CreateSwapChainForHwnd(&device, hwnd, &sc_desc, None, None)
                    .context("CreateSwapChainForHwnd failed")?;
                let sc2: IDXGISwapChain2 = sc.cast()?;
                let _ = sc2.SetMaximumFrameLatency(1);
                let waitable = sc2.GetFrameLatencyWaitableObject();
                // Present one sleek dark frame (#0B0F17) immediately so the viewer never shows a
                // blinding blank white Win32 surface while awaiting the first decoded IDR keyframe.
                // CRITICAL: consume the initial waitable token BEFORE calling Present(0, 0) per
                // Microsoft IDXGISwapChain2::GetFrameLatencyWaitableObject spec so the semaphore
                // count never drifts permanently to 2!
                if !waitable.0.is_null() && WaitForSingleObject(waitable, 100).0 == 0 {
                    if let Ok(back_buf) = sc.GetBuffer::<ID3D11Texture2D>(0) {
                        let mut rtv = None;
                        if device.CreateRenderTargetView(&back_buf, None, Some(&mut rtv)).is_ok() {
                            if let Some(rtv) = rtv {
                                let bg = [0.043f32, 0.059f32, 0.090f32, 1.0f32];
                                context.ClearRenderTargetView(&rtv, &bg);
                                let _ =
                                    sc.Present(0, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0));
                            }
                        }
                    }
                }
                (sc, waitable)
            };

            let (hud_tx, hud_rx) = mpsc::channel::<HudAction>();
            let mut hud = FloatingHudToolbar::new(hwnd, hud_tx, HudTelemetry::default()).ok();
            if let Some(h) = hud.as_mut() {
                h.set_hotkey_hints(hud_hints);
            }

            Ok(Self {
                hwnd,
                device,
                context,
                swap_chain,
                waitable,
                converter: None,
                nv12_upload: None,
                nv12_staging: None,
                active_chroma: ChromaFormat::Yuv420,
                video_w: 0,
                video_h: 0,
                bb_w: init_w.max(64),
                bb_h: init_h.max(64),
                events_rx: rx,
                hud_rx,
                hud,
                is_fullscreen: false,
                passthrough_mode: false,
                relative_mouse_mode: false,
                saved_style: WS_OVERLAPPEDWINDOW.0 as i32,
                saved_placement: WINDOWPLACEMENT {
                    length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                },
                closed: false,
            })
        }

        pub fn is_fullscreen(&self) -> bool {
            self.is_fullscreen
        }

        /// Toggles UU-style borderless fullscreen on the active monitor with zero restart.
        pub fn toggle_fullscreen(&mut self) -> bool {
            unsafe {
                if !self.is_fullscreen {
                    self.saved_placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
                    let _ = GetWindowPlacement(self.hwnd, &mut self.saved_placement);
                    self.saved_style = GetWindowLongW(self.hwnd, GWL_STYLE);

                    let hmon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                        let rc = mi.rcMonitor;
                        let _ = SetWindowLongW(
                            self.hwnd,
                            GWL_STYLE,
                            (WS_POPUP | WS_VISIBLE).0 as i32,
                        );
                        let _ = SetWindowPos(
                            self.hwnd,
                            HWND_TOP,
                            rc.left,
                            rc.top,
                            rc.right - rc.left,
                            rc.bottom - rc.top,
                            SWP_FRAMECHANGED,
                        );
                        self.is_fullscreen = true;
                        // Show floating toolbar immediately on entering fullscreen so exit/shortcuts are unmistakable!
                        if let Some(hud) = self.hud.as_mut() {
                            hud.set_expanded(true);
                        }
                    }
                } else {
                    // Anti-lockout path #7: exiting fullscreen MUST release relative mouse cursor lock!
                    if self.relative_mouse_mode {
                        self.set_relative_mouse_mode(false);
                    }
                    let _ = SetWindowLongW(self.hwnd, GWL_STYLE, self.saved_style);
                    let _ = SetWindowPlacement(self.hwnd, &self.saved_placement);
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
                    );
                    self.is_fullscreen = false;
                    if let Some(hud) = self.hud.as_mut() {
                        hud.set_expanded(false);
                    }
                }
            }
            self.is_fullscreen
        }

        pub fn toggle_hud_expanded(&mut self) {
            if let Some(hud) = self.hud.as_mut() {
                hud.toggle_expanded();
            }
        }

        pub fn show_hud_toast(&mut self, msg: &str) {
            if let Some(hud) = self.hud.as_mut() {
                hud.show_toast(msg);
            }
        }

        pub fn show_hud_toast_for(&mut self, msg: &str, duration: Duration) {
            if let Some(hud) = self.hud.as_mut() {
                hud.show_toast_for(msg, duration);
            }
        }

        pub fn set_hotkey_conflicts(&mut self, summary: Option<String>) {
            if let Some(hud) = self.hud.as_mut() {
                hud.set_hotkey_conflicts(summary);
            }
        }

        pub fn set_hotkeys(&mut self, hotkeys: ResolvedHotkeys) {
            let hints = HudHotkeyHints::from_resolved(&hotkeys);
            ACTIVE_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.hotkeys = hotkeys;
                }
            });
            if let Some(hud) = self.hud.as_mut() {
                hud.set_hotkey_hints(hints);
            }
        }

        pub fn set_passthrough_mode(&mut self, enabled: bool) {
            self.passthrough_mode = enabled;
            ACTIVE_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.passthrough_mode = enabled;
                }
            });
        }

        pub fn is_passthrough_mode(&self) -> bool {
            self.passthrough_mode
        }

        /// Enters or exits 3D/game relative mouse mode (`WM_INPUT` + `ClipCursor` + hidden OS cursor).
        /// Disabling ALWAYS calls `ClipCursor(None)` unconditionally so the cursor can never stay locked.
        pub fn set_relative_mouse_mode(&mut self, enabled: bool) -> bool {
            if enabled {
                let ok = unsafe { enable_relative_mouse(self.hwnd) };
                self.relative_mouse_mode = ok;
                if ok {
                    // Collapse expanded HUD drawer cleanly so it doesn't obscure 3D viewport while locked
                    if let Some(hud) = self.hud.as_mut() {
                        hud.set_expanded(false);
                    }
                }
                ok
            } else {
                unsafe { force_release_relative_mouse(self.hwnd, false) };
                self.relative_mouse_mode = false;
                false
            }
        }

        pub fn is_relative_mouse_mode(&self) -> bool {
            self.relative_mouse_mode
        }

        /// Returns the physical pixel `(width, height)` of the local monitor currently hosting the viewer window,
        /// clamped cleanly to `640..=7680` x `480..=4320` for "Match Local Resolution".
        pub fn local_monitor_resolution(&self) -> (u16, u16) {
            unsafe {
                let hmon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                    let w = (mi.rcMonitor.right - mi.rcMonitor.left).clamp(640, 7680) as u16;
                    let h = (mi.rcMonitor.bottom - mi.rcMonitor.top).clamp(480, 4320) as u16;
                    return (w, h);
                }
                let w = GetSystemMetrics(SM_CXSCREEN).clamp(640, 7680) as u16;
                let h = GetSystemMetrics(SM_CYSCREEN).clamp(480, 4320) as u16;
                (w, h)
            }
        }

        pub fn update_hud_telemetry(&mut self, mut telemetry: HudTelemetry) {
            telemetry.is_fullscreen = self.is_fullscreen;
            telemetry.passthrough_active = self.passthrough_mode;
            telemetry.relative_mouse_active = self.relative_mouse_mode;
            if let Some(hud) = self.hud.as_mut() {
                hud.update_telemetry(telemetry);
            }
        }

        pub fn set_displays(&mut self, displays: &[DisplayInfo], active_index: u8) {
            if let Some(hud) = self.hud.as_mut() {
                hud.set_displays(displays, active_index);
            }
        }

        /// Drains all mouse clicks from the floating HUD toolbar and translates them cleanly.
        pub fn poll_hud_actions(&mut self) -> Vec<HudAction> {
            let mut actions = Vec::new();
            while let Ok(act) = self.hud_rx.try_recv() {
                match act {
                    HudAction::Expand => {
                        if let Some(hud) = self.hud.as_mut() {
                            hud.set_expanded(true);
                        }
                    }
                    HudAction::Collapse => {
                        if let Some(hud) = self.hud.as_mut() {
                            hud.set_expanded(false);
                        }
                    }
                    HudAction::ToggleShortcuts => {
                        if let Some(hud) = self.hud.as_mut() {
                            hud.toggle_shortcuts();
                        }
                    }
                    other => actions.push(other),
                }
            }
            if let Some(hud) = self.hud.as_mut() {
                hud.sync_to_owner(false);
            }
            actions
        }

        pub fn device(&self) -> &ID3D11Device {
            &self.device
        }

        pub fn set_title(&self, title: &str) {
            let h = HSTRING::from(title);
            unsafe {
                let _ = SetWindowTextW(self.hwnd, &h);
            }
        }

        fn cursor_over_client(&self) -> bool {
            unsafe {
                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_err() {
                    return false;
                }
                if WindowFromPoint(pt) != self.hwnd {
                    return false;
                }
                let mut client_pt = pt;
                if !ScreenToClient(self.hwnd, &mut client_pt).as_bool() {
                    return false;
                }
                let mut rc = RECT::default();
                if GetClientRect(self.hwnd, &mut rc).is_err() {
                    return false;
                }
                client_pt.x >= rc.left
                    && client_pt.x < rc.right
                    && client_pt.y >= rc.top
                    && client_pt.y < rc.bottom
            }
        }

        pub fn update_cursor_shape(&self, shape: &CursorShape) {
            let over_client = self.cursor_over_client();
            ACTIVE_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.cursor.register_shape(shape);
                    if over_client && !st.relative_mouse_mode {
                        st.cursor.apply_to_os();
                    }
                }
            });
        }

        pub fn update_cursor_state(&self, shape_id: u64, visible: bool) {
            let over_client = self.cursor_over_client();
            ACTIVE_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.cursor.set_state(shape_id, visible);
                    if over_client && !st.relative_mouse_mode {
                        st.cursor.apply_to_os();
                    }
                }
            });
        }

        pub fn pump_events(&mut self) -> Vec<ViewerEvent> {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        self.closed = true;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            let mut out = Vec::new();
            while let Ok(ev) = self.events_rx.try_recv() {
                match ev {
                    ViewerEvent::Closed => self.closed = true,
                    ViewerEvent::RelativeMouseReleasedByOs => self.relative_mouse_mode = false,
                    _ => {}
                }
                out.push(ev);
            }
            out
        }

        pub fn is_closed(&self) -> bool {
            self.closed
        }

        /// Presents a decoded NV12 frame straight to the Flip-Model SwapChain via GPU VideoProcessor,
        /// supporting full hardware scaling (e.g. 4K -> window size), live window resize, and D3D11VA Texture2DArray slices.
        pub fn present_nv12(&mut self, frame: &DecodedNv12Frame) -> Result<()> {
            if frame.width == 0 || frame.height == 0 {
                return Ok(());
            }

            // Track live window resize / maximize and keep swap chain crisp at client resolution.
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(self.hwnd, &mut rc);
            }
            let client_w = (rc.right - rc.left).max(0) as u32;
            let client_h = (rc.bottom - rc.top).max(0) as u32;
            if client_w >= 64 && client_h >= 64 && (client_w != self.bb_w || client_h != self.bb_h) {
                // CRITICAL: release cached VideoProcessorOutputViews holding SwapChain backbuffers before ResizeBuffers!
                if let Some(conv) = &self.converter {
                    conv.clear_view_cache();
                }
                unsafe {
                    match self.swap_chain.ResizeBuffers(
                        0,
                        client_w,
                        client_h,
                        DXGI_FORMAT_UNKNOWN,
                        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                    ) {
                        Ok(()) => {
                            self.bb_w = client_w;
                            self.bb_h = client_h;
                            self.converter = None;
                        }
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                client_w,
                                client_h,
                                bb_w = self.bb_w,
                                bb_h = self.bb_h,
                                "SwapChain ResizeBuffers failed; preserving previous backbuffer size and retrying next frame"
                            );
                        }
                    }
                }
            }

            unsafe {
                // Non-blocking 1ms wait so SwapChain never stalls incoming UDP shard draining!
                let _ = WaitForSingleObject(self.waitable, 1);
            }
            let backbuffer: ID3D11Texture2D = unsafe { self.swap_chain.GetBuffer(0)? };
            let mut bb_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { backbuffer.GetDesc(&mut bb_desc) };
            let out_w = bb_desc.Width.max(64);
            let out_h = bb_desc.Height.max(64);

            let (conv_dir, dxgi_fmt) = match frame.chroma {
                ChromaFormat::Yuv444 => (ColorConversionDirection::AyuvToBgra, DXGI_FORMAT_AYUV),
                ChromaFormat::Yuv420 => (ColorConversionDirection::Nv12ToBgra, DXGI_FORMAT_NV12),
            };
            let chroma_changed = frame.chroma != self.active_chroma;
            if chroma_changed {
                if let Some(conv) = &self.converter {
                    conv.clear_view_cache();
                }
                self.converter = None;
                self.nv12_upload = None;
                self.nv12_staging = None;
                self.active_chroma = frame.chroma;
            }

            if self.video_w != frame.width
                || self.video_h != frame.height
                || self.bb_w != out_w
                || self.bb_h != out_h
                || self.converter.is_none()
            {
                self.converter = Some(GpuColorConverter::new_scaled_with_direction(
                    &self.device,
                    &self.context,
                    frame.width,
                    frame.height,
                    out_w,
                    out_h,
                    conv_dir,
                )?);
                self.video_w = frame.width;
                self.video_h = frame.height;
                self.bb_w = out_w;
                self.bb_h = out_h;
            }

            // Ensure NV12/AYUV upload/copy staging surface matches incoming texture dimensions strictly
            // so D3D11 `CopyResource` succeeds both when ARS scales DOWN and back UP!
            let cur_nv12_dims = self.nv12_upload.as_ref().map(|t| {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                unsafe { t.GetDesc(&mut d) };
                (d.Width, d.Height)
            });
            let gpu_tex_dims = frame.gpu_texture.as_ref().map(|gpu_tex| {
                let mut gd = D3D11_TEXTURE2D_DESC::default();
                unsafe { gpu_tex.GetDesc(&mut gd) };
                (gd.Width, gd.Height)
            });
            let (need_nv12_surf, alloc_w, alloc_h) =
                nv12_surface_plan(cur_nv12_dims, frame.width, frame.height, gpu_tex_dims);
            if need_nv12_surf || chroma_changed {
                if let Some(conv) = &self.converter {
                    conv.clear_view_cache();
                }
                self.nv12_upload = Some(create_gpu_texture(
                    &self.device,
                    alloc_w,
                    alloc_h,
                    dxgi_fmt,
                )?);
                self.nv12_staging = None;
            }

            let dst_rect = compute_aspect_fit_rect(frame.width, frame.height, out_w, out_h);
            ACTIVE_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.video_rect = Some(dst_rect);
                }
            });

            if let Some(conv) = &self.converter {
                if let Some(gpu_tex) = &frame.gpu_texture {
                    // Fast path: zero-copy VideoProcessor blit straight from D3D11VA texture slice with aspect-ratio lock!
                    let direct_res = conv.blit_slice_rect(
                        gpu_tex,
                        frame.gpu_subresource_index,
                        frame.width,
                        frame.height,
                        &backbuffer,
                        dst_rect,
                    );
                    if direct_res.is_err() {
                        // Driver fallback: VRAM-to-VRAM CopySubresourceRegion of the exact slice into RT texture.
                        if let Some(copy_tex) = &self.nv12_upload {
                            unsafe {
                                self.context.CopySubresourceRegion(
                                    copy_tex,
                                    0,
                                    0,
                                    0,
                                    0,
                                    gpu_tex,
                                    frame.gpu_subresource_index,
                                    None,
                                );
                            }
                            conv.blit_slice_rect(copy_tex, 0, frame.width, frame.height, &backbuffer, dst_rect)?;
                        } else {
                            direct_res?;
                        }
                    }
                } else {
                    let upload_tex = self
                        .nv12_upload
                        .as_ref()
                        .ok_or_else(|| anyhow!("missing YUV upload texture"))?;
                    match frame.chroma {
                        ChromaFormat::Yuv444 => {
                            upload_ayuv_to_texture_cached(
                                &self.device,
                                &self.context,
                                &mut self.nv12_staging,
                                &frame.nv12_bytes,
                                frame.width,
                                frame.height,
                                upload_tex,
                            )?;
                        }
                        ChromaFormat::Yuv420 => {
                            upload_nv12_to_texture_cached(
                                &self.device,
                                &self.context,
                                &mut self.nv12_staging,
                                &frame.nv12_bytes,
                                frame.width,
                                frame.height,
                                upload_tex,
                            )?;
                        }
                    }
                    conv.blit_slice_rect(upload_tex, 0, frame.width, frame.height, &backbuffer, dst_rect)?;
                }
            }

            unsafe {
                let _ = self
                    .swap_chain
                    .Present(0, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0));
            }
            Ok(())
        }
    }

    impl Drop for NativeViewerWindow {
        fn drop(&mut self) {
            // Anti-lockout path #8: unconditional release on Drop even if WM_CLOSE/WM_DESTROY was bypassed!
            unsafe {
                force_release_relative_mouse(self.hwnd, false);
            }
            emergency_release_cursor_clip();
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;

        #[test]
        fn aspect_fit_rect_preserves_ratio_for_letterbox_and_pillarbox() {
            // 16:9 inside 16:10 -> vertical letterboxing (centered top/bottom)
            let lb = compute_aspect_fit_rect(1920, 1080, 1920, 1200);
            assert_eq!(lb.left, 0);
            assert_eq!(lb.right, 1920);
            assert_eq!(lb.top, 60);
            assert_eq!(lb.bottom, 1140);

            // 16:9 inside 21:9 -> horizontal pillarboxing (centered left/right)
            let pb = compute_aspect_fit_rect(1920, 1080, 2560, 1080);
            assert_eq!(pb.top, 0);
            assert_eq!(pb.bottom, 1080);
            assert_eq!(pb.left, 320);
            assert_eq!(pb.right, 2240);

            // Exact 16:9 -> full bleed
            let full = compute_aspect_fit_rect(1920, 1080, 1280, 720);
            assert_eq!((full.left, full.top, full.right, full.bottom), (0, 0, 1280, 720));
        }

        #[test]
        fn nv12_surface_plan_recreates_on_ars_downscale_and_upscale() {
            // Initial allocation
            assert_eq!(nv12_surface_plan(None, 2560, 1440, None), (true, 2560, 1440));
            // Same size -> reuse
            assert_eq!(
                nv12_surface_plan(Some((2560, 1440)), 2560, 1440, None),
                (false, 2560, 1440)
            );
            // ARS downscale 2560x1440 -> 1920x1080 MUST recreate so D3D11 CopyResource matches!
            assert_eq!(
                nv12_surface_plan(Some((2560, 1440)), 1920, 1080, None),
                (true, 1920, 1080)
            );
            // ARS downscale 1920x1080 -> 1280x720
            assert_eq!(
                nv12_surface_plan(Some((1920, 1080)), 1280, 720, None),
                (true, 1280, 720)
            );
            // ARS recovery 1280x720 -> 2560x1440
            assert_eq!(
                nv12_surface_plan(Some((1280, 720)), 2560, 1440, None),
                (true, 2560, 1440)
            );
            // Padded GPU decoder surface (e.g. 1920x1088)
            assert_eq!(
                nv12_surface_plan(Some((1920, 1080)), 1920, 1080, Some((1920, 1088))),
                (true, 1920, 1088)
            );
            assert_eq!(
                nv12_surface_plan(Some((1920, 1088)), 1920, 1080, Some((1920, 1088))),
                (false, 1920, 1088)
            );
        }

        #[test]
        fn embedded_brand_icon_loads_for_titlebar_and_taskbar() {
            let sm = load_brand_hicon(16).expect("16px brand HICON must load");
            let big = load_brand_hicon(32).expect("32px brand HICON must load");
            assert!(!sm.is_invalid());
            assert!(!big.is_invalid());
            unsafe {
                let _ = DestroyIcon(sm);
                let _ = DestroyIcon(big);
            }
        }

        #[test]
        fn t_rn_01_dynamic_classify_local_hotkey_custom_disabled_passthrough_and_f10_context() {
            use crate::hotkeys::HotkeyOverrides;

            // 1. Default table: Alt+Enter hits fullscreen, Ctrl+Alt+F returns None (deduplicated!),
            //    bare F5..F9 pass through, passthrough mode ONLY intercepts Ctrl+Alt+P.
            let defaults = ResolvedHotkeys::defaults();
            for vk in 0x74u16..=0x78 {
                assert!(
                    classify_local_hotkey(&defaults, vk, false, false, false, false).is_none(),
                    "bare F-key 0x{vk:02X} must pass straight through to remote"
                );
            }
            assert!(matches!(
                classify_local_hotkey(&defaults, 0x0D, false, true, false, false),
                Some(ViewerEvent::ToggleFullscreen)
            ));
            assert!(
                classify_local_hotkey(&defaults, 0x46, true, true, false, false).is_none(),
                "default Ctrl+Alt+F must NOT be intercepted after deduplication"
            );
            assert!(matches!(
                classify_local_hotkey(&defaults, 0x52, true, true, false, false),
                Some(ViewerEvent::CycleResolutionPreset)
            ));
            assert!(matches!(
                classify_local_hotkey(&defaults, 0x50, true, true, false, false),
                Some(ViewerEvent::TogglePassthrough)
            ));
            assert!(matches!(
                classify_local_hotkey(&defaults, 0x53, true, true, false, false),
                Some(ViewerEvent::SwitchNextMonitor)
            ));
            assert!(matches!(
                classify_local_hotkey(&defaults, 0x56, true, true, true, false),
                Some(ViewerEvent::RemoteAction(
                    RemoteSystemAction::PullClipboardFiles
                ))
            ));
            assert!(classify_local_hotkey(&defaults, 0x56, true, true, false, false).is_none());

            // Passthrough mode with defaults: ONLY Ctrl+Alt+P is intercepted.
            assert!(matches!(
                classify_local_hotkey(&defaults, 0x50, true, true, false, true),
                Some(ViewerEvent::TogglePassthrough)
            ));
            assert!(classify_local_hotkey(&defaults, 0x0D, false, true, false, true).is_none());
            assert!(classify_local_hotkey(&defaults, 0x52, true, true, false, true).is_none());
            assert!(classify_local_hotkey(&defaults, 0x53, true, true, false, true).is_none());
            assert!(classify_local_hotkey(&defaults, 0x54, true, true, false, true).is_none());
            assert!(classify_local_hotkey(&defaults, 0x08, true, true, false, true).is_none());
            assert!(classify_local_hotkey(&defaults, 0x56, true, true, true, true).is_none());

            // 2. Custom toggle_passthrough = Ctrl+Alt+Shift+P:
            //    New key works in BOTH normal & passthrough modes; old Ctrl+Alt+P passes through!
            let mut ov_pt = HotkeyOverrides::default();
            ov_pt
                .overrides
                .insert("toggle_passthrough".to_string(), "Ctrl+Alt+Shift+P".to_string());
            let hk_pt = ResolvedHotkeys::from_overrides(&ov_pt);
            assert!(matches!(
                classify_local_hotkey(&hk_pt, 0x50, true, true, true, false),
                Some(ViewerEvent::TogglePassthrough)
            ));
            assert!(matches!(
                classify_local_hotkey(&hk_pt, 0x50, true, true, true, true),
                Some(ViewerEvent::TogglePassthrough)
            ));
            assert!(classify_local_hotkey(&hk_pt, 0x50, true, true, false, false).is_none());
            assert!(classify_local_hotkey(&hk_pt, 0x50, true, true, false, true).is_none());

            // 3. Custom toggle_fullscreen = Ctrl+Alt+F + disabled switch_next_monitor = "":
            let mut ov_custom = HotkeyOverrides::default();
            ov_custom
                .overrides
                .insert("toggle_fullscreen".to_string(), "Ctrl+Alt+F".to_string());
            ov_custom
                .overrides
                .insert("switch_next_monitor".to_string(), String::new());
            let hk_custom = ResolvedHotkeys::from_overrides(&ov_custom);
            assert!(matches!(
                classify_local_hotkey(&hk_custom, 0x46, true, true, false, false),
                Some(ViewerEvent::ToggleFullscreen)
            ));
            assert!(classify_local_hotkey(&hk_custom, 0x0D, false, true, false, false).is_none());
            assert!(classify_local_hotkey(&hk_custom, 0x53, true, true, false, false).is_none());

            // 4. Disabled toggle_passthrough = "": in passthrough mode, ALL keyboard combos pass through
            //    (exit relies on independent non-blocked FloatingHudToolbar mouse click).
            let mut ov_pt_dis = HotkeyOverrides::default();
            ov_pt_dis
                .overrides
                .insert("toggle_passthrough".to_string(), String::new());
            let hk_pt_dis = ResolvedHotkeys::from_overrides(&ov_pt_dis);
            assert!(classify_local_hotkey(&hk_pt_dis, 0x50, true, true, false, false).is_none());
            assert!(classify_local_hotkey(&hk_pt_dis, 0x50, true, true, false, true).is_none());
            assert!(classify_local_hotkey(&hk_pt_dis, 0x50, true, true, true, true).is_none());
            assert!(classify_local_hotkey(&hk_pt_dis, 0x0D, false, true, false, true).is_none());
            assert!(classify_local_hotkey(&hk_pt_dis, 0x54, true, true, false, true).is_none());

            // 5. Bare F10 WM_SYSKEYDOWN (bit 29 == 0) must NOT set alt_down = true!
            assert!(!effective_alt_down(false, WM_SYSKEYDOWN, 0));
            assert!(!effective_alt_down(false, WM_SYSKEYUP, 0));
            assert!(effective_alt_down(false, WM_SYSKEYDOWN, 1isize << 29));
            assert!(effective_alt_down(false, WM_SYSKEYUP, 1isize << 29));
            assert!(effective_alt_down(true, WM_KEYDOWN, 0));
        }

        #[test]
        fn raw_input_abi_parsing_and_relative_mouse_10_path_anti_lockout() {
            use windows::Win32::UI::Input::{MOUSE_MOVE_RELATIVE, RAWMOUSE, RAWINPUT_0, RIM_TYPEKEYBOARD};

            // 1. Verify Win64 ABI struct alignment & stack buffer capacity ([u64; 16] = 128B, align 8)
            assert!(std::mem::align_of::<RAWINPUT>() <= std::mem::align_of::<[u64; 16]>());
            assert!(std::mem::size_of::<RAWINPUT>() <= std::mem::size_of::<[u64; 16]>());

            // 2. Relative mouse delta extraction & saturation
            let make_raw = |dw_type: u32, flags: u16, lx: i32, ly: i32| -> RAWINPUT {
                let mut raw = RAWINPUT::default();
                raw.header.dwType = dw_type;
                raw.data = RAWINPUT_0 {
                    mouse: RAWMOUSE {
                        usFlags: windows::Win32::UI::Input::MOUSE_STATE(flags),
                        lLastX: lx,
                        lLastY: ly,
                        ..Default::default()
                    },
                };
                raw
            };
            assert_eq!(
                extract_raw_mouse_delta(&make_raw(RIM_TYPEMOUSE.0, MOUSE_MOVE_RELATIVE.0, 12, -7)),
                Some((12, -7))
            );
            // Overflow clamps cleanly to i16::MIN..=i16::MAX without wraparound
            assert_eq!(
                extract_raw_mouse_delta(&make_raw(RIM_TYPEMOUSE.0, MOUSE_MOVE_RELATIVE.0, 99_999, -99_999)),
                Some((i16::MAX, i16::MIN))
            );
            // Zero delta ignored
            assert_eq!(
                extract_raw_mouse_delta(&make_raw(RIM_TYPEMOUSE.0, MOUSE_MOVE_RELATIVE.0, 0, 0)),
                None
            );
            // Absolute tablet / VM touch pointer MUST be ignored in relative mode
            assert_eq!(
                extract_raw_mouse_delta(&make_raw(RIM_TYPEMOUSE.0, MOUSE_MOVE_ABSOLUTE.0, 500, 300)),
                None
            );
            // Non-mouse (keyboard) raw input ignored
            assert_eq!(
                extract_raw_mouse_delta(&make_raw(RIM_TYPEKEYBOARD.0, MOUSE_MOVE_RELATIVE.0, 5, 5)),
                None
            );

            // 3. Exhaustive verification of ALL anti-lockout release paths:
            //    Every single path must force clip_active=false, active=false, and ShowCursor balance == 0!
            let all_reasons = [
                RelativeMouseReleaseReason::HotkeyToggle,
                RelativeMouseReleaseReason::HudButtonToggle,
                RelativeMouseReleaseReason::WmKillFocus,
                RelativeMouseReleaseReason::WmActivateInactive,
                RelativeMouseReleaseReason::WmSizeMinimized,
                RelativeMouseReleaseReason::WmCaptureChanged,
                RelativeMouseReleaseReason::WmCancelMode,
                RelativeMouseReleaseReason::WmClose,
                RelativeMouseReleaseReason::WmDestroy,
                RelativeMouseReleaseReason::ExitFullscreen,
                RelativeMouseReleaseReason::WindowDrop,
                RelativeMouseReleaseReason::PanicHook,
            ];
            let mut sm = RelativeMouseStateMachine::default();
            // Failed ClipCursor rolls back cleanly without hiding cursor
            assert!(!sm.enter(false));
            assert!(!sm.active && !sm.clip_active && !sm.cursor_hidden && sm.show_cursor_balance == 0);

            for reason in all_reasons {
                assert!(sm.enter(true), "enter before {reason:?}");
                assert!(sm.active && sm.clip_active && sm.cursor_hidden);
                assert_eq!(sm.show_cursor_balance, -1);
                // Re-entering while active must NOT double-hide cursor!
                assert!(sm.enter(true));
                assert_eq!(sm.show_cursor_balance, -1);

                assert!(sm.force_release(reason), "first release for {reason:?}");
                assert!(!sm.active && !sm.clip_active && !sm.cursor_hidden);
                assert_eq!(sm.show_cursor_balance, 0, "ShowCursor unbalanced after {reason:?}");

                // Idempotent double-release must STILL unclip without unbalancing ShowCursor!
                let prev_unclip = sm.unclip_calls;
                assert!(!sm.force_release(reason));
                assert_eq!(sm.unclip_calls, prev_unclip + 1);
                assert_eq!(sm.show_cursor_balance, 0);
            }

            // 4. Hotkey escape under simultaneous passthrough_mode=true + relative_mouse_mode=true
            let defaults = ResolvedHotkeys::defaults();
            assert!(matches!(
                classify_local_hotkey_with_modes(&defaults, 0x47, true, true, false, true, true),
                Some(ViewerEvent::ToggleRelativeMouse)
            ));
            assert!(
                classify_local_hotkey_with_modes(&defaults, 0x47, true, true, false, true, false)
                    .is_none()
            );

            // 5. Emergency global unclip must be safe & idempotent on any thread
            emergency_release_cursor_clip();
        }

        #[test]
        fn relative_mouse_rejects_minimized_and_unfocused_window_without_clip_or_cursor_hide() {
            let mut sm = RelativeMouseStateMachine::default();

            // Non-foreground window (e.g. clicked via WS_EX_NOACTIVATE HUD while another app has focus)
            assert!(!sm.enter_checked(false, false, true));
            assert!(!sm.active);
            assert!(!sm.clip_active);
            assert!(!sm.cursor_hidden);
            assert_eq!(sm.show_cursor_balance, 0);

            // Minimized (iconic) window MUST be refused even if clip would succeed
            assert!(!sm.enter_checked(true, true, true));
            assert!(!sm.active);
            assert!(!sm.clip_active);
            assert!(!sm.cursor_hidden);
            assert_eq!(sm.show_cursor_balance, 0);

            // Both minimized and non-foreground -> refused cleanly
            assert!(!sm.enter_checked(true, false, true));
            assert!(!sm.active);
            assert!(!sm.clip_active);
            assert!(!sm.cursor_hidden);
            assert_eq!(sm.show_cursor_balance, 0);

            // Foreground + non-minimized + clip_ok enters cleanly and releases back to balance 0
            assert!(sm.enter_checked(false, true, true));
            assert!(sm.active && sm.clip_active && sm.cursor_hidden);
            assert_eq!(sm.show_cursor_balance, -1);
            assert!(sm.force_release(RelativeMouseReleaseReason::WmKillFocus));
            assert!(!sm.active && !sm.clip_active && !sm.cursor_hidden);
            assert_eq!(sm.show_cursor_balance, 0);
        }
    }
}

#[cfg(windows)]
pub use win_impl::{emergency_release_cursor_clip, NativeViewerWindow, ViewerEvent};
#[cfg(windows)]
pub use hud_toolbar::{
    HudAction, HudFileTransferProgress, HudHotkeyHints, HudTelemetry, StreamScaleReason,
};
