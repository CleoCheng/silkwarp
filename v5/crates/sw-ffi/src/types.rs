//! Public C-ABI constants, callback typedefs, `#[repr(C)]` structs, zero-panic FFI guards,
//! thread-local reentrancy guard, and internal client handle / telemetry state types.

use std::cell::Cell;
use std::ffi::{c_char, c_void, CStr};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use sw_proto::{audio::MicDtxGate, ControlReconfig, PacketKind, VideoCodec};
use sw_transport::{format_host_port, EncryptedUdpSession};
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, Notify};

/* ========================================================================== */
/* C-ABI Constants (kept in 1:1 sync with include/silkwarp_v5.h)              */
/* ========================================================================== */

pub const SW_OK: i32 = 0;
pub const SW_ERR_INVALID_ARG: i32 = -1;
pub const SW_ERR_NOT_CONNECTED: i32 = -2;
pub const SW_ERR_CHANNEL_CLOSED: i32 = -3;
pub const SW_ERR_CONNECT_FAILED: i32 = -4;
pub const SW_ERR_TOO_LARGE: i32 = -5;
pub const SW_ERR_INVALID_FORMAT: i32 = -6;
pub const SW_ERR_PATH_REJECTED: i32 = -7;
pub const SW_ERR_IO: i32 = -8;
pub const SW_ERR_INTERNAL_PANIC: i32 = -99;

pub const SW_CONN_DISCONNECTED: u8 = 0;
pub const SW_CONN_CONNECTING: u8 = 1;
pub const SW_CONN_CONNECTED: u8 = 2;
pub const SW_CONN_RECONNECTING: u8 = 3;

pub const SW_CONN_REASON_NORMAL: i32 = 0;
pub const SW_CONN_REASON_STALL_TIMEOUT: i32 = 1;
pub const SW_CONN_REASON_RELAY_UPGRADED: i32 = 2;
pub const SW_CONN_REASON_MANUAL_RECONNECT: i32 = 3;
pub const SW_CONN_REASON_HANDSHAKE_FAILED: i32 = -4;

pub const SW_CAPTURE_BACKEND_DXGI: u8 = 0;
pub const SW_CAPTURE_BACKEND_WGC: u8 = 1;
pub const SW_CAPTURE_BACKEND_GDI: u8 = 2;

pub const SW_CHROMA_UNCHANGED: u8 = 0;
pub const SW_CHROMA_YUV420: u8 = 1;
pub const SW_CHROMA_YUV444: u8 = 2;

pub const SW_FT_DIR_UPLOAD: u8 = 0;
pub const SW_FT_DIR_DOWNLOAD: u8 = 1;

pub const SW_FT_STATE_PREPARING: u8 = 0;
pub const SW_FT_STATE_OFFERING: u8 = 1;
pub const SW_FT_STATE_ACTIVE: u8 = 2;
pub const SW_FT_STATE_COMPLETED: u8 = 3;
pub const SW_FT_STATE_CANCELLED: u8 = 4;
pub const SW_FT_STATE_FAILED: u8 = 5;
pub const SW_FT_STATE_NO_FILES: u8 = 6;

pub const SW_ROUTE_DIRECT_LAN: u8 = 0;
pub const SW_ROUTE_PUBLIC_P2P: u8 = 1;
pub const SW_ROUTE_PUBLIC_RELAY: u8 = 2;

pub const SW_MIC_SAMPLE_RATE_HZ: u32 = 48_000;
pub(crate) const SW_MIC_FRAME_SAMPLES: usize = 480; // 10ms @ 48 kHz mono
pub(crate) const MAX_FFI_STRUCT_SIZE: usize = 65_536;

/* ========================================================================== */
/* C-ABI Callback & Struct Types                                              */
/* ========================================================================== */

pub type SwOnVideoFrameFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        frame_id: u32,
        codec: u8,
        flags: u16,
        width: u16,
        height: u16,
        capture_ts_us: u64,
        data: *const u8,
        len: usize,
    ),
>;

pub type SwOnAudioPcmFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        sample_rate: u32,
        channels: u8,
        samples_per_channel: u16,
        pcm_interleaved: *const i16,
        sample_count: usize,
    ),
>;

pub type SwOnCursorShapeFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        shape_id: u64,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        bgra: *const u8,
        bgra_len: usize,
    ),
>;

pub type SwOnCursorStateFn = Option<
    unsafe extern "C" fn(user_data: *mut c_void, shape_id: u64, x: i16, y: i16, visible: bool),
>;

pub type SwOnClipboardFn =
    Option<unsafe extern "C" fn(user_data: *mut c_void, utf8: *const u8, len: usize)>;

pub type SwOnClipboardImagePngFn =
    Option<unsafe extern "C" fn(user_data: *mut c_void, png_data: *const u8, png_len: usize)>;

pub type SwOnFileTransferProgressFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        transfer_id: u32,
        direction: u8,
        state: u8,
        bytes_done: u64,
        bytes_total: u64,
        speed_bps: u64,
        filename_utf8: *const c_char,
    ),
>;

pub type SwOnConnectionStateFn = Option<
    unsafe extern "C" fn(user_data: *mut c_void, state: u8, route_mode: u8, reason_code: i32),
>;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SwClientCallbacks {
    pub on_video_frame: SwOnVideoFrameFn,
    pub on_audio_pcm: SwOnAudioPcmFn,
    pub on_cursor_shape: SwOnCursorShapeFn,
    pub on_cursor_state: SwOnCursorStateFn,
    pub on_clipboard: SwOnClipboardFn,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SwClientStats {
    pub rtt_us: u32,
    pub rx_bitrate_kbps: u32,
    pub video_frames: u64,
    pub audio_frames: u64,
    pub fec_recovered_shards: u64,
    pub dropped_frames: u64,
    pub width: u16,
    pub height: u16,
    pub codec: u8,
    pub connected: u8,
    pub route_mode: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SwConnectConfig {
    pub struct_size: u32,
    pub direct_port: u16,
    pub max_width: u16,
    pub max_height: u16,
    pub target_fps: u16,
    pub target_bitrate_kbps: u32,
    pub preferred_codec: u8,
    pub clarity_lock: bool,
    pub prefer_yuv444: bool,
    pub enable_auto_reconnect: bool,
    pub enable_relay_upgrade: bool,
    pub force_relay_only: bool,
    pub _reserved: [u8; 2],
    pub direct_host_utf8: *const c_char,
    pub relay_csv_utf8: *const c_char,
    pub host_id_utf8: *const c_char,
    pub secret_utf8: *const c_char,
    pub connect_timeout_ms: u32,
    pub _reserved2: u32,
}

impl Default for SwConnectConfig {
    fn default() -> Self {
        Self {
            struct_size: std::mem::size_of::<Self>() as u32,
            direct_port: 19850,
            max_width: 2560,
            max_height: 1440,
            target_fps: 60,
            target_bitrate_kbps: 20_000,
            preferred_codec: VideoCodec::Hevc as u8,
            clarity_lock: false,
            prefer_yuv444: false,
            enable_auto_reconnect: false,
            enable_relay_upgrade: false,
            force_relay_only: false,
            _reserved: [0; 2],
            direct_host_utf8: std::ptr::null(),
            relay_csv_utf8: std::ptr::null(),
            host_id_utf8: std::ptr::null(),
            secret_utf8: std::ptr::null(),
            connect_timeout_ms: 6000,
            _reserved2: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SwClientCallbacksEx {
    pub struct_size: u32,
    pub _reserved: u32,
    pub on_video_frame: SwOnVideoFrameFn,
    pub on_audio_pcm: SwOnAudioPcmFn,
    pub on_cursor_shape: SwOnCursorShapeFn,
    pub on_cursor_state: SwOnCursorStateFn,
    pub on_clipboard: SwOnClipboardFn,
    pub on_clipboard_image_png: SwOnClipboardImagePngFn,
    pub on_file_transfer_progress: SwOnFileTransferProgressFn,
    pub on_connection_state: SwOnConnectionStateFn,
}

impl Default for SwClientCallbacksEx {
    fn default() -> Self {
        Self {
            struct_size: std::mem::size_of::<Self>() as u32,
            _reserved: 0,
            on_video_frame: None,
            on_audio_pcm: None,
            on_cursor_shape: None,
            on_cursor_state: None,
            on_clipboard: None,
            on_clipboard_image_png: None,
            on_file_transfer_progress: None,
            on_connection_state: None,
        }
    }
}

impl From<SwClientCallbacks> for SwClientCallbacksEx {
    fn from(c: SwClientCallbacks) -> Self {
        Self {
            struct_size: std::mem::size_of::<Self>() as u32,
            _reserved: 0,
            on_video_frame: c.on_video_frame,
            on_audio_pcm: c.on_audio_pcm,
            on_cursor_shape: c.on_cursor_shape,
            on_cursor_state: c.on_cursor_state,
            on_clipboard: c.on_clipboard,
            on_clipboard_image_png: None,
            on_file_transfer_progress: None,
            on_connection_state: None,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SwClientDiagnostics {
    pub struct_size: u32,
    pub rtt_us: u32,
    pub rx_bitrate_kbps: u32,
    pub reconnect_attempts: u32,
    pub relay_upgrade_count: u32,
    pub loss_permille: u16,
    pub actual_fps_x10: u16,
    pub video_frames: u64,
    pub audio_frames: u64,
    pub nack_recovered_frames: u64,
    pub fec_recovered_shards: u64,
    pub dropped_frames: u64,
    pub width: u16,
    pub height: u16,
    pub codec: u8,
    pub is_yuv444: u8,
    pub privacy_curtain_active: u8,
    pub capture_backend: u8,
    pub connection_state: u8,
    pub route_mode: u8,
    pub _reserved: [u8; 6],
}

impl Default for SwClientDiagnostics {
    fn default() -> Self {
        Self {
            struct_size: std::mem::size_of::<Self>() as u32,
            rtt_us: 0,
            rx_bitrate_kbps: 0,
            reconnect_attempts: 0,
            relay_upgrade_count: 0,
            loss_permille: 0,
            actual_fps_x10: 0,
            video_frames: 0,
            audio_frames: 0,
            nack_recovered_frames: 0,
            fec_recovered_shards: 0,
            dropped_frames: 0,
            width: 0,
            height: 0,
            codec: 0,
            is_yuv444: 0,
            privacy_curtain_active: 0,
            capture_backend: 0,
            connection_state: SW_CONN_DISCONNECTED,
            route_mode: SW_ROUTE_DIRECT_LAN,
            _reserved: [0; 6],
        }
    }
}

/* ========================================================================== */
/* Thread-Local Reentrancy Guard & Zero-Panic FFI Helpers                     */
/* ========================================================================== */

thread_local! {
    static IN_FFI_CALLBACK: Cell<bool> = const { Cell::new(false) };
}

pub(crate) struct CallbackGuard {
    prev: bool,
}

impl CallbackGuard {
    #[inline]
    pub(crate) fn enter() -> Self {
        let prev = IN_FFI_CALLBACK.with(|c| {
            let old = c.get();
            c.set(true);
            old
        });
        Self { prev }
    }
}

impl Drop for CallbackGuard {
    fn drop(&mut self) {
        IN_FFI_CALLBACK.with(|c| c.set(self.prev));
    }
}

#[inline]
pub(crate) fn is_in_ffi_callback() -> bool {
    IN_FFI_CALLBACK.with(Cell::get)
}

#[inline]
pub(crate) fn ffi_guard_i32<F: FnOnce() -> i32>(f: F) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(SW_ERR_INTERNAL_PANIC)
}

#[inline]
pub(crate) fn ffi_guard_void<F: FnOnce()>(f: F) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
}

#[inline]
pub(crate) fn validate_struct_size<T>(reported: u32) -> bool {
    let min = std::mem::size_of::<T>();
    let n = reported as usize;
    n >= min && n <= MAX_FFI_STRUCT_SIZE
}

/// Safely reads an optional UTF-8 C string (`NULL` -> `Ok(String::new())`, invalid UTF-8 -> `Err(SW_ERR_INVALID_FORMAT)`).
pub(crate) unsafe fn read_opt_cstr(ptr: *const c_char) -> Result<String, i32> {
    if ptr.is_null() {
        return Ok(String::new());
    }
    CStr::from_ptr(ptr)
        .to_str()
        .map(ToOwned::to_owned)
        .map_err(|_| SW_ERR_INVALID_FORMAT)
}

/* ========================================================================== */
/* Pure Cross-Platform Logic Helpers (directly unit-tested)                   */
/* ========================================================================== */

/// Filters resolved relay endpoints strictly to IPv4 so IPv6 literals or AAAA-only hosts never
/// pollute the IPv4-only `SWR5` relay channel.
pub(crate) fn filter_ipv4_relays(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    addrs.into_iter().filter(SocketAddr::is_ipv4).collect()
}

/// Exponential reconnect backoff: `0 -> 1s`, `1 -> 2s`, `2 -> 4s`, `>= 3 -> 8s`.
pub(crate) fn reconnect_backoff(attempt: u32) -> Duration {
    Duration::from_secs(1u64 << attempt.min(3))
}

/// RTT-scaled network stall timeout (`4.5s..=7.5s`) matching `sw-client`.
pub(crate) fn rtt_scaled_net_stall_timeout(rtt_ms: u32) -> Duration {
    Duration::from_millis((4500u64 + u64::from(rtt_ms).saturating_mul(3)).clamp(4500, 7500))
}


pub(crate) fn parse_direct_raw_list(direct_host_csv: &str, direct_port: u16) -> Vec<String> {
    let eff_port = if direct_port == 0 { 19850 } else { direct_port };
    direct_host_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|item| format_host_port(item, eff_port))
        .filter(|s| !s.is_empty())
        .collect()
}

pub(crate) fn parse_relay_raw_list(relay_csv: &str) -> Vec<String> {
    relay_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

#[inline]
pub(crate) fn speed_mbps_to_bps(speed_mbps: f64) -> u64 {
    if speed_mbps.is_finite() && speed_mbps > 0.0 {
        (speed_mbps * 1_048_576.0).round() as u64
    } else {
        0
    }
}

/* ========================================================================== */
/* Internal Runtime State                                                     */
/* ========================================================================== */

pub(crate) enum OutboundCmd {
    Packet { kind: PacketKind, payload: Vec<u8> },
    SendClipboardImagePng(Vec<u8>),
    SendFile(PathBuf),
    CancelFileTransfer,
    ReconnectNow,
    Disconnect,
}

#[derive(Clone)]
pub(crate) struct SavedConnectConfig {
    pub(crate) raw_direct: Vec<String>,
    pub(crate) raw_relays: Vec<String>,
    pub(crate) host_id: String,
    pub(crate) secret: String,
    pub(crate) force_relay_only: bool,
    pub(crate) codec: VideoCodec,
    pub(crate) max_width: u16,
    pub(crate) max_height: u16,
    pub(crate) target_fps: u16,
    pub(crate) target_bitrate_kbps: u32,
    pub(crate) clarity_lock: bool,
    pub(crate) prefer_yuv444: bool,
    pub(crate) chroma_mode_override: u8,
    pub(crate) enable_auto_reconnect: bool,
    pub(crate) enable_relay_upgrade: bool,
    pub(crate) connect_timeout: Duration,
    /// When `true` (legacy `sw_client_connect`), reconnect uses plain `connect_client` if no secret/relay.
    pub(crate) legacy_direct_only: bool,
}

impl SavedConnectConfig {
    pub(crate) fn build_initial_reconfig(&self) -> ControlReconfig {
        let chroma_mode = if self.prefer_yuv444 {
            SW_CHROMA_YUV444
        } else if self.chroma_mode_override == SW_CHROMA_YUV420 {
            SW_CHROMA_YUV420
        } else {
            SW_CHROMA_UNCHANGED
        };
        ControlReconfig {
            target_bitrate_kbps: 0,
            target_fps: 0,
            force_keyframe: true,
            request_cursor_shape: true,
            monitor_index: 0xFF,
            host_mute_mode: 0,
            target_width: 0,
            target_height: 0,
            ars_mode: if self.clarity_lock { 2 } else { 1 },
            chroma_mode,
        }
    }
}

pub(crate) struct AtomicStats {
    pub(crate) rtt_us: AtomicU32,
    pub(crate) rx_bitrate_kbps: AtomicU32,
    pub(crate) reconnect_attempts: AtomicU32,
    pub(crate) relay_upgrade_count: AtomicU32,
    pub(crate) loss_permille: AtomicU32,
    pub(crate) actual_fps_x10: AtomicU32,
    pub(crate) video_frames: AtomicU64,
    pub(crate) audio_frames: AtomicU64,
    pub(crate) nack_recovered_frames: AtomicU64,
    pub(crate) fec_recovered_shards: AtomicU64,
    pub(crate) dropped_frames: AtomicU64,
    pub(crate) width: AtomicU32,
    pub(crate) height: AtomicU32,
    pub(crate) codec: AtomicU32,
    pub(crate) is_yuv444: AtomicBool,
    pub(crate) privacy_curtain_active: AtomicBool,
    pub(crate) capture_backend: AtomicU32,
    pub(crate) connection_state: AtomicU32,
    pub(crate) connected: AtomicBool,
    pub(crate) route_mode: AtomicU32,
}

impl Default for AtomicStats {
    fn default() -> Self {
        Self {
            rtt_us: AtomicU32::new(0),
            rx_bitrate_kbps: AtomicU32::new(0),
            reconnect_attempts: AtomicU32::new(0),
            relay_upgrade_count: AtomicU32::new(0),
            loss_permille: AtomicU32::new(0),
            actual_fps_x10: AtomicU32::new(0),
            video_frames: AtomicU64::new(0),
            audio_frames: AtomicU64::new(0),
            nack_recovered_frames: AtomicU64::new(0),
            fec_recovered_shards: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            codec: AtomicU32::new(0),
            is_yuv444: AtomicBool::new(false),
            privacy_curtain_active: AtomicBool::new(false),
            capture_backend: AtomicU32::new(u32::from(SW_CAPTURE_BACKEND_DXGI)),
            connection_state: AtomicU32::new(u32::from(SW_CONN_DISCONNECTED)),
            connected: AtomicBool::new(false),
            route_mode: AtomicU32::new(u32::from(SW_ROUTE_DIRECT_LAN)),
        }
    }
}

impl AtomicStats {
    pub(crate) fn reset_for_new_connection(&self, session: &EncryptedUdpSession) {
        let neg = &session.negotiated;
        self.rtt_us.store(session.initial_rtt_us(), Ordering::Relaxed);
        self.rx_bitrate_kbps.store(0, Ordering::Relaxed);
        self.reconnect_attempts.store(0, Ordering::Relaxed);
        self.relay_upgrade_count.store(0, Ordering::Relaxed);
        self.loss_permille.store(0, Ordering::Relaxed);
        self.actual_fps_x10.store(0, Ordering::Relaxed);
        self.video_frames.store(0, Ordering::Relaxed);
        self.audio_frames.store(0, Ordering::Relaxed);
        self.nack_recovered_frames.store(0, Ordering::Relaxed);
        self.fec_recovered_shards.store(0, Ordering::Relaxed);
        self.dropped_frames.store(0, Ordering::Relaxed);
        self.width.store(u32::from(neg.max_width), Ordering::Relaxed);
        self.height.store(u32::from(neg.max_height), Ordering::Relaxed);
        self.codec
            .store(u32::from(neg.preferred_codec as u8), Ordering::Relaxed);
        self.is_yuv444.store(neg.prefer_yuv444, Ordering::Relaxed);
        self.privacy_curtain_active.store(false, Ordering::Relaxed);
        self.capture_backend
            .store(u32::from(SW_CAPTURE_BACKEND_DXGI), Ordering::Relaxed);
        self.route_mode
            .store(u32::from(session.route_mode() as u8), Ordering::Relaxed);
        self.connection_state
            .store(u32::from(SW_CONN_CONNECTED), Ordering::SeqCst);
        self.connected.store(true, Ordering::SeqCst);
    }

    pub(crate) fn apply_reconnected_session(&self, session: &EncryptedUdpSession) {
        let neg = &session.negotiated;
        self.rtt_us.store(session.initial_rtt_us(), Ordering::Relaxed);
        self.actual_fps_x10.store(0, Ordering::Relaxed);
        self.width.store(u32::from(neg.max_width), Ordering::Relaxed);
        self.height.store(u32::from(neg.max_height), Ordering::Relaxed);
        self.codec
            .store(u32::from(neg.preferred_codec as u8), Ordering::Relaxed);
        self.is_yuv444.store(neg.prefer_yuv444, Ordering::Relaxed);
        self.route_mode
            .store(u32::from(session.route_mode() as u8), Ordering::Relaxed);
        self.connection_state
            .store(u32::from(SW_CONN_CONNECTED), Ordering::SeqCst);
        self.connected.store(true, Ordering::SeqCst);
    }
}

pub(crate) struct LifecycleState {
    pub(crate) cmd_tx: Option<mpsc::UnboundedSender<OutboundCmd>>,
    pub(crate) stop_flag: Arc<AtomicBool>,
    pub(crate) stop_notify: Arc<Notify>,
    pub(crate) pump_task: Option<tokio::task::JoinHandle<()>>,
}

impl Default for LifecycleState {
    fn default() -> Self {
        Self {
            cmd_tx: None,
            stop_flag: Arc::new(AtomicBool::new(false)),
            stop_notify: Arc::new(Notify::new()),
            pump_task: None,
        }
    }
}

pub(crate) struct MicTxState {
    pub(crate) dtx: MicDtxGate,
    pub(crate) pending_mono: Vec<i16>,
    pub(crate) seq: u32,
}

impl Default for MicTxState {
    fn default() -> Self {
        Self {
            dtx: MicDtxGate::default(),
            pending_mono: Vec::with_capacity(SW_MIC_FRAME_SAMPLES * 2),
            seq: 0,
        }
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestOverrides {
    pub(crate) stall_timeout_ms: AtomicU32,
    pub(crate) upgrade_initial_delay_ms: AtomicU32,
    pub(crate) upgrade_backoff_ms: AtomicU32,
}

pub struct SwClientHandle {
    pub(crate) rt: Option<Runtime>,
    pub(crate) lifecycle: Mutex<LifecycleState>,
    pub(crate) stats: Arc<AtomicStats>,
    pub(crate) clip_seq: AtomicU32,
    pub(crate) download_dir: Arc<RwLock<PathBuf>>,
    pub(crate) mic_state: Mutex<MicTxState>,
    pub(crate) saved_config: Arc<RwLock<Option<SavedConnectConfig>>>,
    #[cfg(test)]
    pub(crate) test_overrides: Arc<TestOverrides>,
}

impl SwClientHandle {
    pub(crate) fn runtime(&self) -> &Runtime {
        self.rt
            .as_ref()
            .expect("SwClientHandle runtime active until destroy")
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SendUserData(usize);
impl SendUserData {
    #[inline]
    pub(crate) fn from_ptr(p: *mut c_void) -> Self {
        Self(p as usize)
    }
    #[inline]
    pub(crate) fn ptr(self) -> *mut c_void {
        self.0 as *mut c_void
    }
}

