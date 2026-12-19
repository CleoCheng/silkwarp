//! Universal Cross-Platform C-ABI Engine (`sw-ffi`) for SilkWarp v5.
#![allow(
    unknown_lints,
    clippy::chunks_exact_to_as_chunks,
    clippy::missing_safety_doc,
    clippy::single_match,
    clippy::collapsible_match
)]
//!
//! Powers native clients across:
//! - **macOS** (Swift -> `libsw_ffi.a` -> VideoToolbox + Metal + `NSCursor` + `AVAudioEngine`)
//! - **Android** (Kotlin/JNI -> `libsw_ffi.so` -> `MediaCodec` Surface + `AudioTrack` + Multi-Touch)
//! - **HarmonyOS NEXT** (ArkTS/C++ NAPI -> `libsw_ffi.so` -> `OH_VideoDecoder` + `XComponent` + `OHAudioRenderer`)
//! - **Windows** (`sw_ffi.dll` / embedded)

use std::cell::Cell;
use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CStr, CString};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use sw_proto::{
    audio::{decode_ima_adpcm, encode_ima_adpcm, AudioCodec, AudioFramePacket, MicDtxGate},
    clipboard_image::{
        ClipboardImageAssembler, ClipboardImageChunk, CLIPBOARD_IMAGE_MAX_BYTES, PNG_MAGIC,
    },
    cursor::{CursorShape, CursorState},
    fec::{FecFrameAssembler, ReassembledFrame},
    file_transfer::{
        is_host_originated, sanitize_file_name, FileTransferPacket, FileTransferStatus,
        TransferDirection, MAX_FILE_TRANSFER_BYTES, TRANSFER_ID_HOST_BIT,
    },
    frame_flags, ClipboardTextPacket, ControlReconfig, InputEvent, PacketKind, RemoteSystemAction,
    TouchEvent, TouchPhase, VideoCodec, VideoShardHeader,
};
use sw_transport::{
    clipboard::ClipboardImageTxQueue,
    connect_client, connect_client_smart_with_options, direct_upgrade_backoff,
    file_transfer::{FileReceiver, FileReceiverEvent, FileSender},
    format_host_port, now_us, probe_direct_upgrade_session, resolve_endpoints_dual_stack,
    resolve_ipv4_endpoints, DirectUpgradeResult, EncryptedUdpSession, ReceiverTelemetry, RouteMode,
};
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
const SW_MIC_FRAME_SAMPLES: usize = 480; // 10ms @ 48 kHz mono
const SW_MIC_MAX_CALL_SAMPLES: usize = 96_000; // 1 second stereo safety cap
const MAX_FFI_STRUCT_SIZE: usize = 65_536;
const DISCONNECT_WAIT_TIMEOUT: Duration = Duration::from_millis(400);
const FT_PROGRESS_THROTTLE: Duration = Duration::from_millis(120);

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

struct CallbackGuard {
    prev: bool,
}

impl CallbackGuard {
    #[inline]
    fn enter() -> Self {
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
fn is_in_ffi_callback() -> bool {
    IN_FFI_CALLBACK.with(Cell::get)
}

#[inline]
fn ffi_guard_i32<F: FnOnce() -> i32>(f: F) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(SW_ERR_INTERNAL_PANIC)
}

#[inline]
fn ffi_guard_void<F: FnOnce()>(f: F) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
}

#[inline]
fn validate_struct_size<T>(reported: u32) -> bool {
    let min = std::mem::size_of::<T>();
    let n = reported as usize;
    n >= min && n <= MAX_FFI_STRUCT_SIZE
}

/// Safely reads an optional UTF-8 C string (`NULL` -> `Ok(String::new())`, invalid UTF-8 -> `Err(SW_ERR_INVALID_FORMAT)`).
unsafe fn read_opt_cstr(ptr: *const c_char) -> Result<String, i32> {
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

/// Cross-platform symlink / Windows NTFS reparse-point detector (zero Windows crate deps).
pub(crate) fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn default_download_dir() -> PathBuf {
    #[cfg(windows)]
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let trimmed = profile.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("Downloads").join("SilkWarp");
        }
    }
    #[cfg(not(windows))]
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("Downloads").join("SilkWarp");
        }
    }
    std::env::temp_dir().join("SilkWarpDownloads")
}

/// Validates and ensures the local download directory used by incoming `Host -> Client` transfers.
pub(crate) fn validate_download_dir(raw: &str) -> Result<PathBuf, i32> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(SW_ERR_INVALID_ARG);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SW_ERR_INVALID_ARG);
    }
    verify_download_dir_for_offer(Path::new(trimmed))
}

/// Re-validates a download directory (both custom and default) via `symlink_metadata` right before
/// accepting an inbound `Host -> Client` file transfer Offer, rejecting symlinks, NTFS junctions /
/// reparse points, relative paths, and parent-dir traversal.
pub(crate) fn verify_download_dir_for_offer(path: &Path) -> Result<PathBuf, i32> {
    if !path.is_absolute() {
        return Err(SW_ERR_PATH_REJECTED);
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(SW_ERR_PATH_REJECTED);
    }

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                return Err(SW_ERR_PATH_REJECTED);
            }
        }
        Err(_) => {
            // Walk up to the nearest existing ancestor and verify it is a real directory,
            // never a symlink / NTFS junction / reparse point.
            let mut ancestor = path.parent();
            while let Some(a) = ancestor {
                if let Ok(meta) = fs::symlink_metadata(a) {
                    if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                        return Err(SW_ERR_PATH_REJECTED);
                    }
                    break;
                }
                ancestor = a.parent();
            }
            fs::create_dir_all(path).map_err(|_| SW_ERR_IO)?;
            let created_meta = fs::symlink_metadata(path).map_err(|_| SW_ERR_IO)?;
            if is_symlink_or_reparse(&created_meta) || !created_meta.is_dir() {
                return Err(SW_ERR_PATH_REJECTED);
            }
        }
    }

    let canon = fs::canonicalize(path).map_err(|_| SW_ERR_IO)?;
    let canon_meta = fs::symlink_metadata(&canon).map_err(|_| SW_ERR_IO)?;
    if is_symlink_or_reparse(&canon_meta) || !canon_meta.is_dir() {
        return Err(SW_ERR_PATH_REJECTED);
    }
    Ok(canon)
}

/// Explicitly rejects raw inbound `Host -> Client` file transfer filenames containing path
/// traversal or path/stream separators (`..`, `/`, `\`, `:`, `\0`) or control characters.
pub(crate) fn is_unsafe_inbound_offer_filename(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.is_empty()
        || trimmed == "."
        || raw.contains("..")
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains(':')
        || raw.contains('\0')
        || raw.chars().any(char::is_control)
}

/// Inspects raw wire bytes of a `PacketKind::FileTransfer` payload BEFORE `FileTransferPacket::decode`
/// strips prefixes via `sanitize_file_name`. Returns `Some(transfer_id)` if this is a
/// host-originated `Offer` (`tag == 1`) carrying an unsafe raw filename (containing `..`, `/`,
/// `\`, `:`, `\0`, control chars, invalid UTF-8, or empty/`.` name) that MUST be rejected explicitly.
pub(crate) fn inspect_unsafe_raw_offer_name(body: &[u8]) -> Option<u32> {
    const TAG_OFFER: u8 = 1;
    if body.len() < 53 || body[0] != TAG_OFFER {
        return None;
    }
    let transfer_id = u32::from_le_bytes([body[1], body[2], body[3], body[4]]);
    if !is_host_originated(transfer_id) {
        return None;
    }
    let nlen = usize::from(u16::from_le_bytes([body[51], body[52]]));
    if body.len() < 53 + nlen {
        return None;
    }
    let raw_bytes = &body[53..53 + nlen];
    match std::str::from_utf8(raw_bytes) {
        Ok(raw_str) if !is_unsafe_inbound_offer_filename(raw_str) => None,
        _ => Some(transfer_id),
    }
}

/// Validates a local regular file or directory path for `sw_client_send_file`.
pub(crate) fn validate_send_file_path(raw: &str) -> Result<PathBuf, i32> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(SW_ERR_INVALID_ARG);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SW_ERR_INVALID_ARG);
    }
    let path = Path::new(trimmed);
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(SW_ERR_PATH_REJECTED);
    }
    let meta = fs::symlink_metadata(path).map_err(|_| SW_ERR_PATH_REJECTED)?;
    if is_symlink_or_reparse(&meta) || (!meta.is_file() && !meta.is_dir()) {
        return Err(SW_ERR_PATH_REJECTED);
    }
    if meta.is_file() && meta.len() > MAX_FILE_TRANSFER_BYTES {
        return Err(SW_ERR_TOO_LARGE);
    }
    let canon = fs::canonicalize(path).map_err(|_| SW_ERR_IO)?;
    let file_name = canon
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(SW_ERR_PATH_REJECTED)?;
    if sanitize_file_name(file_name).is_none() {
        return Err(SW_ERR_PATH_REJECTED);
    }
    Ok(canon)
}

fn parse_direct_raw_list(direct_host_csv: &str, direct_port: u16) -> Vec<String> {
    let eff_port = if direct_port == 0 { 19850 } else { direct_port };
    direct_host_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|item| format_host_port(item, eff_port))
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_relay_raw_list(relay_csv: &str) -> Vec<String> {
    relay_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

#[inline]
fn speed_mbps_to_bps(speed_mbps: f64) -> u64 {
    if speed_mbps.is_finite() && speed_mbps > 0.0 {
        (speed_mbps * 1_048_576.0).round() as u64
    } else {
        0
    }
}

/* ========================================================================== */
/* Internal Runtime State                                                     */
/* ========================================================================== */

enum OutboundCmd {
    Packet { kind: PacketKind, payload: Vec<u8> },
    SendClipboardImagePng(Vec<u8>),
    SendFile(PathBuf),
    CancelFileTransfer,
    ReconnectNow,
    Disconnect,
}

#[derive(Clone)]
struct SavedConnectConfig {
    raw_direct: Vec<String>,
    raw_relays: Vec<String>,
    host_id: String,
    secret: String,
    force_relay_only: bool,
    codec: VideoCodec,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    clarity_lock: bool,
    prefer_yuv444: bool,
    chroma_mode_override: u8,
    enable_auto_reconnect: bool,
    enable_relay_upgrade: bool,
    connect_timeout: Duration,
    /// When `true` (legacy `sw_client_connect`), reconnect uses plain `connect_client` if no secret/relay.
    legacy_direct_only: bool,
}

impl SavedConnectConfig {
    fn build_initial_reconfig(&self) -> ControlReconfig {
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

struct AtomicStats {
    rtt_us: AtomicU32,
    rx_bitrate_kbps: AtomicU32,
    reconnect_attempts: AtomicU32,
    relay_upgrade_count: AtomicU32,
    loss_permille: AtomicU32,
    actual_fps_x10: AtomicU32,
    video_frames: AtomicU64,
    audio_frames: AtomicU64,
    nack_recovered_frames: AtomicU64,
    fec_recovered_shards: AtomicU64,
    dropped_frames: AtomicU64,
    width: AtomicU32,
    height: AtomicU32,
    codec: AtomicU32,
    is_yuv444: AtomicBool,
    privacy_curtain_active: AtomicBool,
    capture_backend: AtomicU32,
    connection_state: AtomicU32,
    connected: AtomicBool,
    route_mode: AtomicU32,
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
    fn reset_for_new_connection(&self, session: &EncryptedUdpSession) {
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

    fn apply_reconnected_session(&self, session: &EncryptedUdpSession) {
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

struct LifecycleState {
    cmd_tx: Option<mpsc::UnboundedSender<OutboundCmd>>,
    stop_flag: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    pump_task: Option<tokio::task::JoinHandle<()>>,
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

struct MicTxState {
    dtx: MicDtxGate,
    pending_mono: Vec<i16>,
    seq: u32,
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
struct TestOverrides {
    stall_timeout_ms: AtomicU32,
    upgrade_initial_delay_ms: AtomicU32,
    upgrade_backoff_ms: AtomicU32,
}

pub struct SwClientHandle {
    rt: Option<Runtime>,
    lifecycle: Mutex<LifecycleState>,
    stats: Arc<AtomicStats>,
    clip_seq: AtomicU32,
    download_dir: Arc<RwLock<PathBuf>>,
    mic_state: Mutex<MicTxState>,
    saved_config: Arc<RwLock<Option<SavedConnectConfig>>>,
    #[cfg(test)]
    test_overrides: Arc<TestOverrides>,
}

impl SwClientHandle {
    fn runtime(&self) -> &Runtime {
        self.rt
            .as_ref()
            .expect("SwClientHandle runtime active until destroy")
    }
}

#[derive(Clone, Copy)]
struct SendUserData(usize);
impl SendUserData {
    #[inline]
    fn from_ptr(p: *mut c_void) -> Self {
        Self(p as usize)
    }
    #[inline]
    fn ptr(self) -> *mut c_void {
        self.0 as *mut c_void
    }
}

#[inline]
fn fire_connection_state(
    callbacks: &SwClientCallbacksEx,
    ud: SendUserData,
    state: u8,
    route_mode: u8,
    reason_code: i32,
) {
    if let Some(cb) = callbacks.on_connection_state {
        let _guard = CallbackGuard::enter();
        unsafe {
            cb(ud.ptr(), state, route_mode, reason_code);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fire_file_transfer_progress(
    callbacks: &SwClientCallbacksEx,
    ud: SendUserData,
    transfer_id: u32,
    direction: u8,
    state: u8,
    bytes_done: u64,
    bytes_total: u64,
    speed_bps: u64,
    filename: &str,
) {
    let Some(cb) = callbacks.on_file_transfer_progress else {
        return;
    };
    let clean = sanitize_file_name(filename).unwrap_or_default();
    let nul_free = clean.replace('\0', "");
    let c_name = CString::new(nul_free).unwrap_or_default();
    let _guard = CallbackGuard::enter();
    unsafe {
        cb(
            ud.ptr(),
            transfer_id,
            direction,
            state,
            bytes_done,
            bytes_total,
            speed_bps,
            c_name.as_ptr(),
        );
    }
}

async fn send_ft_packets(session: &EncryptedUdpSession, packets: &[FileTransferPacket]) {
    let mut enc = Vec::with_capacity(1100);
    for pkt in packets {
        enc.clear();
        pkt.encode(&mut enc);
        let _ = session
            .send_packet(PacketKind::FileTransfer, 0, &enc)
            .await;
    }
}

async fn connect_from_saved_config(
    cfg: &SavedConnectConfig,
    demoted_relay: Option<SocketAddr>,
) -> Result<EncryptedUdpSession, String> {
    let direct_addrs = resolve_endpoints_dual_stack(&cfg.raw_direct).await;
    let relay_addrs = filter_ipv4_relays(resolve_ipv4_endpoints(&cfg.raw_relays).await);

    if cfg.legacy_direct_only && relay_addrs.is_empty() && cfg.host_id.is_empty() && cfg.secret.is_empty() {
        let Some(&addr) = direct_addrs.first() else {
            return Err("no direct address available for reconnect".to_string());
        };
        return connect_client(
            addr,
            cfg.codec,
            cfg.max_width,
            cfg.max_height,
            cfg.target_fps,
            cfg.target_bitrate_kbps,
            cfg.connect_timeout,
        )
        .await
        .map_err(|e| e.to_string());
    }

    connect_client_smart_with_options(
        &direct_addrs,
        &relay_addrs,
        &cfg.host_id,
        &cfg.secret,
        cfg.force_relay_only,
        cfg.codec,
        cfg.max_width,
        cfg.max_height,
        cfg.target_fps,
        cfg.target_bitrate_kbps,
        cfg.prefer_yuv444,
        cfg.connect_timeout,
        demoted_relay,
    )
    .await
    .map_err(|e| e.to_string())
}

fn disconnect_client(client: &SwClientHandle) {
    let in_cb = is_in_ffi_callback();
    let pump_task = {
        let mut lc = client
            .lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        lc.stop_flag.store(true, Ordering::SeqCst);
        lc.stop_notify.notify_waiters();
        if let Some(tx) = lc.cmd_tx.take() {
            let _ = tx.send(OutboundCmd::Disconnect);
        }
        if in_cb {
            // Reentrant disconnect from inside a callback: never block_on or take pump_task,
            // so the outer disconnect/destroy call still awaits full task termination!
            None
        } else {
            lc.pump_task.take()
        }
    };

    if !in_cb {
        if let Some(mut jh) = pump_task {
            if let Some(rt) = client.rt.as_ref() {
                rt.block_on(async {
                    if tokio::time::timeout(DISCONNECT_WAIT_TIMEOUT, &mut jh)
                        .await
                        .is_err()
                    {
                        jh.abort();
                        let _ = jh.await;
                    }
                });
            }
        }
        client.stats.connected.store(false, Ordering::SeqCst);
        client
            .stats
            .connection_state
            .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
    }
}

/// RAII guard wrapping a spawned `tokio::task::JoinHandle<T>` that unconditionally aborts the
/// child task on drop (normal return, parent task `.abort()` cancellation, or panic unwind),
/// preventing background probes (e.g. `probe_direct_upgrade_session`) from detaching and hanging.
struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    #[inline]
    fn none() -> Self {
        Self(None)
    }

    #[inline]
    fn is_none(&self) -> bool {
        self.0.is_none()
    }

    #[inline]
    fn is_finished(&self) -> bool {
        self.0.as_ref().is_some_and(tokio::task::JoinHandle::is_finished)
    }

    #[inline]
    fn take(&mut self) -> Option<tokio::task::JoinHandle<T>> {
        self.0.take()
    }

    /// Replaces the held handle, aborting any previously held task immediately.
    #[inline]
    fn replace(&mut self, handle: tokio::task::JoinHandle<T>) {
        if let Some(prev) = self.0.replace(handle) {
            prev.abort();
        }
    }

    /// Aborts any held task immediately and awaits its cancellation.
    async fn abort_now(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
            let _ = h.await;
        }
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

/// Starts the session pump task after handshake succeeds.
/// Returns `false` only if a pre-registered `pre_stop` token was already cancelled BEFORE
/// emitting `SW_CONN_CONNECTED`; returns `true` otherwise.
fn start_session_pump(
    client: &SwClientHandle,
    session: Arc<EncryptedUdpSession>,
    callbacks: SwClientCallbacksEx,
    user_data: *mut c_void,
    saved_cfg: SavedConnectConfig,
    pre_stop: Option<(Arc<AtomicBool>, Arc<Notify>)>,
) -> bool {
    let initial_route = session.route_mode() as u8;
    let ud = SendUserData::from_ptr(user_data);

    let (stop, stop_notify, had_pre_stop) = match pre_stop {
        Some((s, n)) => (s, n, true),
        None => (Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()), false),
    };
    let (tx, mut rx) = mpsc::unbounded_channel::<OutboundCmd>();

    let cancelled_before_connected = {
        let mut lc = client
            .lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if had_pre_stop && (stop.load(Ordering::SeqCst) || lc.stop_flag.load(Ordering::SeqCst)) {
            lc.cmd_tx = None;
            lc.pump_task = None;
            client.stats.connected.store(false, Ordering::SeqCst);
            client
                .stats
                .connection_state
                .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
            true
        } else {
            lc.stop_flag = stop.clone();
            lc.stop_notify = stop_notify.clone();
            lc.cmd_tx = Some(tx);
            lc.pump_task = None;
            false
        }
    };

    if cancelled_before_connected {
        client.runtime().block_on(async {
            let _ = tokio::time::timeout(
                Duration::from_millis(20),
                session.send_packet(PacketKind::Disconnect, 0, &[]),
            )
            .await;
        });
        drop(session);
        fire_connection_state(
            &callbacks,
            ud,
            SW_CONN_DISCONNECTED,
            initial_route,
            SW_CONN_REASON_NORMAL,
        );
        return false;
    }

    {
        let mut cfg_guard = client
            .saved_config
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *cfg_guard = Some(saved_cfg);
    }

    client.stats.reset_for_new_connection(&session);

    // Emit CONNECTED synchronously before spawning the pump so callers always observe
    // CONNECTING -> CONNECTED strictly before the first video/audio/cursor callback, while
    // reentrant send_* or disconnect inside CONNECTED safely enqueue into `cmd_tx` / `stop_flag`.
    fire_connection_state(
        &callbacks,
        ud,
        SW_CONN_CONNECTED,
        initial_route,
        SW_CONN_REASON_NORMAL,
    );

    let stats = client.stats.clone();
    let download_dir = client.download_dir.clone();
    let saved_config = client.saved_config.clone();
    #[cfg(test)]
    let test_overrides = client.test_overrides.clone();

    let mut session_opt = Some(session);

    // Acquire `lifecycle` lock and perform BOTH the second `stop_flag` check AND
    // `runtime().spawn(...)` + `lc.pump_task = Some(jh)` atomically inside the microsecond
    // critical section. This eliminates the spawn-vs-disconnect UAF race window completely:
    // - Concurrent disconnect arriving BEFORE this lock sets `stop_flag = true`, preventing spawn.
    // - Concurrent disconnect arriving AFTER this lock is guaranteed to observe `Some(jh)` and
    //   await full pump exit before returning.
    let cancelled_before_spawn = {
        let mut lc = client
            .lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if stop.load(Ordering::SeqCst) || lc.stop_flag.load(Ordering::SeqCst) {
            lc.cmd_tx = None;
            lc.pump_task = None;
            client.stats.connected.store(false, Ordering::SeqCst);
            client
                .stats
                .connection_state
                .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
            true
        } else {
            let mut session = session_opt.take().expect("session available for pump");
            let jh = client.runtime().spawn(async move {
        let mut assembler = FecFrameAssembler::new(12);
        let mut telemetry = ReceiverTelemetry::new();
        let init_rtt_us = session.initial_rtt_us().clamp(4_000, 1_500_000);
        telemetry.seed_rtt_us(init_rtt_us);
        assembler.set_rtt_ms((init_rtt_us / 1000).max(4));

        // Send initial 16-byte ControlReconfig (IDR + cursor shape + clarity_lock + chroma_mode).
        {
            let init_rc = saved_config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(SavedConnectConfig::build_initial_reconfig)
                .unwrap_or_else(|| ControlReconfig {
                    force_keyframe: true,
                    request_cursor_shape: true,
                    ..ControlReconfig::default()
                });
            let mut init_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
            init_rc.encode(&mut init_buf);
            let _ = session
                .send_packet(PacketKind::ControlReconfig, 0, &init_buf)
                .await;
        }

        let mut clip_img_tx = ClipboardImageTxQueue::new();
        let mut clip_img_asm = ClipboardImageAssembler::new();
        let mut next_clip_img_id: u32 = 1;

        let mut file_sender = FileSender::new(TransferDirection::ClientToHost, "remote");
        let dl_dir_for_rx = download_dir.clone();
        let mut file_receiver = FileReceiver::new_with_resolver(Box::new(move || {
            dl_dir_for_rx
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }));
        let mut last_up_offered_tid: Option<u32> = None;
        let mut last_up_progress_at: Option<Instant> = None;
        let mut last_dn_progress_at: Option<Instant> = None;

        let mut buf = vec![0u8; 65536];
        let mut last_fb = Instant::now();
        let mut last_ping = Instant::now();
        let mut last_pli: Option<Instant> = None;
        let mut last_rx_packet_at = Instant::now();
        let mut last_video_frame_at = Instant::now();
        let mut session_fps_start = Instant::now();
        let mut fps_window: VecDeque<Instant> = VecDeque::with_capacity(180);
        let mut decoded_frames: u64 = 0;
        let mut acked_frame_id = 0u32;
        let mut pending_pli = false;
        let mut last_loss_permille: u16 = 0;

        let mut connected_at = Instant::now();
        let mut upgrade_failures: u32 = 0;
        let mut last_upgrade_attempt_at: Option<Instant> = None;
        let mut upgrade_task: AbortOnDrop<Option<DirectUpgradeResult>> = AbortOnDrop::none();

        let mut final_disconnect_reason = SW_CONN_REASON_NORMAL;

        'pump: while !stop.load(Ordering::SeqCst) {
            // 1. Drain outbound command queue (coalesce high-frequency pointer/touch moves).
            let mut latest_mouse_move: Option<Vec<u8>> = None;
            let mut latest_touch_move: Option<(u8, Vec<u8>)> = None;
            let mut want_disconnect = false;
            let mut reconnect_trigger: Option<(i32, bool)> = None; // (reason, skip_first_backoff)

            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    OutboundCmd::Packet { kind, payload } => {
                        if kind == PacketKind::InputEvent && payload.first() == Some(&1) {
                            latest_mouse_move = Some(payload);
                            continue;
                        }
                        if kind == PacketKind::TouchEvent
                            && payload.len() >= 2
                            && payload[1] == TouchPhase::Move as u8
                        {
                            let pid = payload[0];
                            if let Some((prev_pid, prev_payload)) = latest_touch_move.take() {
                                if prev_pid != pid {
                                    let _ = session
                                        .send_packet(PacketKind::TouchEvent, 0, &prev_payload)
                                        .await;
                                }
                            }
                            latest_touch_move = Some((pid, payload));
                            continue;
                        }
                        if let Some(mv) = latest_mouse_move.take() {
                            let _ = session
                                .send_packet(PacketKind::InputEvent, 0, &mv)
                                .await;
                        }
                        if let Some((_, tmv)) = latest_touch_move.take() {
                            let _ = session
                                .send_packet(PacketKind::TouchEvent, 0, &tmv)
                                .await;
                        }
                        let _ = session.send_packet(kind, 0, &payload).await;
                    }
                    OutboundCmd::SendClipboardImagePng(png_bytes) => {
                        let id = next_clip_img_id;
                        next_clip_img_id = next_clip_img_id.wrapping_add(1).max(1);
                        let _ = clip_img_tx.enqueue(id, &png_bytes);
                    }
                    OutboundCmd::SendFile(path) => {
                        let step = file_sender.enqueue_files(vec![path]);
                        if !step.packets.is_empty() {
                            send_ft_packets(&session, &step.packets).await;
                        }
                        if let Some(snap) = file_sender.active_progress() {
                            let st = if snap.preparing {
                                SW_FT_STATE_PREPARING
                            } else {
                                SW_FT_STATE_OFFERING
                            };
                            fire_file_transfer_progress(
                                &callbacks,
                                ud,
                                snap.transfer_id,
                                SW_FT_DIR_UPLOAD,
                                st,
                                snap.bytes_done,
                                snap.total_bytes,
                                speed_mbps_to_bps(snap.speed_mbps),
                                &snap.file_name,
                            );
                        }
                    }
                    OutboundCmd::CancelFileTransfer => {
                        let prev_up = file_sender.active_progress();
                        let prev_dn = file_receiver.active_progress();
                        if let Some(cancel_pkt) = file_sender.cancel_all() {
                            send_ft_packets(&session, &[cancel_pkt]).await;
                            if let Some(p) = prev_up {
                                fire_file_transfer_progress(
                                    &callbacks,
                                    ud,
                                    p.transfer_id,
                                    SW_FT_DIR_UPLOAD,
                                    SW_FT_STATE_CANCELLED,
                                    p.bytes_done,
                                    p.total_bytes,
                                    0,
                                    &p.file_name,
                                );
                            }
                            last_up_offered_tid = None;
                        }
                        if let Some(cancel_pkt) = file_receiver.cancel_active() {
                            send_ft_packets(&session, &[cancel_pkt]).await;
                            if let Some(p) = prev_dn {
                                fire_file_transfer_progress(
                                    &callbacks,
                                    ud,
                                    p.transfer_id,
                                    SW_FT_DIR_DOWNLOAD,
                                    SW_FT_STATE_CANCELLED,
                                    p.bytes_done,
                                    p.total_bytes,
                                    0,
                                    &p.file_name,
                                );
                            }
                        }
                    }
                    OutboundCmd::ReconnectNow => {
                        reconnect_trigger = Some((SW_CONN_REASON_MANUAL_RECONNECT, true));
                        break;
                    }
                    OutboundCmd::Disconnect => {
                        want_disconnect = true;
                        break;
                    }
                }
            }

            if want_disconnect || stop.load(Ordering::SeqCst) {
                if let Some(cancel_pkt) = file_sender.cancel_all() {
                    send_ft_packets(&session, &[cancel_pkt]).await;
                }
                if let Some(cancel_pkt) = file_receiver.cancel_active() {
                    send_ft_packets(&session, &[cancel_pkt]).await;
                }
                let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;
                stop.store(true, Ordering::SeqCst);
                break 'pump;
            }

            if let Some(mv) = latest_mouse_move.take() {
                let _ = session.send_packet(PacketKind::InputEvent, 0, &mv).await;
            }
            if let Some((_, tmv)) = latest_touch_move.take() {
                let _ = session.send_packet(PacketKind::TouchEvent, 0, &tmv).await;
            }

            // 2. Check finished background Relay -> Direct SW5U upgrade task.
            if upgrade_task.is_finished() {
                if let Some(jh) = upgrade_task.take() {
                    match jh.await {
                        Ok(Some(upgraded)) => {
                            let new_sess = Arc::new(upgraded.session);
                            let new_route = new_sess.route_mode() as u8;
                            session = new_sess;
                            assembler = FecFrameAssembler::new(12);
                            telemetry = ReceiverTelemetry::new();
                            let seed_us = upgraded.direct_rtt_ms.max(1).saturating_mul(1000);
                            telemetry.seed_rtt_us(seed_us);
                            assembler.set_rtt_ms(upgraded.direct_rtt_ms.max(4));
                            last_rx_packet_at = Instant::now();
                            last_video_frame_at = Instant::now();
                            pending_pli = false;
                            last_pli = None;
                            upgrade_failures = 0;
                            last_upgrade_attempt_at = None;
                            connected_at = Instant::now();

                            let init_rc = saved_config
                                .read()
                                .unwrap_or_else(|e| e.into_inner())
                                .as_ref()
                                .map(SavedConnectConfig::build_initial_reconfig)
                                .unwrap_or_else(|| ControlReconfig {
                                    force_keyframe: true,
                                    request_cursor_shape: true,
                                    ..ControlReconfig::default()
                                });
                            let mut rc_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                            init_rc.encode(&mut rc_buf);
                            let _ = session
                                .send_packet(PacketKind::ControlReconfig, 0, &rc_buf)
                                .await;
                            let _ = session
                                .send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes())
                                .await;
                            last_ping = Instant::now();

                            stats.relay_upgrade_count.fetch_add(1, Ordering::Relaxed);
                            stats
                                .route_mode
                                .store(u32::from(new_route), Ordering::Relaxed);
                            stats.rtt_us.store(seed_us, Ordering::Relaxed);

                            fire_connection_state(
                                &callbacks,
                                ud,
                                SW_CONN_CONNECTED,
                                new_route,
                                SW_CONN_REASON_RELAY_UPGRADED,
                            );
                        }
                        _ => {
                            upgrade_failures = upgrade_failures.saturating_add(1);
                            last_upgrade_attempt_at = Some(Instant::now());
                        }
                    }
                }
            }

            // 3. Maybe trigger background SW5U Relay -> Direct seamless upgrade probe.
            if reconnect_trigger.is_none()
                && upgrade_task.is_none()
                && session.route_mode() == RouteMode::PublicRelay
                && !file_sender.is_active_or_queued()
                && !file_receiver.is_active()
            {
                let cfg_snap = saved_config
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(cfg) = cfg_snap {
                    let has_direct_hint = !cfg.raw_direct.is_empty() || !cfg.host_id.is_empty();
                    #[cfg(test)]
                    let initial_settle = {
                        let ov = test_overrides.upgrade_initial_delay_ms.load(Ordering::Relaxed);
                        if ov > 0 {
                            Duration::from_millis(u64::from(ov))
                        } else {
                            Duration::from_secs(30)
                        }
                    };
                    #[cfg(not(test))]
                    let initial_settle = Duration::from_secs(30);

                    #[cfg(test)]
                    let retry_backoff = {
                        let ov = test_overrides.upgrade_backoff_ms.load(Ordering::Relaxed);
                        if ov > 0 {
                            Duration::from_millis(u64::from(ov))
                        } else {
                            direct_upgrade_backoff(upgrade_failures)
                        }
                    };
                    #[cfg(not(test))]
                    let retry_backoff = direct_upgrade_backoff(upgrade_failures);

                    if cfg.enable_relay_upgrade
                        && !cfg.force_relay_only
                        && has_direct_hint
                        && connected_at.elapsed() >= initial_settle
                        && last_upgrade_attempt_at.is_none_or(|t| t.elapsed() >= retry_backoff)
                    {
                        let relay_rtt_ms = (telemetry.last_rtt_us / 1000).max(1);
                        upgrade_task.replace(tokio::spawn(async move {
                            let direct_addrs =
                                resolve_endpoints_dual_stack(&cfg.raw_direct).await;
                            probe_direct_upgrade_session(
                                &direct_addrs,
                                &cfg.host_id,
                                &cfg.secret,
                                relay_rtt_ms,
                                cfg.codec,
                                cfg.max_width,
                                cfg.max_height,
                                cfg.target_fps,
                                cfg.target_bitrate_kbps,
                                cfg.prefer_yuv444,
                            )
                            .await
                            .ok()
                            .flatten()
                        }));
                    }
                }
            }

            // 4. Normal connected tick when not entering reconnect.
            if reconnect_trigger.is_none() {
                let rtt_ms = (telemetry.last_rtt_us / 1000).max(1);
                let video_congested =
                    last_loss_permille >= 15 || rtt_ms >= 120 || pending_pli;

                // Video-stall PLI watchdog: recover frozen stream in <0.7s.
                if decoded_frames > 0
                    && last_video_frame_at.elapsed() >= Duration::from_millis(650)
                    && last_pli.is_none_or(|t| t.elapsed() >= Duration::from_millis(320))
                {
                    last_pli = Some(Instant::now());
                    let rc = ControlReconfig {
                        force_keyframe: true,
                        ..ControlReconfig::default()
                    };
                    let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                    rc.encode(&mut pli_buf);
                    let _ = session
                        .send_packet(PacketKind::ControlReconfig, 0, &pli_buf)
                        .await;
                }

                // Periodic Ping (400ms) & FeedbackReport (100ms).
                if last_ping.elapsed() >= Duration::from_millis(400) {
                    last_ping = Instant::now();
                    let _ = session
                        .send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes())
                        .await;
                }
                if last_fb.elapsed() >= Duration::from_millis(100) {
                    last_fb = Instant::now();
                    let report = telemetry.build_report(acked_frame_id, pending_pli);
                    last_loss_permille = report.loss_permille;
                    stats
                        .rx_bitrate_kbps
                        .store(report.rx_bitrate_kbps, Ordering::Relaxed);
                    stats.rtt_us.store(report.rtt_us, Ordering::Relaxed);
                    stats
                        .loss_permille
                        .store(u32::from(report.loss_permille), Ordering::Relaxed);
                    pending_pli = false;
                    let mut fb_buf = Vec::new();
                    report.encode(&mut fb_buf);
                    let _ = session
                        .send_packet(PacketKind::FeedbackReport, 0, &fb_buf)
                        .await;
                }

                // Paced clipboard image TX & GC expired RX.
                let now_tx = Instant::now();
                clip_img_asm.gc_expired(now_tx);
                let img_chunks = clip_img_tx.drain_paced_for_route(
                    now_tx,
                    session.route_mode(),
                    video_congested,
                );
                if !img_chunks.is_empty() {
                    let mut cbuf = Vec::with_capacity(1100);
                    for chunk in img_chunks {
                        cbuf.clear();
                        chunk.encode(&mut cbuf);
                        let _ = session
                            .send_packet(PacketKind::ClipboardImage, 0, &cbuf)
                            .await;
                    }
                }

                // Paced file upload TX & idle-timeout check on RX.
                let prev_up = file_sender.active_progress();
                let up_step = file_sender.poll_outbound(
                    now_tx,
                    session.route_mode(),
                    rtt_ms,
                    video_congested,
                );
                let mut up_failed_emitted = false;
                if !up_step.packets.is_empty() {
                    for pkt in &up_step.packets {
                        match pkt {
                            FileTransferPacket::Offer {
                                transfer_id,
                                total_size,
                                file_name,
                                ..
                            } => {
                                if last_up_offered_tid != Some(*transfer_id) {
                                    last_up_offered_tid = Some(*transfer_id);
                                    fire_file_transfer_progress(
                                        &callbacks,
                                        ud,
                                        *transfer_id,
                                        SW_FT_DIR_UPLOAD,
                                        SW_FT_STATE_OFFERING,
                                        0,
                                        *total_size,
                                        0,
                                        file_name,
                                    );
                                }
                            }
                            FileTransferPacket::Cancel { transfer_id } => {
                                up_failed_emitted = true;
                                let fname = prev_up
                                    .as_ref()
                                    .filter(|p| p.transfer_id == *transfer_id)
                                    .map(|p| p.file_name.as_str())
                                    .unwrap_or("");
                                fire_file_transfer_progress(
                                    &callbacks,
                                    ud,
                                    *transfer_id,
                                    SW_FT_DIR_UPLOAD,
                                    SW_FT_STATE_FAILED,
                                    0,
                                    prev_up.as_ref().map(|p| p.total_bytes).unwrap_or(0),
                                    0,
                                    fname,
                                );
                            }
                            _ => {}
                        }
                    }
                    send_ft_packets(&session, &up_step.packets).await;
                }
                let cur_up = file_sender.active_progress();
                if let Some(p) = &prev_up {
                    let vanished = cur_up
                        .as_ref()
                        .is_none_or(|c| c.transfer_id != p.transfer_id);
                    if vanished && !up_failed_emitted && up_step.toast.is_some() {
                        fire_file_transfer_progress(
                            &callbacks,
                            ud,
                            p.transfer_id,
                            SW_FT_DIR_UPLOAD,
                            SW_FT_STATE_FAILED,
                            p.bytes_done,
                            p.total_bytes,
                            0,
                            &p.file_name,
                        );
                    }
                }
                if let Some(snap) = cur_up {
                    if !snap.preparing
                        && snap.bytes_done > 0
                        && last_up_progress_at.is_none_or(|t| t.elapsed() >= FT_PROGRESS_THROTTLE)
                    {
                        last_up_progress_at = Some(now_tx);
                        fire_file_transfer_progress(
                            &callbacks,
                            ud,
                            snap.transfer_id,
                            SW_FT_DIR_UPLOAD,
                            SW_FT_STATE_ACTIVE,
                            snap.bytes_done,
                            snap.total_bytes,
                            speed_mbps_to_bps(snap.speed_mbps),
                            &snap.file_name,
                        );
                    }
                }

                let rx_idle = file_receiver.poll_idle_timeout();
                if !rx_idle.packets.is_empty() {
                    send_ft_packets(&session, &rx_idle.packets).await;
                }
                if let Some(FileReceiverEvent::Cancelled {
                    transfer_id,
                    file_name,
                }) = rx_idle.event
                {
                    fire_file_transfer_progress(
                        &callbacks,
                        ud,
                        transfer_id,
                        SW_FT_DIR_DOWNLOAD,
                        SW_FT_STATE_CANCELLED,
                        0,
                        0,
                        0,
                        &file_name,
                    );
                }

                // Receive incoming encrypted packets (racing with stop_notify for instant shutdown).
                let prev_drops = assembler.dropped_frames;
                let mut ready_batch: Vec<ReassembledFrame> = Vec::new();
                let mut recv_fatal_err = false;
                let mut remote_disconnect = false;

                let first_pkt = tokio::select! {
                    biased;
                    _ = stop_notify.notified() => {
                        None
                    }
                    res = tokio::time::timeout(Duration::from_millis(6), session.recv_packet(&mut buf)) => {
                        match res {
                            Ok(Ok(pkt)) => Some(pkt),
                            Ok(Err(_)) => {
                                recv_fatal_err = true;
                                None
                            }
                            Err(_) => None,
                        }
                    }
                };

                if stop.load(Ordering::SeqCst) {
                    if let Some(cancel_pkt) = file_sender.cancel_all() {
                        send_ft_packets(&session, &[cancel_pkt]).await;
                    }
                    if let Some(cancel_pkt) = file_receiver.cancel_active() {
                        send_ft_packets(&session, &[cancel_pkt]).await;
                    }
                    let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;
                    break 'pump;
                }

                let mut next_pkt = first_pkt;
                let mut drained = 0usize;

                while let Some((hdr, body)) = next_pkt {
                    last_rx_packet_at = Instant::now();
                    telemetry.observe_packet(hdr.seq, hdr.timestamp_us, body.len());
                    match hdr.kind {
                        PacketKind::VideoShard => {
                            if let Ok((sh, payload)) = VideoShardHeader::decode(&body) {
                                if let Ok(Some(frame)) = assembler.push_shard(&sh, payload) {
                                    ready_batch.push(frame);
                                }
                            }
                        }
                        PacketKind::AudioFrame => {
                            if let Ok(apkt) = AudioFramePacket::decode(&body) {
                                let pcm_opt = match apkt.codec {
                                    AudioCodec::ImaAdpcm => decode_ima_adpcm(
                                        &apkt.payload,
                                        apkt.channels,
                                        apkt.samples_per_channel,
                                    )
                                    .ok(),
                                    AudioCodec::Pcm16 => Some(
                                        apkt.payload
                                            .chunks_exact(2)
                                            .map(|c| i16::from_le_bytes([c[0], c[1]]))
                                            .collect(),
                                    ),
                                    AudioCodec::Opus => None,
                                };
                                if let Some(pcm) = pcm_opt {
                                    stats.audio_frames.fetch_add(1, Ordering::Relaxed);
                                    if !stop.load(Ordering::SeqCst) {
                                        if let Some(cb) = callbacks.on_audio_pcm {
                                            let _guard = CallbackGuard::enter();
                                            unsafe {
                                                cb(
                                                    ud.ptr(),
                                                    apkt.sample_rate,
                                                    apkt.channels,
                                                    apkt.samples_per_channel,
                                                    pcm.as_ptr(),
                                                    pcm.len(),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        PacketKind::CursorShape => {
                            if let Ok(shape) = CursorShape::decode(&body) {
                                if !stop.load(Ordering::SeqCst) {
                                    if let Some(cb) = callbacks.on_cursor_shape {
                                        let _guard = CallbackGuard::enter();
                                        unsafe {
                                            cb(
                                                ud.ptr(),
                                                shape.shape_id,
                                                shape.width,
                                                shape.height,
                                                shape.hotspot_x,
                                                shape.hotspot_y,
                                                shape.bgra.as_ptr(),
                                                shape.bgra.len(),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        PacketKind::CursorState => {
                            if let Ok(cs) = CursorState::decode(&body) {
                                if !stop.load(Ordering::SeqCst) {
                                    if let Some(cb) = callbacks.on_cursor_state {
                                        let _guard = CallbackGuard::enter();
                                        unsafe {
                                            cb(ud.ptr(), cs.shape_id, cs.x, cs.y, cs.visible);
                                        }
                                    }
                                }
                            }
                        }
                        PacketKind::ClipboardText => {
                            if let Ok(cp) = ClipboardTextPacket::decode(&body) {
                                if !stop.load(Ordering::SeqCst) {
                                    if let Some(cb) = callbacks.on_clipboard {
                                        let b = cp.text.as_bytes();
                                        let _guard = CallbackGuard::enter();
                                        unsafe {
                                            cb(ud.ptr(), b.as_ptr(), b.len());
                                        }
                                    }
                                }
                            }
                        }
                        PacketKind::ClipboardImage => {
                            if let Ok(chunk) = ClipboardImageChunk::decode(&body) {
                                if let Ok(Some(done)) =
                                    clip_img_asm.push_chunk_at(&chunk, Instant::now())
                                {
                                    if !stop.load(Ordering::SeqCst) {
                                        if let Some(cb) = callbacks.on_clipboard_image_png {
                                            let _guard = CallbackGuard::enter();
                                            unsafe {
                                                cb(
                                                    ud.ptr(),
                                                    done.png_bytes.as_ptr(),
                                                    done.png_bytes.len(),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        PacketKind::FileTransfer => {
                            if let Some(tid) = inspect_unsafe_raw_offer_name(&body) {
                                // Explicitly reject malicious raw filenames (`..`, `/`, `\`, `:`, `\0`)
                                // BEFORE `FileTransferPacket::decode` strips prefixes via `sanitize_file_name`.
                                let reject_ack = FileTransferPacket::Ack {
                                    transfer_id: tid,
                                    next_expected_chunk: 0,
                                    status: FileTransferStatus::RejectIoError,
                                };
                                send_ft_packets(&session, &[reject_ack]).await;
                                if !stop.load(Ordering::SeqCst) {
                                    fire_file_transfer_progress(
                                        &callbacks,
                                        ud,
                                        tid,
                                        SW_FT_DIR_DOWNLOAD,
                                        SW_FT_STATE_FAILED,
                                        0,
                                        0,
                                        0,
                                        "",
                                    );
                                }
                            } else if let Ok(ft_pkt) = FileTransferPacket::decode(&body) {
                                let now_ft = Instant::now();
                                match &ft_pkt {
                                    FileTransferPacket::Ack {
                                        transfer_id,
                                        status,
                                        ..
                                    } if *transfer_id == TRANSFER_ID_HOST_BIT => {
                                        let st = match status {
                                            FileTransferStatus::NoClipboardFiles => {
                                                SW_FT_STATE_NO_FILES
                                            }
                                            FileTransferStatus::Cancelled => SW_FT_STATE_CANCELLED,
                                            _ => SW_FT_STATE_FAILED,
                                        };
                                        if !stop.load(Ordering::SeqCst) {
                                            fire_file_transfer_progress(
                                                &callbacks,
                                                ud,
                                                TRANSFER_ID_HOST_BIT,
                                                SW_FT_DIR_DOWNLOAD,
                                                st,
                                                0,
                                                0,
                                                0,
                                                "",
                                            );
                                        }
                                    }
                                    FileTransferPacket::Ack { transfer_id, .. }
                                    | FileTransferPacket::Cancel { transfer_id }
                                        if !is_host_originated(*transfer_id) =>
                                    {
                                        let tid = *transfer_id;
                                        let ack_status = match &ft_pkt {
                                            FileTransferPacket::Ack { status, .. } => Some(*status),
                                            _ => None,
                                        };
                                        let prev_up = file_sender.active_progress();
                                        let step = file_sender.on_packet(
                                            ft_pkt,
                                            now_ft,
                                            (telemetry.last_rtt_us / 1000).max(1),
                                        );
                                        if !step.packets.is_empty() {
                                            send_ft_packets(&session, &step.packets).await;
                                        }
                                        if let Some(p) = prev_up {
                                            if p.transfer_id == tid && !stop.load(Ordering::SeqCst) {
                                                match ack_status {
                                                    Some(FileTransferStatus::Complete) => {
                                                        last_up_offered_tid = None;
                                                        fire_file_transfer_progress(
                                                            &callbacks,
                                                            ud,
                                                            tid,
                                                            SW_FT_DIR_UPLOAD,
                                                            SW_FT_STATE_COMPLETED,
                                                            p.total_bytes,
                                                            p.total_bytes,
                                                            speed_mbps_to_bps(p.speed_mbps),
                                                            &p.file_name,
                                                        );
                                                    }
                                                    Some(FileTransferStatus::Cancelled) | None => {
                                                        last_up_offered_tid = None;
                                                        fire_file_transfer_progress(
                                                            &callbacks,
                                                            ud,
                                                            tid,
                                                            SW_FT_DIR_UPLOAD,
                                                            SW_FT_STATE_CANCELLED,
                                                            p.bytes_done,
                                                            p.total_bytes,
                                                            0,
                                                            &p.file_name,
                                                        );
                                                    }
                                                    Some(
                                                        FileTransferStatus::RejectTooLarge
                                                        | FileTransferStatus::RejectHashMismatch
                                                        | FileTransferStatus::RejectIoError,
                                                    ) => {
                                                        last_up_offered_tid = None;
                                                        fire_file_transfer_progress(
                                                            &callbacks,
                                                            ud,
                                                            tid,
                                                            SW_FT_DIR_UPLOAD,
                                                            SW_FT_STATE_FAILED,
                                                            p.bytes_done,
                                                            p.total_bytes,
                                                            0,
                                                            &p.file_name,
                                                        );
                                                    }
                                                    Some(
                                                        FileTransferStatus::Accept
                                                        | FileTransferStatus::Progress,
                                                    ) => {
                                                        if last_up_progress_at.is_none_or(|t| {
                                                            t.elapsed() >= FT_PROGRESS_THROTTLE
                                                        }) {
                                                            last_up_progress_at = Some(now_ft);
                                                            if let Some(cur) =
                                                                file_sender.active_progress()
                                                            {
                                                                fire_file_transfer_progress(
                                                                    &callbacks,
                                                                    ud,
                                                                    cur.transfer_id,
                                                                    SW_FT_DIR_UPLOAD,
                                                                    SW_FT_STATE_ACTIVE,
                                                                    cur.bytes_done,
                                                                    cur.total_bytes,
                                                                    speed_mbps_to_bps(
                                                                        cur.speed_mbps,
                                                                    ),
                                                                    &cur.file_name,
                                                                );
                                                            }
                                                        }
                                                    }
                                                    Some(FileTransferStatus::NoClipboardFiles) => {}
                                                }
                                            }
                                        }
                                    }
                                    FileTransferPacket::Offer { transfer_id, .. }
                                    | FileTransferPacket::Chunk { transfer_id, .. }
                                    | FileTransferPacket::Cancel { transfer_id }
                                        if is_host_originated(*transfer_id) =>
                                    {
                                        // Defense-in-depth on every inbound Offer: verify decoded filename
                                        // AND re-validate `download_dir` (including default dir) via
                                        // `symlink_metadata` before allowing `.swpart` file creation.
                                        let offer_rejected = if let FileTransferPacket::Offer {
                                            transfer_id: tid,
                                            file_name,
                                            ..
                                        } = &ft_pkt
                                        {
                                            let cur_dir = download_dir
                                                .read()
                                                .unwrap_or_else(|e| e.into_inner())
                                                .clone();
                                            if is_unsafe_inbound_offer_filename(file_name)
                                                || verify_download_dir_for_offer(&cur_dir).is_err()
                                            {
                                                Some(*tid)
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        };
                                        if let Some(tid) = offer_rejected {
                                            let reject_ack = FileTransferPacket::Ack {
                                                transfer_id: tid,
                                                next_expected_chunk: 0,
                                                status: FileTransferStatus::RejectIoError,
                                            };
                                            send_ft_packets(&session, &[reject_ack]).await;
                                            if !stop.load(Ordering::SeqCst) {
                                                fire_file_transfer_progress(
                                                    &callbacks,
                                                    ud,
                                                    tid,
                                                    SW_FT_DIR_DOWNLOAD,
                                                    SW_FT_STATE_FAILED,
                                                    0,
                                                    0,
                                                    0,
                                                    "",
                                                );
                                            }
                                        } else {
                                        let outcome = file_receiver.handle_packet(ft_pkt);
                                        if !outcome.packets.is_empty() {
                                            send_ft_packets(&session, &outcome.packets).await;
                                        }
                                        if !stop.load(Ordering::SeqCst) {
                                            match outcome.event {
                                                Some(FileReceiverEvent::Started {
                                                    transfer_id,
                                                    file_name,
                                                    total_size,
                                                }) => {
                                                    last_dn_progress_at = Some(now_ft);
                                                    fire_file_transfer_progress(
                                                        &callbacks,
                                                        ud,
                                                        transfer_id,
                                                        SW_FT_DIR_DOWNLOAD,
                                                        SW_FT_STATE_ACTIVE,
                                                        0,
                                                        total_size,
                                                        0,
                                                        &file_name,
                                                    );
                                                }
                                                Some(FileReceiverEvent::Progress {
                                                    transfer_id,
                                                    file_name,
                                                    bytes_received,
                                                    total_size,
                                                    ..
                                                }) => {
                                                    if last_dn_progress_at.is_none_or(|t| {
                                                        t.elapsed() >= FT_PROGRESS_THROTTLE
                                                    }) {
                                                        last_dn_progress_at = Some(now_ft);
                                                        let spd = file_receiver
                                                            .active_progress()
                                                            .map(|s| {
                                                                speed_mbps_to_bps(s.speed_mbps)
                                                            })
                                                            .unwrap_or(0);
                                                        fire_file_transfer_progress(
                                                            &callbacks,
                                                            ud,
                                                            transfer_id,
                                                            SW_FT_DIR_DOWNLOAD,
                                                            SW_FT_STATE_ACTIVE,
                                                            bytes_received,
                                                            total_size,
                                                            spd,
                                                            &file_name,
                                                        );
                                                    }
                                                }
                                                Some(FileReceiverEvent::Completed {
                                                    transfer_id,
                                                    file_name,
                                                    total_size,
                                                    ..
                                                }) => {
                                                    fire_file_transfer_progress(
                                                        &callbacks,
                                                        ud,
                                                        transfer_id,
                                                        SW_FT_DIR_DOWNLOAD,
                                                        SW_FT_STATE_COMPLETED,
                                                        total_size,
                                                        total_size,
                                                        0,
                                                        &file_name,
                                                    );
                                                }
                                                Some(FileReceiverEvent::Failed {
                                                    transfer_id,
                                                    file_name,
                                                    ..
                                                }) => {
                                                    fire_file_transfer_progress(
                                                        &callbacks,
                                                        ud,
                                                        transfer_id,
                                                        SW_FT_DIR_DOWNLOAD,
                                                        SW_FT_STATE_FAILED,
                                                        0,
                                                        0,
                                                        0,
                                                        &file_name,
                                                    );
                                                }
                                                Some(FileReceiverEvent::Cancelled {
                                                    transfer_id,
                                                    file_name,
                                                }) => {
                                                    fire_file_transfer_progress(
                                                        &callbacks,
                                                        ud,
                                                        transfer_id,
                                                        SW_FT_DIR_DOWNLOAD,
                                                        SW_FT_STATE_CANCELLED,
                                                        0,
                                                        0,
                                                        0,
                                                        &file_name,
                                                    );
                                                }
                                                None => {}
                                            }
                                        }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        PacketKind::Pong => {
                            if body.len() >= 8 {
                                let sent = u64::from_le_bytes(body[0..8].try_into().unwrap());
                                let rtt = now_us().saturating_sub(sent);
                                if rtt < 5_000_000 {
                                    telemetry.update_rtt_ewma(rtt as u32);
                                    stats.rtt_us.store(telemetry.last_rtt_us, Ordering::Relaxed);
                                    assembler.set_rtt_ms((telemetry.last_rtt_us / 1000).max(4));
                                }
                            }
                        }
                        PacketKind::Disconnect => {
                            remote_disconnect = true;
                            break;
                        }
                        _ => {}
                    }
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if drained < 128 {
                        drained += 1;
                        next_pkt = session.try_recv_packet(&mut buf);
                    } else {
                        next_pkt = None;
                    }
                }

                let now_tick = Instant::now();
                for nack in assembler.poll_nacks(now_tick) {
                    let mut nbuf = Vec::with_capacity(6 + nack.missing_shards.len() * 2);
                    nack.encode(&mut nbuf);
                    let _ = session.send_packet(PacketKind::Nack, 0, &nbuf).await;
                }
                ready_batch.extend(assembler.drain_ready(now_tick));

                let batch_has_kf = ready_batch
                    .iter()
                    .any(|f| (f.frame_flags & frame_flags::KEYFRAME) != 0);
                if assembler.dropped_frames > prev_drops && !batch_has_kf {
                    pending_pli = true;
                    if last_pli.is_none_or(|t| t.elapsed() >= Duration::from_millis(200)) {
                        last_pli = Some(Instant::now());
                        let rc = ControlReconfig {
                            force_keyframe: true,
                            ..ControlReconfig::default()
                        };
                        let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                        rc.encode(&mut pli_buf);
                        let _ = session
                            .send_packet(PacketKind::ControlReconfig, 0, &pli_buf)
                            .await;
                    }
                }

                for frame in ready_batch {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    acked_frame_id = frame.frame_id;
                    decoded_frames += 1;
                    let frame_now = Instant::now();
                    last_video_frame_at = frame_now;
                    fps_window.push_back(frame_now);
                    while fps_window
                        .front()
                        .is_some_and(|t| frame_now.saturating_duration_since(*t) > Duration::from_secs(1))
                    {
                        fps_window.pop_front();
                    }
                    let fps_x10 = compute_fps_x10(fps_window.len(), session_fps_start.elapsed());
                    stats.actual_fps_x10.store(fps_x10, Ordering::Relaxed);

                    stats.video_frames.fetch_add(1, Ordering::Relaxed);
                    stats.width.store(u32::from(frame.width), Ordering::Relaxed);
                    stats
                        .height
                        .store(u32::from(frame.height), Ordering::Relaxed);
                    stats
                        .codec
                        .store(u32::from(frame.codec as u8), Ordering::Relaxed);
                    stats
                        .is_yuv444
                        .store((frame.frame_flags & frame_flags::YUV444) != 0, Ordering::Relaxed);
                    stats.privacy_curtain_active.store(
                        (frame.frame_flags & frame_flags::PRIVACY_CURTAIN_ACTIVE) != 0,
                        Ordering::Relaxed,
                    );
                    let backend = if (frame.frame_flags & frame_flags::CAPTURE_GDI_FALLBACK) != 0 {
                        SW_CAPTURE_BACKEND_GDI
                    } else if (frame.frame_flags & frame_flags::CAPTURE_WGC_GPU) != 0 {
                        SW_CAPTURE_BACKEND_WGC
                    } else {
                        SW_CAPTURE_BACKEND_DXGI
                    };
                    stats
                        .capture_backend
                        .store(u32::from(backend), Ordering::Relaxed);
                    stats
                        .fec_recovered_shards
                        .store(assembler.total_recovered_shards, Ordering::Relaxed);
                    stats
                        .nack_recovered_frames
                        .store(assembler.nack_recovered_frames, Ordering::Relaxed);
                    stats
                        .dropped_frames
                        .store(assembler.dropped_frames, Ordering::Relaxed);

                    if let Some(cb) = callbacks.on_video_frame {
                        let _guard = CallbackGuard::enter();
                        unsafe {
                            cb(
                                ud.ptr(),
                                frame.frame_id,
                                frame.codec as u8,
                                frame.frame_flags,
                                frame.width,
                                frame.height,
                                frame.capture_ts_us,
                                frame.bytes.as_ptr(),
                                frame.bytes.len(),
                            );
                        }
                    }
                }

                // Zero out actual_fps_x10 when no video frame arrived for >= 1500ms.
                if decoded_frames > 0
                    && last_video_frame_at.elapsed() >= Duration::from_millis(1500)
                {
                    fps_window.clear();
                    stats.actual_fps_x10.store(0, Ordering::Relaxed);
                }

                if stop.load(Ordering::SeqCst) {
                    if let Some(cancel_pkt) = file_sender.cancel_all() {
                        send_ft_packets(&session, &[cancel_pkt]).await;
                    }
                    if let Some(cancel_pkt) = file_receiver.cancel_active() {
                        send_ft_packets(&session, &[cancel_pkt]).await;
                    }
                    let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;
                    break 'pump;
                }

                // Passive stall / remote disconnect / fatal I/O error check.
                let auto_reconnect_enabled = saved_config
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .is_some_and(|c| c.enable_auto_reconnect);

                #[cfg(test)]
                let stall_timeout = {
                    let ov = test_overrides.stall_timeout_ms.load(Ordering::Relaxed);
                    if ov > 0 {
                        Duration::from_millis(u64::from(ov))
                    } else {
                        rtt_scaled_net_stall_timeout((telemetry.last_rtt_us / 1000).max(1))
                    }
                };
                #[cfg(not(test))]
                let stall_timeout =
                    rtt_scaled_net_stall_timeout((telemetry.last_rtt_us / 1000).max(1));

                if remote_disconnect {
                    if auto_reconnect_enabled {
                        reconnect_trigger = Some((SW_CONN_REASON_NORMAL, false));
                    } else {
                        final_disconnect_reason = SW_CONN_REASON_NORMAL;
                        break 'pump;
                    }
                } else if recv_fatal_err {
                    if auto_reconnect_enabled {
                        reconnect_trigger = Some((SW_CONN_REASON_STALL_TIMEOUT, false));
                    } else {
                        final_disconnect_reason = SW_CONN_REASON_STALL_TIMEOUT;
                        break 'pump;
                    }
                } else if auto_reconnect_enabled && last_rx_packet_at.elapsed() >= stall_timeout {
                    reconnect_trigger = Some((SW_CONN_REASON_STALL_TIMEOUT, false));
                }
            }

            // 5. Auto-reconnect / manual-reconnect state machine.
            if let Some((reason, skip_first_backoff)) = reconnect_trigger {
                upgrade_task.abort_now().await;

                // Immediately cancel and clean up any in-flight file transfer belonging to the
                // dead session (close OS handles and delete `.swpart`/`.swzip.tmp` immediately,
                // never waiting 30s for idle timeout and never blocking subsequent SW5U upgrades).
                let prev_up = file_sender.active_progress();
                let prev_dn = file_receiver.active_progress();
                if let Some(cancel_pkt) = file_sender.cancel_all() {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(30),
                        send_ft_packets(&session, &[cancel_pkt]),
                    )
                    .await;
                    last_up_offered_tid = None;
                    last_up_progress_at = None;
                    if let Some(p) = prev_up {
                        if !stop.load(Ordering::SeqCst) {
                            fire_file_transfer_progress(
                                &callbacks,
                                ud,
                                p.transfer_id,
                                SW_FT_DIR_UPLOAD,
                                SW_FT_STATE_CANCELLED,
                                p.bytes_done,
                                p.total_bytes,
                                0,
                                &p.file_name,
                            );
                        }
                    }
                }
                if let Some(cancel_pkt) = file_receiver.cancel_active() {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(30),
                        send_ft_packets(&session, &[cancel_pkt]),
                    )
                    .await;
                    last_dn_progress_at = None;
                    if let Some(p) = prev_dn {
                        if !stop.load(Ordering::SeqCst) {
                            fire_file_transfer_progress(
                                &callbacks,
                                ud,
                                p.transfer_id,
                                SW_FT_DIR_DOWNLOAD,
                                SW_FT_STATE_CANCELLED,
                                p.bytes_done,
                                p.total_bytes,
                                0,
                                &p.file_name,
                            );
                        }
                    }
                }

                if stop.load(Ordering::SeqCst) {
                    final_disconnect_reason = SW_CONN_REASON_NORMAL;
                    break 'pump;
                }

                let prev_route = session.route_mode() as u8;
                let demoted_relay = if session.route_mode() == RouteMode::PublicRelay {
                    session.active_relay_addr()
                } else {
                    None
                };
                // Best-effort notify peer to free previous slot immediately; pause Ping/Feedback.
                let _ = tokio::time::timeout(
                    Duration::from_millis(40),
                    session.send_packet(PacketKind::Disconnect, 0, &[]),
                )
                .await;

                stats.connected.store(false, Ordering::SeqCst);
                stats
                    .connection_state
                    .store(u32::from(SW_CONN_RECONNECTING), Ordering::SeqCst);
                fire_connection_state(&callbacks, ud, SW_CONN_RECONNECTING, prev_route, reason);

                let mut attempt: u32 = 0;
                loop {
                    if stop.load(Ordering::SeqCst) {
                        final_disconnect_reason = SW_CONN_REASON_NORMAL;
                        break 'pump;
                    }

                    let need_sleep = attempt > 0 || !skip_first_backoff;
                    if need_sleep {
                        let backoff_idx = if skip_first_backoff {
                            attempt.saturating_sub(1)
                        } else {
                            attempt
                        };
                        let wait_dur = reconnect_backoff(backoff_idx);
                        let sleep_fut = tokio::time::sleep(wait_dur);
                        tokio::pin!(sleep_fut);
                        let mut abort_pump = false;
                        loop {
                            tokio::select! {
                                biased;
                                _ = stop_notify.notified() => {
                                    abort_pump = true;
                                    break;
                                }
                                cmd = rx.recv() => {
                                    match cmd {
                                        Some(OutboundCmd::Disconnect) | None => {
                                            stop.store(true, Ordering::SeqCst);
                                            abort_pump = true;
                                            break;
                                        }
                                        Some(OutboundCmd::ReconnectNow) => {
                                            // Break backoff wait early for immediate manual retry.
                                            break;
                                        }
                                        Some(OutboundCmd::CancelFileTransfer) => {
                                            let _ = file_sender.cancel_all();
                                            let _ = file_receiver.cancel_active();
                                        }
                                        _ => {}
                                    }
                                }
                                _ = &mut sleep_fut => {
                                    break;
                                }
                            }
                        }
                        if abort_pump || stop.load(Ordering::SeqCst) {
                            final_disconnect_reason = SW_CONN_REASON_NORMAL;
                            break 'pump;
                        }
                    }

                    let Some(cfg_snap) = saved_config
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                    else {
                        final_disconnect_reason = SW_CONN_REASON_HANDSHAKE_FAILED;
                        break 'pump;
                    };

                    stats.reconnect_attempts.fetch_add(1, Ordering::Relaxed);
                    let connect_fut = connect_from_saved_config(&cfg_snap, demoted_relay);
                    tokio::pin!(connect_fut);

                    let outcome = loop {
                        tokio::select! {
                            biased;
                            _ = stop_notify.notified() => {
                                break None;
                            }
                            cmd = rx.recv() => {
                                match cmd {
                                    Some(OutboundCmd::Disconnect) | None => {
                                        stop.store(true, Ordering::SeqCst);
                                        break None;
                                    }
                                    Some(OutboundCmd::CancelFileTransfer) => {
                                        let _ = file_sender.cancel_all();
                                        let _ = file_receiver.cancel_active();
                                    }
                                    _ => {}
                                }
                            }
                            res = &mut connect_fut => {
                                break Some(res);
                            }
                        }
                    };

                    match outcome {
                        None => {
                            final_disconnect_reason = SW_CONN_REASON_NORMAL;
                            break 'pump;
                        }
                        Some(Ok(new_sess)) => {
                            session = Arc::new(new_sess);
                            assembler = FecFrameAssembler::new(12);
                            telemetry = ReceiverTelemetry::new();
                            let init_rtt_us = session.initial_rtt_us().clamp(4_000, 1_500_000);
                            telemetry.seed_rtt_us(init_rtt_us);
                            assembler.set_rtt_ms((init_rtt_us / 1000).max(4));
                            clip_img_asm = ClipboardImageAssembler::new();
                            fps_window.clear();
                            session_fps_start = Instant::now();
                            last_rx_packet_at = Instant::now();
                            last_video_frame_at = Instant::now();
                            connected_at = Instant::now();
                            last_upgrade_attempt_at = None;
                            upgrade_failures = 0;
                            decoded_frames = 0;
                            acked_frame_id = 0;
                            pending_pli = false;
                            last_pli = None;

                            stats.apply_reconnected_session(&session);

                            let init_rc = saved_config
                                .read()
                                .unwrap_or_else(|e| e.into_inner())
                                .as_ref()
                                .map(SavedConnectConfig::build_initial_reconfig)
                                .unwrap_or_else(|| ControlReconfig {
                                    force_keyframe: true,
                                    request_cursor_shape: true,
                                    ..ControlReconfig::default()
                                });
                            let mut rc_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                            init_rc.encode(&mut rc_buf);
                            let _ = session
                                .send_packet(PacketKind::ControlReconfig, 0, &rc_buf)
                                .await;
                            let _ = session
                                .send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes())
                                .await;
                            last_ping = Instant::now();
                            last_fb = Instant::now();

                            fire_connection_state(
                                &callbacks,
                                ud,
                                SW_CONN_CONNECTED,
                                session.route_mode() as u8,
                                SW_CONN_REASON_NORMAL,
                            );
                            break;
                        }
                        Some(Err(_)) => {
                            attempt = attempt.saturating_add(1);
                            if !cfg_snap.enable_auto_reconnect {
                                final_disconnect_reason = SW_CONN_REASON_HANDSHAKE_FAILED;
                                break 'pump;
                            }
                        }
                    }
                }
            }
        }

        // Clean exit path: abort any in-flight upgrade task, close file handles & clean .swpart/.swzip.tmp.
        upgrade_task.abort_now().await;
        let _ = file_sender.cancel_all();
        let _ = file_receiver.cancel_active();
        drop(file_sender);
        drop(file_receiver);

        let last_route = stats.route_mode.load(Ordering::Relaxed) as u8;
        stats.connected.store(false, Ordering::SeqCst);
        stats
            .connection_state
            .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
        fire_connection_state(
            &callbacks,
            ud,
            SW_CONN_DISCONNECTED,
            last_route,
            final_disconnect_reason,
        );
            });
            lc.pump_task = Some(jh);
            false
        }
    };

    if cancelled_before_spawn {
        if let Some(sess) = session_opt.take() {
            client.runtime().block_on(async {
                let _ = tokio::time::timeout(
                    Duration::from_millis(20),
                    sess.send_packet(PacketKind::Disconnect, 0, &[]),
                )
                .await;
            });
        }
        fire_connection_state(
            &callbacks,
            ud,
            SW_CONN_DISCONNECTED,
            initial_route,
            SW_CONN_REASON_NORMAL,
        );
    }

    true
}

#[inline]
fn compute_fps_x10(window_frames: usize, elapsed_since_start: Duration) -> u32 {
    if window_frames == 0 {
        return 0;
    }
    let elapsed_ms = elapsed_since_start.as_millis() as u64;
    let val = if elapsed_ms < 1000 {
        let denom = elapsed_ms.max(250);
        ((window_frames as u64).saturating_mul(10_000) / denom).max(1)
    } else {
        (window_frames as u64).saturating_mul(10)
    };
    val.min(u64::from(u16::MAX)) as u32
}

fn send_cmd(handle: *mut SwClientHandle, kind: PacketKind, payload: Vec<u8>) -> i32 {
    if handle.is_null() {
        return SW_ERR_INVALID_ARG;
    }
    let client = unsafe { &*handle };
    let tx_opt = client
        .lifecycle
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .cmd_tx
        .clone();
    let Some(tx) = tx_opt else {
        return SW_ERR_NOT_CONNECTED;
    };
    if tx.send(OutboundCmd::Packet { kind, payload }).is_ok() {
        SW_OK
    } else {
        SW_ERR_CHANNEL_CLOSED
    }
}

fn send_outbound_cmd(handle: *mut SwClientHandle, cmd: OutboundCmd) -> i32 {
    if handle.is_null() {
        return SW_ERR_INVALID_ARG;
    }
    let client = unsafe { &*handle };
    let tx_opt = client
        .lifecycle
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .cmd_tx
        .clone();
    let Some(tx) = tx_opt else {
        return SW_ERR_NOT_CONNECTED;
    };
    if tx.send(cmd).is_ok() {
        SW_OK
    } else {
        SW_ERR_CHANNEL_CLOSED
    }
}

/* ========================================================================== */
/* Legacy 17 Exported C-ABI Functions (100% Backward Compatible)              */
/* ========================================================================== */

#[no_mangle]
pub extern "C" fn sw_client_create() -> *mut SwClientHandle {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        else {
            return std::ptr::null_mut();
        };
        Box::into_raw(Box::new(SwClientHandle {
            rt: Some(rt),
            lifecycle: Mutex::new(LifecycleState::default()),
            stats: Arc::new(AtomicStats::default()),
            clip_seq: AtomicU32::new(1),
            download_dir: Arc::new(RwLock::new(default_download_dir())),
            mic_state: Mutex::new(MicTxState::default()),
            saved_config: Arc::new(RwLock::new(None)),
            #[cfg(test)]
            test_overrides: Arc::new(TestOverrides::default()),
        }))
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_destroy(handle: *mut SwClientHandle) {
    ffi_guard_void(|| {
        if handle.is_null() {
            return;
        }
        let mut boxed = Box::from_raw(handle);
        disconnect_client(&boxed);
        if let Some(rt) = boxed.rt.take() {
            if is_in_ffi_callback() || tokio::runtime::Handle::try_current().is_ok() {
                rt.shutdown_background();
            } else {
                drop(rt);
            }
        }
        drop(boxed);
    });
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_connect(
    handle: *mut SwClientHandle,
    host_ip_utf8: *const c_char,
    port: u16,
    preferred_codec: u8,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    callbacks: SwClientCallbacks,
    user_data: *mut c_void,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || host_ip_utf8.is_null() {
            return -1;
        }
        let client = &*handle;
        disconnect_client(client);

        let Ok(host_str) = CStr::from_ptr(host_ip_utf8).to_str() else {
            return -2;
        };
        let Ok(ip) = host_str.parse::<IpAddr>() else {
            return -3;
        };
        let addr = SocketAddr::new(ip, port);
        let codec = VideoCodec::from_u8(preferred_codec).unwrap_or(VideoCodec::Hevc);
        let eff_w = max_width.max(640);
        let eff_h = max_height.max(360);
        let eff_fps = target_fps.clamp(30, 144);
        let eff_bitrate = target_bitrate_kbps.clamp(2_500, 80_000);

        let session = match client.runtime().block_on(connect_client(
            addr,
            codec,
            eff_w,
            eff_h,
            eff_fps,
            eff_bitrate,
            Duration::from_secs(4),
        )) {
            Ok(s) => Arc::new(s),
            Err(_) => return -4,
        };

        let saved_cfg = SavedConnectConfig {
            raw_direct: vec![addr.to_string()],
            raw_relays: Vec::new(),
            host_id: String::new(),
            secret: String::new(),
            force_relay_only: false,
            codec,
            max_width: eff_w,
            max_height: eff_h,
            target_fps: eff_fps,
            target_bitrate_kbps: eff_bitrate,
            clarity_lock: false,
            prefer_yuv444: false,
            chroma_mode_override: SW_CHROMA_UNCHANGED,
            enable_auto_reconnect: false,
            enable_relay_upgrade: false,
            connect_timeout: Duration::from_secs(4),
            legacy_direct_only: true,
        };

        start_session_pump(client, session, callbacks.into(), user_data, saved_cfg, None);
        0
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_connect_public(
    handle: *mut SwClientHandle,
    direct_host_utf8: *const c_char,
    direct_port: u16,
    relay_csv_utf8: *const c_char,
    host_id_utf8: *const c_char,
    secret_utf8: *const c_char,
    force_relay_only: bool,
    preferred_codec: u8,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    callbacks: SwClientCallbacks,
    user_data: *mut c_void,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() {
            return -1;
        }
        let client = &*handle;
        disconnect_client(client);

        let direct_host = if direct_host_utf8.is_null() {
            ""
        } else {
            CStr::from_ptr(direct_host_utf8).to_str().unwrap_or("")
        };
        let relay_csv = if relay_csv_utf8.is_null() {
            ""
        } else {
            CStr::from_ptr(relay_csv_utf8).to_str().unwrap_or("")
        };
        let host_id = if host_id_utf8.is_null() {
            ""
        } else {
            CStr::from_ptr(host_id_utf8).to_str().unwrap_or("")
        };
        let secret = if secret_utf8.is_null() {
            ""
        } else {
            CStr::from_ptr(secret_utf8).to_str().unwrap_or("")
        };
        let codec = VideoCodec::from_u8(preferred_codec).unwrap_or(VideoCodec::Hevc);
        let eff_w = max_width.max(640);
        let eff_h = max_height.max(360);
        let eff_fps = target_fps.clamp(30, 144);
        let eff_bitrate = target_bitrate_kbps.clamp(2_500, 80_000);

        let mut raw_direct: Vec<String> = Vec::new();
        let d_trimmed = direct_host.trim();
        if !d_trimmed.is_empty() && direct_port > 0 {
            raw_direct.push(format_host_port(d_trimmed, direct_port));
        }
        let raw_relays = parse_relay_raw_list(relay_csv);

        let session = match client.runtime().block_on(async {
            let direct_addrs = resolve_endpoints_dual_stack(&raw_direct).await;
            let relay_addrs = filter_ipv4_relays(resolve_ipv4_endpoints(&raw_relays).await);
            connect_client_smart_with_options(
                &direct_addrs,
                &relay_addrs,
                host_id,
                secret,
                force_relay_only,
                codec,
                eff_w,
                eff_h,
                eff_fps,
                eff_bitrate,
                false,
                Duration::from_secs(6),
                None,
            )
            .await
        }) {
            Ok(s) => Arc::new(s),
            Err(_) => return -4,
        };

        let saved_cfg = SavedConnectConfig {
            raw_direct,
            raw_relays,
            host_id: host_id.to_string(),
            secret: secret.to_string(),
            force_relay_only,
            codec,
            max_width: eff_w,
            max_height: eff_h,
            target_fps: eff_fps,
            target_bitrate_kbps: eff_bitrate,
            clarity_lock: false,
            prefer_yuv444: false,
            chroma_mode_override: SW_CHROMA_UNCHANGED,
            enable_auto_reconnect: false,
            enable_relay_upgrade: false,
            connect_timeout: Duration::from_secs(6),
            legacy_direct_only: false,
        };

        start_session_pump(client, session, callbacks.into(), user_data, saved_cfg, None);
        0
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_disconnect(handle: *mut SwClientHandle) {
    ffi_guard_void(|| {
        if handle.is_null() {
            return;
        }
        let client = &*handle;
        disconnect_client(client);
    });
}

#[no_mangle]
pub extern "C" fn sw_client_send_mouse_abs(
    handle: *mut SwClientHandle,
    norm_x: u16,
    norm_y: u16,
) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(8);
        InputEvent::MouseMoveAbs {
            x: norm_x,
            y: norm_y,
        }
        .encode(&mut buf);
        send_cmd(handle, PacketKind::InputEvent, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_send_mouse_rel(
    handle: *mut SwClientHandle,
    dx: i16,
    dy: i16,
) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(8);
        InputEvent::MouseMoveRel { dx, dy }.encode(&mut buf);
        send_cmd(handle, PacketKind::InputEvent, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_send_mouse_button(
    handle: *mut SwClientHandle,
    button: u8,
    down: bool,
) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(4);
        InputEvent::MouseButton { button, down }.encode(&mut buf);
        send_cmd(handle, PacketKind::InputEvent, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_send_mouse_wheel(
    handle: *mut SwClientHandle,
    dx: i16,
    dy: i16,
) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(8);
        InputEvent::MouseWheel { dx, dy }.encode(&mut buf);
        send_cmd(handle, PacketKind::InputEvent, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_send_key(
    handle: *mut SwClientHandle,
    scancode: u16,
    extended: bool,
    down: bool,
) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(8);
        InputEvent::Key {
            scancode,
            extended,
            down,
        }
        .encode(&mut buf);
        send_cmd(handle, PacketKind::InputEvent, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_send_touch(
    handle: *mut SwClientHandle,
    pointer_id: u8,
    phase: u8,
    norm_x: u16,
    norm_y: u16,
    pressure: u16,
) -> i32 {
    ffi_guard_i32(|| {
        let Ok(phase) = TouchPhase::from_u8(phase) else {
            return -4;
        };
        let mut buf = Vec::with_capacity(8);
        TouchEvent {
            pointer_id,
            phase,
            x: norm_x,
            y: norm_y,
            pressure,
        }
        .encode(&mut buf);
        send_cmd(handle, PacketKind::TouchEvent, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_set_bitrate_live(
    handle: *mut SwClientHandle,
    bitrate_kbps: u32,
    force_keyframe: bool,
) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
        ControlReconfig {
            target_bitrate_kbps: bitrate_kbps,
            force_keyframe,
            ..ControlReconfig::default()
        }
        .encode(&mut buf);
        send_cmd(handle, PacketKind::ControlReconfig, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_switch_monitor(handle: *mut SwClientHandle, monitor_index: u8) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
        ControlReconfig {
            force_keyframe: true,
            monitor_index,
            ..ControlReconfig::default()
        }
        .encode(&mut buf);
        send_cmd(handle, PacketKind::ControlReconfig, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_set_host_mute(handle: *mut SwClientHandle, muted: bool) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
        ControlReconfig {
            host_mute_mode: if muted { 2 } else { 1 },
            ..ControlReconfig::default()
        }
        .encode(&mut buf);
        send_cmd(handle, PacketKind::ControlReconfig, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_send_system_action(
    handle: *mut SwClientHandle,
    action_code: u8,
) -> i32 {
    ffi_guard_i32(|| {
        if RemoteSystemAction::from_u8(action_code).is_err() {
            return -4;
        }
        send_cmd(handle, PacketKind::SystemAction, vec![action_code])
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_send_clipboard(
    handle: *mut SwClientHandle,
    utf8: *const u8,
    len: usize,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || utf8.is_null() || len == 0 {
            return -1;
        }
        let client = &*handle;
        let slice = std::slice::from_raw_parts(utf8, len.min(ClipboardTextPacket::MAX_BYTES));
        let seq = client.clip_seq.fetch_add(1, Ordering::Relaxed);
        let mut buf = Vec::with_capacity(slice.len() + 8);
        ClipboardTextPacket {
            seq,
            text: String::from_utf8_lossy(slice).into_owned(),
        }
        .encode(&mut buf);
        send_cmd(handle, PacketKind::ClipboardText, buf)
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_get_stats(
    handle: *mut SwClientHandle,
    out_stats: *mut SwClientStats,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || out_stats.is_null() {
            return -1;
        }
        let s = &(*handle).stats;
        std::ptr::write_unaligned(
            out_stats,
            SwClientStats {
                rtt_us: s.rtt_us.load(Ordering::Relaxed),
                rx_bitrate_kbps: s.rx_bitrate_kbps.load(Ordering::Relaxed),
                video_frames: s.video_frames.load(Ordering::Relaxed),
                audio_frames: s.audio_frames.load(Ordering::Relaxed),
                fec_recovered_shards: s.fec_recovered_shards.load(Ordering::Relaxed),
                dropped_frames: s.dropped_frames.load(Ordering::Relaxed),
                width: s.width.load(Ordering::Relaxed) as u16,
                height: s.height.load(Ordering::Relaxed) as u16,
                codec: s.codec.load(Ordering::Relaxed) as u8,
                connected: u8::from(s.connected.load(Ordering::Relaxed)),
                route_mode: s.route_mode.load(Ordering::Relaxed) as u8,
            },
        );
        0
    })
}

/* ========================================================================== */
/* Extended Cross-Platform Parity C-ABI Functions (v5.0.0-beta.26+)           */
/* ========================================================================== */

#[no_mangle]
pub unsafe extern "C" fn sw_client_connect_ex(
    handle: *mut SwClientHandle,
    config: *const SwConnectConfig,
    callbacks_ex: *const SwClientCallbacksEx,
    user_data: *mut c_void,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || config.is_null() {
            return SW_ERR_INVALID_ARG;
        }
        // Strictly read the 4-byte `struct_size` header BEFORE dereferencing the full struct
        // so truncated callers never cause out-of-bounds UB!
        let reported_cfg_size = std::ptr::read_unaligned(config as *const u32);
        if !validate_struct_size::<SwConnectConfig>(reported_cfg_size) {
            return SW_ERR_INVALID_ARG;
        }
        let cfg = std::ptr::read_unaligned(config);

        let cbs = if callbacks_ex.is_null() {
            SwClientCallbacksEx::default()
        } else {
            let reported_cb_size = std::ptr::read_unaligned(callbacks_ex as *const u32);
            if !validate_struct_size::<SwClientCallbacksEx>(reported_cb_size) {
                return SW_ERR_INVALID_ARG;
            }
            std::ptr::read_unaligned(callbacks_ex)
        };

        let direct_host = match read_opt_cstr(cfg.direct_host_utf8) {
            Ok(s) => s,
            Err(code) => return code,
        };
        let relay_csv = match read_opt_cstr(cfg.relay_csv_utf8) {
            Ok(s) => s,
            Err(code) => return code,
        };
        let host_id = match read_opt_cstr(cfg.host_id_utf8) {
            Ok(s) => s,
            Err(code) => return code,
        };
        let secret = match read_opt_cstr(cfg.secret_utf8) {
            Ok(s) => s,
            Err(code) => return code,
        };

        if direct_host.trim().is_empty()
            && relay_csv.trim().is_empty()
            && host_id.trim().is_empty()
        {
            return SW_ERR_INVALID_ARG;
        }

        let client = &*handle;
        disconnect_client(client);

        let codec = VideoCodec::from_u8(cfg.preferred_codec).unwrap_or(VideoCodec::Hevc);
        let max_width = if cfg.max_width == 0 {
            2560
        } else {
            cfg.max_width.clamp(640, 7680)
        };
        let max_height = if cfg.max_height == 0 {
            1440
        } else {
            cfg.max_height.clamp(360, 4320)
        };
        let target_fps = if cfg.target_fps == 0 {
            60
        } else {
            cfg.target_fps.clamp(30, 144)
        };
        let target_bitrate_kbps = if cfg.target_bitrate_kbps == 0 {
            20_000
        } else {
            cfg.target_bitrate_kbps.clamp(800, 80_000)
        };
        let connect_timeout = Duration::from_millis(u64::from(if cfg.connect_timeout_ms == 0 {
            6000
        } else {
            cfg.connect_timeout_ms.clamp(1000, 30_000)
        }));

        let raw_direct = parse_direct_raw_list(&direct_host, cfg.direct_port);
        let raw_relays = parse_relay_raw_list(&relay_csv);

        // Refresh `stop_flag` / `stop_notify` BEFORE emitting `SW_CONN_CONNECTING` so a reentrant
        // `sw_client_disconnect(handle)` inside the `CONNECTING` callback (or from another thread
        // during handshake) immediately aborts the handshake without waiting for `connect_timeout`.
        let connect_stop = Arc::new(AtomicBool::new(false));
        let connect_stop_notify = Arc::new(Notify::new());
        {
            let mut lc = client
                .lifecycle
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            lc.stop_flag = connect_stop.clone();
            lc.stop_notify = connect_stop_notify.clone();
            lc.cmd_tx = None;
            lc.pump_task = None;
        }

        let ud = SendUserData::from_ptr(user_data);
        client
            .stats
            .connection_state
            .store(u32::from(SW_CONN_CONNECTING), Ordering::SeqCst);
        fire_connection_state(
            &cbs,
            ud,
            SW_CONN_CONNECTING,
            SW_ROUTE_DIRECT_LAN,
            SW_CONN_REASON_NORMAL,
        );

        if connect_stop.load(Ordering::SeqCst) {
            client.stats.connected.store(false, Ordering::SeqCst);
            client
                .stats
                .connection_state
                .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
            fire_connection_state(
                &cbs,
                ud,
                SW_CONN_DISCONNECTED,
                SW_ROUTE_DIRECT_LAN,
                SW_CONN_REASON_NORMAL,
            );
            return SW_ERR_CONNECT_FAILED;
        }

        let handshake_res = client.runtime().block_on(async {
            let notified = connect_stop_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if connect_stop.load(Ordering::SeqCst) {
                return Err(true);
            }
            let fut = async {
                let direct_addrs = resolve_endpoints_dual_stack(&raw_direct).await;
                let relay_addrs = filter_ipv4_relays(resolve_ipv4_endpoints(&raw_relays).await);
                connect_client_smart_with_options(
                    &direct_addrs,
                    &relay_addrs,
                    &host_id,
                    &secret,
                    cfg.force_relay_only,
                    codec,
                    max_width,
                    max_height,
                    target_fps,
                    target_bitrate_kbps,
                    cfg.prefer_yuv444,
                    connect_timeout,
                    None,
                )
                .await
            };
            tokio::select! {
                biased;
                _ = &mut notified => Err(true),
                res = fut => match res {
                    Ok(s) => Ok(s),
                    Err(_) => Err(false),
                }
            }
        });

        let session = match handshake_res {
            Ok(s) => {
                if connect_stop.load(Ordering::SeqCst) {
                    client.runtime().block_on(async {
                        let _ = tokio::time::timeout(
                            Duration::from_millis(20),
                            s.send_packet(PacketKind::Disconnect, 0, &[]),
                        )
                        .await;
                    });
                    client.stats.connected.store(false, Ordering::SeqCst);
                    client
                        .stats
                        .connection_state
                        .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
                    fire_connection_state(
                        &cbs,
                        ud,
                        SW_CONN_DISCONNECTED,
                        SW_ROUTE_DIRECT_LAN,
                        SW_CONN_REASON_NORMAL,
                    );
                    return SW_ERR_CONNECT_FAILED;
                }
                Arc::new(s)
            }
            Err(cancelled) => {
                client.stats.connected.store(false, Ordering::SeqCst);
                client
                    .stats
                    .connection_state
                    .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
                fire_connection_state(
                    &cbs,
                    ud,
                    SW_CONN_DISCONNECTED,
                    SW_ROUTE_DIRECT_LAN,
                    if cancelled {
                        SW_CONN_REASON_NORMAL
                    } else {
                        SW_CONN_REASON_HANDSHAKE_FAILED
                    },
                );
                return SW_ERR_CONNECT_FAILED;
            }
        };

        let saved_cfg = SavedConnectConfig {
            raw_direct,
            raw_relays,
            host_id,
            secret,
            force_relay_only: cfg.force_relay_only,
            codec,
            max_width,
            max_height,
            target_fps,
            target_bitrate_kbps,
            clarity_lock: cfg.clarity_lock,
            prefer_yuv444: cfg.prefer_yuv444,
            chroma_mode_override: if cfg.prefer_yuv444 {
                SW_CHROMA_YUV444
            } else {
                SW_CHROMA_UNCHANGED
            },
            enable_auto_reconnect: cfg.enable_auto_reconnect,
            enable_relay_upgrade: cfg.enable_relay_upgrade,
            connect_timeout,
            legacy_direct_only: false,
        };

        if !start_session_pump(
            client,
            session,
            cbs,
            user_data,
            saved_cfg,
            Some((connect_stop, connect_stop_notify)),
        ) {
            return SW_ERR_CONNECT_FAILED;
        }
        SW_OK
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_reconnect(handle: *mut SwClientHandle) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() {
            return SW_ERR_INVALID_ARG;
        }
        let client = &*handle;
        let has_saved = client
            .saved_config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if !has_saved {
            return SW_ERR_NOT_CONNECTED;
        }
        send_outbound_cmd(handle, OutboundCmd::ReconnectNow)
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_get_diagnostics(
    handle: *mut SwClientHandle,
    out_diag: *mut SwClientDiagnostics,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || out_diag.is_null() {
            return SW_ERR_INVALID_ARG;
        }
        let reported_size = std::ptr::read_unaligned(out_diag as *const u32);
        if !validate_struct_size::<SwClientDiagnostics>(reported_size) {
            return SW_ERR_INVALID_ARG;
        }
        let s = &(*handle).stats;
        let diag = SwClientDiagnostics {
            struct_size: std::mem::size_of::<SwClientDiagnostics>() as u32,
            rtt_us: s.rtt_us.load(Ordering::Relaxed),
            rx_bitrate_kbps: s.rx_bitrate_kbps.load(Ordering::Relaxed),
            reconnect_attempts: s.reconnect_attempts.load(Ordering::Relaxed),
            relay_upgrade_count: s.relay_upgrade_count.load(Ordering::Relaxed),
            loss_permille: s.loss_permille.load(Ordering::Relaxed) as u16,
            actual_fps_x10: s.actual_fps_x10.load(Ordering::Relaxed) as u16,
            video_frames: s.video_frames.load(Ordering::Relaxed),
            audio_frames: s.audio_frames.load(Ordering::Relaxed),
            nack_recovered_frames: s.nack_recovered_frames.load(Ordering::Relaxed),
            fec_recovered_shards: s.fec_recovered_shards.load(Ordering::Relaxed),
            dropped_frames: s.dropped_frames.load(Ordering::Relaxed),
            width: s.width.load(Ordering::Relaxed) as u16,
            height: s.height.load(Ordering::Relaxed) as u16,
            codec: s.codec.load(Ordering::Relaxed) as u8,
            is_yuv444: u8::from(s.is_yuv444.load(Ordering::Relaxed)),
            privacy_curtain_active: u8::from(s.privacy_curtain_active.load(Ordering::Relaxed)),
            capture_backend: s.capture_backend.load(Ordering::Relaxed) as u8,
            connection_state: s.connection_state.load(Ordering::Relaxed) as u8,
            route_mode: s.route_mode.load(Ordering::Relaxed) as u8,
            _reserved: [0; 6],
        };
        std::ptr::write_unaligned(out_diag, diag);
        SW_OK
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_reconfig_stream(
    handle: *mut SwClientHandle,
    width: u16,
    height: u16,
    target_fps: u16,
    bitrate_kbps: u32,
    clarity_lock: bool,
    chroma_mode: u8,
    force_keyframe: bool,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() {
            return SW_ERR_INVALID_ARG;
        }
        if chroma_mode > SW_CHROMA_YUV444 {
            return SW_ERR_INVALID_FORMAT;
        }
        let is_unchanged_res = width == 0 && height == 0;
        let is_restore_res = width == 0xFFFF && height == 0xFFFF;
        if !is_unchanged_res
            && !is_restore_res
            && (!(640..=7680).contains(&width) || !(480..=4320).contains(&height))
        {
            return SW_ERR_INVALID_ARG;
        }
        let eff_fps = if target_fps == 0 {
            0
        } else {
            target_fps.clamp(30, 144)
        };
        let eff_bitrate = if bitrate_kbps == 0 {
            0
        } else {
            bitrate_kbps.clamp(800, 80_000)
        };

        let rc = ControlReconfig {
            target_bitrate_kbps: eff_bitrate,
            target_fps: eff_fps,
            force_keyframe,
            request_cursor_shape: false,
            monitor_index: 0xFF,
            host_mute_mode: 0,
            target_width: width,
            target_height: height,
            ars_mode: if clarity_lock { 2 } else { 1 },
            chroma_mode,
        };
        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
        rc.encode(&mut buf);

        let send_res = send_cmd(handle, PacketKind::ControlReconfig, buf);
        if send_res == SW_OK {
            let client = &*handle;
            let mut guard = client
                .saved_config
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cfg) = guard.as_mut() {
                cfg.clarity_lock = clarity_lock;
                if eff_fps != 0 {
                    cfg.target_fps = eff_fps;
                }
                if eff_bitrate != 0 {
                    cfg.target_bitrate_kbps = eff_bitrate;
                }
                match chroma_mode {
                    SW_CHROMA_YUV420 => {
                        cfg.prefer_yuv444 = false;
                        cfg.chroma_mode_override = SW_CHROMA_YUV420;
                    }
                    SW_CHROMA_YUV444 => {
                        cfg.prefer_yuv444 = true;
                        cfg.chroma_mode_override = SW_CHROMA_YUV444;
                    }
                    _ => {}
                }
            }
        }
        send_res
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_send_clipboard_image_png(
    handle: *mut SwClientHandle,
    png_data: *const u8,
    len: usize,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || png_data.is_null() || len == 0 {
            return SW_ERR_INVALID_ARG;
        }
        if len > CLIPBOARD_IMAGE_MAX_BYTES {
            return SW_ERR_TOO_LARGE;
        }
        if len < PNG_MAGIC.len() {
            return SW_ERR_INVALID_FORMAT;
        }
        let slice = std::slice::from_raw_parts(png_data, len);
        if slice[..PNG_MAGIC.len()] != PNG_MAGIC {
            return SW_ERR_INVALID_FORMAT;
        }
        send_outbound_cmd(handle, OutboundCmd::SendClipboardImagePng(slice.to_vec()))
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_set_download_dir(
    handle: *mut SwClientHandle,
    dir_utf8: *const c_char,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || dir_utf8.is_null() {
            return SW_ERR_INVALID_ARG;
        }
        let raw = match read_opt_cstr(dir_utf8) {
            Ok(s) => s,
            Err(code) => return code,
        };
        let validated = match validate_download_dir(&raw) {
            Ok(p) => p,
            Err(code) => return code,
        };
        let client = &*handle;
        let mut guard = client
            .download_dir
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = validated;
        SW_OK
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_send_file(
    handle: *mut SwClientHandle,
    local_path_utf8: *const c_char,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || local_path_utf8.is_null() {
            return SW_ERR_INVALID_ARG;
        }
        let raw = match read_opt_cstr(local_path_utf8) {
            Ok(s) => s,
            Err(code) => return code,
        };
        let canonical = match validate_send_file_path(&raw) {
            Ok(p) => p,
            Err(code) => return code,
        };
        send_outbound_cmd(handle, OutboundCmd::SendFile(canonical))
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_pull_clipboard_files(handle: *mut SwClientHandle) -> i32 {
    ffi_guard_i32(|| {
        send_cmd(
            handle,
            PacketKind::SystemAction,
            vec![RemoteSystemAction::PullClipboardFiles as u8],
        )
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_cancel_file_transfer(handle: *mut SwClientHandle) -> i32 {
    ffi_guard_i32(|| send_outbound_cmd(handle, OutboundCmd::CancelFileTransfer))
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_send_mic_pcm(
    handle: *mut SwClientHandle,
    sample_rate: u32,
    channels: u8,
    pcm_i16: *const i16,
    sample_count: usize,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || pcm_i16.is_null() || sample_count == 0 {
            return SW_ERR_INVALID_ARG;
        }
        if sample_rate != SW_MIC_SAMPLE_RATE_HZ {
            return SW_ERR_INVALID_FORMAT;
        }
        if channels != 1 && channels != 2 {
            return SW_ERR_INVALID_FORMAT;
        }
        if !sample_count.is_multiple_of(usize::from(channels))
            || sample_count > SW_MIC_MAX_CALL_SAMPLES
        {
            return SW_ERR_INVALID_ARG;
        }

        let client = &*handle;
        let tx_opt = client
            .lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cmd_tx
            .clone();
        let Some(tx) = tx_opt else {
            return SW_ERR_NOT_CONNECTED;
        };

        let samples = std::slice::from_raw_parts(pcm_i16, sample_count);
        let mut encoded_packets: Vec<Vec<u8>> = Vec::new();
        {
            let mut mic = client.mic_state.lock().unwrap_or_else(|e| e.into_inner());
            if channels == 1 {
                mic.pending_mono.extend_from_slice(samples);
            } else {
                for pair in samples.chunks_exact(2) {
                    let mono = ((i32::from(pair[0]) + i32::from(pair[1])) / 2) as i16;
                    mic.pending_mono.push(mono);
                }
            }
            while mic.pending_mono.len() >= SW_MIC_FRAME_SAMPLES {
                let frame: Vec<i16> = mic.pending_mono.drain(..SW_MIC_FRAME_SAMPLES).collect();
                if mic.dtx.should_transmit(&frame) {
                    let adpcm = encode_ima_adpcm(&frame, 1);
                    mic.seq = mic.seq.wrapping_add(1);
                    let pkt = AudioFramePacket {
                        seq: mic.seq,
                        sample_rate: SW_MIC_SAMPLE_RATE_HZ,
                        channels: 1,
                        codec: AudioCodec::ImaAdpcm,
                        samples_per_channel: SW_MIC_FRAME_SAMPLES as u16,
                        payload: adpcm,
                    };
                    let mut wire = Vec::with_capacity(AudioFramePacket::HEADER_LEN + pkt.payload.len());
                    pkt.encode(&mut wire);
                    encoded_packets.push(wire);
                }
            }
        }

        for payload in encoded_packets {
            if tx
                .send(OutboundCmd::Packet {
                    kind: PacketKind::MicAudioFrame,
                    payload,
                })
                .is_err()
            {
                return SW_ERR_CHANNEL_CLOSED;
            }
        }
        SW_OK
    })
}

/* ========================================================================== */
/* Comprehensive Headless Regression Tests (T-FFI-01 .. T-FFI-10 + Legacy)    */
/* ========================================================================== */

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::sync::atomic::AtomicUsize;
    use sw_proto::{
        audio::encode_ima_adpcm,
        clipboard_image::split_clipboard_image,
        cursor::{normalize_dxgi_cursor, RawCursorFormat},
        frame_flags,
        relay::{parse_relay_forward, wrap_relay_forward, DialStatus, RelayMessage},
    };
    use sw_transport::{
        accept_client, accept_client_with_capabilities, accept_client_with_secret,
        bind_udp_socket, complete_pending_host_handshake_with_capabilities, HostCapabilities,
        HostRecvEvent, HostRelayConfig,
    };
    use tokio::net::UdpSocket;

    fn unique_temp_dir(tag: &str) -> PathBuf {
        static CTR: AtomicU64 = AtomicU64::new(1);
        let id = CTR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sw_ffi_test_{}_{}_{}",
            tag,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct TempDirCleanup(PathBuf);
    impl Drop for TempDirCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    type FtEventRecord = (u32, u8, u8, u64, u64, String);

    #[derive(Default)]
    struct TestCtx {
        video_rx: AtomicU32,
        audio_rx: AtomicU32,
        cursor_rx: AtomicU32,
        conn_events: Mutex<Vec<(u8, u8, i32)>>,
        clip_images: Mutex<Vec<Vec<u8>>>,
        ft_events: Mutex<Vec<FtEventRecord>>,
    }

    unsafe extern "C" fn on_video(
        ud: *mut c_void,
        _fid: u32,
        _codec: u8,
        _flags: u16,
        _w: u16,
        _h: u16,
        _ts: u64,
        _data: *const u8,
        len: usize,
    ) {
        if len > 0 {
            (*(ud as *const TestCtx))
                .video_rx
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    unsafe extern "C" fn on_audio(
        ud: *mut c_void,
        _sr: u32,
        _ch: u8,
        _spc: u16,
        _pcm: *const i16,
        count: usize,
    ) {
        if count == 960 {
            (*(ud as *const TestCtx))
                .audio_rx
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    unsafe extern "C" fn on_cursor(
        ud: *mut c_void,
        _id: u64,
        _w: u16,
        _h: u16,
        _hx: u16,
        _hy: u16,
        _bgra: *const u8,
        len: usize,
    ) {
        if len > 0 {
            (*(ud as *const TestCtx))
                .cursor_rx
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    unsafe extern "C" fn on_conn_state(
        ud: *mut c_void,
        state: u8,
        route_mode: u8,
        reason_code: i32,
    ) {
        let ctx = &*(ud as *const TestCtx);
        ctx.conn_events
            .lock()
            .unwrap()
            .push((state, route_mode, reason_code));
    }

    unsafe extern "C" fn on_clip_img(ud: *mut c_void, png_data: *const u8, png_len: usize) {
        if png_data.is_null() || png_len == 0 {
            return;
        }
        let ctx = &*(ud as *const TestCtx);
        let bytes = std::slice::from_raw_parts(png_data, png_len).to_vec();
        ctx.clip_images.lock().unwrap().push(bytes);
    }

    unsafe extern "C" fn on_ft_progress(
        ud: *mut c_void,
        transfer_id: u32,
        direction: u8,
        state: u8,
        bytes_done: u64,
        bytes_total: u64,
        _speed_bps: u64,
        filename_utf8: *const c_char,
    ) {
        let ctx = &*(ud as *const TestCtx);
        let name = if filename_utf8.is_null() {
            String::new()
        } else {
            CStr::from_ptr(filename_utf8).to_string_lossy().into_owned()
        };
        ctx.ft_events
            .lock()
            .unwrap()
            .push((transfer_id, direction, state, bytes_done, bytes_total, name));
    }

    #[test]
    fn c_abi_end_to_end_video_audio_cursor_and_touch() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (port, server_handle) = rt.block_on(async {
            let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let port = sock.local_addr().unwrap().port();
            let h = tokio::spawn(async move {
                let sess = accept_client(sock, VideoCodec::Hevc, 1920, 1080, 60, 20_000)
                    .await
                    .unwrap();
                let video = vec![0x5Au8; 4096];
                sess.send_video_frame(
                    1,
                    VideoCodec::Hevc,
                    frame_flags::KEYFRAME | frame_flags::CURSOR_SEPARATED,
                    1920,
                    1080,
                    now_us(),
                    &video,
                    100,
                )
                .await
                .unwrap();
                let pcm = vec![1200i16; 960];
                let apkt = AudioFramePacket {
                    seq: 1,
                    sample_rate: 48_000,
                    channels: 2,
                    codec: AudioCodec::ImaAdpcm,
                    samples_per_channel: 480,
                    payload: encode_ima_adpcm(&pcm, 2),
                };
                let mut abuf = Vec::new();
                apkt.encode(&mut abuf);
                sess.send_packet(PacketKind::AudioFrame, 0, &abuf)
                    .await
                    .unwrap();
                let raw_cur = [0b0011_1111, 0b1111_1111, 0b0100_0000, 0b0000_0000];
                let shape =
                    normalize_dxgi_cursor(RawCursorFormat::Monochrome, 8, 4, 1, 0, 0, &raw_cur)
                        .unwrap();
                let mut cbuf = Vec::new();
                shape.encode(&mut cbuf);
                sess.send_packet(PacketKind::CursorShape, 0, &cbuf)
                    .await
                    .unwrap();

                let mut rx = vec![0u8; 2048];
                let mut got_touch = false;
                for _ in 0..8 {
                    if let Ok(Ok((hdr, body))) =
                        tokio::time::timeout(Duration::from_millis(400), sess.recv_packet(&mut rx))
                            .await
                    {
                        if hdr.kind == PacketKind::TouchEvent {
                            let te = TouchEvent::decode(&body).unwrap();
                            assert_eq!(te.pointer_id, 0);
                            assert_eq!(te.phase, TouchPhase::Down);
                            got_touch = true;
                            break;
                        }
                    }
                }
                assert!(got_touch, "host must receive TouchEvent sent through C ABI");
            });
            (port, h)
        });

        let ctx = Box::new(TestCtx::default());
        let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
        let handle = sw_client_create();
        assert!(!handle.is_null());

        let host_c = CString::new("127.0.0.1").unwrap();
        let cbs = SwClientCallbacks {
            on_video_frame: Some(on_video),
            on_audio_pcm: Some(on_audio),
            on_cursor_shape: Some(on_cursor),
            on_cursor_state: None,
            on_clipboard: None,
        };
        unsafe {
            assert_eq!(
                sw_client_connect(
                    handle,
                    host_c.as_ptr(),
                    port,
                    2,
                    1920,
                    1080,
                    60,
                    20_000,
                    cbs,
                    ctx_ptr
                ),
                0
            );
            assert_eq!(sw_client_send_touch(handle, 0, 1, 32768, 32768, 65535), 0);
            assert_eq!(sw_client_set_bitrate_live(handle, 12_000, false), 0);

            for _ in 0..40 {
                if ctx.video_rx.load(Ordering::Relaxed) >= 1
                    && ctx.audio_rx.load(Ordering::Relaxed) >= 1
                    && ctx.cursor_rx.load(Ordering::Relaxed) >= 1
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut stats = SwClientStats::default();
            assert_eq!(sw_client_get_stats(handle, &mut stats), 0);
            assert_eq!(stats.connected, 1);
            assert!(stats.video_frames >= 1);
            assert!(stats.audio_frames >= 1);
            assert!(ctx.cursor_rx.load(Ordering::Relaxed) >= 1);

            sw_client_destroy(handle);
        }
        rt.block_on(server_handle).unwrap();
    }

    #[test]
    fn legacy_17_c_api_abi_and_struct_size_guards() {
        // Exact ABI sizes locked by arch_b26_spec.md
        assert_eq!(std::mem::size_of::<SwClientStats>(), 48);
        assert_eq!(std::mem::size_of::<SwClientDiagnostics>(), 80);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<SwConnectConfig>(), 64);
            assert_eq!(std::mem::size_of::<SwClientCallbacksEx>(), 72);
            assert_eq!(std::mem::size_of::<SwClientCallbacks>(), 40);
        }

        let handle = sw_client_create();
        assert!(!handle.is_null());

        unsafe {
            // Null checks
            assert_eq!(
                sw_client_connect_ex(
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null_mut()
                ),
                SW_ERR_INVALID_ARG
            );
            assert_eq!(
                sw_client_connect_ex(
                    handle,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null_mut()
                ),
                SW_ERR_INVALID_ARG
            );
            assert_eq!(
                sw_client_get_diagnostics(std::ptr::null_mut(), std::ptr::null_mut()),
                SW_ERR_INVALID_ARG
            );
            assert_eq!(
                sw_client_get_diagnostics(handle, std::ptr::null_mut()),
                SW_ERR_INVALID_ARG
            );

            // Truncated buffer tests (ONLY 4 bytes allocated to verify no out-of-bounds read!)
            let mut tiny_zero: u32 = 0;
            let tiny_minus1: u32 = (std::mem::size_of::<SwConnectConfig>() - 1) as u32;
            let mut huge: u32 = 100_000;
            assert_eq!(
                sw_client_connect_ex(
                    handle,
                    (&tiny_zero as *const u32).cast::<SwConnectConfig>(),
                    std::ptr::null(),
                    std::ptr::null_mut()
                ),
                SW_ERR_INVALID_ARG
            );
            assert_eq!(
                sw_client_connect_ex(
                    handle,
                    (&tiny_minus1 as *const u32).cast::<SwConnectConfig>(),
                    std::ptr::null(),
                    std::ptr::null_mut()
                ),
                SW_ERR_INVALID_ARG
            );
            assert_eq!(
                sw_client_connect_ex(
                    handle,
                    (&huge as *const u32).cast::<SwConnectConfig>(),
                    std::ptr::null(),
                    std::ptr::null_mut()
                ),
                SW_ERR_INVALID_ARG
            );

            // Valid config, invalid callbacks_ex struct_size (4-byte truncated buffer)
            let valid_host = CString::new("127.0.0.1").unwrap();
            let valid_cfg = SwConnectConfig {
                direct_host_utf8: valid_host.as_ptr(),
                ..SwConnectConfig::default()
            };
            let cb_too_small: u32 = (std::mem::size_of::<SwClientCallbacksEx>() - 1) as u32;
            assert_eq!(
                sw_client_connect_ex(
                    handle,
                    &valid_cfg,
                    (&cb_too_small as *const u32).cast::<SwClientCallbacksEx>(),
                    std::ptr::null_mut()
                ),
                SW_ERR_INVALID_ARG
            );
            assert_eq!(
                sw_client_connect_ex(
                    handle,
                    &valid_cfg,
                    (&huge as *const u32).cast::<SwClientCallbacksEx>(),
                    std::ptr::null_mut()
                ),
                SW_ERR_INVALID_ARG
            );

            // Diagnostics struct_size guard (4-byte truncated buffer)
            let mut diag_small: u32 = (std::mem::size_of::<SwClientDiagnostics>() - 1) as u32;
            assert_eq!(
                sw_client_get_diagnostics(
                    handle,
                    (&mut tiny_zero as *mut u32).cast::<SwClientDiagnostics>()
                ),
                SW_ERR_INVALID_ARG
            );
            assert_eq!(
                sw_client_get_diagnostics(
                    handle,
                    (&mut diag_small as *mut u32).cast::<SwClientDiagnostics>()
                ),
                SW_ERR_INVALID_ARG
            );
            assert_eq!(
                sw_client_get_diagnostics(
                    handle,
                    (&mut huge as *mut u32).cast::<SwClientDiagnostics>()
                ),
                SW_ERR_INVALID_ARG
            );

            // Invalid UTF-8 string check
            let bad_utf8: [u8; 3] = [0xFF, 0xFE, 0x00];
            let bad_cfg = SwConnectConfig {
                direct_host_utf8: bad_utf8.as_ptr().cast::<c_char>(),
                ..SwConnectConfig::default()
            };
            assert_eq!(
                sw_client_connect_ex(handle, &bad_cfg, std::ptr::null(), std::ptr::null_mut()),
                SW_ERR_INVALID_FORMAT
            );

            // All endpoints empty -> SW_ERR_INVALID_ARG
            let empty_cfg = SwConnectConfig::default();
            assert_eq!(
                sw_client_connect_ex(handle, &empty_cfg, std::ptr::null(), std::ptr::null_mut()),
                SW_ERR_INVALID_ARG
            );

            // Unconnected calls return SW_ERR_NOT_CONNECTED
            assert_eq!(sw_client_reconnect(handle), SW_ERR_NOT_CONNECTED);
            assert_eq!(sw_client_pull_clipboard_files(handle), SW_ERR_NOT_CONNECTED);
            assert_eq!(sw_client_cancel_file_transfer(handle), SW_ERR_NOT_CONNECTED);

            // Valid diagnostics when disconnected
            let mut diag = SwClientDiagnostics::default();
            assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
            assert_eq!(
                diag.struct_size,
                std::mem::size_of::<SwClientDiagnostics>() as u32
            );
            assert_eq!(diag.connection_state, SW_CONN_DISCONNECTED);

            sw_client_destroy(handle);
        }
    }

    #[test]
    fn connect_ex_direct_psk_auth_and_reject_wrong_secret() {
        const PSK: &str = "psk-test-26";
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (port, server_handle) = rt.block_on(async {
            let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let port = sock.local_addr().unwrap().port();
            let h = tokio::spawn(async move {
                let sess = accept_client_with_secret(
                    sock,
                    VideoCodec::Hevc,
                    1920,
                    1080,
                    60,
                    20_000,
                    PSK,
                )
                .await
                .expect("server accepts valid PSK client");
                let mut rx = vec![0u8; 2048];
                let _ = tokio::time::timeout(Duration::from_millis(600), sess.recv_packet(&mut rx))
                    .await;
            });
            (port, h)
        });

        let ctx = Box::new(TestCtx::default());
        let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
        let handle = sw_client_create();
        let host_c = CString::new("127.0.0.1").unwrap();
        let wrong_secret = CString::new("wrong-psk-999").unwrap();
        let empty_secret = CString::new("").unwrap();
        let right_secret = CString::new(PSK).unwrap();
        let cbs = SwClientCallbacksEx {
            on_connection_state: Some(on_conn_state),
            ..SwClientCallbacksEx::default()
        };

        unsafe {
            // 1. Wrong PSK rejected
            let bad_cfg = SwConnectConfig {
                direct_port: port,
                direct_host_utf8: host_c.as_ptr(),
                secret_utf8: wrong_secret.as_ptr(),
                connect_timeout_ms: 1000,
                ..SwConnectConfig::default()
            };
            assert_eq!(
                sw_client_connect_ex(handle, &bad_cfg, &cbs, ctx_ptr),
                SW_ERR_CONNECT_FAILED
            );

            // 2. Empty PSK rejected
            let empty_cfg = SwConnectConfig {
                direct_port: port,
                direct_host_utf8: host_c.as_ptr(),
                secret_utf8: empty_secret.as_ptr(),
                connect_timeout_ms: 1000,
                ..SwConnectConfig::default()
            };
            assert_eq!(
                sw_client_connect_ex(handle, &empty_cfg, &cbs, ctx_ptr),
                SW_ERR_CONNECT_FAILED
            );

            ctx.conn_events.lock().unwrap().clear();

            // 3. Correct PSK connects cleanly and fires CONNECTING -> CONNECTED
            let ok_cfg = SwConnectConfig {
                direct_port: port,
                direct_host_utf8: host_c.as_ptr(),
                secret_utf8: right_secret.as_ptr(),
                connect_timeout_ms: 2000,
                ..SwConnectConfig::default()
            };
            assert_eq!(sw_client_connect_ex(handle, &ok_cfg, &cbs, ctx_ptr), SW_OK);

            let events = ctx.conn_events.lock().unwrap().clone();
            assert!(
                events.len() >= 2
                    && events[0].0 == SW_CONN_CONNECTING
                    && events[1].0 == SW_CONN_CONNECTED,
                "expected CONNECTING -> CONNECTED, got {:?}",
                events
            );

            sw_client_destroy(handle);
        }
        rt.block_on(server_handle).unwrap();
    }

    #[test]
    fn relay_csv_filters_out_ipv6_endpoints_strictly() {
        let mixed: Vec<SocketAddr> = vec![
            "[::1]:19851".parse().unwrap(),
            "127.0.0.1:19851".parse().unwrap(),
            "[2001:db8::1]:19851".parse().unwrap(),
            "10.0.0.5:19851".parse().unwrap(),
        ];
        let filtered = filter_ipv4_relays(mixed);
        assert_eq!(
            filtered,
            vec![
                "127.0.0.1:19851".parse::<SocketAddr>().unwrap(),
                "10.0.0.5:19851".parse::<SocketAddr>().unwrap(),
            ]
        );
        assert!(filtered.iter().all(SocketAddr::is_ipv4));

        // Async resolve_ipv4_endpoints + filter_ipv4_relays on mixed CSV
        let rt = tokio::runtime::Runtime::new().unwrap();
        let raw_relays =
            parse_relay_raw_list("[::1]:19851, 127.0.0.1:19851, [2001:db8::1]:19851");
        let resolved_relays =
            rt.block_on(async { filter_ipv4_relays(resolve_ipv4_endpoints(&raw_relays).await) });
        assert_eq!(
            resolved_relays,
            vec!["127.0.0.1:19851".parse::<SocketAddr>().unwrap()]
        );

        // Dual-stack direct endpoint formatting supports both IPv4 and bare/bracketed IPv6
        let raw_direct = parse_direct_raw_list("::1, [2001:db8::1]:20000, 127.0.0.1", 19850);
        assert_eq!(
            raw_direct,
            vec![
                "[::1]:19850".to_string(),
                "[2001:db8::1]:20000".to_string(),
                "127.0.0.1:19850".to_string(),
            ]
        );
        let dual_resolved =
            rt.block_on(async { resolve_endpoints_dual_stack(&raw_direct).await });
        assert!(dual_resolved.iter().any(SocketAddr::is_ipv6));
        assert!(dual_resolved.iter().any(SocketAddr::is_ipv4));
    }

    #[test]
    fn reconfig_stream_and_diagnostics_roundtrip() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (port, server_handle) = rt.block_on(async {
            let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let port = sock.local_addr().unwrap().port();
            let h = tokio::spawn(async move {
                let sess = accept_client_with_capabilities(
                    sock,
                    None,
                    "",
                    HostCapabilities {
                        default_codec: VideoCodec::Av1,
                        supports_av1: true,
                        supports_hevc: true,
                        supports_yuv444: true,
                    },
                    2560,
                    1440,
                    144,
                    30_000,
                )
                .await
                .unwrap();

                let mut rx = vec![0u8; 2048];
                let mut got_reconfig = false;
                for _ in 0..20 {
                    if let Ok(Ok((hdr, body))) =
                        tokio::time::timeout(Duration::from_millis(250), sess.recv_packet(&mut rx))
                            .await
                    {
                        if hdr.kind == PacketKind::ControlReconfig {
                            let rc = ControlReconfig::decode(&body).unwrap();
                            if rc.target_width == 1920 && rc.target_height == 1080 {
                                assert_eq!(body.len(), ControlReconfig::ENCODED_LEN);
                                assert_eq!(rc.target_fps, 120);
                                assert_eq!(rc.target_bitrate_kbps, 25_000);
                                assert_eq!(rc.ars_mode, 2);
                                assert_eq!(rc.chroma_mode, SW_CHROMA_YUV444);
                                assert!(rc.force_keyframe);
                                got_reconfig = true;
                                break;
                            }
                        } else if hdr.kind == PacketKind::Ping {
                            let _ = sess.send_packet(PacketKind::Pong, 0, &body).await;
                        }
                    }
                }
                assert!(got_reconfig, "host must receive exact 16B ControlReconfig");

                // Send video frame with YUV444 | PRIVACY_CURTAIN_ACTIVE | CAPTURE_WGC_GPU
                let payload = vec![0x33u8; 2048];
                for fid in 1..=3 {
                    sess.send_video_frame(
                        fid,
                        VideoCodec::Av1,
                        frame_flags::KEYFRAME
                            | frame_flags::YUV444
                            | frame_flags::PRIVACY_CURTAIN_ACTIVE
                            | frame_flags::CAPTURE_WGC_GPU,
                        1920,
                        1080,
                        now_us(),
                        &payload,
                        100,
                    )
                    .await
                    .unwrap();
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            });
            (port, h)
        });

        let ctx = Box::new(TestCtx::default());
        let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
        let handle = sw_client_create();
        let host_c = CString::new("127.0.0.1").unwrap();
        let cfg = SwConnectConfig {
            direct_port: port,
            direct_host_utf8: host_c.as_ptr(),
            preferred_codec: VideoCodec::Av1 as u8,
            target_fps: 144,
            prefer_yuv444: true,
            ..SwConnectConfig::default()
        };
        let cbs = SwClientCallbacksEx {
            on_video_frame: Some(on_video),
            ..SwClientCallbacksEx::default()
        };

        unsafe {
            assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);

            // Invalid reconfig params rejected
            assert_eq!(
                sw_client_reconfig_stream(handle, 1920, 1080, 60, 10_000, false, 9, false),
                SW_ERR_INVALID_FORMAT
            );
            assert_eq!(
                sw_client_reconfig_stream(handle, 320, 240, 60, 10_000, false, 0, false),
                SW_ERR_INVALID_ARG
            );

            // Valid 16B reconfig
            assert_eq!(
                sw_client_reconfig_stream(
                    handle,
                    1920,
                    1080,
                    120,
                    25_000,
                    true,
                    SW_CHROMA_YUV444,
                    true
                ),
                SW_OK
            );

            for _ in 0..50 {
                if ctx.video_rx.load(Ordering::Relaxed) >= 3 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }

            let mut diag = SwClientDiagnostics::default();
            assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
            assert_eq!(diag.struct_size, 80);
            assert_eq!(diag.connection_state, SW_CONN_CONNECTED);
            assert_eq!(diag.route_mode, SW_ROUTE_DIRECT_LAN);
            assert_eq!(diag.width, 1920);
            assert_eq!(diag.height, 1080);
            assert_eq!(diag.codec, VideoCodec::Av1 as u8);
            assert_eq!(diag.is_yuv444, 1);
            assert_eq!(diag.privacy_curtain_active, 1);
            assert_eq!(diag.capture_backend, SW_CAPTURE_BACKEND_WGC);
            assert!(diag.video_frames >= 3);
            assert!(diag.actual_fps_x10 > 0);
            assert_eq!(diag.dropped_frames, 0);

            sw_client_destroy(handle);
        }
        rt.block_on(server_handle).unwrap();
    }

    #[test]
    fn auto_reconnect_backoff_state_machine_and_manual_reconnect() {
        // 1. Deterministic exponential backoff & stall timeout checks
        let expected_secs = [1, 2, 4, 8, 8, 8];
        for (attempt, &secs) in expected_secs.iter().enumerate() {
            assert_eq!(
                reconnect_backoff(attempt as u32),
                Duration::from_secs(secs)
            );
        }
        assert_eq!(rtt_scaled_net_stall_timeout(0), Duration::from_millis(4500));
        assert_eq!(
            rtt_scaled_net_stall_timeout(500),
            Duration::from_millis(6000)
        );
        assert_eq!(
            rtt_scaled_net_stall_timeout(2000),
            Duration::from_millis(7500)
        );

        // 2. End-to-end reconnect: Server 1 -> Server 2 on same port, preserving clarity_lock,
        //    prefer_yuv444, download_dir, and monotonic mic_seq!
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (port, s1_ready_rx, s2_done_handle) = rt.block_on(async {
            let sock1 = bind_udp_socket("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let port = sock1.local_addr().unwrap().port();
            let (tx_s1_done, rx_s1_done) = tokio::sync::oneshot::channel::<()>();

            let h = tokio::spawn(async move {
                // Server 1 accepts initial session and records mic_seq #1
                let sess1 = accept_client_with_capabilities(
                    sock1.clone(),
                    None,
                    "reconn-psk",
                    HostCapabilities {
                        default_codec: VideoCodec::Hevc,
                        supports_av1: false,
                        supports_hevc: true,
                        supports_yuv444: true,
                    },
                    1920,
                    1080,
                    60,
                    20_000,
                )
                .await
                .unwrap();

                let mut rx = vec![0u8; 2048];
                let mut seq1 = 0u32;
                for _ in 0..30 {
                    if let Ok(Ok((hdr, body))) =
                        tokio::time::timeout(Duration::from_millis(150), sess1.recv_packet(&mut rx))
                            .await
                    {
                        if hdr.kind == PacketKind::MicAudioFrame {
                            let ap = AudioFramePacket::decode(&body).unwrap();
                            seq1 = ap.seq;
                            break;
                        } else if hdr.kind == PacketKind::Ping {
                            let _ = sess1.send_packet(PacketKind::Pong, 0, &body).await;
                        }
                    }
                }
                assert!(seq1 >= 1, "Server 1 must receive mic frame before reconnect");

                // Shut down Server 1 and bring up Server 2 on the exact same port!
                drop(sess1);
                drop(sock1);
                let _ = tx_s1_done.send(());

                let sock2 = bind_udp_socket(SocketAddr::new(
                    IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                    port,
                ))
                .await
                .unwrap();
                let sess2 = accept_client_with_capabilities(
                    sock2,
                    None,
                    "reconn-psk",
                    HostCapabilities {
                        default_codec: VideoCodec::Hevc,
                        supports_av1: false,
                        supports_hevc: true,
                        supports_yuv444: true,
                    },
                    1920,
                    1080,
                    60,
                    20_000,
                )
                .await
                .unwrap();

                let mut got_init_rc = false;
                let mut seq2 = 0u32;
                for _ in 0..40 {
                    if let Ok(Ok((hdr, body))) =
                        tokio::time::timeout(Duration::from_millis(150), sess2.recv_packet(&mut rx))
                            .await
                    {
                        if hdr.kind == PacketKind::ControlReconfig {
                            let rc = ControlReconfig::decode(&body).unwrap();
                            if rc.force_keyframe && rc.request_cursor_shape {
                                assert_eq!(rc.ars_mode, 2, "clarity_lock must survive reconnect");
                                assert_eq!(
                                    rc.chroma_mode, SW_CHROMA_YUV444,
                                    "prefer_yuv444 must survive reconnect"
                                );
                                got_init_rc = true;
                            }
                        } else if hdr.kind == PacketKind::MicAudioFrame {
                            let ap = AudioFramePacket::decode(&body).unwrap();
                            seq2 = ap.seq;
                        } else if hdr.kind == PacketKind::Ping {
                            let _ = sess2.send_packet(PacketKind::Pong, 0, &body).await;
                        }
                        if got_init_rc && seq2 > seq1 {
                            break;
                        }
                    }
                }
                assert!(got_init_rc, "Server 2 must receive initial 16B ControlReconfig");
                assert!(
                    seq2 > seq1,
                    "mic_seq must remain strictly monotonic across reconnect ({seq1} -> {seq2})"
                );
            });
            (port, rx_s1_done, h)
        });

        let dl_dir = unique_temp_dir("reconn_dl");
        let _dl_cleanup = TempDirCleanup(dl_dir.clone());
        let dl_c = CString::new(dl_dir.to_string_lossy().as_ref()).unwrap();

        let ctx = Box::new(TestCtx::default());
        let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
        let handle = sw_client_create();
        let host_c = CString::new("127.0.0.1").unwrap();
        let secret_c = CString::new("reconn-psk").unwrap();
        let cfg = SwConnectConfig {
            direct_port: port,
            direct_host_utf8: host_c.as_ptr(),
            secret_utf8: secret_c.as_ptr(),
            clarity_lock: true,
            prefer_yuv444: true,
            enable_auto_reconnect: true,
            connect_timeout_ms: 2000,
            ..SwConnectConfig::default()
        };
        let cbs = SwClientCallbacksEx {
            on_connection_state: Some(on_conn_state),
            ..SwClientCallbacksEx::default()
        };

        unsafe {
            assert_eq!(sw_client_set_download_dir(handle, dl_c.as_ptr()), SW_OK);
            assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);

            // Send speech PCM frame #1 to Server 1
            let speech = vec![3000i16; 480];
            assert_eq!(
                sw_client_send_mic_pcm(handle, 48_000, 1, speech.as_ptr(), speech.len()),
                SW_OK
            );

            // Wait until Server 1 has shut down and Server 2 is bound
            rt.block_on(s1_ready_rx).unwrap();
            std::thread::sleep(Duration::from_millis(60));

            // Trigger immediate manual reconnect (0ms initial backoff)
            assert_eq!(sw_client_reconnect(handle), SW_OK);

            // Wait for RECONNECTING -> CONNECTED transition
            let mut reconnected = false;
            for _ in 0..80 {
                let evs = ctx.conn_events.lock().unwrap();
                if let Some(pos) = evs.iter().position(|e| e.0 == SW_CONN_RECONNECTING) {
                    if evs[pos + 1..].iter().any(|e| e.0 == SW_CONN_CONNECTED) {
                        reconnected = true;
                        break;
                    }
                }
                drop(evs);
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(reconnected, "client must emit RECONNECTING -> CONNECTED");

            let mut diag = SwClientDiagnostics::default();
            assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
            assert!(diag.reconnect_attempts >= 1);
            assert_eq!(diag.connection_state, SW_CONN_CONNECTED);

            // Download dir preserved across reconnect
            let preserved_dl = (&*handle).download_dir.read().unwrap().clone();
            assert_eq!(preserved_dl, fs::canonicalize(&dl_dir).unwrap());

            // Send speech PCM frame #2 to Server 2 -> mic_seq strictly monotonic
            assert_eq!(
                sw_client_send_mic_pcm(handle, 48_000, 1, speech.as_ptr(), speech.len()),
                SW_OK
            );
        }
        rt.block_on(s2_done_handle).unwrap();

        // 3. Verify calling sw_client_disconnect during reconnect backoff exits cleanly in <200ms!
        unsafe {
            // Trigger reconnect against now-closed port so pump enters backoff wait
            (&*handle)
                .saved_config
                .write()
                .unwrap()
                .as_mut()
                .unwrap()
                .connect_timeout = Duration::from_millis(500);
            assert_eq!(sw_client_reconnect(handle), SW_OK);
            std::thread::sleep(Duration::from_millis(60));
            let t0 = Instant::now();
            sw_client_disconnect(handle);
            let elapsed = t0.elapsed();
            assert!(
                elapsed < Duration::from_millis(200),
                "disconnect during reconnect must abort immediately, took {:?}",
                elapsed
            );
            sw_client_destroy(handle);
        }
    }

    #[test]
    fn background_relay_to_direct_sw5u_upgrade_and_failure_isolation() {
        const SECRET: &str = "b26-ffi-upg-psk";
        const HOST_ID: &str = "host-ffi-upg-01";

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (relay_addr, host_direct_addr, host_task, relay_task) = rt.block_on(async {
            let relay_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let relay_addr = relay_sock.local_addr().unwrap();
            // Mini sw-relay that injects realistic 50ms WAN RTT on relayed traffic so loopback
            // direct (<5ms) genuinely satisfies `should_commit_direct_upgrade(relay_rtt, direct_rtt)`.
            let relay_task = tokio::spawn(async move {
                let mut host_map: HashMap<u64, SocketAddr> = HashMap::new();
                let mut routes: HashMap<u64, (SocketAddr, SocketAddr)> = HashMap::new();
                let mut next_tok: u64 = 900;
                let mut buf = vec![0u8; 4096];
                loop {
                    let Ok((n, from)) = relay_sock.recv_from(&mut buf).await else {
                        break;
                    };
                    let raw = &buf[..n];
                    if let Some((tok, payload)) = parse_relay_forward(raw) {
                        if let Some(&(h_addr, c_addr)) = routes.get(&tok) {
                            let target = if from == h_addr { c_addr } else { h_addr };
                            let mut out = Vec::with_capacity(payload.len() + 16);
                            wrap_relay_forward(tok, payload, &mut out);
                            let s = relay_sock.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(30)).await;
                                let _ = s.send_to(&out, target).await;
                            });
                        }
                        continue;
                    }
                    if let Ok(msg) = RelayMessage::decode(raw) {
                        match msg {
                            RelayMessage::HostRegister { host_id_hash, .. } => {
                                host_map.insert(host_id_hash, from);
                                let mut ack = Vec::new();
                                RelayMessage::HostRegisterAck {
                                    observed_ip: [127, 0, 0, 1],
                                    observed_port: from.port(),
                                }
                                .encode(&mut ack);
                                let _ = relay_sock.send_to(&ack, from).await;
                            }
                            RelayMessage::ClientDial { host_id_hash, .. } => {
                                let mut resp = Vec::new();
                                if let Some(&h_addr) = host_map.get(&host_id_hash) {
                                    let tok = next_tok;
                                    next_tok += 1;
                                    routes.insert(tok, (h_addr, from));
                                    RelayMessage::DialResponse {
                                        status: DialStatus::Ok,
                                        route_token: tok,
                                        peer_ip: [0, 0, 0, 0],
                                        peer_port: 0,
                                    }
                                    .encode(&mut resp);
                                } else {
                                    RelayMessage::DialResponse {
                                        status: DialStatus::HostOffline,
                                        route_token: 0,
                                        peer_ip: [0, 0, 0, 0],
                                        peer_port: 0,
                                    }
                                    .encode(&mut resp);
                                }
                                let _ = relay_sock.send_to(&resp, from).await;
                            }
                            _ => {}
                        }
                    }
                }
            });

            let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let host_direct_addr = host_sock.local_addr().unwrap();
            let host_relay_cfg = HostRelayConfig {
                relay_addrs: vec![relay_addr],
                relay_hostnames: Vec::new(),
                host_id: HOST_ID.to_string(),
                secret: SECRET.to_string(),
            };

            let host_sock_clone = host_sock.clone();
            let cfg_clone = host_relay_cfg.clone();
            let host_task = tokio::spawn(async move {
                let s1 = accept_client_with_capabilities(
                    host_sock_clone.clone(),
                    Some(&cfg_clone),
                    SECRET,
                    HostCapabilities::from_codec(VideoCodec::Hevc),
                    1920,
                    1080,
                    60,
                    20_000,
                )
                .await
                .expect("host accept relay session");
                assert_eq!(s1.route_mode(), RouteMode::PublicRelay);

                let mut buf = [0u8; 4096];
                let pending = loop {
                    match tokio::time::timeout(
                        Duration::from_secs(5),
                        s1.recv_packet_host_dual_stack(&mut buf, Some(&cfg_clone), None),
                    )
                    .await
                    .expect("host recv timeout waiting for SW5U upgrade")
                    .expect("host recv")
                    {
                        HostRecvEvent::Packet(hdr, body) => {
                            if hdr.kind == PacketKind::Ping {
                                let _ = s1.send_packet(PacketKind::Pong, 0, &body).await;
                            }
                        }
                        HostRecvEvent::NewHandshake(p) => break p,
                    }
                };
                assert_eq!(pending.route_mode(), RouteMode::DirectLan);

                let s2 = complete_pending_host_handshake_with_capabilities(
                    host_sock_clone,
                    pending,
                    SECRET,
                    HostCapabilities::from_codec(VideoCodec::Hevc),
                    1920,
                    1080,
                    60,
                    20_000,
                )
                .await
                .expect("complete direct upgrade");
                assert_eq!(s2.route_mode(), RouteMode::DirectLan);

                // Answer pings on upgraded direct session
                for _ in 0..10 {
                    if let Ok(Ok((hdr, body))) =
                        tokio::time::timeout(Duration::from_millis(120), s2.recv_packet(&mut buf))
                            .await
                    {
                        if hdr.kind == PacketKind::Ping {
                            let _ = s2.send_packet(PacketKind::Pong, 0, &body).await;
                            break;
                        }
                    }
                }
            });

            tokio::time::sleep(Duration::from_millis(80)).await;
            (relay_addr, host_direct_addr, host_task, relay_task)
        });

        let ctx = Box::new(TestCtx::default());
        let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
        let handle = sw_client_create();
        unsafe {
            let client = &*handle;
            client
                .test_overrides
                .upgrade_initial_delay_ms
                .store(120, Ordering::Relaxed);
            client
                .test_overrides
                .upgrade_backoff_ms
                .store(120, Ordering::Relaxed);
        }

        // Start via relay only (unreachable direct dummy at initial connect), then inject real
        // direct hint to simulate initial relay fallback followed by background SW5U upgrade!
        let relay_c = CString::new(relay_addr.to_string()).unwrap();
        let host_id_c = CString::new(HOST_ID).unwrap();
        let secret_c = CString::new(SECRET).unwrap();
        let unreachable_c = CString::new("127.0.0.1:1").unwrap();
        let cbs = SwClientCallbacksEx {
            on_connection_state: Some(on_conn_state),
            ..SwClientCallbacksEx::default()
        };

        unsafe {
            let cfg = SwConnectConfig {
                direct_port: 1,
                direct_host_utf8: unreachable_c.as_ptr(),
                relay_csv_utf8: relay_c.as_ptr(),
                host_id_utf8: host_id_c.as_ptr(),
                secret_utf8: secret_c.as_ptr(),
                enable_relay_upgrade: true,
                force_relay_only: false,
                connect_timeout_ms: 4000,
                ..SwConnectConfig::default()
            };
            assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);

            // Initial connection must be PublicRelay
            let mut diag = SwClientDiagnostics::default();
            assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
            assert_eq!(diag.route_mode, SW_ROUTE_PUBLIC_RELAY);
            assert_eq!(diag.relay_upgrade_count, 0);

            // First probe against unreachable 127.0.0.1:1 must fail silently with ZERO disruption!
            std::thread::sleep(Duration::from_millis(280));
            assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
            assert_eq!(diag.connection_state, SW_CONN_CONNECTED);
            assert_eq!(diag.route_mode, SW_ROUTE_PUBLIC_RELAY);
            assert_eq!(diag.relay_upgrade_count, 0);

            // Second probe against REAL host_direct_addr with WRONG PSK must also fail silently
            // with ZERO host preemption and ZERO relay disruption!
            {
                let client = &*handle;
                let mut sc = client.saved_config.write().unwrap();
                let cfg_mut = sc.as_mut().unwrap();
                cfg_mut.raw_direct = vec![host_direct_addr.to_string()];
                cfg_mut.secret = "wrong-psk-upgrade-probe".to_string();
            }
            std::thread::sleep(Duration::from_millis(320));
            assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
            assert_eq!(diag.connection_state, SW_CONN_CONNECTED);
            assert_eq!(diag.route_mode, SW_ROUTE_PUBLIC_RELAY);
            assert_eq!(diag.relay_upgrade_count, 0);

            // Restore valid PSK -> background SW5U probe upgrades seamlessly to DirectLan!
            {
                let client = &*handle;
                let mut sc = client.saved_config.write().unwrap();
                sc.as_mut().unwrap().secret = SECRET.to_string();
            }

            let mut upgraded = false;
            for _ in 0..80 {
                assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
                if diag.route_mode == SW_ROUTE_DIRECT_LAN && diag.relay_upgrade_count >= 1 {
                    upgraded = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(
                upgraded,
                "expected seamless SW5U upgrade to DirectLan, got route={} count={}",
                diag.route_mode, diag.relay_upgrade_count
            );

            let events = ctx.conn_events.lock().unwrap().clone();
            assert!(
                events.iter().any(|&(st, rt, rsn)| {
                    st == SW_CONN_CONNECTED
                        && rt == SW_ROUTE_DIRECT_LAN
                        && rsn == SW_CONN_REASON_RELAY_UPGRADED
                }),
                "must fire SW_CONN_REASON_RELAY_UPGRADED, got {:?}",
                events
            );

            sw_client_destroy(handle);
        }

        rt.block_on(host_task).unwrap();
        relay_task.abort();
    }

    #[test]
    fn clipboard_image_png_bidirectional_and_limits() {
        let mut client_png = Vec::with_capacity(3200);
        client_png.extend_from_slice(&PNG_MAGIC);
        client_png.resize(3200, 0x42);

        let mut host_png = Vec::with_capacity(2800);
        host_png.extend_from_slice(&PNG_MAGIC);
        host_png.resize(2800, 0x77);

        let host_png_tx = host_png.clone();
        let expected_client_png = client_png.clone();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (port, server_handle) = rt.block_on(async move {
            let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let port = sock.local_addr().unwrap().port();
            let h = tokio::spawn(async move {
                let sess = accept_client(sock, VideoCodec::Hevc, 1920, 1080, 60, 20_000)
                    .await
                    .unwrap();

                // 1. Send PNG chunks Host -> Client
                let chunks = split_clipboard_image(99, &host_png_tx).unwrap();
                let mut cbuf = Vec::new();
                for c in chunks {
                    cbuf.clear();
                    c.encode(&mut cbuf);
                    sess.send_packet(PacketKind::ClipboardImage, 0, &cbuf)
                        .await
                        .unwrap();
                }

                // 2. Receive PNG chunks Client -> Host and reassemble
                let mut asm = ClipboardImageAssembler::new();
                let mut rx = vec![0u8; 4096];
                let mut got_png = None;
                for _ in 0..40 {
                    if let Ok(Ok((hdr, body))) =
                        tokio::time::timeout(Duration::from_millis(200), sess.recv_packet(&mut rx))
                            .await
                    {
                        if hdr.kind == PacketKind::ClipboardImage {
                            let chunk = ClipboardImageChunk::decode(&body).unwrap();
                            if let Ok(Some(done)) = asm.push_chunk(&chunk) {
                                got_png = Some(done.png_bytes);
                                break;
                            }
                        }
                    }
                }
                assert_eq!(got_png, Some(expected_client_png));
            });
            (port, h)
        });

        let ctx = Box::new(TestCtx::default());
        let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
        let handle = sw_client_create();
        let host_c = CString::new("127.0.0.1").unwrap();
        let cfg = SwConnectConfig {
            direct_port: port,
            direct_host_utf8: host_c.as_ptr(),
            ..SwConnectConfig::default()
        };
        let cbs = SwClientCallbacksEx {
            on_clipboard_image_png: Some(on_clip_img),
            ..SwClientCallbacksEx::default()
        };

        unsafe {
            assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);

            // Reject non-PNG magic (-6) and > 4 MiB (-5)
            let bad_magic = [0x01u8; 32];
            assert_eq!(
                sw_client_send_clipboard_image_png(handle, bad_magic.as_ptr(), bad_magic.len()),
                SW_ERR_INVALID_FORMAT
            );
            assert_eq!(
                sw_client_send_clipboard_image_png(
                    handle,
                    client_png.as_ptr(),
                    CLIPBOARD_IMAGE_MAX_BYTES + 1
                ),
                SW_ERR_TOO_LARGE
            );

            // Valid PNG Client -> Host
            assert_eq!(
                sw_client_send_clipboard_image_png(handle, client_png.as_ptr(), client_png.len()),
                SW_OK
            );

            // Wait for Host -> Client PNG callback
            for _ in 0..50 {
                if !ctx.clip_images.lock().unwrap().is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let rx_imgs = ctx.clip_images.lock().unwrap().clone();
            assert_eq!(rx_imgs.len(), 1);
            assert_eq!(rx_imgs[0], host_png);

            sw_client_destroy(handle);
        }
        rt.block_on(server_handle).unwrap();
    }

    #[test]
    fn file_transfer_upload_download_cancel_and_path_traversal_guards() {
        let work_dir = unique_temp_dir("ft_work");
        let _work_cleanup = TempDirCleanup(work_dir.clone());
        let dl_dir = work_dir.join("downloads");
        let host_rx_dir = work_dir.join("host_rx");
        let host_tx_dir = work_dir.join("host_tx");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&host_rx_dir).unwrap();
        fs::create_dir_all(&host_tx_dir).unwrap();

        // Prepare upload file, download file, and cancel-in-flight partial download
        let up_file = work_dir.join("client_upload.txt");
        let up_bytes: Vec<u8> = (0..6000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&up_file, &up_bytes).unwrap();

        let dn_file = host_tx_dir.join("host_download.bin");
        let dn_bytes: Vec<u8> = (0..5000u32).map(|i| ((i * 7) % 251) as u8).collect();
        fs::write(&dn_file, &dn_bytes).unwrap();

        let handle = sw_client_create();

        // 1. Path traversal & invalid path guards
        unsafe {
            let rel_c = CString::new("relative/downloads").unwrap();
            let trav_c = CString::new(format!("{}/../escape", dl_dir.display())).unwrap();
            let missing_c =
                CString::new(work_dir.join("does_not_exist.bin").to_string_lossy().as_ref())
                    .unwrap();
            assert_eq!(sw_client_set_download_dir(handle, rel_c.as_ptr()), SW_ERR_PATH_REJECTED);
            assert_eq!(sw_client_set_download_dir(handle, trav_c.as_ptr()), SW_ERR_PATH_REJECTED);
            assert_eq!(sw_client_send_file(handle, trav_c.as_ptr()), SW_ERR_PATH_REJECTED);
            assert_eq!(sw_client_send_file(handle, missing_c.as_ptr()), SW_ERR_PATH_REJECTED);

            let dl_c = CString::new(dl_dir.to_string_lossy().as_ref()).unwrap();
            assert_eq!(sw_client_set_download_dir(handle, dl_c.as_ptr()), SW_OK);
        }

        // 2. Full bidirectional upload + download + PullClipboardFiles + Cancel (.swpart cleanup)
        let host_rx_dir_clone = host_rx_dir.clone();
        let dn_file_clone = dn_file.clone();
        let up_bytes_expected = up_bytes.clone();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (port, cancel_ready_rx, server_handle) = rt.block_on(async move {
            let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let port = sock.local_addr().unwrap().port();
            let (tx_cancel_ready, rx_cancel_ready) = tokio::sync::oneshot::channel::<()>();
            let mut tx_cancel_ready = Some(tx_cancel_ready);

            let h = tokio::spawn(async move {
                let sess = accept_client(sock, VideoCodec::Hevc, 1920, 1080, 60, 20_000)
                    .await
                    .unwrap();
                let mut host_rx = FileReceiver::new(host_rx_dir_clone.clone());
                let mut host_tx = FileSender::new(TransferDirection::HostToClient, "client");
                let mut rx = vec![0u8; 4096];
                let mut upload_done = false;
                let mut got_pull_action = false;
                let mut started_download = false;
                let mut download_done = false;
                let mut sent_cancel_offer = false;
                let mut got_cancel_from_client = false;

                let deadline = Instant::now() + Duration::from_secs(8);
                while Instant::now() < deadline && !got_cancel_from_client {
                    let step = host_tx.poll_outbound(Instant::now(), RouteMode::DirectLan, 5, false);
                    if !step.packets.is_empty() {
                        send_ft_packets(&sess, &step.packets).await;
                    }

                    if let Ok(Ok((hdr, body))) =
                        tokio::time::timeout(Duration::from_millis(15), sess.recv_packet(&mut rx))
                            .await
                    {
                        match hdr.kind {
                            PacketKind::SystemAction => {
                                if body.first()
                                    == Some(&(RemoteSystemAction::PullClipboardFiles as u8))
                                {
                                    got_pull_action = true;
                                    if !started_download {
                                        started_download = true;
                                        let s = host_tx.enqueue_files(vec![dn_file_clone.clone()]);
                                        if !s.packets.is_empty() {
                                            send_ft_packets(&sess, &s.packets).await;
                                        }
                                    }
                                }
                            }
                            PacketKind::FileTransfer => {
                                let pkt = FileTransferPacket::decode(&body).unwrap();
                                match &pkt {
                                    FileTransferPacket::Offer { transfer_id, .. }
                                    | FileTransferPacket::Chunk { transfer_id, .. }
                                        if !is_host_originated(*transfer_id) =>
                                    {
                                        let out = host_rx.handle_packet(pkt);
                                        if !out.packets.is_empty() {
                                            send_ft_packets(&sess, &out.packets).await;
                                        }
                                        if let Some(FileReceiverEvent::Completed {
                                            saved_path,
                                            ..
                                        }) = out.event
                                        {
                                            assert_eq!(
                                                fs::read(&saved_path).unwrap(),
                                                up_bytes_expected
                                            );
                                            upload_done = true;
                                        }
                                    }
                                    FileTransferPacket::Ack {
                                        transfer_id,
                                        status,
                                        ..
                                    } if is_host_originated(*transfer_id) => {
                                        let tid = *transfer_id;
                                        let st = *status;
                                        let s = host_tx.on_packet(pkt, Instant::now(), 5);
                                        if !s.packets.is_empty() {
                                            send_ft_packets(&sess, &s.packets).await;
                                        }
                                        if st == FileTransferStatus::Complete {
                                            download_done = true;
                                        }
                                        // Once partial download Offer (tid 0x8000_0099) is Accepted,
                                        // send chunk 0 only (creating `.swpart` on client) and signal cancel!
                                        if tid == (TRANSFER_ID_HOST_BIT | 0x99)
                                            && st == FileTransferStatus::Accept
                                        {
                                            let chunk0 = FileTransferPacket::Chunk {
                                                transfer_id: tid,
                                                chunk_idx: 0,
                                                data: vec![0xAAu8; 1024],
                                            };
                                            send_ft_packets(&sess, &[chunk0]).await;
                                        }
                                    }
                                    FileTransferPacket::Cancel { transfer_id }
                                        if *transfer_id == (TRANSFER_ID_HOST_BIT | 0x99) =>
                                    {
                                        got_cancel_from_client = true;
                                    }
                                    _ => {}
                                }
                            }
                            _ => {}
                        }
                    }

                    if upload_done && download_done && !sent_cancel_offer {
                        sent_cancel_offer = true;
                        // Offer a 4-chunk file that will be cancelled mid-flight
                        let partial_offer = FileTransferPacket::Offer {
                            transfer_id: TRANSFER_ID_HOST_BIT | 0x99,
                            total_size: 4096,
                            chunk_size: 1024,
                            total_chunks: 4,
                            sha256: [0x11; 32],
                            file_name: "will_cancel.bin".to_string(),
                        };
                        send_ft_packets(&sess, &[partial_offer]).await;
                        if let Some(tx) = tx_cancel_ready.take() {
                            let _ = tx.send(());
                        }
                    }
                }
                assert!(upload_done, "upload must complete");
                assert!(got_pull_action, "PullClipboardFiles action(9) must arrive");
                assert!(download_done, "download must complete");
                assert!(got_cancel_from_client, "host must receive Cancel packet");
            });
            (port, rx_cancel_ready, h)
        });

        let ctx = Box::new(TestCtx::default());
        let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
        let host_c = CString::new("127.0.0.1").unwrap();
        let cfg = SwConnectConfig {
            direct_port: port,
            direct_host_utf8: host_c.as_ptr(),
            ..SwConnectConfig::default()
        };
        let cbs = SwClientCallbacksEx {
            on_file_transfer_progress: Some(on_ft_progress),
            ..SwClientCallbacksEx::default()
        };

        unsafe {
            assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);

            // Start upload + pull clipboard files
            let up_c = CString::new(up_file.to_string_lossy().as_ref()).unwrap();
            assert_eq!(sw_client_send_file(handle, up_c.as_ptr()), SW_OK);
            assert_eq!(sw_client_pull_clipboard_files(handle), SW_OK);

            // Wait until partial transfer Offer is sent and `.swpart` is created on disk
            rt.block_on(cancel_ready_rx).unwrap();
            let mut saw_swpart = false;
            for _ in 0..40 {
                if fs::read_dir(&dl_dir)
                    .unwrap()
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy().ends_with(".swpart"))
                {
                    saw_swpart = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(saw_swpart, "partial download must create .swpart before cancel");

            // Cancel mid-flight -> immediately sends Cancel, closes handle, deletes .swpart!
            assert_eq!(sw_client_cancel_file_transfer(handle), SW_OK);
            for _ in 0..40 {
                let any_part = fs::read_dir(&dl_dir)
                    .unwrap()
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy().ends_with(".swpart"));
                if !any_part {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                !fs::read_dir(&dl_dir)
                    .unwrap()
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy().ends_with(".swpart")),
                ".swpart file must be immediately cleaned up on cancel"
            );

            // Verify downloaded file content matches byte-for-byte
            let saved_dn = dl_dir.join("host_download.bin");
            assert_eq!(fs::read(&saved_dn).unwrap(), dn_bytes);

            // Verify progress callbacks observed upload complete, download complete, and cancel
            let evs = ctx.ft_events.lock().unwrap().clone();
            assert!(
                evs.iter()
                    .any(|e| e.1 == SW_FT_DIR_UPLOAD && e.2 == SW_FT_STATE_COMPLETED),
                "missing upload COMPLETED callback: {:?}",
                evs
            );
            assert!(
                evs.iter()
                    .any(|e| e.1 == SW_FT_DIR_DOWNLOAD && e.2 == SW_FT_STATE_COMPLETED),
                "missing download COMPLETED callback: {:?}",
                evs
            );
            assert!(
                evs.iter()
                    .any(|e| e.1 == SW_FT_DIR_DOWNLOAD && e.2 == SW_FT_STATE_CANCELLED),
                "missing download CANCELLED callback: {:?}",
                evs
            );

            sw_client_destroy(handle);
        }
        rt.block_on(server_handle).unwrap();
    }

    #[test]
    fn mic_pcm_dtx_silence_suppression_adpcm_and_monotonic_seq() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (port, server_handle) = rt.block_on(async {
            let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let port = sock.local_addr().unwrap().port();
            let h = tokio::spawn(async move {
                let sess = accept_client(sock, VideoCodec::Hevc, 1920, 1080, 60, 20_000)
                    .await
                    .unwrap();
                let mut rx = vec![0u8; 2048];
                let mut received: Vec<AudioFramePacket> = Vec::new();
                let deadline = Instant::now() + Duration::from_millis(900);
                while Instant::now() < deadline && received.len() < 2 {
                    if let Ok(Ok((hdr, body))) =
                        tokio::time::timeout(Duration::from_millis(120), sess.recv_packet(&mut rx))
                            .await
                    {
                        if hdr.kind == PacketKind::MicAudioFrame {
                            assert_eq!(body.len(), 256, "10ms mono IMA-ADPCM frame must be 256B");
                            let pkt = AudioFramePacket::decode(&body).unwrap();
                            assert_eq!(pkt.sample_rate, 48_000);
                            assert_eq!(pkt.channels, 1);
                            assert_eq!(pkt.codec, AudioCodec::ImaAdpcm);
                            assert_eq!(pkt.samples_per_channel, 480);
                            let pcm =
                                decode_ima_adpcm(&pkt.payload, pkt.channels, pkt.samples_per_channel)
                                    .unwrap();
                            assert_eq!(pcm.len(), 480);
                            received.push(pkt);
                        }
                    }
                }
                assert_eq!(
                    received.len(),
                    2,
                    "only 2 speech frames (1 mono + 1 stereo downmixed) should transmit; silence frames must be suppressed"
                );
                assert_eq!(received[0].seq, 1);
                assert_eq!(received[1].seq, 2);
            });
            (port, h)
        });

        let handle = sw_client_create();
        let host_c = CString::new("127.0.0.1").unwrap();
        let cfg = SwConnectConfig {
            direct_port: port,
            direct_host_utf8: host_c.as_ptr(),
            ..SwConnectConfig::default()
        };

        unsafe {
            assert_eq!(
                sw_client_connect_ex(handle, &cfg, std::ptr::null(), std::ptr::null_mut()),
                SW_OK
            );

            // Reject invalid sample rates, channels, odd stereo count, or > 96_000 cap
            let dummy = [1000i16; 480];
            assert_eq!(
                sw_client_send_mic_pcm(handle, 44_100, 1, dummy.as_ptr(), 480),
                SW_ERR_INVALID_FORMAT
            );
            assert_eq!(
                sw_client_send_mic_pcm(handle, 48_000, 3, dummy.as_ptr(), 480),
                SW_ERR_INVALID_FORMAT
            );
            assert_eq!(
                sw_client_send_mic_pcm(handle, 48_000, 2, dummy.as_ptr(), 479),
                SW_ERR_INVALID_ARG
            );
            assert_eq!(
                sw_client_send_mic_pcm(handle, 48_000, 1, dummy.as_ptr(), 96_001),
                SW_ERR_INVALID_ARG
            );

            // 1. Pure silence frames -> DTX suppresses completely (0 packets sent, returns SW_OK)
            let silence = [0i16; 480];
            for _ in 0..5 {
                assert_eq!(
                    sw_client_send_mic_pcm(handle, 48_000, 1, silence.as_ptr(), silence.len()),
                    SW_OK
                );
            }

            // 2. Mono speech frame (seq = 1)
            let mono_speech: Vec<i16> = (0..480)
                .map(|i| (((i as f64) * 0.1).sin() * 6000.0) as i16)
                .collect();
            assert_eq!(
                sw_client_send_mic_pcm(handle, 48_000, 1, mono_speech.as_ptr(), mono_speech.len()),
                SW_OK
            );

            // 3. Stereo speech frame downmixed to mono (seq = 2)
            let mut stereo_speech = Vec::with_capacity(960);
            for i in 0..480 {
                let s = (((i as f64) * 0.15).sin() * 8000.0) as i16;
                stereo_speech.push(s);
                stereo_speech.push(s);
            }
            assert_eq!(
                sw_client_send_mic_pcm(
                    handle,
                    48_000,
                    2,
                    stereo_speech.as_ptr(),
                    stereo_speech.len()
                ),
                SW_OK
            );

            rt.block_on(server_handle).unwrap();
            sw_client_destroy(handle);
        }
    }

    #[test]
    fn disconnect_and_destroy_no_uaf_no_deadlock_on_reentrant_callback() {
        struct ReentrantCtx {
            handle_ptr: AtomicU64,
            after_disconnect_flag: AtomicBool,
            callbacks_seen: AtomicUsize,
            callbacks_after_disconnect: AtomicUsize,
            reentrant_disconnect_triggered: AtomicBool,
        }

        unsafe extern "C" fn reentrant_on_video(
            ud: *mut c_void,
            _fid: u32,
            _codec: u8,
            _flags: u16,
            _w: u16,
            _h: u16,
            _ts: u64,
            _data: *const u8,
            _len: usize,
        ) {
            let ctx = &*(ud as *const ReentrantCtx);
            let n = ctx.callbacks_seen.fetch_add(1, Ordering::SeqCst);
            if ctx.after_disconnect_flag.load(Ordering::SeqCst) {
                ctx.callbacks_after_disconnect
                    .fetch_add(1, Ordering::SeqCst);
            }
            if n == 2 && !ctx.reentrant_disconnect_triggered.swap(true, Ordering::SeqCst) {
                let h = ctx.handle_ptr.load(Ordering::SeqCst) as *mut SwClientHandle;
                // Reentrant call from inside pump callback thread MUST NOT deadlock!
                sw_client_disconnect(h);
            }
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (port, server_handle) = rt.block_on(async {
            let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let port = sock.local_addr().unwrap().port();
            let h = tokio::spawn(async move {
                let sess = accept_client(sock, VideoCodec::Hevc, 1280, 720, 60, 10_000)
                    .await
                    .unwrap();
                let payload = vec![0x99u8; 2048];
                for fid in 1..=40 {
                    let _ = sess
                        .send_video_frame(
                            fid,
                            VideoCodec::Hevc,
                            frame_flags::KEYFRAME,
                            1280,
                            720,
                            now_us(),
                            &payload,
                            100,
                        )
                        .await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            (port, h)
        });

        let handle = sw_client_create();
        let ctx = Box::new(ReentrantCtx {
            handle_ptr: AtomicU64::new(handle as usize as u64),
            after_disconnect_flag: AtomicBool::new(false),
            callbacks_seen: AtomicUsize::new(0),
            callbacks_after_disconnect: AtomicUsize::new(0),
            reentrant_disconnect_triggered: AtomicBool::new(false),
        });
        let ctx_ptr = &*ctx as *const ReentrantCtx as *mut c_void;
        let host_c = CString::new("127.0.0.1").unwrap();
        let cfg = SwConnectConfig {
            direct_port: port,
            direct_host_utf8: host_c.as_ptr(),
            ..SwConnectConfig::default()
        };
        let cbs = SwClientCallbacksEx {
            on_video_frame: Some(reentrant_on_video),
            ..SwClientCallbacksEx::default()
        };

        unsafe {
            assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);
            for _ in 0..50 {
                if ctx.reentrant_disconnect_triggered.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            assert!(
                ctx.reentrant_disconnect_triggered.load(Ordering::SeqCst),
                "reentrant callback should have fired and called sw_client_disconnect without deadlock"
            );

            // Outer disconnect awaits full pump termination; zero callbacks may fire afterwards!
            sw_client_disconnect(handle);
            ctx.after_disconnect_flag.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(150));
            assert_eq!(
                ctx.callbacks_after_disconnect.load(Ordering::SeqCst),
                0,
                "zero callbacks permitted after sw_client_disconnect returns (no UAF)"
            );
            sw_client_destroy(handle);
        }
        rt.block_on(server_handle).unwrap();
    }

    #[test]
    fn passive_stall_timeout_triggers_auto_reconnect() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (port, server_handle) = rt.block_on(async {
            let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let port = sock.local_addr().unwrap().port();
            let h = tokio::spawn(async move {
                // Accept connection #1, then go silent (never send Pong) to trigger passive stall!
                let sess1 = accept_client(sock.clone(), VideoCodec::Hevc, 1280, 720, 60, 10_000)
                    .await
                    .unwrap();
                let mut rx = vec![0u8; 2048];
                let _ = tokio::time::timeout(Duration::from_millis(80), sess1.recv_packet(&mut rx))
                    .await;
                drop(sess1);

                // Accept reconnected session #2 on same socket
                let sess2 = accept_client(sock, VideoCodec::Hevc, 1280, 720, 60, 10_000)
                    .await
                    .unwrap();
                let _ = tokio::time::timeout(Duration::from_millis(200), sess2.recv_packet(&mut rx))
                    .await;
            });
            (port, h)
        });

        let ctx = Box::new(TestCtx::default());
        let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
        let handle = sw_client_create();
        unsafe {
            (&*handle)
                .test_overrides
                .stall_timeout_ms
                .store(150, Ordering::Relaxed);
        }
        let host_c = CString::new("127.0.0.1").unwrap();
        let cfg = SwConnectConfig {
            direct_port: port,
            direct_host_utf8: host_c.as_ptr(),
            enable_auto_reconnect: true,
            connect_timeout_ms: 2000,
            ..SwConnectConfig::default()
        };
        let cbs = SwClientCallbacksEx {
            on_connection_state: Some(on_conn_state),
            ..SwClientCallbacksEx::default()
        };

        unsafe {
            assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);

            let mut recovered = false;
            for _ in 0..80 {
                let evs = ctx.conn_events.lock().unwrap();
                if let Some(pos) = evs
                    .iter()
                    .position(|&(st, _, rsn)| st == SW_CONN_RECONNECTING && rsn == SW_CONN_REASON_STALL_TIMEOUT)
                {
                    if evs[pos + 1..].iter().any(|&(st, _, _)| st == SW_CONN_CONNECTED) {
                        recovered = true;
                        break;
                    }
                }
                drop(evs);
                std::thread::sleep(Duration::from_millis(40));
            }
            assert!(
                recovered,
                "passive stall must emit RECONNECTING(STALL_TIMEOUT) -> CONNECTED, got {:?}",
                ctx.conn_events.lock().unwrap()
            );
            sw_client_destroy(handle);
        }
        rt.block_on(server_handle).unwrap();
    }

    #[test]
    fn abort_on_drop_cancels_child_task_on_drop_and_parent_abort() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            // 1. Dropping AbortOnDrop directly aborts the held child task immediately.
            let child1_dropped = Arc::new(AtomicBool::new(false));
            let (tx1, rx1) = tokio::sync::oneshot::channel();
            {
                let mut guard: AbortOnDrop<()> = AbortOnDrop::none();
                let flag = child1_dropped.clone();
                guard.replace(tokio::spawn(async move {
                    let _df = DropFlag(flag);
                    let _ = tx1.send(());
                    std::future::pending::<()>().await;
                }));
                rx1.await.unwrap();
                assert!(!child1_dropped.load(Ordering::SeqCst));
            }
            for _ in 0..50 {
                if child1_dropped.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                child1_dropped.load(Ordering::SeqCst),
                "AbortOnDrop::drop must abort held child task immediately"
            );

            // 2. When a parent task owning AbortOnDrop is cancelled via `parent.abort()`,
            //    the nested child task (e.g. SW5U probe) MUST also be aborted, never detached!
            let child2_dropped = Arc::new(AtomicBool::new(false));
            let (tx2, rx2) = tokio::sync::oneshot::channel();
            let child2_flag = child2_dropped.clone();
            let parent_jh = tokio::spawn(async move {
                let mut upgrade_guard: AbortOnDrop<()> = AbortOnDrop::none();
                upgrade_guard.replace(tokio::spawn(async move {
                    let _df = DropFlag(child2_flag);
                    let _ = tx2.send(());
                    std::future::pending::<()>().await;
                }));
                std::future::pending::<()>().await;
            });
            rx2.await.unwrap();
            assert!(!child2_dropped.load(Ordering::SeqCst));

            parent_jh.abort();
            let _ = parent_jh.await;

            for _ in 0..50 {
                if child2_dropped.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                child2_dropped.load(Ordering::SeqCst),
                "aborting parent pump task must unwind AbortOnDrop and abort nested upgrade task"
            );

            // 3. replace() aborts the previously held handle, and abort_now() cancels cleanly.
            let old_dropped = Arc::new(AtomicBool::new(false));
            let new_dropped = Arc::new(AtomicBool::new(false));
            let (tx_old, rx_old) = tokio::sync::oneshot::channel();
            let (tx_new, rx_new) = tokio::sync::oneshot::channel();
            let mut guard: AbortOnDrop<()> = AbortOnDrop::none();
            let f_old = old_dropped.clone();
            guard.replace(tokio::spawn(async move {
                let _df = DropFlag(f_old);
                let _ = tx_old.send(());
                std::future::pending::<()>().await;
            }));
            rx_old.await.unwrap();

            let f_new = new_dropped.clone();
            guard.replace(tokio::spawn(async move {
                let _df = DropFlag(f_new);
                let _ = tx_new.send(());
                std::future::pending::<()>().await;
            }));
            rx_new.await.unwrap();

            for _ in 0..50 {
                if old_dropped.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(old_dropped.load(Ordering::SeqCst), "replace() must abort previous task");
            assert!(!new_dropped.load(Ordering::SeqCst));

            guard.abort_now().await;
            assert!(guard.is_none());
            assert!(new_dropped.load(Ordering::SeqCst), "abort_now() must abort & await task");
        });
    }

    #[test]
    fn connecting_and_connected_reentrant_and_concurrent_disconnect_zero_uaf() {
        // --- Subcase A: Reentrant sw_client_disconnect inside SW_CONN_CONNECTING aborts handshake immediately ---
        struct ConnectingCancelCtx {
            handle_ptr: AtomicU64,
            events: Mutex<Vec<(u8, u8, i32)>>,
        }
        unsafe extern "C" fn cancel_in_connecting_cb(
            ud: *mut c_void,
            state: u8,
            route_mode: u8,
            reason_code: i32,
        ) {
            let ctx = &*(ud as *const ConnectingCancelCtx);
            ctx.events.lock().unwrap().push((state, route_mode, reason_code));
            if state == SW_CONN_CONNECTING {
                let h = ctx.handle_ptr.load(Ordering::SeqCst) as *mut SwClientHandle;
                sw_client_disconnect(h);
            }
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        // Bind a silent UDP socket that never replies so handshake would otherwise block for 5000ms.
        let silent_sock = rt.block_on(bind_udp_socket("127.0.0.1:0".parse().unwrap())).unwrap();
        let silent_port = silent_sock.local_addr().unwrap().port();

        let handle_a = sw_client_create();
        let ctx_a = Box::new(ConnectingCancelCtx {
            handle_ptr: AtomicU64::new(handle_a as usize as u64),
            events: Mutex::new(Vec::new()),
        });
        let host_c = CString::new("127.0.0.1").unwrap();
        let cfg_a = SwConnectConfig {
            direct_port: silent_port,
            direct_host_utf8: host_c.as_ptr(),
            connect_timeout_ms: 5000,
            ..SwConnectConfig::default()
        };
        let cbs_a = SwClientCallbacksEx {
            on_connection_state: Some(cancel_in_connecting_cb),
            ..SwClientCallbacksEx::default()
        };
        unsafe {
            let t0 = Instant::now();
            let rc = sw_client_connect_ex(
                handle_a,
                &cfg_a,
                &cbs_a,
                &*ctx_a as *const ConnectingCancelCtx as *mut c_void,
            );
            let elapsed = t0.elapsed();
            assert_eq!(
                rc, SW_ERR_CONNECT_FAILED,
                "reentrant disconnect inside SW_CONN_CONNECTING must abort handshake"
            );
            assert!(
                elapsed < Duration::from_millis(1000),
                "aborted handshake must return immediately, took {:?}",
                elapsed
            );
            let evs = ctx_a.events.lock().unwrap().clone();
            assert_eq!(
                evs,
                vec![
                    (SW_CONN_CONNECTING, SW_ROUTE_DIRECT_LAN, SW_CONN_REASON_NORMAL),
                    (SW_CONN_DISCONNECTED, SW_ROUTE_DIRECT_LAN, SW_CONN_REASON_NORMAL),
                ]
            );
            assert!((&*handle_a).lifecycle.lock().unwrap().pump_task.is_none());
            sw_client_destroy(handle_a);
        }
        drop(silent_sock);

        // --- Subcase B: Reentrant sw_client_disconnect inside SW_CONN_CONNECTED leaves zero orphan pump ---
        struct ConnectedCancelCtx {
            handle_ptr: AtomicU64,
            events: Mutex<Vec<(u8, u8, i32)>>,
            video_seen: AtomicUsize,
        }
        unsafe extern "C" fn cancel_in_connected_cb(
            ud: *mut c_void,
            state: u8,
            route_mode: u8,
            reason_code: i32,
        ) {
            let ctx = &*(ud as *const ConnectedCancelCtx);
            ctx.events.lock().unwrap().push((state, route_mode, reason_code));
            if state == SW_CONN_CONNECTED {
                let h = ctx.handle_ptr.load(Ordering::SeqCst) as *mut SwClientHandle;
                sw_client_disconnect(h);
            }
        }
        unsafe extern "C" fn count_video_cb(
            ud: *mut c_void,
            _fid: u32,
            _codec: u8,
            _flags: u16,
            _w: u16,
            _h: u16,
            _ts: u64,
            _data: *const u8,
            _len: usize,
        ) {
            let ctx = &*(ud as *const ConnectedCancelCtx);
            ctx.video_seen.fetch_add(1, Ordering::SeqCst);
        }

        let (port_b, srv_b) = rt.block_on(async {
            let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
            let port = sock.local_addr().unwrap().port();
            let h = tokio::spawn(async move {
                let sess = accept_client(sock, VideoCodec::Hevc, 1280, 720, 60, 10_000)
                    .await
                    .unwrap();
                let payload = vec![0x42u8; 1024];
                for fid in 1..=10 {
                    let _ = sess
                        .send_video_frame(
                            fid,
                            VideoCodec::Hevc,
                            frame_flags::KEYFRAME,
                            1280,
                            720,
                            now_us(),
                            &payload,
                            100,
                        )
                        .await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            (port, h)
        });

        let handle_b = sw_client_create();
        let ctx_b = Box::new(ConnectedCancelCtx {
            handle_ptr: AtomicU64::new(handle_b as usize as u64),
            events: Mutex::new(Vec::new()),
            video_seen: AtomicUsize::new(0),
        });
        let cfg_b = SwConnectConfig {
            direct_port: port_b,
            direct_host_utf8: host_c.as_ptr(),
            ..SwConnectConfig::default()
        };
        let cbs_b = SwClientCallbacksEx {
            on_video_frame: Some(count_video_cb),
            on_connection_state: Some(cancel_in_connected_cb),
            ..SwClientCallbacksEx::default()
        };
        unsafe {
            assert_eq!(
                sw_client_connect_ex(
                    handle_b,
                    &cfg_b,
                    &cbs_b,
                    &*ctx_b as *const ConnectedCancelCtx as *mut c_void,
                ),
                SW_OK
            );
            assert!(
                (&*handle_b).lifecycle.lock().unwrap().pump_task.is_none(),
                "reentrant disconnect in SW_CONN_CONNECTED must NOT spawn an orphan pump task"
            );
            std::thread::sleep(Duration::from_millis(120));
            assert_eq!(
                ctx_b.video_seen.load(Ordering::SeqCst),
                0,
                "zero video callbacks permitted when disconnected in SW_CONN_CONNECTED"
            );
            let evs = ctx_b.events.lock().unwrap().clone();
            assert!(evs.iter().any(|e| e.0 == SW_CONN_CONNECTED));
            assert_eq!(evs.last().map(|e| e.0), Some(SW_CONN_DISCONNECTED));
            sw_client_destroy(handle_b);
        }
        rt.block_on(srv_b).unwrap();

        // --- Subcase C: Concurrent thread racing sw_client_disconnect at SW_CONN_CONNECTED -> spawn ---
        struct RaceCtx {
            wake_disconnect: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            closed: AtomicBool,
            callbacks_after_closed: AtomicUsize,
        }
        unsafe extern "C" fn race_conn_cb(
            ud: *mut c_void,
            state: u8,
            _route_mode: u8,
            _reason_code: i32,
        ) {
            let ctx = &*(ud as *const RaceCtx);
            if ctx.closed.load(Ordering::SeqCst) {
                ctx.callbacks_after_closed.fetch_add(1, Ordering::SeqCst);
            }
            if state == SW_CONN_CONNECTED {
                if let Some(tx) = ctx.wake_disconnect.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            }
        }
        unsafe extern "C" fn race_video_cb(
            ud: *mut c_void,
            _fid: u32,
            _codec: u8,
            _flags: u16,
            _w: u16,
            _h: u16,
            _ts: u64,
            _data: *const u8,
            _len: usize,
        ) {
            let ctx = &*(ud as *const RaceCtx);
            if ctx.closed.load(Ordering::SeqCst) {
                ctx.callbacks_after_closed.fetch_add(1, Ordering::SeqCst);
            }
        }

        for _ in 0..8 {
            let (port_c, srv_c) = rt.block_on(async {
                let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
                let port = sock.local_addr().unwrap().port();
                let h = tokio::spawn(async move {
                    if let Ok(sess) =
                        accept_client(sock, VideoCodec::Hevc, 1280, 720, 60, 10_000).await
                    {
                        let payload = vec![0x77u8; 1024];
                        for fid in 1..=15 {
                            let _ = sess
                                .send_video_frame(
                                    fid,
                                    VideoCodec::Hevc,
                                    frame_flags::KEYFRAME,
                                    1280,
                                    720,
                                    now_us(),
                                    &payload,
                                    100,
                                )
                                .await;
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                    }
                });
                (port, h)
            });

            let handle_c = sw_client_create();
            let handle_addr = handle_c as usize;
            let (wake_tx, wake_rx) = std::sync::mpsc::channel::<()>();
            let ctx_c = Box::new(RaceCtx {
                wake_disconnect: Mutex::new(Some(wake_tx)),
                closed: AtomicBool::new(false),
                callbacks_after_closed: AtomicUsize::new(0),
            });

            let racer = std::thread::spawn(move || {
                let _ = wake_rx.recv();
                unsafe {
                    sw_client_disconnect(handle_addr as *mut SwClientHandle);
                }
            });

            let cfg_c = SwConnectConfig {
                direct_port: port_c,
                direct_host_utf8: host_c.as_ptr(),
                ..SwConnectConfig::default()
            };
            let cbs_c = SwClientCallbacksEx {
                on_video_frame: Some(race_video_cb),
                on_connection_state: Some(race_conn_cb),
                ..SwClientCallbacksEx::default()
            };
            unsafe {
                let _ = sw_client_connect_ex(
                    handle_c,
                    &cfg_c,
                    &cbs_c,
                    &*ctx_c as *const RaceCtx as *mut c_void,
                );
                racer.join().unwrap();
                // Ensure any pump task created before disconnect has completely exited
                sw_client_disconnect(handle_c);
                ctx_c.closed.store(true, Ordering::SeqCst);
                assert!(
                    (&*handle_c).lifecycle.lock().unwrap().pump_task.is_none(),
                    "no orphan pump_task may remain after concurrent connect/disconnect race"
                );
                std::thread::sleep(Duration::from_millis(50));
                assert_eq!(
                    ctx_c.callbacks_after_closed.load(Ordering::SeqCst),
                    0,
                    "zero callbacks permitted after connect + disconnect race finishes (no UAF)"
                );
                sw_client_destroy(handle_c);
            }
            rt.block_on(srv_c).unwrap();
        }
    }

    #[test]
    fn inbound_malicious_offer_filename_symlink_dir_and_reconnect_cleans_swpart() {
        // 1. Unit-test raw Offer wire inspection & filename predicate
        let build_raw_offer = |tid: u32, raw_name: &[u8]| -> Vec<u8> {
            let mut out = Vec::new();
            out.push(1u8); // TAG_OFFER
            out.extend_from_slice(&tid.to_le_bytes());
            out.extend_from_slice(&1024u64.to_le_bytes());
            out.extend_from_slice(&1024u16.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
            out.extend_from_slice(&[0x22u8; 32]);
            out.extend_from_slice(&(raw_name.len() as u16).to_le_bytes());
            out.extend_from_slice(raw_name);
            out
        };

        let host_tid = TRANSFER_ID_HOST_BIT | 0x42;
        for evil in [
            b"../evil.exe".as_slice(),
            b"../../Windows/System32/evil.dll".as_slice(),
            b"sub/evil.txt".as_slice(),
            b"sub\\evil.txt".as_slice(),
            b"C:\\evil.txt".as_slice(),
            b"foo:ads".as_slice(),
            b"evil\0.txt".as_slice(),
            b"..".as_slice(),
            b".".as_slice(),
            b"".as_slice(),
            &[0xFF, 0xFE, 0x00],
        ] {
            let wire = build_raw_offer(host_tid, evil);
            assert_eq!(
                inspect_unsafe_raw_offer_name(&wire),
                Some(host_tid),
                "malicious raw offer name must be explicitly rejected: {:?}",
                evil
            );
        }
        for safe in [
            b"report_2026.pdf".as_slice(),
            "测试🚀文档.txt".as_bytes(),
        ] {
            let wire = build_raw_offer(host_tid, safe);
            assert_eq!(inspect_unsafe_raw_offer_name(&wire), None);
        }
        // Non-host-originated offer is not intercepted by host-inbound guard
        assert_eq!(inspect_unsafe_raw_offer_name(&build_raw_offer(1, b"../x")), None);

        // 2. Unit-test `verify_download_dir_for_offer` (rejects relative, `..`, file-as-dir, and symlink/junction)
        let base_dir = unique_temp_dir("p2_2_sec");
        let _cleanup = TempDirCleanup(base_dir.clone());
        let valid_dl = base_dir.join("dl");
        fs::create_dir_all(&valid_dl).unwrap();
        assert!(verify_download_dir_for_offer(&valid_dl).is_ok());
        assert_eq!(
            verify_download_dir_for_offer(Path::new("relative/dir")),
            Err(SW_ERR_PATH_REJECTED)
        );
        assert_eq!(
            verify_download_dir_for_offer(&base_dir.join("..").join("escape")),
            Err(SW_ERR_PATH_REJECTED)
        );
        let file_as_dir = base_dir.join("not_a_dir.txt");
        fs::write(&file_as_dir, b"file").unwrap();
        assert_eq!(
            verify_download_dir_for_offer(&file_as_dir),
            Err(SW_ERR_PATH_REJECTED)
        );

        let real_target = base_dir.join("real_target");
        fs::create_dir_all(&real_target).unwrap();
        let sym_link_dir = base_dir.join("sym_dl");
        #[cfg(windows)]
        let sym_created = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                sym_link_dir.to_str().unwrap(),
                real_target.to_str().unwrap(),
            ])
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let sym_created = std::os::unix::fs::symlink(&real_target, &sym_link_dir).is_ok();
        if sym_created {
            assert_eq!(
                verify_download_dir_for_offer(&sym_link_dir),
                Err(SW_ERR_PATH_REJECTED),
                "symlink / NTFS junction download_dir MUST be rejected by symlink_metadata re-check"
            );
        }

        // 3. End-to-end UDP test:
        //    (a) Malicious raw Offer is explicitly rejected (Ack::RejectIoError, 0 files written)
        //    (b) Symlink/invalid download_dir Offer is rejected (Ack::RejectIoError, 0 files written)
        //    (c) In-flight `.swpart` download is IMMEDIATELY cleaned up on auto-reconnect (no 30s wait)
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (tx_part_ready, rx_part_ready) = tokio::sync::oneshot::channel::<()>();
        let (tx_drop_sess1, rx_drop_sess1) = tokio::sync::oneshot::channel::<()>();
        let bad_wire1 = build_raw_offer(TRANSFER_ID_HOST_BIT | 0x101, b"../../escape.bin");
        let bad_wire2 = build_raw_offer(TRANSFER_ID_HOST_BIT | 0x102, b"sub/evil.txt");
        let bad_wire3 = build_raw_offer(TRANSFER_ID_HOST_BIT | 0x103, b"file:ads.bin");

        let (port, server_handle) = rt.block_on(async {
            let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
            let port = sock.local_addr().unwrap().port();
            let h = tokio::spawn(async move {
                let sess1 = accept_client(sock.clone(), VideoCodec::Hevc, 1280, 720, 60, 10_000)
                    .await
                    .unwrap();

                // Send 3 malicious raw offers
                for raw in [&bad_wire1, &bad_wire2, &bad_wire3] {
                    sess1
                        .send_packet(PacketKind::FileTransfer, 0, raw)
                        .await
                        .unwrap();
                }

                // Collect RejectIoError acks for all 3 malicious offers
                let mut rx_buf = vec![0u8; 2048];
                let mut rejected_ids = Vec::new();
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline && rejected_ids.len() < 3 {
                    if let Ok(Ok((hdr, body))) =
                        tokio::time::timeout(Duration::from_millis(80), sess1.recv_packet(&mut rx_buf))
                            .await
                    {
                        if hdr.kind == PacketKind::FileTransfer {
                            if let Ok(FileTransferPacket::Ack {
                                transfer_id,
                                status: FileTransferStatus::RejectIoError,
                                ..
                            }) = FileTransferPacket::decode(&body)
                            {
                                if !rejected_ids.contains(&transfer_id) {
                                    rejected_ids.push(transfer_id);
                                }
                            }
                        }
                    }
                }
                assert_eq!(
                    rejected_ids.len(),
                    3,
                    "all 3 malicious raw Offers must receive RejectIoError Ack, got {:?}",
                    rejected_ids
                );

                // Now send a legitimate 4-chunk Offer + chunk 0 so client creates `.swpart`
                let legit_tid = TRANSFER_ID_HOST_BIT | 0x201;
                let legit_offer = FileTransferPacket::Offer {
                    transfer_id: legit_tid,
                    total_size: 4096,
                    chunk_size: 1024,
                    total_chunks: 4,
                    sha256: [0x33; 32],
                    file_name: "in_flight_reconnect.bin".to_string(),
                };
                send_ft_packets(&sess1, &[legit_offer]).await;

                let mut accepted = false;
                let deadline2 = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline2 && !accepted {
                    if let Ok(Ok((hdr, body))) =
                        tokio::time::timeout(Duration::from_millis(80), sess1.recv_packet(&mut rx_buf))
                            .await
                    {
                        if hdr.kind == PacketKind::FileTransfer {
                            if let Ok(FileTransferPacket::Ack {
                                transfer_id,
                                status: FileTransferStatus::Accept,
                                ..
                            }) = FileTransferPacket::decode(&body)
                            {
                                if transfer_id == legit_tid {
                                    accepted = true;
                                }
                            }
                        }
                    }
                }
                assert!(accepted, "legitimate Offer must be accepted");

                let chunk0 = FileTransferPacket::Chunk {
                    transfer_id: legit_tid,
                    chunk_idx: 0,
                    data: vec![0xCCu8; 1024],
                };
                send_ft_packets(&sess1, &[chunk0]).await;
                let _ = tx_part_ready.send(());

                // Wait until client confirms `.swpart` is on disk, then drop sess1 to force stall->reconnect!
                let _ = rx_drop_sess1.await;
                drop(sess1);

                // Accept reconnected session 2
                let sess2 = accept_client(sock, VideoCodec::Hevc, 1280, 720, 60, 10_000)
                    .await
                    .unwrap();
                let _ = tokio::time::timeout(Duration::from_millis(200), sess2.recv_packet(&mut rx_buf))
                    .await;
            });
            (port, h)
        });

        let handle = sw_client_create();
        unsafe {
            let dir_c = CString::new(valid_dl.to_string_lossy().as_ref()).unwrap();
            assert_eq!(sw_client_set_download_dir(handle, dir_c.as_ptr()), SW_OK);
            (&*handle)
                .test_overrides
                .stall_timeout_ms
                .store(150, Ordering::Relaxed);
        }

        let ctx = Box::new(TestCtx::default());
        let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
        let host_c = CString::new("127.0.0.1").unwrap();
        let cfg = SwConnectConfig {
            direct_port: port,
            direct_host_utf8: host_c.as_ptr(),
            enable_auto_reconnect: true,
            connect_timeout_ms: 2000,
            ..SwConnectConfig::default()
        };
        let cbs = SwClientCallbacksEx {
            on_file_transfer_progress: Some(on_ft_progress),
            on_connection_state: Some(on_conn_state),
            ..SwClientCallbacksEx::default()
        };

        unsafe {
            assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);
            rt.block_on(rx_part_ready).unwrap();

            // Wait until `.swpart` for the legitimate download exists, and verify ZERO evil files exist
            let mut saw_part = false;
            for _ in 0..40 {
                let entries: Vec<String> = fs::read_dir(&valid_dl)
                    .unwrap()
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                assert!(
                    !entries.iter().any(|n| n.contains("escape") || n.contains("evil") || n.contains("ads")),
                    "malicious filenames must never create files in download_dir: {:?}",
                    entries
                );
                if entries.iter().any(|n| n.ends_with(".swpart")) {
                    saw_part = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(saw_part, "legitimate partial download must create .swpart");

            // Drop session 1 -> trigger auto-reconnect -> `.swpart` must be deleted IMMEDIATELY!
            let _ = tx_drop_sess1.send(());

            let mut cleaned_and_reconnected = false;
            for _ in 0..100 {
                let has_part = fs::read_dir(&valid_dl)
                    .unwrap()
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy().ends_with(".swpart"));
                let evs = ctx.conn_events.lock().unwrap();
                let reconnected = evs
                    .iter()
                    .position(|&(st, _, _)| st == SW_CONN_RECONNECTING)
                    .is_some_and(|pos| evs[pos + 1..].iter().any(|&(st, _, _)| st == SW_CONN_CONNECTED));
                drop(evs);
                if !has_part && reconnected {
                    cleaned_and_reconnected = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            assert!(
                cleaned_and_reconnected,
                "auto-reconnect must immediately delete in-flight .swpart and reconnect cleanly"
            );

            let ft_evs = ctx.ft_events.lock().unwrap().clone();
            assert!(
                ft_evs
                    .iter()
                    .any(|e| e.1 == SW_FT_DIR_DOWNLOAD && e.2 == SW_FT_STATE_FAILED),
                "malicious offers must emit SW_FT_STATE_FAILED: {:?}",
                ft_evs
            );
            assert!(
                ft_evs.iter().any(|e| {
                    e.1 == SW_FT_DIR_DOWNLOAD
                        && e.2 == SW_FT_STATE_CANCELLED
                        && e.5 == "in_flight_reconnect.bin"
                }),
                "auto-reconnect must emit SW_FT_STATE_CANCELLED for aborted download: {:?}",
                ft_evs
            );

            sw_client_destroy(handle);
        }
        rt.block_on(server_handle).unwrap();
    }
}
