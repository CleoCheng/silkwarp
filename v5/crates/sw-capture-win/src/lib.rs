//! Windows Desktop Capture engine with true cursor separation.
//!
//! Primary path: **DXGI Desktop Duplication** (`IDXGIOutputDuplication`) on the
//! matching hardware adapter (`PerMonitorV2` DPI aware), acquiring a GPU-resident
//! cursor-free `ID3D11Texture2D` plus independent pointer shape/position metadata.
//!
//! Automatic resilient fallback: if DXGI returns `E_ACCESSDENIED` (for example
//! when running inside a restricted/non-elevated token or when another process
//! holds exclusive desktop duplication), seamlessly falls back to Win32 `BitBlt`
//! (which ALSO excludes the cursor!) + `GetCursorInfo`/`GetIconInfo` bitmap
//! extraction uploaded to a GPU `ID3D11Texture2D` on the same hardware D3D11 device,
//! so the Media Foundation hardware encoder pipeline keeps working uninterrupted.

pub mod desktop;
pub mod display_mode;
pub mod virtual_display;
pub mod wgc;

pub use display_mode::{
    rank_display_mode_candidates, select_best_display_mode, DisplayModeCandidate, ModeMatchTier,
    ResolutionSwitchOutcome, SelectedDisplayMode,
};
pub use virtual_display::{
    detect_virtual_display_driver, is_sudovda_installed, VirtualDisplayDriverStatus,
};

#[cfg(windows)]
mod win_impl {
    use crate::display_mode::{
        rank_display_mode_candidates,
        win_mode::{
            apply_temporary_display_mode, enumerate_supported_modes, preflight_display_mode,
            query_current_devmode, resolve_device_name_from_point, restore_saved_display_mode,
            SavedDisplayMode,
        },
        DisplayModeCandidate, ResolutionSwitchOutcome,
    };
    use crate::virtual_display::VirtualDisplayGuard;
    use crate::wgc::win_wgc::WgcMonitorCapture;
    use anyhow::{anyhow, Context, Result};
    use std::time::{Duration, Instant};
    use sw_proto::{
        cursor::{
            hash_cursor_shape, normalize_dxgi_cursor, CursorShape, CursorState, RawCursorFormat,
        },
        DisplayInfo,
    };
    use windows::{
        core::Interface,
        Win32::{
            Devices::Display::{
                SetDisplayConfig, SDC_APPLY, SDC_TOPOLOGY_CLONE, SDC_TOPOLOGY_EXTEND,
                SDC_TOPOLOGY_EXTERNAL, SDC_TOPOLOGY_INTERNAL,
            },
            Foundation::{HMODULE, LUID, POINT},
            Graphics::{
                Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
                Direct3D11::{
                    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
                    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
                },
                Dxgi::{
                    Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutput5,
                    IDXGIOutputDuplication, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_ACCESS_LOST,
                    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_NOT_FOUND,
                    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
                    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
                    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
                    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
                },
                Gdi::{
                    BitBlt, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
                    GetObjectW, InvalidateRect, ReleaseDC, SelectObject, SetBrushOrgEx,
                    SetStretchBltMode, StretchBlt, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
                    DIB_RGB_COLORS, HALFTONE, SRCCOPY,
                },
            },
            UI::{
                HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
                WindowsAndMessaging::{
                    GetCursorInfo, GetIconInfo, GetSystemMetrics, CURSORINFO, CURSOR_SHOWING,
                    HCURSOR, ICONINFO, SM_CXSCREEN, SM_CYSCREEN,
                },
            },
        },
    };

    pub struct CapturedFrame {
        /// GPU-resident BGRA texture (cursor excluded).
        pub texture: Option<ID3D11Texture2D>,
        pub width: u32,
        pub height: u32,
        /// Populated only when the OS cursor bitmap changed.
        pub cursor_shape: Option<CursorShape>,
        /// Populated whenever cursor position or visibility updated.
        pub cursor_state: Option<CursorState>,
    }

    enum CaptureBackend {
        Dxgi {
            duplication: Option<IDXGIOutputDuplication>,
            output_index: u32,
            pointer_buf: Vec<u8>,
        },
        Wgc {
            wgc: WgcMonitorCapture,
            output_index: u32,
            started_at: Instant,
            real_frames: u64,
            last_frame_at: Instant,
            last_gdi_hash: u64,
            last_gdi_probe_at: Instant,
        },
        GdiFallback {
            hdc_mem: windows::Win32::Graphics::Gdi::HDC,
            hbm: windows::Win32::Graphics::Gdi::HBITMAP,
            bits_ptr: *mut u8,
            last_hcursor: isize,
            frame_count: u64,
            accum_capture_us: u64,
        },
    }

    // SAFETY: CaptureBackend is owned and driven exclusively by the single host capture loop.
    unsafe impl Send for CaptureBackend {}

    struct GdiProbeBuffer {
        hdc_mem: windows::Win32::Graphics::Gdi::HDC,
        hbm: windows::Win32::Graphics::Gdi::HBITMAP,
        bits_ptr: *mut u8,
        width: u32,
        height: u32,
    }

    // SAFETY: GdiProbeBuffer is owned and driven exclusively by the single host capture loop.
    unsafe impl Send for GdiProbeBuffer {}

    impl Drop for GdiProbeBuffer {
        fn drop(&mut self) {
            unsafe {
                if !self.hbm.is_invalid() {
                    let _ = DeleteObject(self.hbm);
                }
                if !self.hdc_mem.is_invalid() {
                    let _ = DeleteDC(self.hdc_mem);
                }
            }
        }
    }

    impl Drop for CaptureBackend {
        fn drop(&mut self) {
            if let CaptureBackend::GdiFallback { hdc_mem, hbm, .. } = self {
                unsafe {
                    if !hbm.is_invalid() {
                        let _ = DeleteObject(*hbm);
                    }
                    if !hdc_mem.is_invalid() {
                        let _ = DeleteDC(*hdc_mem);
                    }
                }
            }
        }
    }

    pub struct DxgiCapture {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        backend: CaptureBackend,
        width: u32,
        height: u32,
        monitor_left: i32,
        monitor_top: i32,
        monitor_phys_w: u32,
        monitor_phys_h: u32,
        target_output_index: u32,
        device_generation: u64,
        copy_tex: Option<ID3D11Texture2D>,
        last_shape_id: u64,
        last_pos: POINT,
        last_visible: bool,
        last_os_hcursor: isize,
        last_os_cursor_poll: Option<Instant>,
        dxgi_empty_timeouts: u32,
        dxgi_reinit_no_frame: u32,
        dxgi_prefer_legacy_v1: bool,
        dxgi_cooldown_until: Option<Instant>,
        last_dxgi_hresult: u32,
        dxgi_real_frames: u64,
        dxgi_started_at: Instant,
        last_dxgi_frame_at: Instant,
        seeded_by_gdi: bool,
        frozen_dxgi_fallback: bool,
        nudged_zero_dxgi: bool,
        last_gdi_hash: u64,
        last_gdi_probe_at: Option<Instant>,
        last_input_seq: u64,
        last_input_at: Option<Instant>,
        input_events_since_dxgi_frame: u32,
        gdi_probe_buf: Option<GdiProbeBuffer>,
        consecutive_black_frames: u32,
        last_reprobe_at: Instant,
        gdi_dxgi_probe_failures: u32,
        dxgi_probed_from_gdi: bool,
        last_known_desktop_name: Option<String>,
        virtual_display: Option<VirtualDisplayGuard>,
        active_device_name: Option<String>,
        saved_original_mode: Option<SavedDisplayMode>,
        pending_resolution_restore: bool,
        last_restore_retry_at: Option<Instant>,
        pub backend_name: &'static str,
    }

    impl Drop for DxgiCapture {
        fn drop(&mut self) {
            self.restore_display_resolution(false);
        }
    }

    struct OpenedDxgiOutput {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        duplication: IDXGIOutputDuplication,
        width: u32,
        height: u32,
        left: i32,
        top: i32,
        device_name: String,
        desc_label: String,
    }

    thread_local! {
        static CAPTURE_LAST_DESKTOP_SYNC: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    }

    struct DiscoveredOutput {
        adapter: IDXGIAdapter1,
        output: windows::Win32::Graphics::Dxgi::IDXGIOutput,
        adapter_name: String,
        device_name: String,
        width: u32,
        height: u32,
        left: i32,
        top: i32,
        is_primary: bool,
    }

    /// Exponential backoff schedule for non-black Tier-3 GDI -> Tier-1 DXGI self-heal probes.
    /// Prevents permanent lock-in after transient UAC/DWM/driver glitches while avoiding
    /// oscillation loops on permanently broken IddCx virtual displays.
    pub(crate) const GDI_DXGI_PROBE_BASE_SECS: u64 = 20;
    pub(crate) const GDI_DXGI_PROBE_MAX_SECS: u64 = 300;
    pub(crate) const GDI_DXGI_STABLE_RESET_FRAMES: u64 = 3;
    pub(crate) const GDI_DXGI_STABLE_RESET_SECS: u64 = 10;

    /// Returns true ONLY when DWM/GDI pixels demonstrably changed while DXGI delivered no pixel update.
    /// Never evicts a healthy DXGI duplication on a completely static desktop or hardware-cursor-only movement.
    pub(crate) fn should_declare_dxgi_frozen(
        gdi_pixels_changed: bool,
        dxgi_real_frames: u64,
        last_gdi_hash: u64,
        cur_hash: u64,
    ) -> bool {
        let _ = dxgi_real_frames;
        gdi_pixels_changed && last_gdi_hash != 0 && cur_hash != 0 && cur_hash != last_gdi_hash
    }

    /// Computes Tier-3 GDI capture dimensions for physical monitor `(phys_w, phys_h)`.
    ///
    /// Clarity-first contract:
    /// - Up to and including 4K UHD (`<= 3840x2160`): ALWAYS capture 1:1 native via `BitBlt(SRCCOPY)`
    ///   with zero CPU downscaling (preserves 1px CJK strokes and avoids slow GDI software StretchBlt!).
    /// - Above 4K (`> 3840` wide or `> 2160` tall, e.g. 5K/6K/8K ultrawide): preserve exact aspect ratio
    ///   within a `3840x2160` ceiling (even-aligned) and scale ONLY via `HALFTONE` + `SetBrushOrgEx(0, 0)`.
    pub(crate) fn compute_gdi_capture_dims(phys_w: u32, phys_h: u32) -> (u32, u32) {
        let pw = (phys_w & !1).max(640);
        let ph = (phys_h & !1).max(480);
        const MAX_GDI_NATIVE_W: u32 = 3840;
        const MAX_GDI_NATIVE_H: u32 = 2160;
        if pw <= MAX_GDI_NATIVE_W && ph <= MAX_GDI_NATIVE_H {
            return (pw, ph);
        }
        let scale_w = f64::from(MAX_GDI_NATIVE_W) / f64::from(pw);
        let scale_h = f64::from(MAX_GDI_NATIVE_H) / f64::from(ph);
        let s = scale_w.min(scale_h);
        let cap_w = (((f64::from(pw) * s).round() as u32) & !1).clamp(640, MAX_GDI_NATIVE_W);
        let cap_h = (((f64::from(ph) * s).round() as u32) & !1).clamp(480, MAX_GDI_NATIVE_H);
        (cap_w, cap_h)
    }

    pub(crate) fn gdi_dxgi_probe_interval(consecutive_failures: u32) -> Duration {
        let exp = consecutive_failures.min(4);
        let secs = GDI_DXGI_PROBE_BASE_SECS.saturating_mul(1u64 << exp);
        Duration::from_secs(secs.min(GDI_DXGI_PROBE_MAX_SECS))
    }

    pub(crate) fn should_probe_dxgi_from_gdi(
        on_secure_desktop: bool,
        cooldown_elapsed: bool,
        consecutive_black_frames: u32,
        elapsed_since_last_probe: Duration,
        consecutive_probe_failures: u32,
    ) -> bool {
        if on_secure_desktop || !cooldown_elapsed {
            return false;
        }
        // Black-screen fast recovery (monitor waking from sleep): keep 2s cadence.
        if consecutive_black_frames >= 15 {
            return elapsed_since_last_probe >= Duration::from_secs(2);
        }
        // Non-black live desktop: periodic low-overhead recovery with exponential backoff
        // 20s -> 40s -> 80s -> 160s -> 300s (cap).
        elapsed_since_last_probe >= gdi_dxgi_probe_interval(consecutive_probe_failures)
    }

    fn utf16z_to_string(slice: &[u16]) -> String {
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..end])
    }

    /// Fast 64-bit FNV-1a sparse pixel fingerprint across a 32x18 grid + bottom-right taskbar strip
    /// (<5 microseconds) used to prove DWM/GDI pixels updated while DXGI AcquireNextFrame stayed frozen.
    pub(crate) unsafe fn hash_dib_sparse(bits_ptr: *const u8, width: u32, height: u32) -> u64 {
        if bits_ptr.is_null() || width < 16 || height < 16 {
            return 0;
        }
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let step_x = (width / 32).max(1) as usize;
        let step_y = (height / 18).max(1) as usize;
        let stride = (width as usize) * 4;
        for gy in 0..18 {
            let y = (gy * step_y).min(height as usize - 1);
            let row = bits_ptr.add(y * stride);
            for gx in 0..32 {
                let x = (gx * step_x).min(width as usize - 1);
                let px = row.add(x * 4);
                let val = (u32::from(*px))
                    | (u32::from(*px.add(1)) << 8)
                    | (u32::from(*px.add(2)) << 16);
                h ^= u64::from(val);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        // Also sample bottom-right clock/tray strip so even idle minute rollovers are caught cleanly.
        let br_x0 = width.saturating_sub(260) as usize;
        let br_y0 = height.saturating_sub(64) as usize;
        for dy in (0..64).step_by(8) {
            let y = (br_y0 + dy).min(height as usize - 1);
            let row = bits_ptr.add(y * stride);
            for dx in (0..260).step_by(16) {
                let x = (br_x0 + dx).min(width as usize - 1);
                let px = row.add(x * 4);
                let val = (u32::from(*px))
                    | (u32::from(*px.add(1)) << 8)
                    | (u32::from(*px.add(2)) << 16);
                h ^= u64::from(val);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        if h == 0 {
            1
        } else {
            h
        }
    }

    /// Samples a sparse 16x16 grid across a 32-bit BGRA DIB to detect all-black frames
    /// (e.g. display powered off / sleeping / detached virtual display privacy state).
    unsafe fn dib_is_solid_black(bits_ptr: *const u8, width: u32, height: u32) -> bool {
        if bits_ptr.is_null() || width < 16 || height < 16 {
            return true;
        }
        let step_x = (width / 16).max(1) as usize;
        let step_y = (height / 16).max(1) as usize;
        let stride = (width as usize) * 4;
        for gy in 0..16 {
            let y = (gy * step_y).min(height as usize - 1);
            let row = bits_ptr.add(y * stride);
            for gx in 0..16 {
                let x = (gx * step_x).min(width as usize - 1);
                let px = row.add(x * 4);
                if *px != 0 || *px.add(1) != 0 || *px.add(2) != 0 {
                    return false;
                }
            }
        }
        true
    }

    fn create_gdi_dib_section(
        width: u32,
        height: u32,
    ) -> Result<(
        windows::Win32::Graphics::Gdi::HDC,
        windows::Win32::Graphics::Gdi::HBITMAP,
        *mut u8,
    )> {
        unsafe {
            let hdc_screen = GetDC(None);
            let hdc_mem = CreateCompatibleDC(hdc_screen);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut raw_bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let hbm = windows::Win32::Graphics::Gdi::CreateDIBSection(
                hdc_screen,
                &bmi,
                DIB_RGB_COLORS,
                &mut raw_bits,
                None,
                0,
            )
            .context("CreateDIBSection for GDI fallback failed")?;
            ReleaseDC(None, hdc_screen);
            SelectObject(hdc_mem, hbm);
            Ok((hdc_mem, hbm, raw_bits.cast::<u8>()))
        }
    }

    impl DxgiCapture {
        pub fn new(output_index: u32) -> Result<Self> {
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            let initial_desktop = crate::desktop::sync_thread_to_input_desktop_with_name()
                .map(|(_, name)| name)
                .unwrap_or(None);

            // Try multi-adapter DXGI Desktop Duplication first (with Primary display sorted to index 0).
            match Self::try_open_dxgi(output_index, false) {
                Ok(opened) => {
                    tracing::info!(
                        width = opened.width,
                        height = opened.height,
                        left = opened.left,
                        top = opened.top,
                        output_index,
                        display = %opened.desc_label,
                        backend = "dxgi_duplication",
                        "Desktop capture initialized"
                    );
                    return Ok(Self {
                        device: opened.device,
                        context: opened.context,
                        backend: CaptureBackend::Dxgi {
                            duplication: Some(opened.duplication),
                            output_index,
                            pointer_buf: Vec::with_capacity(64 * 1024),
                        },
                        width: opened.width,
                        height: opened.height,
                        monitor_left: opened.left,
                        monitor_top: opened.top,
                        monitor_phys_w: opened.width,
                        monitor_phys_h: opened.height,
                        target_output_index: output_index,
                        device_generation: 1,
                        copy_tex: None,
                        last_shape_id: 0,
                        last_pos: POINT { x: 0, y: 0 },
                        last_visible: false,
                        last_os_hcursor: 0,
                        last_os_cursor_poll: None,
                        dxgi_empty_timeouts: 0,
                        dxgi_reinit_no_frame: 0,
                        dxgi_prefer_legacy_v1: false,
                        dxgi_cooldown_until: None,
                        last_dxgi_hresult: 0,
                        dxgi_real_frames: 0,
                        dxgi_started_at: Instant::now(),
                        last_dxgi_frame_at: Instant::now(),
                        seeded_by_gdi: false,
                        frozen_dxgi_fallback: false,
                        nudged_zero_dxgi: false,
                        last_gdi_hash: 0,
                        last_gdi_probe_at: None,
                        last_input_seq: 0,
                        last_input_at: None,
                        input_events_since_dxgi_frame: 0,
                        gdi_probe_buf: None,
                        consecutive_black_frames: 0,
                        last_reprobe_at: Instant::now(),
                        gdi_dxgi_probe_failures: 0,
                        dxgi_probed_from_gdi: false,
                        last_known_desktop_name: initial_desktop,
                        virtual_display: None,
                        active_device_name: Some(opened.device_name),
                        saved_original_mode: None,
                        pending_resolution_restore: false,
                        last_restore_retry_at: None,
                        backend_name: "dxgi_duplication",
                    });
                }
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "DXGI Desktop Duplication unavailable; falling back to GPU-backed GDI capture + GetCursorInfo"
                    );
                }
            }

            // Resilient fallback: create hardware D3D11 device + persistent zero-alloc DIBSection BitBlt + GetCursorInfo!
            let (device, context) = Self::create_d3d11_device(None)?;
            let phys_w = unsafe { GetSystemMetrics(SM_CXSCREEN).max(640) as u32 };
            let phys_h = unsafe { GetSystemMetrics(SM_CYSCREEN).max(480) as u32 };
            let (width, height) = compute_gdi_capture_dims(phys_w, phys_h);
            let (hdc_mem, hbm, bits_ptr) = create_gdi_dib_section(width, height)?;
            let fallback_dev_name = resolve_device_name_from_point(0, 0);
            let mut cap = Self {
                device,
                context,
                backend: CaptureBackend::GdiFallback {
                    hdc_mem,
                    hbm,
                    bits_ptr,
                    last_hcursor: 0,
                    frame_count: 0,
                    accum_capture_us: 0,
                },
                width,
                height,
                monitor_left: 0,
                monitor_top: 0,
                monitor_phys_w: phys_w,
                monitor_phys_h: phys_h,
                target_output_index: output_index,
                device_generation: 1,
                copy_tex: None,
                last_shape_id: 0,
                last_pos: POINT { x: 0, y: 0 },
                last_visible: false,
                last_os_hcursor: 0,
                last_os_cursor_poll: None,
                dxgi_empty_timeouts: 0,
                dxgi_reinit_no_frame: 0,
                dxgi_prefer_legacy_v1: false,
                dxgi_cooldown_until: None,
                last_dxgi_hresult: 0,
                dxgi_real_frames: 0,
                dxgi_started_at: Instant::now(),
                last_dxgi_frame_at: Instant::now(),
                seeded_by_gdi: false,
                frozen_dxgi_fallback: false,
                nudged_zero_dxgi: false,
                last_gdi_hash: 0,
                last_gdi_probe_at: None,
                last_input_seq: 0,
                last_input_at: None,
                input_events_since_dxgi_frame: 0,
                gdi_probe_buf: None,
                consecutive_black_frames: 0,
                last_reprobe_at: Instant::now(),
                gdi_dxgi_probe_failures: 0,
                dxgi_probed_from_gdi: false,
                last_known_desktop_name: initial_desktop,
                virtual_display: None,
                active_device_name: fallback_dev_name,
                saved_original_mode: None,
                pending_resolution_restore: false,
                last_restore_retry_at: None,
                backend_name: "gdi_gpu_fallback",
            };
            cap.ensure_copy_texture_dims(width, height)?;
            tracing::info!(width, height, backend = cap.backend_name, "Desktop capture initialized");
            Ok(cap)
        }

        fn create_d3d11_device(adapter: Option<&IDXGIAdapter1>) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device = None;
            let mut context = None;
            let driver_type = if adapter.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            };
            let adapter_param = adapter.map(|a| a.cast::<windows::Win32::Graphics::Dxgi::IDXGIAdapter>().unwrap());
            unsafe {
                D3D11CreateDevice(
                    adapter_param.as_ref(),
                    driver_type,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .context("D3D11CreateDevice failed")?;
            }
            let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned null device"))?;
            let context = context.ok_or_else(|| anyhow!("D3D11CreateDevice returned null context"))?;
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                unsafe {
                    let _ = mt.SetMultithreadProtected(true);
                }
            }
            Ok((device, context))
        }

        fn collect_dxgi_outputs() -> Result<Vec<DiscoveredOutput>> {
            unsafe {
                let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
                let mut outputs = Vec::new();
                let mut adapter_idx = 0u32;
                loop {
                    let adapter = match factory.EnumAdapters1(adapter_idx) {
                        Ok(a) => a,
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(e) => return Err(e.into()),
                    };
                    adapter_idx += 1;
                    let adapter_name = adapter
                        .GetDesc1()
                        .map(|d| utf16z_to_string(&d.Description))
                        .unwrap_or_else(|_| format!("Adapter#{adapter_idx}"));

                    let mut out_idx = 0u32;
                    loop {
                        let output = match adapter.EnumOutputs(out_idx) {
                            Ok(o) => o,
                            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                            Err(_) => break,
                        };
                        out_idx += 1;
                        let Ok(desc) = output.GetDesc() else {
                            continue;
                        };
                        if !desc.AttachedToDesktop.as_bool() {
                            continue;
                        }
                        let width = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(1) as u32;
                        let height = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(1) as u32;
                        let left = desc.DesktopCoordinates.left;
                        let top = desc.DesktopCoordinates.top;
                        let is_primary = left == 0 && top == 0;
                        let device_name = utf16z_to_string(&desc.DeviceName);
                        outputs.push(DiscoveredOutput {
                            adapter: adapter.clone(),
                            output,
                            adapter_name: adapter_name.clone(),
                            device_name,
                            width,
                            height,
                            left,
                            top,
                            is_primary,
                        });
                    }
                }
                // Always sort Primary desktop (`0,0`) first so virtual/extended displays (e.g. UU 超级屏)
                // never steal monitor #0 from the real active desktop!
                outputs.sort_by(|a, b| {
                    b.is_primary
                        .cmp(&a.is_primary)
                        .then_with(|| a.left.cmp(&b.left))
                        .then_with(|| a.top.cmp(&b.top))
                });
                Ok(outputs)
            }
        }

        /// Picks the strongest hardware GPU adapter LUID + dedicated VRAM size (skipping Basic Render Driver)
        /// so on-demand virtual displays bind to the real GPU and pick an optimal resolution for iGPU vs dGPU.
        fn pick_best_hardware_gpu() -> Option<(LUID, usize)> {
            unsafe {
                let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
                let mut best: Option<(usize, usize, LUID)> = None;
                let mut idx = 0u32;
                loop {
                    let adapter = match factory.EnumAdapters1(idx) {
                        Ok(a) => a,
                        Err(_) => break,
                    };
                    idx += 1;
                    let Ok(desc) = adapter.GetDesc1() else {
                        continue;
                    };
                    if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
                        continue;
                    }
                    let name = utf16z_to_string(&desc.Description);
                    if name.contains("Basic Render Driver") {
                        continue;
                    }
                    let cand = (desc.DedicatedVideoMemory, desc.SharedSystemMemory, desc.AdapterLuid);
                    let better = match best {
                        None => true,
                        Some((best_ded, best_sh, _)) => {
                            cand.0 > best_ded || (cand.0 == best_ded && cand.1 > best_sh)
                        }
                    };
                    if better {
                        best = Some(cand);
                    }
                }
                best.map(|(ded_vram, _, luid)| (luid, ded_vram))
            }
        }

        /// Cycles Windows CCD topologies (`INTERNAL` -> `EXTERNAL` -> `EXTEND` -> `CLONE`) when 0
        /// desktop outputs are attached (e.g. after UU 超级屏 detached and left physical screens disabled).
        /// Returns `true` as soon as at least one attached DXGI output appears.
        fn restore_physical_display_topology() -> bool {
            let topologies = [
                ("INTERNAL", SDC_TOPOLOGY_INTERNAL),
                ("EXTERNAL", SDC_TOPOLOGY_EXTERNAL),
                ("EXTEND", SDC_TOPOLOGY_EXTEND),
                ("CLONE", SDC_TOPOLOGY_CLONE),
            ];
            for (label, flag) in topologies {
                let rc = unsafe { SetDisplayConfig(None, None, SDC_APPLY | flag) };
                if rc == 0 {
                    std::thread::sleep(Duration::from_millis(150));
                    if let Ok(found) = Self::collect_dxgi_outputs() {
                        if !found.is_empty() {
                            tracing::info!(
                                topology = label,
                                outputs = found.len(),
                                "Restored Windows physical display topology via SetDisplayConfig"
                            );
                            return true;
                        }
                    }
                }
            }
            false
        }

        fn try_open_dxgi(
            target_output_index: u32,
            prefer_legacy_v1: bool,
        ) -> Result<OpenedDxgiOutput> {
            let mut outputs = Self::collect_dxgi_outputs()?;
            if outputs.is_empty() {
                tracing::warn!("0 attached desktop DXGI outputs detected; requesting Windows CCD to restore display topology");
                let _ = Self::restore_physical_display_topology();
                outputs = Self::collect_dxgi_outputs()?;
                if outputs.is_empty() {
                    return Err(anyhow!("no attached desktop DXGI output found"));
                }
            }
            let preferred = (target_output_index as usize).min(outputs.len() - 1);
            let mut order: Vec<usize> = Vec::with_capacity(outputs.len());
            order.push(preferred);
            for i in 0..outputs.len() {
                if i != preferred {
                    order.push(i);
                }
            }

            let mut last_err = anyhow!("no DXGI output allowed DuplicateOutput");
            for idx in order {
                let cand = &outputs[idx];
                let Ok((device, context)) = Self::create_d3d11_device(Some(&cand.adapter)) else {
                    last_err = anyhow!("D3D11CreateDevice failed on adapter {}", cand.adapter_name);
                    continue;
                };
                let dupl_res = if !prefer_legacy_v1 {
                    if let Ok(output5) = cand.output.cast::<IDXGIOutput5>() {
                        // Prefer DuplicateOutput1 first: handles HDR / 10-bit / WCG & Indirect Virtual Displays.
                        let formats = [DXGI_FORMAT_B8G8R8A8_UNORM];
                        unsafe { output5.DuplicateOutput1(&device, 0, &formats) }.or_else(|_| {
                            let output1: IDXGIOutput1 = cand.output.cast()?;
                            unsafe { output1.DuplicateOutput(&device) }
                        })
                    } else {
                        let Ok(output1) = cand.output.cast::<IDXGIOutput1>() else {
                            continue;
                        };
                        unsafe { output1.DuplicateOutput(&device) }
                    }
                } else {
                    // Explicit IDXGIOutput1::DuplicateOutput fallback when DuplicateOutput1 hits IddCx/iGPU ACCESS_LOST.
                    let Ok(output1) = cand.output.cast::<IDXGIOutput1>() else {
                        continue;
                    };
                    unsafe { output1.DuplicateOutput(&device) }
                };
                match dupl_res {
                    Ok(dupl) => {
                        let label = format!(
                            "{} [{}] {}x{} primary={}",
                            cand.device_name, cand.adapter_name, cand.width, cand.height, cand.is_primary
                        );
                        return Ok(OpenedDxgiOutput {
                            device,
                            context,
                            duplication: dupl,
                            width: cand.width,
                            height: cand.height,
                            left: cand.left,
                            top: cand.top,
                            device_name: cand.device_name.clone(),
                            desc_label: label,
                        });
                    }
                    Err(e) => {
                        tracing::debug!(
                            adapter = %cand.adapter_name,
                            output = %cand.device_name,
                            width = cand.width,
                            height = cand.height,
                            primary = cand.is_primary,
                            %e,
                            "DXGI DuplicateOutput failed on candidate output"
                        );
                        last_err = anyhow!(
                            "DuplicateOutput failed on {} [{}]: {e}",
                            cand.device_name,
                            cand.adapter_name
                        );
                    }
                }
            }
            Err(last_err)
        }

        pub fn device(&self) -> &ID3D11Device {
            &self.device
        }

        pub fn context(&self) -> &ID3D11DeviceContext {
            &self.context
        }

        pub fn dimensions(&self) -> (u32, u32) {
            (self.width, self.height)
        }

        /// Active captured monitor physical desktop rectangle `(left, top, width, height)` in virtual screen pixels
        /// (always physical monitor dimensions even when GDI fallback downscales 4K -> 1080p for high FPS).
        pub fn active_monitor_rect(&self) -> (i32, i32, u32, u32) {
            (
                self.monitor_left,
                self.monitor_top,
                self.monitor_phys_w.max(1),
                self.monitor_phys_h.max(1),
            )
        }

        /// Monotonically increments whenever the underlying D3D11 device or capture backend is recreated
        /// (e.g., cross-adapter hot-plug when UU 超级屏 attaches/detaches), signaling `sw-host` to rebuild the encoder.
        pub fn device_generation(&self) -> u64 {
            self.device_generation
        }

        /// True when recent captured frames appear completely solid-black (e.g. monitor asleep / privacy screen).
        pub fn is_likely_black_screen(&self) -> bool {
            self.consecutive_black_frames >= 12 || (self.copy_tex.is_none() && self.dxgi_empty_timeouts >= 20)
        }

        /// Resets cached cursor handle/shape state at the start of every client session so new
        /// clients and reconnects ALWAYS receive the live initial `CursorShape` & `CursorState`.
        pub fn reset_cursor_for_new_session(&mut self) {
            self.last_os_hcursor = 0;
            self.last_shape_id = 0;
            self.last_pos = POINT {
                x: i32::MIN,
                y: i32::MIN,
            };
            self.last_os_cursor_poll = None;
            if let CaptureBackend::GdiFallback { last_hcursor, .. } = &mut self.backend {
                *last_hcursor = 0;
            }
        }

        /// Immediately extracts the current OS cursor bitmap via `GetCursorInfo` (used to satisfy
        /// `ControlReconfig { request_cursor_shape: true }` even before the first cursor change).
        pub fn extract_current_cursor(&mut self) -> Option<CursorShape> {
            unsafe {
                let mut ci = CURSORINFO {
                    cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                    ..Default::default()
                };
                if GetCursorInfo(&mut ci).is_err() {
                    return None;
                }
                let visible = (ci.flags.0 & CURSOR_SHOWING.0) != 0;
                let hcur_val = ci.hCursor.0 as isize;
                if !visible || hcur_val == 0 {
                    return None;
                }
                let shape = extract_hcursor_shape(ci.hCursor)?;
                self.last_os_hcursor = hcur_val;
                self.last_shape_id = shape.shape_id;
                if let CaptureBackend::GdiFallback { last_hcursor, .. } = &mut self.backend {
                    *last_hcursor = hcur_val;
                }
                Some(shape)
            }
        }

        /// Observes monotonically increasing host input sequence so the Frozen-DXGI watchdog can
        /// verify within <300ms whether DWM/GDI updated while DXGI delivered zero pixel frames.
        pub fn observe_input_seq(&mut self, seq: u64) {
            if seq != self.last_input_seq {
                self.last_input_seq = seq;
                self.last_input_at = Some(Instant::now());
                self.input_events_since_dxgi_frame =
                    self.input_events_since_dxgi_frame.saturating_add(1);
            }
        }

        /// Tries Tier-2 zero-copy GPU `Windows.Graphics.Capture` (`WGC`) before falling back to
        /// Tier-3 fast GPU-backed GDI capture. WGC avoids all 4K CPU readback/upload overhead!
        /// Skips WGC on Windows secure desktops (`Winlogon` / UAC / Lock screen) where WGC cannot capture.
        fn switch_to_wgc_or_gdi_fallback(&mut self, output_index: u32, frozen_dxgi: bool) -> Result<bool> {
            if let CaptureBackend::Dxgi { duplication, .. } = &mut self.backend {
                duplication.take();
            }
            if crate::desktop::current_input_desktop_name()
                .as_deref()
                .is_some_and(crate::desktop::is_secure_desktop_name)
            {
                tracing::info!("Active input desktop is a secure desktop; bypassing WGC straight to GDI capture");
                return self.switch_to_gdi_fallback(output_index, frozen_dxgi);
            }
            match WgcMonitorCapture::new(&self.device, self.monitor_left, self.monitor_top) {
                Ok(wgc) => {
                    let w = wgc.width.max(64);
                    let h = wgc.height.max(64);
                    let dims_changed = w != self.width || h != self.height;
                    self.width = w;
                    self.height = h;
                    self.monitor_phys_w = w;
                    self.monitor_phys_h = h;
                    if dims_changed {
                        self.copy_tex = None;
                    }
                    self.ensure_copy_texture_dims(w, h)?;
                    let now = Instant::now();
                    self.backend = CaptureBackend::Wgc {
                        wgc,
                        output_index,
                        started_at: now,
                        real_frames: 0,
                        last_frame_at: now,
                        last_gdi_hash: self.last_gdi_hash,
                        last_gdi_probe_at: now,
                    };
                    self.target_output_index = output_index;
                    self.last_reprobe_at = now;
                    self.dxgi_empty_timeouts = 0;
                    self.frozen_dxgi_fallback = frozen_dxgi;
                    self.backend_name = "wgc_gpu_capture";
                    tracing::info!(
                        width = w,
                        height = h,
                        gen = self.device_generation,
                        frozen_dxgi,
                        "Switched capture seamlessly to Tier-2 zero-copy Windows.Graphics.Capture (WGC)"
                    );
                    Ok(true)
                }
                Err(err) => {
                    tracing::warn!(%err, "Tier-2 WGC monitor capture unavailable; falling back to fast GPU-backed GDI capture");
                    self.switch_to_gdi_fallback(output_index, frozen_dxgi)
                }
            }
        }

        /// Switches directly into Tier-3 GPU-backed GDI capture at 1:1 native dimensions (up to 4K UHD)
        /// preserving crisp 1px text strokes while keeping physical mouse mapping exact.
        fn switch_to_gdi_fallback(&mut self, output_index: u32, frozen_dxgi: bool) -> Result<bool> {
            self.target_output_index = output_index;
            self.last_reprobe_at = Instant::now();
            self.dxgi_empty_timeouts = 0;
            self.gdi_probe_buf = None;
            self.frozen_dxgi_fallback = frozen_dxgi;

            let was_gpu_backend = matches!(
                self.backend,
                CaptureBackend::Dxgi { .. } | CaptureBackend::Wgc { .. }
            );
            if let CaptureBackend::Dxgi { duplication, .. } = &mut self.backend {
                duplication.take();
            }

            let is_primary = self.monitor_left == 0 && self.monitor_top == 0;
            let (phys_w, phys_h) = if is_primary {
                let w = unsafe { GetSystemMetrics(SM_CXSCREEN).max(640) as u32 };
                let h = unsafe { GetSystemMetrics(SM_CYSCREEN).max(480) as u32 };
                (w, h)
            } else {
                (self.monitor_phys_w.max(640), self.monitor_phys_h.max(480))
            };
            // Clarity-first policy: capture 1:1 native up to 3840x2160 via zero-downscale BitBlt;
            // only >4K screens scale aspect-preserving into 3840x2160 via HALFTONE + SetBrushOrgEx.
            let (cap_w, cap_h) = compute_gdi_capture_dims(phys_w, phys_h);

            let need_new_backend = !matches!(self.backend, CaptureBackend::GdiFallback { .. });
            if need_new_backend && !was_gpu_backend {
                let (device, context) = Self::create_d3d11_device(None)?;
                self.device = device;
                self.context = context;
                self.device_generation = self.device_generation.wrapping_add(1);
            }
            if need_new_backend || cap_w != self.width || cap_h != self.height {
                let (hdc_mem, hbm, bits_ptr) = create_gdi_dib_section(cap_w, cap_h)?;
                self.backend = CaptureBackend::GdiFallback {
                    hdc_mem,
                    hbm,
                    bits_ptr,
                    last_hcursor: 0,
                    frame_count: 0,
                    accum_capture_us: 0,
                };
                let dims_changed = cap_w != self.width || cap_h != self.height;
                self.width = cap_w;
                self.height = cap_h;
                self.monitor_phys_w = phys_w;
                self.monitor_phys_h = phys_h;
                if is_primary {
                    self.monitor_left = 0;
                    self.monitor_top = 0;
                }
                if dims_changed {
                    self.copy_tex = None;
                }
                if self.ensure_copy_texture_dims(cap_w, cap_h).is_err() {
                    let (device, context) = Self::create_d3d11_device(None)?;
                    self.device = device;
                    self.context = context;
                    self.device_generation = self.device_generation.wrapping_add(1);
                    self.copy_tex = None;
                    self.ensure_copy_texture_dims(cap_w, cap_h)?;
                }
                self.backend_name = "gdi_gpu_fallback";
                tracing::info!(
                    cap_w,
                    cap_h,
                    phys_w,
                    phys_h,
                    gen = self.device_generation,
                    frozen_dxgi,
                    last_dxgi_err = format_args!("0x{:08X}", self.last_dxgi_hresult),
                    "Switched capture cleanly to native-clarity GPU-backed GDI fallback"
                );
                return Ok(true);
            }
            Ok(false)
        }

        /// Synchronizes the calling OS thread to Windows' active input desktop (`Default` <-> `Winlogon` / UAC).
        /// Per-thread 150ms throttle makes this resilient across Tokio worker thread migrations with near-zero cost.
        fn sync_input_desktop_if_needed(&mut self, force: bool, allow_reinit: bool) -> bool {
            let now = Instant::now();
            let due = force
                || CAPTURE_LAST_DESKTOP_SYNC.with(|cell| {
                    cell.get()
                        .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(150))
                });
            if !due {
                return false;
            }
            CAPTURE_LAST_DESKTOP_SYNC.with(|cell| cell.set(Some(now)));

            let (thread_switched, cur_name) =
                crate::desktop::sync_thread_to_input_desktop_with_name().unwrap_or((false, None));
            let global_changed = match (&self.last_known_desktop_name, &cur_name) {
                (Some(prev), Some(curr)) => !prev.eq_ignore_ascii_case(curr),
                (None, Some(_)) => true,
                _ => false,
            };
            if cur_name.is_some() {
                self.last_known_desktop_name = cur_name.clone();
            }

            let on_secure = cur_name
                .as_deref()
                .is_some_and(crate::desktop::is_secure_desktop_name);
            let on_default_desktop = cur_name
                .as_deref()
                .is_some_and(|n| !crate::desktop::is_secure_desktop_name(n));

            if global_changed {
                // Reset 3-strike circuit breaker and GDI->DXGI backoff on genuine desktop transitions (`Default` <-> `Winlogon`).
                self.dxgi_reinit_no_frame = 0;
                self.dxgi_cooldown_until = None;
                self.frozen_dxgi_fallback = false;
                self.gdi_dxgi_probe_failures = 0;
                self.dxgi_probed_from_gdi = false;
                tracing::info!(
                    desktop = ?cur_name,
                    on_secure,
                    backend = self.backend_name,
                    "Detected Windows input desktop switch; resetting DXGI breaker and rebinding capture"
                );
                let mut reinit_done = false;
                if on_default_desktop
                    && self.pending_resolution_restore
                    && self.saved_original_mode.is_some()
                {
                    tracing::info!(
                        desktop = ?cur_name,
                        "Returned to Default desktop with pending display resolution restore; retrying automatically"
                    );
                    let restored = self.restore_display_resolution(allow_reinit);
                    reinit_done = restored && allow_reinit;
                }
                if allow_reinit && !reinit_done {
                    // Rebind cleanly on desktop transition (also drops WGC when entering Winlogon/UAC,
                    // since switch_to_wgc_or_gdi_fallback bypasses WGC on secure desktops).
                    let _ = self.reinitialize(self.target_output_index);
                }
                return true;
            }
            if on_default_desktop
                && self.pending_resolution_restore
                && self.saved_original_mode.is_some()
                && self
                    .last_restore_retry_at
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
            {
                tracing::info!(
                    desktop = ?cur_name,
                    "Retrying pending display resolution restore on Default desktop"
                );
                let restored = self.restore_display_resolution(allow_reinit);
                if restored {
                    return true;
                }
            }
            thread_switched
        }

        /// Handles a DXGI `AcquireNextFrame` failure with a 3-strike zero-frame thrash circuit breaker:
        /// - Strike 1: drop old duplication, wait 80ms, retry `DuplicateOutput1`.
        /// - Strike 2: drop old duplication, wait 120ms, retry plain `IDXGIOutput1::DuplicateOutput`.
        /// - Strike 3+: switch cleanly to GPU-backed GDI capture (15s cooldown, or exponential backoff if
        ///   triggered during a GDI->DXGI self-heal probe) so we NEVER loop rebuilds at 0 FPS!
        pub fn handle_dxgi_failure(&mut self, output_index: u32, err_code: u32) {
            self.last_dxgi_hresult = err_code;
            if let CaptureBackend::Dxgi { duplication, .. } = &mut self.backend {
                duplication.take();
            }
            if self.sync_input_desktop_if_needed(true, false) {
                // Genuine desktop switch (e.g. UAC / LockScreen): reset strikes and rebind immediately!
                self.dxgi_reinit_no_frame = 0;
                self.dxgi_cooldown_until = None;
                let _ = self.reinitialize(output_index);
                return;
            }
            self.dxgi_reinit_no_frame = self.dxgi_reinit_no_frame.saturating_add(1);
            if self.dxgi_reinit_no_frame >= 3 {
                tracing::warn!(
                    strikes = self.dxgi_reinit_no_frame,
                    err = format_args!("0x{:08X}", err_code),
                    probed_from_gdi = self.dxgi_probed_from_gdi,
                    "DXGI AcquireNextFrame failed repeatedly without producing a frame; tripping circuit breaker to GPU-backed GDI capture"
                );
                if self.dxgi_probed_from_gdi {
                    self.gdi_dxgi_probe_failures = self.gdi_dxgi_probe_failures.saturating_add(1);
                    self.dxgi_probed_from_gdi = false;
                    let backoff = gdi_dxgi_probe_interval(self.gdi_dxgi_probe_failures);
                    self.dxgi_cooldown_until = Some(Instant::now() + backoff);
                } else {
                    self.dxgi_cooldown_until = Some(Instant::now() + Duration::from_secs(15));
                }
                let _ = self.switch_to_wgc_or_gdi_fallback(output_index, false);
                return;
            }
            if self.dxgi_reinit_no_frame == 2 {
                self.dxgi_prefer_legacy_v1 = true;
                std::thread::sleep(Duration::from_millis(120));
            } else {
                std::thread::sleep(Duration::from_millis(80));
            }
            let _ = self.reinitialize(output_index);
        }

        /// Re-probes live Windows display topology across ALL adapters (handling UU 超级屏 attach/detach,
        /// monitor sleep wake-up, resolution switches, and seamless DXGI <-> GDI hot-switching).
        pub fn reinitialize(&mut self, output_index: u32) -> Result<bool> {
            let _ = crate::desktop::sync_thread_to_input_desktop();
            self.target_output_index = output_index;
            self.last_reprobe_at = Instant::now();
            self.dxgi_empty_timeouts = 0;

            // Always release any existing IDXGIOutputDuplication BEFORE creating a new one!
            if let CaptureBackend::Dxgi { duplication, .. } = &mut self.backend {
                duplication.take();
            }

            let in_cooldown = self
                .dxgi_cooldown_until
                .map(|t| Instant::now() < t)
                .unwrap_or(false);

            if !in_cooldown {
                if let Ok(opened) = Self::try_open_dxgi(output_index, self.dxgi_prefer_legacy_v1) {
                    self.device = opened.device;
                    self.context = opened.context;
                    self.backend = CaptureBackend::Dxgi {
                        duplication: Some(opened.duplication),
                        output_index,
                        pointer_buf: Vec::with_capacity(64 * 1024),
                    };
                    self.width = opened.width;
                    self.height = opened.height;
                    self.monitor_left = opened.left;
                    self.monitor_top = opened.top;
                    self.monitor_phys_w = opened.width;
                    self.monitor_phys_h = opened.height;
                    self.active_device_name = Some(opened.device_name);
                    self.copy_tex = None;
                    self.device_generation = self.device_generation.wrapping_add(1);
                    self.consecutive_black_frames = 0;
                    self.dxgi_real_frames = 0;
                    self.dxgi_started_at = Instant::now();
                    self.last_dxgi_frame_at = Instant::now();
                    self.seeded_by_gdi = false;
                    self.frozen_dxgi_fallback = false;
                    self.nudged_zero_dxgi = false;
                    self.last_gdi_hash = 0;
                    self.last_gdi_probe_at = None;
                    self.input_events_since_dxgi_frame = 0;
                    self.gdi_probe_buf = None;
                    self.backend_name = "dxgi_duplication";
                    tracing::info!(
                        width = opened.width,
                        height = opened.height,
                        display = %opened.desc_label,
                        legacy_v1 = self.dxgi_prefer_legacy_v1,
                        gen = self.device_generation,
                        "Reinitialized DXGI capture across live display topology"
                    );
                    return Ok(true);
                }
            }

            self.switch_to_wgc_or_gdi_fallback(output_index, self.frozen_dxgi_fallback)
        }

        /// True when Windows currently has at least one desktop-attached DXGI output.
        pub fn has_attached_dxgi_output(&self) -> bool {
            Self::collect_dxgi_outputs()
                .map(|v| !v.is_empty())
                .unwrap_or(false)
        }

        /// True when SilkWarp v5 has an active session-scoped SudoVDA virtual display plugged in.
        pub fn virtual_display_active(&self) -> bool {
            self.virtual_display.is_some()
        }

        /// Unplugs any session-scoped SudoVDA virtual display on client disconnect (zero ghost monitors!).
        pub fn release_virtual_display(&mut self) {
            self.dxgi_reinit_no_frame = 0;
            self.dxgi_prefer_legacy_v1 = false;
            if self.virtual_display.take().is_some() {
                // Only clear DXGI cooldown when a virtual display topology actually changed!
                self.dxgi_cooldown_until = None;
                self.frozen_dxgi_fallback = false;
                self.gdi_dxgi_probe_failures = 0;
                self.dxgi_probed_from_gdi = false;
                // Drop triggers IOCTL_REMOVE_VIRTUAL_DISPLAY + stops watchdog ping thread cleanly.
                let _ = self.reinitialize(self.target_output_index);
            }
        }

        /// Guarantees the remote host has at least one live, desktop-attached display for an incoming
        /// (or mid-session headless) remote control session:
        /// 1. If a real/existing attached DXGI output already exists -> refresh capture cleanly (never touches SudoVDA).
        /// 2. If 0 outputs exist (lid-closed laptop / headless PC / UU 超级屏 detached) -> try Windows CCD topologies first.
        /// 3. If still 0 outputs -> hot-plug a session-scoped SudoVDA virtual display bound to the hardware GPU
        ///    (1080p60 on iGPUs <2GB dedicated VRAM for rock-solid low-latency encoding & high FPS; up to 1440p60 on dGPUs),
        ///    wait for Windows WDDM/DWM to attach it, and bind DXGI Desktop Duplication directly to it!
        pub fn ensure_live_display_for_session(
            &mut self,
            output_index: u32,
            desired_w: u32,
            desired_h: u32,
            desired_fps: u16,
        ) {
            self.dxgi_reinit_no_frame = 0;
            self.dxgi_prefer_legacy_v1 = false;
            self.last_dxgi_hresult = 0;

            if self.has_attached_dxgi_output() {
                // Keep active Frozen-DXGI cooldown on quick reconnects so we don't freeze again on broken IddCx outputs.
                if !self.frozen_dxgi_fallback
                    || self
                        .dxgi_cooldown_until
                        .is_none_or(|t| Instant::now() >= t)
                {
                    self.dxgi_cooldown_until = None;
                }
                self.refresh_for_new_session(output_index);
                return;
            }

            self.dxgi_cooldown_until = None;
            self.frozen_dxgi_fallback = false;
            self.gdi_dxgi_probe_failures = 0;
            self.dxgi_probed_from_gdi = false;

            tracing::warn!(
                desired_w,
                desired_h,
                desired_fps,
                "Host has 0 attached desktop displays; attempting CCD physical topology + SudoVDA virtual display recovery"
            );

            if Self::restore_physical_display_topology() {
                let _ = self.reinitialize(output_index);
                return;
            }

            // Helper to wait for Windows WDDM + CCD to attach the newly plugged SudoVDA monitor.
            let wait_for_attach = |cap: &DxgiCapture, max_steps: usize| -> bool {
                for step in 0..max_steps {
                    std::thread::sleep(Duration::from_millis(100));
                    if cap.has_attached_dxgi_output() {
                        return true;
                    }
                    if step == 5 || step == 11 || step == 17 {
                        unsafe {
                            let _ = SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND);
                            let _ = SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTERNAL);
                        }
                    }
                }
                false
            };

            // Choose an optimal virtual display resolution based on GPU tier:
            // - Integrated GPUs (< 2 GiB dedicated VRAM, e.g. Intel Iris Xe): 1920x1080@60 (4x lighter VRAM/encode + 30-60 FPS even on fallback!)
            // - Discrete GPUs (>= 2 GiB dedicated VRAM): up to 2560x1440@60 matching requested resolution.
            let gpu_info = Self::pick_best_hardware_gpu();
            let is_discrete_gpu = gpu_info
                .map(|(_, ded_vram)| ded_vram >= 2 * 1024 * 1024 * 1024)
                .unwrap_or(false);
            let (max_vda_w, max_vda_h) = if is_discrete_gpu {
                (2560u32, 1440u32)
            } else {
                (1920u32, 1080u32)
            };
            let (target_w, target_h) = if desired_w >= 1280 && desired_h >= 720 {
                (
                    desired_w.clamp(1280, max_vda_w) & !1,
                    desired_h.clamp(720, max_vda_h) & !1,
                )
            } else {
                (1920, 1080)
            };

            let mut used_explicit_luid = false;
            if self.virtual_display.is_none() {
                let gpu_luid = gpu_info.map(|(luid, _)| luid);
                used_explicit_luid = gpu_luid.is_some();
                let activated = VirtualDisplayGuard::activate(target_w, target_h, desired_fps, gpu_luid)
                    .or_else(|err| {
                        if target_w > 1920 || target_h > 1080 {
                            tracing::warn!(
                                %err,
                                target_w,
                                target_h,
                                "High-res SudoVDA activation failed; retrying at 1920x1080@60"
                            );
                            VirtualDisplayGuard::activate(1920, 1080, 60, gpu_luid)
                        } else {
                            Err(err)
                        }
                    });
                match activated {
                    Ok(guard) => {
                        self.virtual_display = Some(guard);
                    }
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            "On-demand SudoVDA virtual display unavailable on headless host; staying on fallback capture"
                        );
                        self.refresh_for_new_session(output_index);
                        return;
                    }
                }
            }

            let mut attached = wait_for_attach(self, 20);
            // Multi-GPU / Optimus safety net: if explicit dGPU LUID failed to attach an active desktop path,
            // fall back once to Windows default WDDM adapter (render_adapter_luid = None) at 1920x1080@60!
            if !attached && used_explicit_luid {
                tracing::warn!("SudoVDA did not attach output on preferred GPU LUID; retrying on Windows default WDDM adapter");
                self.virtual_display = None;
                std::thread::sleep(Duration::from_millis(120));
                if let Ok(guard) = VirtualDisplayGuard::activate(1920, 1080, 60, None) {
                    self.virtual_display = Some(guard);
                    attached = wait_for_attach(self, 20);
                }
            }

            if attached {
                // Give Windows DWM + IddCx 250ms to finish settling the new virtual monitor swapchain before DuplicateOutput!
                std::thread::sleep(Duration::from_millis(250));
                let _ = self.reinitialize(0);
                if self.backend_name != "dxgi_duplication" {
                    std::thread::sleep(Duration::from_millis(250));
                    let _ = self.reinitialize(0);
                }
                tracing::info!(
                    backend = self.backend_name,
                    width = self.width,
                    height = self.height,
                    "Headless virtual display attached and capture bound successfully"
                );
            } else {
                tracing::warn!("SudoVDA virtual display plugged in, but Windows did not attach a DXGI output in time");
                self.refresh_for_new_session(output_index);
            }
        }

        /// Called when a new remote client connects so stale boot-time display topology / resolution
        /// (e.g. UU 超级屏 attached/detached while host was idle) is refreshed before encoding starts.
        pub fn refresh_for_new_session(&mut self, output_index: u32) {
            let live_w = unsafe { GetSystemMetrics(SM_CXSCREEN).max(640) as u32 };
            let live_h = unsafe { GetSystemMetrics(SM_CYSCREEN).max(480) as u32 };
            let in_frozen_cooldown = self.frozen_dxgi_fallback
                && self
                    .dxgi_cooldown_until
                    .is_some_and(|t| Instant::now() < t);
            let is_fallback = matches!(
                self.backend,
                CaptureBackend::GdiFallback { .. } | CaptureBackend::Wgc { .. }
            );
            let should_reprobe = (is_fallback && !in_frozen_cooldown)
                || self.copy_tex.is_none()
                || live_w != self.monitor_phys_w
                || live_h != self.monitor_phys_h;
            if should_reprobe {
                let _ = self.reinitialize(output_index);
            }
        }

        /// Enumerates all desktop-attached DXGI displays (Primary first) for multi-monitor switching.
        pub fn list_displays(&self) -> Vec<DisplayInfo> {
            let mut displays = Vec::new();
            let mode_tag = match (
                self.backend_name,
                self.virtual_display.is_some(),
                self.frozen_dxgi_fallback,
                self.last_dxgi_hresult,
            ) {
                ("dxgi_duplication", true, _, _) => " [dxgi-vda]".to_string(),
                ("dxgi_duplication", false, _, _) => String::new(),
                ("wgc_gpu_capture", true, _, _) => " [wgc-vda]".to_string(),
                ("wgc_gpu_capture", false, _, _) => " [wgc-live]".to_string(),
                (_, true, _, 0) => " [gdi-vda]".to_string(),
                (_, true, _, code) => format!(" [gdi-vda err=0x{code:08X}]"),
                (_, false, true, _) => " [gdi-live]".to_string(),
                (_, false, false, 0) => " [gdi]".to_string(),
                (_, false, false, code) => format!(" [gdi err=0x{code:08X}]"),
            };
            if let Ok(found) = Self::collect_dxgi_outputs() {
                for (i, out) in found.into_iter().enumerate() {
                    let suffix = if i == 0 { mode_tag.as_str() } else { "" };
                    displays.push(DisplayInfo {
                        index: i as u8,
                        width: out.width as u16,
                        height: out.height as u16,
                        refresh_hz: 60,
                        primary: out.is_primary,
                        name: format!("{} ({}){}", out.device_name, out.adapter_name, suffix),
                    });
                }
            }
            if displays.is_empty() {
                displays.push(DisplayInfo {
                    index: 0,
                    width: self.width as u16,
                    height: self.height as u16,
                    refresh_hz: 60,
                    primary: true,
                    name: format!("Primary Display{mode_tag}"),
                });
            }
            displays
        }

        /// Resolves the Win32 GDI device name (`\\.\DISPLAY1`, etc.) of the currently captured display.
        pub fn active_display_device_name(&self) -> Option<String> {
            self.active_device_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| resolve_device_name_from_point(self.monitor_left, self.monitor_top))
        }

        /// Enumerates all supported graphics modes for the active display (read-only, zero screen mutation).
        pub fn list_supported_modes_for_active(&self) -> Vec<DisplayModeCandidate> {
            let Some(dev_name) = self.active_display_device_name() else {
                return Vec::new();
            };
            enumerate_supported_modes(&dev_name)
        }

        /// Returns `true` if a temporary session resolution override is currently active and pending restore.
        pub fn has_modified_resolution(&self) -> bool {
            self.saved_original_mode.is_some()
        }

        /// Temporarily switches the active display's OS resolution for the current remote session.
        ///
        /// Safety invariants:
        /// - Refuses to modify display settings while on a Windows secure desktop (`Winlogon`/UAC/lock screen).
        /// - Runs `ChangeDisplaySettingsExW(..., CDS_TEST, None)` preflight before applying any candidate.
        /// - Preserves the FIRST pre-session `DEVMODEW` across repeated switches (`2K -> 1080P -> 720P`).
        /// - Strictly applies `CDS_TYPE(0)` (never `CDS_UPDATEREGISTRY`), so the Windows registry is never polluted.
        pub fn set_display_resolution(
            &mut self,
            target_w: u32,
            target_h: u32,
        ) -> ResolutionSwitchOutcome {
            if crate::desktop::current_input_desktop_name()
                .as_deref()
                .is_some_and(crate::desktop::is_secure_desktop_name)
            {
                tracing::warn!(
                    target_w,
                    target_h,
                    "Refusing OS display resolution change while on Windows secure desktop"
                );
                return ResolutionSwitchOutcome::RejectedSecureDesktop;
            }
            let Some(device_name) = self.active_display_device_name() else {
                return ResolutionSwitchOutcome::UnsupportedOrFailed {
                    disp_change_code: -1,
                };
            };
            let Some((cur_dm, cur_cand)) = query_current_devmode(&device_name) else {
                return ResolutionSwitchOutcome::UnsupportedOrFailed {
                    disp_change_code: -1,
                };
            };
            if cur_dm.dmPelsWidth == target_w && cur_dm.dmPelsHeight == target_h {
                return ResolutionSwitchOutcome::AlreadyAtTarget {
                    width: target_w,
                    height: target_h,
                };
            }

            let supported = enumerate_supported_modes(&device_name);
            let ranked = rank_display_mode_candidates(&supported, cur_cand, target_w, target_h);
            if ranked.is_empty() {
                return ResolutionSwitchOutcome::UnsupportedOrFailed {
                    disp_change_code: -2,
                };
            }

            let mut last_code: i32 = -2;
            let mut dropped_duplication = false;
            for sel in ranked {
                let next_dm = match preflight_display_mode(&device_name, &cur_dm, sel.mode) {
                    Ok(dm) => dm,
                    Err(code) => {
                        last_code = code;
                        continue;
                    }
                };

                // If another display still holds an unrestored override, restore it before saving this display.
                // If restoring the previous display fails, refuse to overwrite its snapshot and abort cleanly.
                let prev_other_device = self
                    .saved_original_mode
                    .as_ref()
                    .filter(|prev| !prev.device_name.eq_ignore_ascii_case(&device_name))
                    .map(|prev| prev.device_name.clone());
                if let Some(prev_device) = prev_other_device {
                    if !self.restore_display_resolution(false) {
                        tracing::warn!(
                            prev_device = %prev_device,
                            new_device = %device_name,
                            "Failed to restore previous monitor resolution; refusing to overwrite saved snapshot"
                        );
                        last_code = -1;
                        break;
                    }
                }

                // Save pre-session DEVMODEW ONLY once per device (never overwrite across chained switches!).
                let newly_saved = if self.saved_original_mode.is_none() {
                    self.saved_original_mode = Some(SavedDisplayMode {
                        device_name: device_name.clone(),
                        devmode: cur_dm,
                    });
                    true
                } else {
                    false
                };

                // Drop existing DXGI duplication before changing the OS display mode.
                if let CaptureBackend::Dxgi { duplication, .. } = &mut self.backend {
                    if duplication.take().is_some() {
                        dropped_duplication = true;
                    }
                }

                match apply_temporary_display_mode(&device_name, &next_dm, sel.tier) {
                    Ok(()) => {
                        self.pending_resolution_restore = false;
                        std::thread::sleep(Duration::from_millis(120));
                        self.active_device_name = Some(device_name);
                        self.monitor_phys_w = sel.mode.width;
                        self.monitor_phys_h = sel.mode.height;
                        let _ = self.reinitialize(self.target_output_index);
                        return ResolutionSwitchOutcome::AppliedOsMode {
                            width: sel.mode.width,
                            height: sel.mode.height,
                            refresh_hz: sel.mode.refresh_hz,
                            tier: sel.tier,
                        };
                    }
                    Err(code) => {
                        last_code = code;
                        if newly_saved {
                            self.saved_original_mode = None;
                        }
                    }
                }
            }

            // Guarantee DXGI duplication is NEVER left as `None` when resolution switching fails.
            if dropped_duplication
                || matches!(
                    self.backend,
                    CaptureBackend::Dxgi {
                        duplication: None,
                        ..
                    }
                )
            {
                let _ = self.reinitialize(self.target_output_index);
            }

            ResolutionSwitchOutcome::UnsupportedOrFailed {
                disp_change_code: last_code,
            }
        }

        /// Restores the saved pre-session display resolution (if any). Returns `true` only when
        /// Win32 actually restored the saved mode; on failure, preserves `saved_original_mode` for retry.
        pub fn restore_display_resolution(&mut self, reinit_capture: bool) -> bool {
            self.restore_display_resolution_with(reinit_capture, restore_saved_display_mode)
        }

        fn restore_display_resolution_with<F>(
            &mut self,
            reinit_capture: bool,
            restore_fn: F,
        ) -> bool
        where
            F: FnOnce(&SavedDisplayMode) -> bool,
        {
            let Some(saved) = self.saved_original_mode.take() else {
                self.pending_resolution_restore = false;
                return false;
            };
            if let Ok((_, Some(cur_name))) = crate::desktop::sync_thread_to_input_desktop_with_name()
            {
                self.last_known_desktop_name = Some(cur_name);
            } else {
                let _ = crate::desktop::sync_thread_to_input_desktop();
            }
            let mut dropped_duplication = false;
            if reinit_capture {
                if let CaptureBackend::Dxgi { duplication, .. } = &mut self.backend {
                    if duplication.take().is_some() {
                        dropped_duplication = true;
                    }
                }
            }
            let restored_ok = restore_fn(&saved);
            if !restored_ok {
                tracing::warn!(
                    device = %saved.device_name,
                    width = saved.devmode.dmPelsWidth,
                    height = saved.devmode.dmPelsHeight,
                    reinit_capture,
                    "Display resolution restore failed; preserving saved original mode snapshot for later retry"
                );
                self.saved_original_mode = Some(saved);
                self.pending_resolution_restore = true;
                self.last_restore_retry_at = Some(Instant::now());
                if reinit_capture
                    && (dropped_duplication
                        || matches!(
                            self.backend,
                            CaptureBackend::Dxgi {
                                duplication: None,
                                ..
                            }
                        ))
                {
                    let _ = self.reinitialize(self.target_output_index);
                }
                return false;
            }
            self.pending_resolution_restore = false;
            self.last_restore_retry_at = None;
            if reinit_capture {
                std::thread::sleep(Duration::from_millis(120));
                if self
                    .active_device_name
                    .as_deref()
                    .is_none_or(|n| n.eq_ignore_ascii_case(&saved.device_name))
                {
                    self.monitor_phys_w = saved.devmode.dmPelsWidth.max(640);
                    self.monitor_phys_h = saved.devmode.dmPelsHeight.max(480);
                }
                let _ = self.reinitialize(self.target_output_index);
            }
            true
        }

        /// Switches active DXGI monitor output live (falls back gracefully if unavailable).
        /// Always restores any temporary resolution override on the previous monitor first.
        pub fn switch_monitor(&mut self, target_index: u32) -> Result<bool> {
            let restored_prev = self.restore_display_resolution(false);
            if restored_prev {
                std::thread::sleep(Duration::from_millis(80));
            }
            if let CaptureBackend::Dxgi { duplication, .. } = &mut self.backend {
                duplication.take();
            }
            if let Ok(opened) = Self::try_open_dxgi(target_index, self.dxgi_prefer_legacy_v1) {
                self.device = opened.device;
                self.context = opened.context;
                self.backend = CaptureBackend::Dxgi {
                    duplication: Some(opened.duplication),
                    output_index: target_index,
                    pointer_buf: Vec::with_capacity(64 * 1024),
                };
                self.width = opened.width;
                self.height = opened.height;
                self.monitor_left = opened.left;
                self.monitor_top = opened.top;
                self.monitor_phys_w = opened.width;
                self.monitor_phys_h = opened.height;
                self.active_device_name = Some(opened.device_name);
                self.target_output_index = target_index;
                self.copy_tex = None;
                self.device_generation = self.device_generation.wrapping_add(1);
                self.dxgi_empty_timeouts = 0;
                self.dxgi_reinit_no_frame = 0;
                self.consecutive_black_frames = 0;
                self.dxgi_real_frames = 0;
                self.dxgi_started_at = Instant::now();
                self.last_dxgi_frame_at = Instant::now();
                self.seeded_by_gdi = false;
                self.frozen_dxgi_fallback = false;
                self.gdi_dxgi_probe_failures = 0;
                self.dxgi_probed_from_gdi = false;
                self.nudged_zero_dxgi = false;
                self.last_gdi_hash = 0;
                self.input_events_since_dxgi_frame = 0;
                self.gdi_probe_buf = None;
                self.backend_name = "dxgi_duplication";
                tracing::info!(
                    monitor = target_index,
                    display = %opened.desc_label,
                    "Switched active DXGI monitor"
                );
                return Ok(true);
            }
            // Always reinitialize after dropping duplication above (even when `restored_prev == false`).
            let _ = self.reinitialize(self.target_output_index);
            Ok(false)
        }

        fn ensure_copy_texture_dims(&mut self, width: u32, height: u32) -> Result<ID3D11Texture2D> {
            let need_new = match &self.copy_tex {
                None => true,
                Some(t) => {
                    let mut d = D3D11_TEXTURE2D_DESC::default();
                    unsafe { t.GetDesc(&mut d) };
                    d.Width != width || d.Height != height
                }
            };
            if need_new {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex = None;
                unsafe {
                    self.device
                        .CreateTexture2D(&desc, None, Some(&mut tex))
                        .context("CreateTexture2D for capture copy failed")?;
                }
                self.copy_tex = tex;
            }
            self.copy_tex
                .clone()
                .ok_or_else(|| anyhow!("missing capture copy texture"))
        }

        pub fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
            let _ = self.sync_input_desktop_if_needed(false, true);
            match &mut self.backend {
                CaptureBackend::Dxgi { .. } => self.capture_next_dxgi(timeout_ms),
                CaptureBackend::Wgc { .. } => self.capture_next_wgc(timeout_ms),
                CaptureBackend::GdiFallback { .. } => self.capture_next_gdi(timeout_ms),
            }
        }

        fn capture_next_wgc(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
            let out_idx = match &self.backend {
                CaptureBackend::Wgc { output_index, .. } => *output_index,
                _ => unreachable!(),
            };
            let acquired = if let CaptureBackend::Wgc { wgc, .. } = &self.backend {
                wgc.wait_for_latest_texture(Duration::from_millis(u64::from(timeout_ms.clamp(1, 14))))
            } else {
                None
            };

            if let Some((tex, tw, th)) = acquired {
                self.width = tw;
                self.height = th;
                self.monitor_phys_w = tw;
                self.monitor_phys_h = th;
                let dst = self.ensure_copy_texture_dims(tw, th)?;
                unsafe {
                    self.context.CopyResource(&dst, &tex);
                }
                self.consecutive_black_frames = 0;
                if let CaptureBackend::Wgc {
                    real_frames,
                    last_frame_at,
                    last_gdi_hash,
                    ..
                } = &mut self.backend
                {
                    *real_frames = real_frames.saturating_add(1);
                    *last_frame_at = Instant::now();
                    *last_gdi_hash = 0;
                }
                let (os_shape, os_state) = self.poll_os_cursor_hybrid(self.last_shape_id == 0);
                return Ok(Some(CapturedFrame {
                    texture: Some(dst),
                    width: tw,
                    height: th,
                    cursor_shape: os_shape,
                    cursor_state: os_state,
                }));
            }

            // Frozen-WGC safety guard: if WGC produces 0 frames for >=1.1s OR GDI pixels change
            // while WGC stays silent after input, transition seamlessly to fast 1080p-capped GPU-GDI!
            let (wgc_dead, need_probe) = match &self.backend {
                CaptureBackend::Wgc {
                    started_at,
                    real_frames,
                    last_frame_at,
                    last_gdi_probe_at,
                    ..
                } => {
                    let dead_startup = *real_frames == 0 && started_at.elapsed() >= Duration::from_millis(1100);
                    let input_silent = self
                        .last_input_at
                        .is_some_and(|t| t > *last_frame_at && t.elapsed() >= Duration::from_millis(300))
                        && last_gdi_probe_at.elapsed() >= Duration::from_millis(350);
                    let startup_probe = *real_frames == 0
                        && started_at.elapsed() >= Duration::from_millis(450)
                        && last_gdi_probe_at.elapsed() >= Duration::from_millis(300);
                    (dead_startup, input_silent || startup_probe)
                }
                _ => (false, false),
            };

            if wgc_dead {
                tracing::warn!(
                    "Tier-2 WGC produced 0 frames after 1.1s; falling back to fast GPU-backed GDI capture"
                );
                let _ = self.switch_to_gdi_fallback(out_idx, true);
                return Ok(None);
            }

            if need_probe {
                let pw = self.monitor_phys_w.max(64);
                let ph = self.monitor_phys_h.max(64);
                let need_buf = self
                    .gdi_probe_buf
                    .as_ref()
                    .is_none_or(|b| b.width != pw || b.height != ph);
                if need_buf {
                    if let Ok((hdc_mem, hbm, bits_ptr)) = create_gdi_dib_section(pw, ph) {
                        self.gdi_probe_buf = Some(GdiProbeBuffer {
                            hdc_mem,
                            hbm,
                            bits_ptr,
                            width: pw,
                            height: ph,
                        });
                    }
                }
                let src_x = self.monitor_left;
                let src_y = self.monitor_top;
                let cur_hash = if let Some(buf) = self.gdi_probe_buf.as_ref() {
                    unsafe {
                        let hdc_screen = GetDC(None);
                        let ok = BitBlt(
                            buf.hdc_mem,
                            0,
                            0,
                            pw as i32,
                            ph as i32,
                            hdc_screen,
                            src_x,
                            src_y,
                            SRCCOPY,
                        )
                        .is_ok();
                        ReleaseDC(None, hdc_screen);
                        if ok && !dib_is_solid_black(buf.bits_ptr, pw, ph) {
                            hash_dib_sparse(buf.bits_ptr, pw, ph)
                        } else {
                            0
                        }
                    }
                } else {
                    0
                };
                let mut gdi_changed = false;
                if let CaptureBackend::Wgc {
                    last_gdi_hash,
                    last_gdi_probe_at,
                    ..
                } = &mut self.backend
                {
                    *last_gdi_probe_at = Instant::now();
                    if cur_hash != 0 {
                        if *last_gdi_hash != 0 && cur_hash != *last_gdi_hash {
                            gdi_changed = true;
                        } else if *last_gdi_hash == 0 {
                            *last_gdi_hash = cur_hash;
                        }
                    }
                }
                if gdi_changed {
                    tracing::warn!(
                        "Tier-2 WGC stayed silent while DWM/GDI pixels updated; switching to fast GPU-backed GDI capture"
                    );
                    let _ = self.switch_to_gdi_fallback(out_idx, true);
                    return Ok(None);
                }
            }

            let (os_shape, os_state) = self.poll_os_cursor_hybrid(self.last_shape_id == 0);
            if os_shape.is_some() || os_state.is_some() {
                return Ok(Some(CapturedFrame {
                    texture: None,
                    width: self.width,
                    height: self.height,
                    cursor_shape: os_shape,
                    cursor_state: os_state,
                }));
            }
            Ok(None)
        }

        /// Seeds `copy_tex` once via GDI BitBlt when DXGI starts on a 100% static desktop
        /// so the connecting client receives an instant visible desktop frame instead of black!
        fn seed_first_frame_from_gdi(&mut self) -> Option<CapturedFrame> {
            let w = self.width.max(64);
            let h = self.height.max(64);
            let src_x = self.monitor_left;
            let src_y = self.monitor_top;
            let Ok((hdc_mem, hbm, bits_ptr)) = create_gdi_dib_section(w, h) else {
                return None;
            };
            let result = unsafe {
                let hdc_screen = GetDC(None);
                let ok = BitBlt(hdc_mem, 0, 0, w as i32, h as i32, hdc_screen, src_x, src_y, SRCCOPY).is_ok();
                ReleaseDC(None, hdc_screen);
                let black = !ok || dib_is_solid_black(bits_ptr, w, h);
                let hash = if ok && !black {
                    hash_dib_sparse(bits_ptr, w, h)
                } else {
                    0
                };
                let tex = if ok && !bits_ptr.is_null() {
                    if let Ok(dst_tex) = self.ensure_copy_texture_dims(w, h) {
                        self.context
                            .UpdateSubresource(&dst_tex, 0, None, bits_ptr.cast(), w * 4, 0);
                        Some(dst_tex)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let _ = DeleteObject(hbm);
                let _ = DeleteDC(hdc_mem);
                (tex, black, hash)
            };
            if result.1 {
                self.consecutive_black_frames = self.consecutive_black_frames.saturating_add(1);
            } else {
                self.consecutive_black_frames = 0;
                self.seeded_by_gdi = true;
                self.last_gdi_hash = result.2;
                self.last_gdi_probe_at = Some(Instant::now());
            }
            let (os_shape, os_state) = self.poll_os_cursor_hybrid(true);
            result.0.map(|tex| CapturedFrame {
                texture: Some(tex),
                width: w,
                height: h,
                cursor_shape: os_shape,
                cursor_state: os_state,
            })
        }

        /// Detects a **Frozen DXGI Output Duplication** (e.g. UU 超级屏 / GameViewer / IddCx virtual
        /// displays where `AcquireNextFrame` keeps returning `DXGI_ERROR_WAIT_TIMEOUT` or `AccumulatedFrames == 0`
        /// forever even while DWM/GDI pixels are changing live on clicks, hovers, or clock ticks!).
        ///
        /// Zero overhead on healthy physical DXGI displays (runs only when DXGI has been silent >=350ms,
        /// and only switches when GDI pixels demonstrably changed OR DXGI delivered 0 real frames even
        /// after a desktop repaint nudge + timeout/user input).
        fn check_frozen_dxgi_and_recover(&mut self, out_idx: u32) -> Option<CapturedFrame> {
            // Fast path: healthy DXGI that delivered a real pixel frame recently incurs 0 overhead!
            if self.dxgi_real_frames > 0 && self.last_dxgi_frame_at.elapsed() < Duration::from_millis(350) {
                return None;
            }
            let startup_zero = self.dxgi_real_frames == 0
                && self.dxgi_started_at.elapsed() >= Duration::from_millis(450)
                && self
                    .last_gdi_probe_at
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(250));
            let input_stalled = self
                .last_input_at
                .is_some_and(|t| t > self.last_dxgi_frame_at && t.elapsed() >= Duration::from_millis(240))
                && self
                    .last_gdi_probe_at
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(280));
            let idle_check = self.last_dxgi_frame_at.elapsed() >= Duration::from_secs(3)
                && self
                    .last_gdi_probe_at
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(2));

            if !startup_zero && !input_stalled && !idle_check {
                return None;
            }
            self.last_gdi_probe_at = Some(Instant::now());

            // Give healthy DXGI one gentle desktop repaint nudge before declaring 0-frame DXGI frozen.
            if self.dxgi_real_frames == 0
                && !self.nudged_zero_dxgi
                && self.dxgi_started_at.elapsed() >= Duration::from_millis(550)
            {
                self.nudged_zero_dxgi = true;
                unsafe {
                    let _ = InvalidateRect(None, None, false);
                }
            }

            let w = self.width.max(64);
            let h = self.height.max(64);
            let need_buf = self
                .gdi_probe_buf
                .as_ref()
                .is_none_or(|b| b.width != w || b.height != h);
            if need_buf {
                let Ok((hdc_mem, hbm, bits_ptr)) = create_gdi_dib_section(w, h) else {
                    return None;
                };
                self.gdi_probe_buf = Some(GdiProbeBuffer {
                    hdc_mem,
                    hbm,
                    bits_ptr,
                    width: w,
                    height: h,
                });
            }

            let src_x = self.monitor_left;
            let src_y = self.monitor_top;
            let (ok, is_black, cur_hash, bits_ptr) = {
                let buf = self.gdi_probe_buf.as_ref()?;
                unsafe {
                    let hdc_screen = GetDC(None);
                    let ok = BitBlt(
                        buf.hdc_mem,
                        0,
                        0,
                        w as i32,
                        h as i32,
                        hdc_screen,
                        src_x,
                        src_y,
                        SRCCOPY,
                    )
                    .is_ok();
                    ReleaseDC(None, hdc_screen);
                    let is_black = !ok || dib_is_solid_black(buf.bits_ptr, w, h);
                    let hash = if ok && !is_black {
                        hash_dib_sparse(buf.bits_ptr, w, h)
                    } else {
                        0
                    };
                    (ok, is_black, hash, buf.bits_ptr)
                }
            };
            if !ok || is_black || cur_hash == 0 {
                return None;
            }

            let gdi_pixels_changed = self.last_gdi_hash != 0 && cur_hash != self.last_gdi_hash;

            if should_declare_dxgi_frozen(
                gdi_pixels_changed,
                self.dxgi_real_frames,
                self.last_gdi_hash,
                cur_hash,
            ) {
                tracing::warn!(
                    gdi_pixels_changed,
                    dxgi_real_frames = self.dxgi_real_frames,
                    inputs_since_dxgi = self.input_events_since_dxgi_frame,
                    probed_from_gdi = self.dxgi_probed_from_gdi,
                    "Frozen DXGI output duplication verified by live DWM/GDI pixel change; switching seamlessly to fallback capture"
                );
                let uploaded = if let Ok(dst_tex) = self.ensure_copy_texture_dims(w, h) {
                    unsafe {
                        self.context
                            .UpdateSubresource(&dst_tex, 0, None, bits_ptr.cast(), w * 4, 0);
                    }
                    Some(dst_tex)
                } else {
                    None
                };
                self.last_gdi_hash = cur_hash;
                if self.dxgi_probed_from_gdi {
                    self.gdi_dxgi_probe_failures = self.gdi_dxgi_probe_failures.saturating_add(1);
                    self.dxgi_probed_from_gdi = false;
                    let backoff = gdi_dxgi_probe_interval(self.gdi_dxgi_probe_failures);
                    self.dxgi_cooldown_until = Some(Instant::now() + backoff);
                } else {
                    self.dxgi_cooldown_until = Some(Instant::now() + Duration::from_secs(60));
                }
                let _ = self.switch_to_wgc_or_gdi_fallback(out_idx, true);
                let (os_shape, os_state) = self.poll_os_cursor_hybrid(self.last_shape_id == 0);
                // Only emit the pre-uploaded texture if the new backend kept identical dimensions
                // (if GDI fallback scaled >4K down to 4K ceiling, let sw-host rebuild the encoder first!).
                let same_dims = self.width == w && self.height == h;
                return uploaded.filter(|_| same_dims).map(|tex| CapturedFrame {
                    texture: Some(tex),
                    width: self.width,
                    height: self.height,
                    cursor_shape: os_shape,
                    cursor_state: os_state,
                });
            }

            if self.last_gdi_hash == 0 {
                self.last_gdi_hash = cur_hash;
            }
            None
        }

        /// Polls Win32 `GetCursorInfo` as a hybrid fallback when DXGI Desktop Duplication on an Indirect
        /// Virtual Display (e.g. `GameViewer` / `SudoVDA` / Intel Iris Xe) leaves `LastMouseUpdateTime == 0`.
        fn poll_os_cursor_hybrid(&mut self, force_initial: bool) -> (Option<CursorShape>, Option<CursorState>) {
            if !force_initial
                && self
                    .last_os_cursor_poll
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(16))
            {
                return (None, None);
            }
            self.last_os_cursor_poll = Some(Instant::now());
            unsafe {
                let mut ci = CURSORINFO {
                    cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                    ..Default::default()
                };
                if GetCursorInfo(&mut ci).is_err() {
                    return (None, None);
                }
                let visible = (ci.flags.0 & CURSOR_SHOWING.0) != 0;
                let hcur_val = ci.hCursor.0 as isize;
                let mut shape_out = None;
                if visible && hcur_val != 0 && (hcur_val != self.last_os_hcursor || self.last_shape_id == 0) {
                    if let Some(shape) = extract_hcursor_shape(ci.hCursor) {
                        self.last_os_hcursor = hcur_val;
                        self.last_shape_id = shape.shape_id;
                        shape_out = Some(shape);
                    }
                }
                let moved = ci.ptScreenPos.x != self.last_pos.x
                    || ci.ptScreenPos.y != self.last_pos.y
                    || visible != self.last_visible
                    || shape_out.is_some()
                    || force_initial;
                if moved {
                    self.last_pos = ci.ptScreenPos;
                    self.last_visible = visible;
                    let rel_x = ci.ptScreenPos.x - self.monitor_left;
                    let rel_y = ci.ptScreenPos.y - self.monitor_top;
                    let st = CursorState {
                        shape_id: self.last_shape_id,
                        x: rel_x.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                        y: rel_y.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                        visible,
                    };
                    (shape_out, Some(st))
                } else {
                    (shape_out, None)
                }
            }
        }

        fn capture_next_dxgi(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            let (out_idx, acquire_res) = {
                let CaptureBackend::Dxgi {
                    duplication,
                    output_index,
                    ..
                } = &self.backend
                else {
                    unreachable!();
                };
                let out_idx = *output_index;
                match duplication.as_ref() {
                    Some(dupl) => (
                        out_idx,
                        Some(unsafe {
                            dupl.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
                        }),
                    ),
                    None => (out_idx, None),
                }
            };

            let Some(acquire_res) = acquire_res else {
                tracing::warn!(
                    out_idx,
                    "DXGI duplication handle was None in capture_next_dxgi; triggering guarded self-heal"
                );
                self.handle_dxgi_failure(out_idx, 0x887A_0026);
                return Ok(None);
            };

            if let Err(err) = acquire_res {
                if err.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    if self.copy_tex.is_none() {
                        self.dxgi_empty_timeouts = self.dxgi_empty_timeouts.saturating_add(1);
                        // Static desktop or freshly hot-plugged virtual display: seed first frame immediately via GDI!
                        if self.dxgi_empty_timeouts >= 4 {
                            self.dxgi_empty_timeouts = 0;
                            if let Some(seeded) = self.seed_first_frame_from_gdi() {
                                return Ok(Some(seeded));
                            }
                        }
                    }
                    // Check if DXGI duplication is frozen while DWM/GDI desktop is live (e.g. UU 超级屏 IddCx)!
                    if let Some(recovered) = self.check_frozen_dxgi_and_recover(out_idx) {
                        return Ok(Some(recovered));
                    }
                    // Even on static frames / virtual displays where DXGI doesn't emit mouse updates,
                    // keep cursor shape & position responsive via Win32 GetCursorInfo!
                    let (os_shape, os_state) = self.poll_os_cursor_hybrid(self.last_shape_id == 0);
                    if os_shape.is_some() || os_state.is_some() {
                        return Ok(Some(CapturedFrame {
                            texture: None,
                            width: self.width,
                            height: self.height,
                            cursor_shape: os_shape,
                            cursor_state: os_state,
                        }));
                    }
                    return Ok(None);
                }
                let code_u32 = err.code().0 as u32;
                if err.code() == DXGI_ERROR_ACCESS_LOST
                    || err.code() == DXGI_ERROR_INVALID_CALL
                    || err.code() == DXGI_ERROR_DEVICE_REMOVED
                {
                    tracing::warn!(
                        code = format_args!("0x{:08X}", code_u32),
                        out_idx,
                        strikes = self.dxgi_reinit_no_frame + 1,
                        "DXGI duplication lost (display sleep / resolution switch / virtual display transition); running guarded self-heal"
                    );
                    self.handle_dxgi_failure(out_idx, code_u32);
                    return Ok(None);
                }
                self.handle_dxgi_failure(out_idx, code_u32);
                return Ok(None);
            }

            self.dxgi_empty_timeouts = 0;
            self.consecutive_black_frames = 0;
            if frame_info.AccumulatedFrames > 0 {
                self.dxgi_reinit_no_frame = 0;
                self.last_dxgi_hresult = 0;
            }
            let res = self.extract_dxgi_contents(&frame_info, resource);
            if let CaptureBackend::Dxgi {
                duplication: Some(dupl),
                ..
            } = &self.backend
            {
                unsafe {
                    let _ = dupl.ReleaseFrame();
                }
            }
            if frame_info.AccumulatedFrames == 0 {
                // Mouse-only / zero-pixel DXGI packets must NOT mask a frozen desktop image!
                if let Some(recovered) = self.check_frozen_dxgi_and_recover(out_idx) {
                    return Ok(Some(recovered));
                }
            }
            res.map(Some)
        }

        fn extract_dxgi_contents(
            &mut self,
            frame_info: &DXGI_OUTDUPL_FRAME_INFO,
            resource: Option<windows::Win32::Graphics::Dxgi::IDXGIResource>,
        ) -> Result<CapturedFrame> {
            let mut cursor_shape: Option<CursorShape> = None;
            if frame_info.PointerShapeBufferSize > 0 {
                let needed = frame_info.PointerShapeBufferSize as usize;
                let mut required = 0u32;
                let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                let res = {
                    let CaptureBackend::Dxgi {
                        duplication: Some(dupl),
                        pointer_buf,
                        ..
                    } = &mut self.backend
                    else {
                        unreachable!();
                    };
                    if pointer_buf.len() < needed {
                        pointer_buf.resize(needed, 0);
                    }
                    unsafe {
                        dupl.GetFramePointerShape(
                            needed as u32,
                            pointer_buf.as_mut_ptr().cast(),
                            &mut required,
                            &mut shape_info,
                        )
                    }
                };
                if res.is_ok() {
                    let fmt = if shape_info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
                        Some(RawCursorFormat::Monochrome)
                    } else if shape_info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
                        Some(RawCursorFormat::ColorBgra)
                    } else if shape_info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                        Some(RawCursorFormat::MaskedColorBgra)
                    } else {
                        None
                    };
                    if let Some(raw_fmt) = fmt {
                        let CaptureBackend::Dxgi { pointer_buf, .. } = &self.backend else {
                            unreachable!();
                        };
                        if let Ok(shape) = normalize_dxgi_cursor(
                            raw_fmt,
                            shape_info.Width as u16,
                            shape_info.Height as u16,
                            shape_info.Pitch as usize,
                            shape_info.HotSpot.x.max(0) as u16,
                            shape_info.HotSpot.y.max(0) as u16,
                            &pointer_buf[..required as usize],
                        ) {
                            self.last_shape_id = shape.shape_id;
                            cursor_shape = Some(shape);
                        }
                    }
                }
            }

            let mut cursor_state: Option<CursorState> = None;
            if frame_info.LastMouseUpdateTime != 0 || cursor_shape.is_some() {
                self.last_pos = frame_info.PointerPosition.Position;
                self.last_visible = frame_info.PointerPosition.Visible.as_bool();
                cursor_state = Some(CursorState {
                    shape_id: self.last_shape_id,
                    x: self.last_pos.x.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                    y: self.last_pos.y.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                    visible: self.last_visible,
                });
            } else {
                // Indirect virtual displays (GameViewer / SudoVDA / iGPU) often leave LastMouseUpdateTime == 0;
                // fall back smoothly to Win32 GetCursorInfo so cursor shapes (I-beam/Hand/Resize) always sync!
                let (os_shape, os_state) = self.poll_os_cursor_hybrid(self.last_shape_id == 0);
                if cursor_shape.is_none() {
                    cursor_shape = os_shape;
                }
                if cursor_state.is_none() {
                    cursor_state = os_state;
                }
            }

            let mut out_tex = None;
            if frame_info.AccumulatedFrames > 0 || self.copy_tex.is_none() {
                if let Some(res) = resource {
                    let desktop_tex: ID3D11Texture2D = res.cast()?;
                    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { desktop_tex.GetDesc(&mut src_desc) };
                    self.width = src_desc.Width;
                    self.height = src_desc.Height;
                    self.monitor_phys_w = src_desc.Width;
                    self.monitor_phys_h = src_desc.Height;
                    let dst = self.ensure_copy_texture_dims(src_desc.Width, src_desc.Height)?;
                    unsafe {
                        self.context.CopyResource(&dst, &desktop_tex);
                    }
                    if frame_info.AccumulatedFrames > 0 {
                        self.dxgi_real_frames = self.dxgi_real_frames.saturating_add(1);
                        self.last_dxgi_frame_at = Instant::now();
                        self.seeded_by_gdi = false;
                        self.input_events_since_dxgi_frame = 0;
                        self.last_gdi_hash = 0;
                        if self.dxgi_probed_from_gdi
                            && self.dxgi_real_frames >= GDI_DXGI_STABLE_RESET_FRAMES
                            && self.dxgi_started_at.elapsed()
                                >= Duration::from_secs(GDI_DXGI_STABLE_RESET_SECS)
                        {
                            tracing::info!(
                                real_frames = self.dxgi_real_frames,
                                "DXGI recovered from Tier-3 GDI remained stable >=10s; resetting exponential backoff"
                            );
                            self.gdi_dxgi_probe_failures = 0;
                            self.dxgi_probed_from_gdi = false;
                            self.frozen_dxgi_fallback = false;
                        }
                    }
                    out_tex = Some(dst);
                }
            }

            Ok(CapturedFrame {
                texture: out_tex,
                width: self.width,
                height: self.height,
                cursor_shape,
                cursor_state,
            })
        }

        /// Non-destructive atomic probe from Tier-3 GDI -> Tier-1 DXGI:
        /// opens a candidate DXGI duplication WITHOUT tearing down the active GDI DIB buffer first,
        /// runs a 60ms liveness pre-check, and only commits the switch if healthy (zero flicker / zero
        /// encoder rebuild on failure).
        fn try_recover_dxgi_from_gdi(&mut self) -> bool {
            self.last_reprobe_at = Instant::now();
            let latest_gdi_hash = if self.consecutive_black_frames == 0 {
                if let CaptureBackend::GdiFallback { bits_ptr, .. } = &self.backend {
                    unsafe { hash_dib_sparse(*bits_ptr, self.width, self.height) }
                } else {
                    0
                }
            } else {
                0
            };

            let opened = match Self::try_open_dxgi(self.target_output_index, false) {
                Ok(o) => o,
                Err(err) => {
                    self.gdi_dxgi_probe_failures = self.gdi_dxgi_probe_failures.saturating_add(1);
                    tracing::debug!(
                        %err,
                        failures = self.gdi_dxgi_probe_failures,
                        next_probe_secs = gdi_dxgi_probe_interval(self.gdi_dxgi_probe_failures).as_secs(),
                        "Periodic GDI->DXGI self-heal probe could not open DXGI; staying on GDI"
                    );
                    return false;
                }
            };

            if self.frozen_dxgi_fallback {
                unsafe {
                    let _ = InvalidateRect(None, None, false);
                }
            }
            let mut probe_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut probe_res = None;
            let acq = unsafe {
                opened
                    .duplication
                    .AcquireNextFrame(60, &mut probe_info, &mut probe_res)
            };
            match acq {
                Ok(()) => {
                    drop(probe_res);
                    unsafe {
                        let _ = opened.duplication.ReleaseFrame();
                    }
                    if probe_info.AccumulatedFrames == 0
                        && self.frozen_dxgi_fallback
                        && self.gdi_dxgi_probe_failures > 0
                    {
                        self.gdi_dxgi_probe_failures =
                            self.gdi_dxgi_probe_failures.saturating_add(1);
                        tracing::debug!(
                            failures = self.gdi_dxgi_probe_failures,
                            next_probe_secs =
                                gdi_dxgi_probe_interval(self.gdi_dxgi_probe_failures).as_secs(),
                            "GDI->DXGI liveness probe saw 0 accumulated frames on previously frozen output; keeping GDI"
                        );
                        return false;
                    }
                }
                Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if self.frozen_dxgi_fallback && self.gdi_dxgi_probe_failures > 0 {
                        self.gdi_dxgi_probe_failures =
                            self.gdi_dxgi_probe_failures.saturating_add(1);
                        tracing::debug!(
                            failures = self.gdi_dxgi_probe_failures,
                            next_probe_secs =
                                gdi_dxgi_probe_interval(self.gdi_dxgi_probe_failures).as_secs(),
                            "GDI->DXGI liveness probe timed out on previously frozen output; keeping GDI"
                        );
                        return false;
                    }
                }
                Err(err) => {
                    self.last_dxgi_hresult = err.code().0 as u32;
                    self.gdi_dxgi_probe_failures = self.gdi_dxgi_probe_failures.saturating_add(1);
                    tracing::debug!(
                        %err,
                        failures = self.gdi_dxgi_probe_failures,
                        next_probe_secs =
                            gdi_dxgi_probe_interval(self.gdi_dxgi_probe_failures).as_secs(),
                        "GDI->DXGI liveness probe AcquireNextFrame failed; keeping GDI without rebuild"
                    );
                    return false;
                }
            }

            let preserved_hash = if latest_gdi_hash != 0 {
                latest_gdi_hash
            } else {
                self.last_gdi_hash
            };
            self.device = opened.device;
            self.context = opened.context;
            self.backend = CaptureBackend::Dxgi {
                duplication: Some(opened.duplication),
                output_index: self.target_output_index,
                pointer_buf: Vec::with_capacity(64 * 1024),
            };
            self.width = opened.width;
            self.height = opened.height;
            self.monitor_left = opened.left;
            self.monitor_top = opened.top;
            self.monitor_phys_w = opened.width;
            self.monitor_phys_h = opened.height;
            self.active_device_name = Some(opened.device_name);
            self.copy_tex = None;
            self.device_generation = self.device_generation.wrapping_add(1);
            self.consecutive_black_frames = 0;
            self.dxgi_empty_timeouts = 0;
            self.dxgi_reinit_no_frame = 0;
            self.dxgi_real_frames = 0;
            self.dxgi_started_at = Instant::now();
            self.last_dxgi_frame_at = Instant::now();
            self.seeded_by_gdi = false;
            self.nudged_zero_dxgi = false;
            self.last_gdi_hash = preserved_hash;
            self.last_gdi_probe_at = None;
            self.input_events_since_dxgi_frame = 0;
            self.gdi_probe_buf = None;
            self.dxgi_probed_from_gdi = true;
            self.backend_name = "dxgi_duplication";
            tracing::info!(
                width = opened.width,
                height = opened.height,
                display = %opened.desc_label,
                gen = self.device_generation,
                "Recovered Tier-1 DXGI Desktop Duplication atomically from Tier-3 GDI fallback"
            );
            true
        }

        fn capture_next_gdi(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
            if timeout_ms > 1 {
                std::thread::sleep(Duration::from_millis(u64::from(timeout_ms - 1).min(8)));
            }
            // Live resolution hot-plug check: compare against physical monitor dimensions (so >4K
            // ceiling scaling never falsely triggers a topology reinitialize!).
            let is_primary = self.monitor_left == 0 && self.monitor_top == 0;
            if is_primary {
                let live_w = unsafe { GetSystemMetrics(SM_CXSCREEN).max(640) as u32 };
                let live_h = unsafe { GetSystemMetrics(SM_CYSCREEN).max(480) as u32 };
                if live_w != self.monitor_phys_w || live_h != self.monitor_phys_h {
                    tracing::info!(
                        old_w = self.monitor_phys_w,
                        old_h = self.monitor_phys_h,
                        live_w,
                        live_h,
                        "Live display resolution changed while on GDI fallback; reinitializing capture"
                    );
                    let _ = self.reinitialize(self.target_output_index);
                    return Ok(None);
                }
            }

            // Periodic non-destructive DXGI self-heal probe:
            // - Black screen (>=15 frames): 2s fast recovery cadence;
            // - Live desktop: exponential backoff 20s -> 40s -> 80s -> 160s -> 300s (never during secure desktop).
            let on_secure_desktop = self
                .last_known_desktop_name
                .as_deref()
                .is_some_and(crate::desktop::is_secure_desktop_name);
            let cooldown_ok = self
                .dxgi_cooldown_until
                .map(|t| Instant::now() >= t)
                .unwrap_or(true);
            if should_probe_dxgi_from_gdi(
                on_secure_desktop,
                cooldown_ok,
                self.consecutive_black_frames,
                self.last_reprobe_at.elapsed(),
                self.gdi_dxgi_probe_failures,
            ) && self.try_recover_dxgi_from_gdi()
            {
                return Ok(None);
            }

            let w = self.width;
            let h = self.height;
            let phys_w = self.monitor_phys_w.max(w);
            let phys_h = self.monitor_phys_h.max(h);
            let src_x = self.monitor_left;
            let src_y = self.monitor_top;
            let dst_tex = self.ensure_copy_texture_dims(w, h)?;

            let mut cursor_shape = None;
            let mut cursor_state = None;

            let CaptureBackend::GdiFallback {
                hdc_mem,
                bits_ptr,
                last_hcursor,
                frame_count,
                accum_capture_us,
                ..
            } = &mut self.backend
            else {
                unreachable!();
            };

            let cap_t0 = Instant::now();
            let bitblt_ok;
            let is_black;
            unsafe {
                let hdc_screen = GetDC(None);
                // SRCCOPY without CAPTUREBLT excludes hardware cursor cleanly and writes directly into persistent DIB.
                // Up to 4K UHD (<=3840x2160) ALWAYS runs 1:1 native BitBlt with zero CPU downscaling!
                // Only >4K screens scale via HALFTONE + SetBrushOrgEx(0, 0).
                if w != phys_w || h != phys_h {
                    let _ = SetStretchBltMode(*hdc_mem, HALFTONE);
                    let _ = SetBrushOrgEx(*hdc_mem, 0, 0, None);
                    bitblt_ok = StretchBlt(
                        *hdc_mem,
                        0,
                        0,
                        w as i32,
                        h as i32,
                        hdc_screen,
                        src_x,
                        src_y,
                        phys_w as i32,
                        phys_h as i32,
                        SRCCOPY,
                    )
                    .as_bool();
                } else {
                    bitblt_ok = BitBlt(*hdc_mem, 0, 0, w as i32, h as i32, hdc_screen, src_x, src_y, SRCCOPY).is_ok();
                }
                ReleaseDC(None, hdc_screen);

                is_black = !bitblt_ok || dib_is_solid_black(*bits_ptr, w, h);

                if bitblt_ok && !bits_ptr.is_null() {
                    self.context
                        .UpdateSubresource(&dst_tex, 0, None, (*bits_ptr).cast(), w * 4, 0);
                }

                // Extract live OS cursor bitmap (both color & monochrome!) & position separately via GetCursorInfo!
                let mut ci = CURSORINFO {
                    cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                    ..Default::default()
                };
                if GetCursorInfo(&mut ci).is_ok() {
                    let visible = (ci.flags.0 & CURSOR_SHOWING.0) != 0;
                    let hcur_val = ci.hCursor.0 as isize;
                    if visible && hcur_val != 0 && (hcur_val != *last_hcursor || self.last_shape_id == 0) {
                        if let Some(shape) = extract_hcursor_shape(ci.hCursor) {
                            *last_hcursor = hcur_val;
                            self.last_os_hcursor = hcur_val;
                            self.last_shape_id = shape.shape_id;
                            cursor_shape = Some(shape);
                        }
                    }
                    self.last_pos = ci.ptScreenPos;
                    self.last_visible = visible;
                    let rel_x = ci.ptScreenPos.x - src_x;
                    let rel_y = ci.ptScreenPos.y - src_y;
                    cursor_state = Some(CursorState {
                        shape_id: self.last_shape_id,
                        x: rel_x.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                        y: rel_y.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                        visible,
                    });
                }
            }
            *frame_count = frame_count.saturating_add(1);
            *accum_capture_us = accum_capture_us.saturating_add(cap_t0.elapsed().as_micros() as u64);
            if *frame_count % 60 == 0 {
                let avg_ms = (*accum_capture_us as f64) / 60_000.0;
                tracing::debug!(
                    width = w,
                    height = h,
                    phys_w,
                    phys_h,
                    avg_capture_ms = format!("{avg_ms:.2}"),
                    "Tier-3 GDI capture cadence"
                );
                *accum_capture_us = 0;
            }

            if !bitblt_ok {
                // BitBlt failure on SYSTEM service mode frequently indicates an active desktop switch (UAC/LockScreen).
                // If capture reinitialized onto a new desktop/ID3D11Device, discard the old-device `dst_tex` immediately.
                if self.sync_input_desktop_if_needed(true, true) {
                    return Ok(None);
                }
            }

            if is_black {
                self.consecutive_black_frames = self.consecutive_black_frames.saturating_add(1);
            } else {
                self.consecutive_black_frames = 0;
            }

            Ok(Some(CapturedFrame {
                texture: Some(dst_tex),
                width: w,
                height: h,
                cursor_shape,
                cursor_state,
            }))
        }

        pub fn last_texture(&self) -> Option<ID3D11Texture2D> {
            self.copy_tex.clone()
        }
    }

    unsafe fn extract_hcursor_shape(hcursor: HCURSOR) -> Option<CursorShape> {
        let mut info = ICONINFO::default();
        if GetIconInfo(windows::Win32::UI::WindowsAndMessaging::HICON(hcursor.0), &mut info).is_err() {
            return None;
        }
        let shape = if !info.hbmColor.is_invalid() {
            let mut bm = BITMAP::default();
            GetObjectW(
                info.hbmColor,
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bm as *mut BITMAP).cast()),
            );
            let w = bm.bmWidth.clamp(1, 128) as u16;
            let h = bm.bmHeight.abs().clamp(1, 128) as u16;
            let mut bgra = vec![0u8; usize::from(w) * usize::from(h) * 4];
            let hdc = GetDC(None);
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: i32::from(w),
                    biHeight: -i32::from(h),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let rows = GetDIBits(
                hdc,
                info.hbmColor,
                0,
                u32::from(h),
                Some(bgra.as_mut_ptr().cast()),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            // Many standard Windows cursors store A=0 in hbmColor and encode opacity in hbmMask!
            // If all alpha bytes are 0, reconstruct alpha from hbmMask so the client never renders an invisible cursor!
            let has_real_alpha = bgra.iter().skip(3).step_by(4).any(|&a| a != 0);
            if rows > 0 && !has_real_alpha && !info.hbmMask.is_invalid() {
                #[repr(C)]
                struct MaskBmi {
                    hdr: BITMAPINFOHEADER,
                    colors: [u32; 2],
                }
                let row_pitch = (usize::from(w).div_ceil(32) * 4).max(4);
                let mut mask_bits = vec![0xFFu8; row_pitch * usize::from(h)];
                let mut mbmi = MaskBmi {
                    hdr: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: i32::from(w),
                        biHeight: -i32::from(h),
                        biPlanes: 1,
                        biBitCount: 1,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    colors: [0x0000_0000, 0x00FF_FFFF],
                };
                let mrows = GetDIBits(
                    hdc,
                    info.hbmMask,
                    0,
                    u32::from(h),
                    Some(mask_bits.as_mut_ptr().cast()),
                    (&mut mbmi as *mut MaskBmi).cast(),
                    DIB_RGB_COLORS,
                );
                if mrows > 0 {
                    for y in 0..usize::from(h) {
                        let mrow = &mask_bits[y * row_pitch..(y + 1) * row_pitch];
                        for x in 0..usize::from(w) {
                            let mask_bit = (mrow[x >> 3] & (0x80u8 >> (x & 7))) != 0;
                            let dst = (y * usize::from(w) + x) * 4;
                            // AND mask 0 = opaque pixel; AND mask 1 = transparent background unless non-black XOR pixel
                            if !mask_bit || bgra[dst] != 0 || bgra[dst + 1] != 0 || bgra[dst + 2] != 0 {
                                bgra[dst + 3] = 255;
                            } else {
                                bgra[dst + 3] = 0;
                            }
                        }
                    }
                }
            }
            ReleaseDC(None, hdc);
            let visible_px = bgra.iter().skip(3).step_by(4).filter(|&&a| a >= 32).count();
            if rows > 0 && visible_px >= 2 {
                let hx = (info.xHotspot as u16).min(w - 1);
                let hy = (info.yHotspot as u16).min(h - 1);
                let shape_id = hash_cursor_shape(w, h, hx, hy, &bgra);
                Some(CursorShape {
                    shape_id,
                    width: w,
                    height: h,
                    hotspot_x: hx,
                    hotspot_y: hy,
                    bgra,
                })
            } else {
                None
            }
        } else if !info.hbmMask.is_invalid() {
            // Standard Windows monochrome cursor (arrow / I-beam): hbmMask holds top AND + bottom XOR 1-bpp masks.
            let mut bm = BITMAP::default();
            GetObjectW(
                info.hbmMask,
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bm as *mut BITMAP).cast()),
            );
            let w = bm.bmWidth.clamp(1, 128) as u16;
            let total_h = bm.bmHeight.abs().clamp(2, 256) as u16;
            let row_pitch = (usize::from(w).div_ceil(32) * 4).max(4);
            let mut bits = vec![0u8; row_pitch * usize::from(total_h)];
            // BITMAPINFO with 2-color palette (black + white) for 1-bpp GetDIBits
            #[repr(C)]
            struct MonoBmi {
                hdr: BITMAPINFOHEADER,
                colors: [u32; 2],
            }
            let mut bmi = MonoBmi {
                hdr: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: i32::from(w),
                    biHeight: -i32::from(total_h),
                    biPlanes: 1,
                    biBitCount: 1,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                colors: [0x0000_0000, 0x00FF_FFFF],
            };
            let hdc = GetDC(None);
            let rows = GetDIBits(
                hdc,
                info.hbmMask,
                0,
                u32::from(total_h),
                Some(bits.as_mut_ptr().cast()),
                (&mut bmi as *mut MonoBmi).cast(),
                DIB_RGB_COLORS,
            );
            ReleaseDC(None, hdc);
            if rows > 0 {
                normalize_dxgi_cursor(
                    RawCursorFormat::Monochrome,
                    w,
                    total_h,
                    row_pitch,
                    info.xHotspot as u16,
                    info.yHotspot as u16,
                    &bits,
                )
                .ok()
            } else {
                None
            }
        } else {
            None
        };

        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(info.hbmColor);
        }
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(info.hbmMask);
        }
        shape
    }

    #[cfg(test)]
    mod internal_tests {
        use super::*;
        use windows::Win32::Graphics::Gdi::DEVMODEW;

        #[test]
        fn dxgi_capture_recovers_when_duplication_is_none() {
            let mut cap = DxgiCapture::new(0).expect("capture must initialize");
            if let CaptureBackend::Dxgi { duplication, .. } = &mut cap.backend {
                // Simulate a dropped duplication handle left behind by a failed mode switch
                duplication.take();
                assert!(matches!(
                    cap.backend,
                    CaptureBackend::Dxgi {
                        duplication: None,
                        ..
                    }
                ));
                let prev_gen = cap.device_generation();
                let res = cap.capture_next_dxgi(16).expect("capture_next_dxgi must not error");
                assert!(res.is_none());
                assert_eq!(
                    cap.last_dxgi_hresult, 0x887A_0026,
                    "duplication=None must route through handle_dxgi_failure(ACCESS_LOST) instead of silent spin"
                );
                assert!(
                    !matches!(
                        cap.backend,
                        CaptureBackend::Dxgi {
                            duplication: None,
                            ..
                        }
                    ),
                    "capture_next_dxgi self-heal must restore DXGI duplication or transition cleanly to WGC/GDI"
                );
                if matches!(cap.backend, CaptureBackend::Dxgi { .. }) {
                    assert!(
                        cap.device_generation() > prev_gen,
                        "reinitialized DXGI device must advance device_generation"
                    );
                }
            }
        }

        #[test]
        fn restore_display_resolution_preserves_snapshot_on_failure_and_clears_on_retry_success() {
            let mut cap = DxgiCapture::new(0).expect("capture must initialize");
            let orig_phys_w = cap.monitor_phys_w;
            let orig_phys_h = cap.monitor_phys_h;
            let dev_name = cap
                .active_display_device_name()
                .unwrap_or_else(|| r"\\.\DISPLAY1".to_string());

            // Inject a synthetic pre-session snapshot without ever mutating the real host display.
            let fake_dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                dmPelsWidth: 3840,
                dmPelsHeight: 2160,
                dmBitsPerPel: 32,
                dmDisplayFrequency: 60,
                ..Default::default()
            };
            cap.saved_original_mode = Some(SavedDisplayMode {
                device_name: dev_name.clone(),
                devmode: fake_dm,
            });
            assert!(cap.has_modified_resolution());

            // 1. Failure with reinit_capture = false must preserve snapshot and leave monitor_phys_w/h intact
            let ok1 = cap.restore_display_resolution_with(false, |_| false);
            assert!(!ok1);
            assert!(
                cap.has_modified_resolution(),
                "failed restore must preserve saved_original_mode"
            );
            assert!(
                cap.pending_resolution_restore,
                "failed restore must mark pending_resolution_restore for Default-desktop retry"
            );
            assert_eq!(cap.monitor_phys_w, orig_phys_w);
            assert_eq!(cap.monitor_phys_h, orig_phys_h);

            // 2. Failure with reinit_capture = true must still preserve snapshot, not overwrite monitor_phys_w/h
            //    with unapplied saved dims, and must reinitialize DXGI duplication instead of leaving None.
            let ok2 = cap.restore_display_resolution_with(true, |_| false);
            assert!(!ok2);
            assert!(cap.has_modified_resolution());
            assert!(cap.pending_resolution_restore);
            assert_eq!(cap.monitor_phys_w, orig_phys_w);
            assert_eq!(cap.monitor_phys_h, orig_phys_h);
            assert!(
                !matches!(
                    cap.backend,
                    CaptureBackend::Dxgi {
                        duplication: None,
                        ..
                    }
                ),
                "failed restore with reinit_capture=true must not leave DXGI duplication as None"
            );

            // 3. Subsequent retry succeeding must clear saved_original_mode and pending_resolution_restore
            let mut saw_expected_snapshot = false;
            let ok3 = cap.restore_display_resolution_with(false, |saved| {
                saw_expected_snapshot = saved.device_name == dev_name
                    && saved.devmode.dmPelsWidth == 3840
                    && saved.devmode.dmPelsHeight == 2160;
                true
            });
            assert!(ok3);
            assert!(saw_expected_snapshot);
            assert!(
                !cap.has_modified_resolution(),
                "successful retry must consume saved_original_mode"
            );
            assert!(!cap.pending_resolution_restore);

            // 4. Subsequent call is an idempotent no-op returning false
            assert!(!cap.restore_display_resolution_with(false, |_| true));
        }
    }
}

#[cfg(windows)]
pub use win_impl::{CapturedFrame, DxgiCapture};

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn capture_enumerates_primary_first_and_initializes_cleanly() {
        let mut cap = DxgiCapture::new(0).expect("capture must initialize via DXGI or GDI fallback");
        let displays = cap.list_displays();
        assert!(!displays.is_empty(), "must enumerate at least 1 display");
        if displays.iter().any(|d| d.primary) {
            assert!(displays[0].primary, "Primary display must always be sorted to index 0");
        }
        let (w, h) = cap.dimensions();
        assert!(w >= 640 && h >= 480);
        println!(
            "CAPTURE_DIAG backend={} dims={}x{} gen={} displays={:?}",
            cap.backend_name, w, h, cap.device_generation(), displays
        );
        // Verify refresh_for_new_session, reset_cursor_for_new_session, and capture_next never panic
        cap.reset_cursor_for_new_session();
        cap.refresh_for_new_session(0);
        let _ = cap.capture_next(50).expect("capture_next must not fail");
    }

    #[test]
    fn hash_dib_sparse_detects_live_updates_and_taskbar_clock() {
        let w = 640u32;
        let h = 360u32;
        let mut buf = vec![42u8; (w * h * 4) as usize];
        let h1 = unsafe { win_impl::hash_dib_sparse(buf.as_ptr(), w, h) };
        let h1_repeat = unsafe { win_impl::hash_dib_sparse(buf.as_ptr(), w, h) };
        assert_ne!(h1, 0);
        assert_eq!(h1, h1_repeat, "identical frame must produce identical hash");

        // Mutate a pixel in the sampled 32x18 grid (desktop menu / window change)
        let idx = ((2 * (h / 18) * w + 4 * (w / 32)) * 4) as usize;
        buf[idx] = 200;
        let h2 = unsafe { win_impl::hash_dib_sparse(buf.as_ptr(), w, h) };
        assert_ne!(h1, h2, "desktop pixel change must alter sparse liveness hash");

        // Mutate a pixel in the bottom-right taskbar clock strip
        let br_x = (w - 260) + 16;
        let br_y = (h - 64) + 8;
        let br_idx = ((br_y * w + br_x) * 4) as usize;
        buf[br_idx + 1] = 240;
        let h3 = unsafe { win_impl::hash_dib_sparse(buf.as_ptr(), w, h) };
        assert_ne!(h2, h3, "taskbar clock change must alter sparse liveness hash");
    }

    #[test]
    fn display_resolution_guard_noop_restore_when_unmodified() {
        let mut cap = DxgiCapture::new(0).expect("capture must initialize");
        assert!(!cap.has_modified_resolution());
        // Read-only restore when no override happened must be a strict no-op (false)
        assert!(!cap.restore_display_resolution(false));
        assert!(!cap.has_modified_resolution());

        // Read-only enumeration of active display modes must be non-empty and include current dims
        let (cur_w, cur_h) = cap.dimensions();
        let (_, _, phys_w, phys_h) = cap.active_monitor_rect();
        let modes = cap.list_supported_modes_for_active();
        assert!(
            !modes.is_empty(),
            "active display must enumerate at least one supported graphics mode"
        );
        assert!(
            modes
                .iter()
                .any(|m| m.bits_per_pel == 32 && m.width == phys_w && m.height == phys_h),
            "enumerated modes must include current physical mode {}x{} (capture {}x{})",
            phys_w,
            phys_h,
            cur_w,
            cur_h
        );
    }

    #[test]
    fn gdi_capture_dims_keeps_native_1to1_up_to_4k_and_preserves_aspect_above_4k() {
        assert_eq!(win_impl::compute_gdi_capture_dims(1920, 1080), (1920, 1080));
        assert_eq!(win_impl::compute_gdi_capture_dims(2560, 1440), (2560, 1440));
        assert_eq!(win_impl::compute_gdi_capture_dims(3840, 2160), (3840, 2160));
        assert_eq!(win_impl::compute_gdi_capture_dims(5120, 2880), (3840, 2160));
        assert_eq!(win_impl::compute_gdi_capture_dims(5120, 1440), (3840, 1080));
        assert_eq!(win_impl::compute_gdi_capture_dims(7680, 4320), (3840, 2160));
    }

    #[test]
    fn frozen_dxgi_predicate_requires_real_gdi_pixel_change() {
        // Static desktop or hardware cursor move (no GDI pixel change): NEVER declare DXGI frozen!
        assert!(!win_impl::should_declare_dxgi_frozen(false, 0, 111, 111));
        assert!(!win_impl::should_declare_dxgi_frozen(false, 0, 111, 222));
        assert!(!win_impl::should_declare_dxgi_frozen(false, 50, 111, 222));
        // Zero/uninitialized hashes must not trigger false positives
        assert!(!win_impl::should_declare_dxgi_frozen(true, 0, 0, 222));
        assert!(!win_impl::should_declare_dxgi_frozen(true, 0, 111, 0));
        assert!(!win_impl::should_declare_dxgi_frozen(true, 0, 111, 111));
        // Real GDI pixel change with distinct non-zero hashes declares DXGI frozen
        assert!(win_impl::should_declare_dxgi_frozen(true, 0, 111, 222));
        assert!(win_impl::should_declare_dxgi_frozen(true, 42, 111, 222));
    }

    #[test]
    fn gdi_dxgi_recovery_backoff_schedule_and_secure_desktop_gate() {
        use std::time::Duration;
        // Exponential backoff schedule: 20s -> 40s -> 80s -> 160s -> 300s (cap)
        assert_eq!(win_impl::gdi_dxgi_probe_interval(0), Duration::from_secs(20));
        assert_eq!(win_impl::gdi_dxgi_probe_interval(1), Duration::from_secs(40));
        assert_eq!(win_impl::gdi_dxgi_probe_interval(2), Duration::from_secs(80));
        assert_eq!(win_impl::gdi_dxgi_probe_interval(3), Duration::from_secs(160));
        assert_eq!(win_impl::gdi_dxgi_probe_interval(4), Duration::from_secs(300));
        assert_eq!(win_impl::gdi_dxgi_probe_interval(5), Duration::from_secs(300));
        assert_eq!(win_impl::gdi_dxgi_probe_interval(6), Duration::from_secs(300));

        // Secure desktop (Winlogon/UAC) ALWAYS suppresses probe
        assert!(!win_impl::should_probe_dxgi_from_gdi(
            true,
            true,
            0,
            Duration::from_secs(600),
            0
        ));
        assert!(!win_impl::should_probe_dxgi_from_gdi(
            true,
            true,
            30,
            Duration::from_secs(10),
            0
        ));
        // Active cooldown ALWAYS suppresses probe
        assert!(!win_impl::should_probe_dxgi_from_gdi(
            false,
            false,
            0,
            Duration::from_secs(600),
            0
        ));
        assert!(!win_impl::should_probe_dxgi_from_gdi(
            false,
            false,
            30,
            Duration::from_secs(10),
            0
        ));
        // Solid-black >= 15 frames keeps fast 2s cadence regardless of failure count
        assert!(!win_impl::should_probe_dxgi_from_gdi(
            false,
            true,
            15,
            Duration::from_secs(1),
            4
        ));
        assert!(win_impl::should_probe_dxgi_from_gdi(
            false,
            true,
            15,
            Duration::from_secs(2),
            4
        ));
        // Live non-black desktop respects exponential backoff
        assert!(!win_impl::should_probe_dxgi_from_gdi(
            false,
            true,
            0,
            Duration::from_secs(19),
            0
        ));
        assert!(win_impl::should_probe_dxgi_from_gdi(
            false,
            true,
            0,
            Duration::from_secs(20),
            0
        ));
        assert!(!win_impl::should_probe_dxgi_from_gdi(
            false,
            true,
            0,
            Duration::from_secs(79),
            2
        ));
        assert!(win_impl::should_probe_dxgi_from_gdi(
            false,
            true,
            0,
            Duration::from_secs(80),
            2
        ));
    }
}
