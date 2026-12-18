//! Remote physical-screen Privacy Curtain (`WDA_EXCLUDEFROMCAPTURE`).
//!
//! Covers the host's physical virtual desktop with a solid-black topmost click-through window
//! that is strictly excluded from DXGI Desktop Duplication & Windows Graphics Capture (WGC),
//! so remote viewers continue seeing the real desktop at full clarity while bystanders see pure black.
//!
//! Safety guarantees:
//! 1. Refuses to activate on Tier-3 GDI capture (`gdi_gpu_fallback`) or Secure Desktop (UAC/Winlogon).
//! 2. Creates the window HIDDEN first, calls `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`,
//!    and double-verifies via `GetWindowDisplayAffinity` BEFORE calling `ShowWindow`. If either
//!    call fails or mismatches, the window is destroyed immediately (zero chance of blacking out capture).
//! 3. Runs its own lightweight Win32 message-pump thread (`sw-privacy-curtain`) so the curtain never
//!    stalls `sw-host`'s capture/encode loop and responds immediately to `WM_DISPLAYCHANGE` & shutdown.
//! 4. Automatically self-heals & destroys the curtain on: GDI fallback, secure desktop transition,
//!    Ctrl+Alt+Del, 3 consecutive black/error frames, client disconnect, graceful shutdown, and `Drop`.

use std::sync::atomic::{AtomicIsize, Ordering};
use std::thread::JoinHandle;

/// Number of consecutive failed/black capture frames before tripping the anti-blackout circuit breaker.
pub const BLACKOUT_CIRCUIT_BREAKER_THRESHOLD: u32 = 3;

/// Process-wide handle to the active curtain window (0 when inactive) for emergency cleanup hooks.
static ACTIVE_CURTAIN_HWND: AtomicIsize = AtomicIsize::new(0);

/// Pure eligibility guard verifying whether enabling the privacy curtain is safe for the current
/// capture backend and desktop state.
pub fn can_enable_privacy_curtain(
    capture_backend: &str,
    is_secure_desktop: bool,
) -> Result<(), &'static str> {
    if is_secure_desktop {
        return Err("安全桌面不支持防窥黑屏");
    }
    match capture_backend {
        "dxgi_duplication" | "wgc_gpu_capture" => Ok(()),
        _ => Err("当前 GDI 采集模式不支持防窥黑屏，已自动拒绝以防黑屏"),
    }
}

/// Manages a thread-isolated Win32 physical-screen privacy curtain with RAII `Drop` teardown.
pub struct PrivacyCurtain {
    active_hwnd: Option<isize>,
    thread: Option<JoinHandle<()>>,
    consecutive_black_or_error: u32,
    /// Test-only synthetic active flag for pure state-machine unit tests without creating a real HWND.
    #[cfg(test)]
    synthetic_active: bool,
}

impl Default for PrivacyCurtain {
    fn default() -> Self {
        Self::new()
    }
}

impl PrivacyCurtain {
    pub fn new() -> Self {
        Self {
            active_hwnd: None,
            thread: None,
            consecutive_black_or_error: 0,
            #[cfg(test)]
            synthetic_active: false,
        }
    }

    pub fn is_active(&self) -> bool {
        #[cfg(test)]
        if self.synthetic_active {
            return true;
        }
        self.active_hwnd.is_some()
    }

    /// Enables the privacy curtain if the capture backend and desktop state allow it.
    /// Idempotent when already active.
    pub fn enable(
        &mut self,
        capture_backend: &str,
        is_secure_desktop: bool,
    ) -> Result<(), String> {
        can_enable_privacy_curtain(capture_backend, is_secure_desktop)
            .map_err(|e| e.to_string())?;
        if self.is_active() {
            self.refresh_geometry();
            return Ok(());
        }
        #[cfg(windows)]
        {
            let (hwnd, handle) = win32::spawn_curtain_window()?;
            self.active_hwnd = Some(hwnd);
            self.thread = Some(handle);
            self.consecutive_black_or_error = 0;
            ACTIVE_CURTAIN_HWND.store(hwnd, Ordering::SeqCst);
            tracing::info!("Privacy curtain enabled (WDA_EXCLUDEFROMCAPTURE verified)");
            Ok(())
        }
        #[cfg(not(windows))]
        {
            Err("防窥黑屏仅支持 Windows 宿主".to_string())
        }
    }

    /// Destroys the privacy curtain window and joins its UI thread synchronously.
    /// Idempotent and safe to call on every exit/cleanup/Drop path.
    pub fn disable(&mut self) {
        self.consecutive_black_or_error = 0;
        #[cfg(test)]
        {
            self.synthetic_active = false;
        }
        let hwnd = self.active_hwnd.take();
        let thread = self.thread.take();
        #[cfg(windows)]
        if let Some(raw_hwnd) = hwnd {
            ACTIVE_CURTAIN_HWND.compare_exchange(
                raw_hwnd,
                0,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ).ok();
            win32::shutdown_curtain_window(raw_hwnd, thread);
            tracing::info!("Privacy curtain disabled and physical display restored");
        } else if let Some(handle) = thread {
            let _ = handle.join();
        }
        #[cfg(not(windows))]
        {
            let _ = (hwnd, thread);
        }
    }

    /// Re-queries virtual screen bounds (e.g. after remote resolution switch or monitor change).
    pub fn refresh_geometry(&self) {
        #[cfg(windows)]
        if let Some(raw_hwnd) = self.active_hwnd {
            win32::post_refresh_bounds(raw_hwnd);
        }
    }

    /// Toggles the privacy curtain on/off. Returns the resulting active state on success.
    pub fn toggle(
        &mut self,
        capture_backend: &str,
        is_secure_desktop: bool,
    ) -> Result<bool, String> {
        if self.is_active() {
            self.disable();
            Ok(false)
        } else {
            self.enable(capture_backend, is_secure_desktop)?;
            Ok(true)
        }
    }

    /// Evaluates capture health on every capture tick while the curtain is active.
    ///
    /// Automatically disables the curtain and returns `true` (tripped) if:
    /// - Capture degraded to Tier-3 GDI or switched to a Secure Desktop, OR
    /// - `BLACKOUT_CIRCUIT_BREAKER_THRESHOLD` (3) consecutive capture frames failed or read all-black.
    pub fn record_capture_health(
        &mut self,
        capture_backend: &str,
        is_secure_desktop: bool,
        frame_ok_and_non_black: bool,
    ) -> bool {
        if !self.is_active() {
            self.consecutive_black_or_error = 0;
            return false;
        }
        if let Err(reason) = can_enable_privacy_curtain(capture_backend, is_secure_desktop) {
            tracing::warn!(
                capture_backend,
                is_secure_desktop,
                reason,
                "Privacy curtain auto-disabled: capture mode became ineligible"
            );
            self.disable();
            return true;
        }
        if frame_ok_and_non_black {
            self.consecutive_black_or_error = 0;
            false
        } else {
            self.consecutive_black_or_error = self.consecutive_black_or_error.saturating_add(1);
            if self.consecutive_black_or_error >= BLACKOUT_CIRCUIT_BREAKER_THRESHOLD {
                tracing::warn!(
                    consecutive = self.consecutive_black_or_error,
                    "Privacy curtain anti-blackout circuit breaker tripped; destroying curtain"
                );
                self.disable();
                true
            } else {
                false
            }
        }
    }

    /// Emergency best-effort cleanup hook for signal/panic handlers.
    pub fn emergency_destroy_global() {
        let raw = ACTIVE_CURTAIN_HWND.swap(0, Ordering::SeqCst);
        #[cfg(windows)]
        if raw != 0 {
            win32::post_shutdown_nonblocking(raw);
        }
        #[cfg(not(windows))]
        let _ = raw;
    }

    #[cfg(all(test, windows))]
    fn raw_hwnd(&self) -> Option<isize> {
        self.active_hwnd
    }
}

impl Drop for PrivacyCurtain {
    fn drop(&mut self) {
        self.disable();
    }
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;
    use std::sync::mpsc;
    use std::sync::OnceLock;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, DeleteObject, DrawTextW, EndPaint, FillRect, GetStockObject,
        SelectObject, SetBkMode, SetTextColor, BLACK_BRUSH, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
        DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_SINGLELINE, DT_VCENTER, FF_SWISS,
        FW_NORMAL, FW_SEMIBOLD, HBRUSH, OUT_DEFAULT_PRECIS, PAINTSTRUCT, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, GetWindowDisplayAffinity, GetWindowThreadProcessId, IsWindow,
        PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassExW,
        SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
        TranslateMessage, CS_HREDRAW, CS_VREDRAW, HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA,
        MA_NOACTIVATE, MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE,
        WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_ERASEBKGND,
        WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WM_QUIT, WNDCLASSEXW, WS_EX_LAYERED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    const WM_APP_SHUTDOWN: u32 = WM_APP + 0x41;
    const WM_APP_REFRESH_BOUNDS: u32 = WM_APP + 0x42;

    const CLASS_NAME_WIDE: &[u16] = &[
        b'S' as u16, b'i' as u16, b'l' as u16, b'k' as u16, b'W' as u16, b'a' as u16, b'r' as u16,
        b'p' as u16, b'V' as u16, b'5' as u16, b'P' as u16, b'r' as u16, b'i' as u16, b'v' as u16,
        b'a' as u16, b'c' as u16, b'y' as u16, b'C' as u16, b'u' as u16, b'r' as u16, b't' as u16,
        b'a' as u16, b'i' as u16, b'n' as u16, 0,
    ];

    fn virtual_desktop_rect() -> (i32, i32, i32, i32) {
        unsafe {
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            (x, y, w, h)
        }
    }

    fn ensure_class_registered() -> Result<(), String> {
        static REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();
        REGISTERED
            .get_or_init(|| unsafe {
                let hinst = GetModuleHandleW(PCWSTR::null())
                    .map_err(|e| format!("GetModuleHandleW failed: {e}"))?;
                let black_brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(curtain_wnd_proc),
                    hInstance: hinst.into(),
                    hbrBackground: black_brush,
                    lpszClassName: PCWSTR(CLASS_NAME_WIDE.as_ptr()),
                    ..Default::default()
                };
                if RegisterClassExW(&wc) == 0 {
                    // ERROR_CLASS_ALREADY_EXISTS (1410) is benign across tests
                    let err = windows::Win32::Foundation::GetLastError().0;
                    if err != 1410 {
                        return Err(format!("RegisterClassExW failed: win32={err}"));
                    }
                }
                Ok(())
            })
            .clone()
    }

    unsafe extern "system" fn curtain_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                if !hdc.0.is_null() {
                    let black = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                    let mut rc = RECT::default();
                    let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
                    let _ = FillRect(hdc, &rc, black);

                    // Low-contrast dark-gray notice (RGB 51, 65, 85) centered on physical display
                    // with paired DeleteObject on every GDI font so zero handles ever leak.
                    let _ = SetBkMode(hdc, TRANSPARENT);
                    let _ = SetTextColor(hdc, COLORREF(51 | (65 << 8) | (85 << 16)));
                    let face = HSTRING::from("Segoe UI");
                    let title_font = CreateFontW(
                        -22,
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
                        &face,
                    );
                    let sub_font = CreateFontW(
                        -14,
                        0,
                        0,
                        0,
                        FW_NORMAL.0 as i32,
                        0,
                        0,
                        0,
                        DEFAULT_CHARSET.0 as u32,
                        OUT_DEFAULT_PRECIS.0 as u32,
                        CLIP_DEFAULT_PRECIS.0 as u32,
                        CLEARTYPE_QUALITY.0 as u32,
                        (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                        &face,
                    );
                    let cy = (rc.top + rc.bottom) / 2;
                    let mut old_font = None;
                    if !title_font.0.is_null() {
                        old_font = Some(SelectObject(hdc, title_font));
                    }
                    let mut line1: Vec<u16> =
                        HSTRING::from("SilkWarp v5 · 防窥黑屏保护已开启").as_wide().to_vec();
                    let mut r1 = RECT {
                        left: rc.left,
                        top: cy - 30,
                        right: rc.right,
                        bottom: cy,
                    };
                    DrawTextW(hdc, &mut line1, &mut r1, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                    if !sub_font.0.is_null() {
                        let prev = SelectObject(hdc, sub_font);
                        if old_font.is_none() {
                            old_font = Some(prev);
                        }
                    }
                    let mut line2: Vec<u16> = HSTRING::from(
                        "当前设备正处于加密远控运维，断开后自动恢复显示",
                    )
                    .as_wide()
                    .to_vec();
                    let mut r2 = RECT {
                        left: rc.left,
                        top: cy + 6,
                        right: rc.right,
                        bottom: cy + 32,
                    };
                    DrawTextW(hdc, &mut line2, &mut r2, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                    if let Some(prev) = old_font {
                        SelectObject(hdc, prev);
                    }
                    if !title_font.0.is_null() {
                        let _ = DeleteObject(title_font);
                    }
                    if !sub_font.0.is_null() {
                        let _ = DeleteObject(sub_font);
                    }
                }
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_DISPLAYCHANGE | WM_APP_REFRESH_BOUNDS => {
                let (vx, vy, vw, vh) = virtual_desktop_rect();
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    vx,
                    vy,
                    vw,
                    vh,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                LRESULT(0)
            }
            WM_APP_SHUTDOWN | WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn spawn_curtain_window() -> Result<(isize, JoinHandle<()>), String> {
        ensure_class_registered()?;
        // Rendezvous (0-buffer) channel guarantees that if `rx.recv_timeout` times out and drops `rx`,
        // `tx.send(Ok(hwnd))` strictly returns `Err` and the worker thread immediately destroys the orphan HWND.
        let (tx, rx) = mpsc::sync_channel::<Result<isize, String>>(0);
        let handle = thread::Builder::new()
            .name("sw-privacy-curtain".to_string())
            .spawn(move || unsafe {
                let hinst = match GetModuleHandleW(PCWSTR::null()) {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = tx.send(Err(format!("GetModuleHandleW failed: {e}")));
                        return;
                    }
                };
                let (vx, vy, vw, vh) = virtual_desktop_rect();
                let ex_style = WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_LAYERED;
                // CRITICAL: create HIDDEN first (NO WS_VISIBLE) until WDA_EXCLUDEFROMCAPTURE is verified!
                let hwnd = match CreateWindowExW(
                    ex_style,
                    PCWSTR(CLASS_NAME_WIDE.as_ptr()),
                    PCWSTR::null(),
                    WS_POPUP,
                    vx,
                    vy,
                    vw,
                    vh,
                    HWND::default(),
                    None,
                    hinst,
                    None,
                ) {
                    Ok(h) if !h.0.is_null() => h,
                    Ok(_) => {
                        let _ = tx.send(Err("CreateWindowExW returned null HWND".to_string()));
                        return;
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("CreateWindowExW failed: {e}")));
                        return;
                    }
                };

                // Double verification BEFORE making the curtain visible:
                // 1) SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) must succeed.
                if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
                    let _ = DestroyWindow(hwnd);
                    let _ = tx.send(Err(format!(
                        "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) 失败: {e}"
                    )));
                    return;
                }
                // 2) GetWindowDisplayAffinity must read back exact WDA_EXCLUDEFROMCAPTURE.
                let mut actual_affinity = 0u32;
                if GetWindowDisplayAffinity(hwnd, &mut actual_affinity).is_err()
                    || actual_affinity != WDA_EXCLUDEFROMCAPTURE.0
                {
                    let _ = DestroyWindow(hwnd);
                    let _ = tx.send(Err(format!(
                        "防窥窗口安全属性校验失败 (expected=0x{:X}, actual=0x{:X})",
                        WDA_EXCLUDEFROMCAPTURE.0, actual_affinity
                    )));
                    return;
                }

                // Opaque black click-through layered window (`WS_EX_LAYERED | WS_EX_TRANSPARENT`).
                if let Err(e) = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) {
                    let _ = DestroyWindow(hwnd);
                    let _ = tx.send(Err(format!("SetLayeredWindowAttributes failed: {e}")));
                    return;
                }

                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    vx,
                    vy,
                    vw,
                    vh,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );

                if tx.send(Ok(hwnd.0 as isize)).is_err() {
                    // Caller already timed out and dropped receiver: immediately destroy orphan window!
                    let _ = DestroyWindow(hwnd);
                    return;
                }

                let mut msg = MSG::default();
                loop {
                    let ret = GetMessageW(&mut msg, HWND::default(), 0, 0).0;
                    if ret <= 0 {
                        // 0 = WM_QUIT, -1 = Win32 error (never spin infinitely on -1!)
                        break;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                // Defense-in-depth: guarantee window is destroyed before thread exits.
                if IsWindow(hwnd).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
            })
            .map_err(|e| format!("spawn privacy curtain thread failed: {e}"))?;

        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(raw_hwnd)) => Ok((raw_hwnd, handle)),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => Err("创建防窥黑屏窗口超时".to_string()),
        }
    }

    pub fn post_refresh_bounds(raw_hwnd: isize) {
        if raw_hwnd == 0 {
            return;
        }
        unsafe {
            let hwnd = HWND(raw_hwnd as *mut c_void);
            if IsWindow(hwnd).as_bool() {
                let _ = PostMessageW(hwnd, WM_APP_REFRESH_BOUNDS, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn post_shutdown_nonblocking(raw_hwnd: isize) {
        if raw_hwnd == 0 {
            return;
        }
        unsafe {
            let hwnd = HWND(raw_hwnd as *mut c_void);
            if IsWindow(hwnd).as_bool() {
                let _ = PostMessageW(hwnd, WM_APP_SHUTDOWN, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn shutdown_curtain_window(raw_hwnd: isize, thread: Option<JoinHandle<()>>) {
        unsafe {
            let hwnd = HWND(raw_hwnd as *mut c_void);
            let tid = if IsWindow(hwnd).as_bool() {
                let tid = GetWindowThreadProcessId(hwnd, None);
                let _ = PostMessageW(hwnd, WM_APP_SHUTDOWN, WPARAM(0), LPARAM(0));
                tid
            } else {
                0
            };
            if let Some(handle) = thread {
                // Fast join path: Wait briefly then nudge with WM_QUIT if message queue stalled.
                let start = std::time::Instant::now();
                while !handle.is_finished() && start.elapsed() < Duration::from_millis(400) {
                    thread::sleep(Duration::from_millis(5));
                }
                if !handle.is_finished() && tid != 0 {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
                let _ = handle.join();
            }
        }
    }

    #[cfg(test)]
    pub fn verify_window_alive_and_excluded(raw_hwnd: isize) -> (bool, u32) {
        unsafe {
            let hwnd = HWND(raw_hwnd as *mut c_void);
            let alive = IsWindow(hwnd).as_bool();
            let mut aff = 0u32;
            if alive {
                let _ = GetWindowDisplayAffinity(hwnd, &mut aff);
            }
            (alive, aff)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_curtain_01_eligibility_and_blackout_circuit_breaker() {
        assert!(can_enable_privacy_curtain("dxgi_duplication", false).is_ok());
        assert!(can_enable_privacy_curtain("wgc_gpu_capture", false).is_ok());
        assert!(can_enable_privacy_curtain("gdi_gpu_fallback", false).is_err());
        assert!(can_enable_privacy_curtain("dxgi_duplication", true).is_err());
        assert!(can_enable_privacy_curtain("wgc_gpu_capture", true).is_err());

        // Test anti-blackout circuit breaker state transitions without touching display
        let mut c = PrivacyCurtain::new();
        c.synthetic_active = true;
        assert!(c.is_active());

        // 2 bad frames followed by 1 good frame resets counter and keeps curtain active
        assert!(!c.record_capture_health("dxgi_duplication", false, false));
        assert!(!c.record_capture_health("dxgi_duplication", false, false));
        assert!(c.is_active());
        assert!(!c.record_capture_health("dxgi_duplication", false, true));
        assert_eq!(c.consecutive_black_or_error, 0);
        assert!(c.is_active());

        // 3 consecutive bad frames trips circuit breaker and disables curtain immediately
        assert!(!c.record_capture_health("dxgi_duplication", false, false));
        assert!(!c.record_capture_health("dxgi_duplication", false, false));
        assert!(c.record_capture_health("dxgi_duplication", false, false));
        assert!(!c.is_active());

        // Mid-session fallback to Tier-3 GDI trips immediately on frame 1
        c.synthetic_active = true;
        assert!(c.record_capture_health("gdi_gpu_fallback", false, true));
        assert!(!c.is_active());

        // Mid-session Secure Desktop (UAC/Winlogon) trips immediately on frame 1
        c.synthetic_active = true;
        assert!(c.record_capture_health("wgc_gpu_capture", true, true));
        assert!(!c.is_active());
    }

    #[cfg(windows)]
    #[test]
    fn t_curtain_02_real_win32_lifecycle_and_drop_cleanup() {
        let mut curtain = PrivacyCurtain::new();
        // GDI backend MUST be rejected immediately before creating any window
        assert!(curtain.enable("gdi_gpu_fallback", false).is_err());
        assert!(!curtain.is_active());

        // Real Win32 WDA_EXCLUDEFROMCAPTURE lifecycle + Drop automatic teardown
        match curtain.enable("dxgi_duplication", false) {
            Ok(()) => {
                assert!(curtain.is_active());
                let raw_hwnd = curtain.raw_hwnd().expect("active curtain must hold HWND");
                let (alive, aff) = win32::verify_window_alive_and_excluded(raw_hwnd);
                assert!(alive, "curtain window must exist while active");
                assert_eq!(
                    aff,
                    windows::Win32::UI::WindowsAndMessaging::WDA_EXCLUDEFROMCAPTURE.0,
                    "curtain window must enforce WDA_EXCLUDEFROMCAPTURE"
                );
                // Drop WITHOUT explicitly calling disable() -> Drop MUST destroy HWND!
                drop(curtain);
                let (alive_after_drop, _) = win32::verify_window_alive_and_excluded(raw_hwnd);
                assert!(
                    !alive_after_drop,
                    "Drop must synchronously destroy privacy curtain HWND so physical display never stays black!"
                );
            }
            Err(err) => {
                // Headless CI / Session 0 without DWM composition may reject SetWindowDisplayAffinity;
                // verify zero leaked window & inactive state.
                assert!(!curtain.is_active());
                if std::env::var_os("CI").is_none() {
                    panic!("real desktop PrivacyCurtain::enable failed unexpectedly: {err}");
                }
            }
        }
    }
}
