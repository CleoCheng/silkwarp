//! SilkWarp v5 Native Single-Process Client (`sw-client`).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![allow(clippy::single_match, clippy::collapsible_match)]
//!
//! Full end-to-end native streaming viewer:
//!   - Video: AEAD UDP -> Striped FEC recovery -> MF Hardware Decoder -> D3D11 Flip-Model Waitable SwapChain
//!   - Audio: 48kHz stereo IMA-ADPCM -> WASAPI low-latency playback
//!   - Cursor: True 0ms zero-ghosting native Win32 `HCURSOR`
//!   - Live Controls: `Ctrl+Alt+M` host mute, `Ctrl+Alt+1..4` live 5M/10M/20M/35M bitrate, `Ctrl+Alt+S` switch monitor, `Ctrl+Alt+R` switch resolution, `Ctrl+Alt+P` full-key passthrough (bare `F5..F9` pass through to remote)

mod file_sender;

use anyhow::Result;
use clap::Parser;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use sw_audio_win::{
    list_audio_input_devices, list_audio_output_devices, AudioInputDevice, WasapiAudioPlayer,
    WasapiMicCapture,
};
use sw_codec_win::{create_hardware_d3d11_device, MfHardwareDecoder};
use sw_proto::{
    audio::{decode_ima_adpcm, AudioCodec, AudioFramePacket},
    clipboard_image::{ClipboardImageAssembler, ClipboardImageChunk},
    cursor::{CursorShape, CursorState},
    fec::{FecFrameAssembler, ReassembledFrame},
    file_transfer::{
        is_host_originated, FileTransferPacket, FileTransferStatus, TransferDirection,
        TRANSFER_ID_HOST_BIT,
    },
    frame_flags, ArsModeRequest, ChromaModeRequest, ClipboardTextPacket, ControlReconfig,
    DisplayInfo, DisplayListPacket, InputEvent, PacketKind, RemoteSystemAction, VideoCodec,
    VideoShardHeader,
};
use sw_render_win::{
    emergency_release_cursor_clip,
    hotkeys::{
        format_conflict_summary, load_hotkey_overrides, probe_hotkey_conflicts_with_overrides,
        HotkeyFileWatcher, HotkeyOverrides, ResolvedHotkeys,
    },
    HudAction, HudFileTransferProgress, HudTelemetry, NativeViewerWindow, StreamScaleReason,
    ViewerEvent,
};
use sw_transport::{
    clipboard::{ClipboardImageTxQueue, ClipboardPayload, ClipboardSync},
    connect_client_smart_with_options, direct_upgrade_backoff, now_us,
    probe_direct_upgrade_session, resolve_endpoints_dual_stack, resolve_ipv4_endpoints,
    DirectUpgradeResult, EncryptedUdpSession, ReceiverTelemetry, RouteMode,
};

#[derive(Parser)]
#[command(name = "sw-client", about = "SilkWarp v5 Native Single-Process Remote Viewer")]
struct Args {
    /// Optional direct Host UDP address (e.g. 127.0.0.1:19850 or 10.144.0.11:19850)
    #[arg(long)]
    connect: Option<String>,
    /// Public sw-relay endpoint(s) (e.g. relay.example.com:19851), repeatable or comma-separated
    #[arg(long)]
    relay: Vec<String>,
    /// Target host_id registered on public sw-relay
    #[arg(long, default_value = "")]
    host_id: String,
    /// Shared network secret for public sw-relay authentication (or set SILKWARP_NETWORK_SECRET)
    #[arg(long, default_value = "")]
    secret: String,
    /// Force encrypted relay path (skip direct/P2P hole-punch; useful for relay validation)
    #[arg(long, default_value_t = false)]
    force_relay: bool,
    /// Preferred video codec: av1, hevc (default), or h264
    #[arg(long, default_value = "hevc")]
    codec: String,
    /// Prefer YUV 4:4:4 lossless chroma subsampling when supported by both endpoints (auto-fallback to 4:2:0)
    #[arg(long, default_value_t = false)]
    yuv444: bool,
    /// Target FPS
    #[arg(long, default_value_t = 60)]
    fps: u16,
    /// Initial target bitrate in kbps
    #[arg(long, default_value_t = 20_000)]
    bitrate_kbps: u32,
    /// Disable local audio playback
    #[arg(long, default_value_t = false)]
    no_audio: bool,
    /// Preferred Windows WASAPI audio output device ID (empty = system default)
    #[arg(long, default_value = "")]
    audio_device: String,
    /// Preferred Windows WASAPI microphone input device ID or name substring for bidirectional voice (default muted)
    #[arg(long, default_value = "")]
    mic_device: String,
    /// Initial local audio playback volume in percent (0..=150, default 100)
    #[arg(long, default_value_t = 100)]
    audio_volume: u8,
    /// Clarity-first native resolution lock (disables remote host automatic ARS downscaling)
    #[arg(long, default_value_t = false)]
    no_ars: bool,
    /// Disable mid-session background Relay -> Direct automatic upgrade probing
    #[arg(long, default_value_t = false)]
    no_direct_upgrade: bool,
    /// Headless real-hardware end-to-end benchmark duration in seconds (0 = open GUI viewer)
    #[arg(long, default_value_t = 0)]
    bench_seconds: u64,
}

impl std::fmt::Debug for Args {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Args")
            .field("connect", &self.connect)
            .field("relay", &self.relay)
            .field("host_id", &self.host_id)
            .field(
                "secret",
                if self.secret.trim().is_empty() {
                    &""
                } else {
                    &"[REDACTED]"
                },
            )
            .field("force_relay", &self.force_relay)
            .field("codec", &self.codec)
            .field("yuv444", &self.yuv444)
            .field("fps", &self.fps)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("no_audio", &self.no_audio)
            .field("audio_device", &self.audio_device)
            .field("mic_device", &self.mic_device)
            .field("audio_volume", &self.audio_volume)
            .field("no_ars", &self.no_ars)
            .field("no_direct_upgrade", &self.no_direct_upgrade)
            .field("bench_seconds", &self.bench_seconds)
            .finish()
    }
}

/// Derives display-friendly ARS scale percentage (`100` / `75` / `50`) from live stream width vs native width.
fn derive_ars_scale_pct(stream_w: u16, native_w: u16) -> u8 {
    if native_w > 0 && stream_w > 0 && stream_w < native_w {
        let ratio_pct = (u32::from(stream_w) * 100) / u32::from(native_w);
        if ratio_pct <= 60 {
            50
        } else if ratio_pct <= 88 {
            75
        } else {
            100
        }
    } else {
        100
    }
}

/// Distinguishes network ARS downscaling from Tier-3 GDI fallback capture and user-selected GPU scaling,
/// keeping 100% backward compatibility with older hosts that do not emit `frame_flags` bits 4..6.
fn classify_stream_scale(
    flags: u16,
    stream_w: u16,
    native_w: u16,
    remote_res_modified: bool,
    active_display_is_gdi: bool,
) -> (StreamScaleReason, u8) {
    let pct = derive_ars_scale_pct(stream_w, native_w);
    if (flags & frame_flags::MANUAL_GPU_SCALED) != 0 || remote_res_modified {
        (StreamScaleReason::ManualGpuScale, pct)
    } else if (flags & frame_flags::ARS_SCALED) != 0 && pct < 100 {
        (StreamScaleReason::NetworkArs, pct)
    } else if (flags & frame_flags::CAPTURE_GDI_FALLBACK) != 0 || active_display_is_gdi {
        (StreamScaleReason::GdiFallback, pct)
    } else if pct < 100 {
        (StreamScaleReason::NetworkArs, pct)
    } else {
        (StreamScaleReason::None, 100)
    }
}

fn is_active_display_gdi(displays: &[DisplayInfo], active_index: u8) -> bool {
    displays
        .iter()
        .find(|d| d.index == active_index)
        .or_else(|| displays.first())
        .is_some_and(|d| d.name.contains("[gdi"))
}

fn format_title_scale_tag(reason: StreamScaleReason, pct: u8) -> String {
    match reason {
        StreamScaleReason::None => String::new(),
        StreamScaleReason::ManualGpuScale => {
            if pct < 100 {
                " [GPU缩放]".to_string()
            } else {
                String::new()
            }
        }
        StreamScaleReason::NetworkArs => {
            if pct < 100 {
                format!(" [ARS {pct}%]")
            } else {
                String::new()
            }
        }
        StreamScaleReason::GdiFallback => {
            if pct < 100 {
                format!(" [GDI 兼容 {pct}%]")
            } else {
                " [GDI 原生]".to_string()
            }
        }
    }
}

fn step_local_volume(current: u8, delta: i8) -> u8 {
    (i16::from(current) + i16::from(delta)).clamp(0, 150) as u8
}

/// Minimum interval between PLI (force-keyframe) requests scaled to live RTT so a high-RTT link
/// (e.g. 270ms Mesh/WAN) never fires duplicate overlapping IDR bursts before 1 full RTT elapses.
fn rtt_scaled_pli_cooldown(rtt_ms: u32) -> Duration {
    Duration::from_millis((u64::from(rtt_ms) * 2 + 100).clamp(180, 900))
}

/// Maximum time to stay in `awaiting_keyframe` before flushing the decoder, scaled to >2 RTTs
/// so a 270ms RTT IDR keyframe + 1-RTT NACK reply is never aborted mid-flight.
fn rtt_scaled_keyframe_wait(rtt_ms: u32) -> Duration {
    Duration::from_millis((u64::from(rtt_ms) * 3 + 350).clamp(750, 1800))
}

/// Video-stall watchdog threshold scaled to live RTT so LAN recovers in 650ms while a 270ms link
/// gives 1-RTT NACK keyframe recovery ~1.15s before forcing a new IDR.
fn rtt_scaled_video_stall_watchdog(rtt_ms: u32) -> Duration {
    Duration::from_millis((u64::from(rtt_ms) * 3 + 350).clamp(650, 1800))
}

/// Network-silence reconnect threshold scaled with RTT so brief 1-2s Wi-Fi/routing micro-blips
/// self-heal in-place via proactive Ping probes without flashing a reconnect storm!
fn rtt_scaled_net_stall_timeout(rtt_ms: u32) -> Duration {
    Duration::from_millis((4_500 + u64::from(rtt_ms) * 3).clamp(4_500, 6_000))
}

/// Video-silence reconnect threshold scaled with RTT (gives RTT-scaled PLIs multiple rounds to heal).
fn rtt_scaled_video_reconnect_timeout(rtt_ms: u32) -> Duration {
    Duration::from_millis((5_500 + u64::from(rtt_ms) * 3).clamp(5_500, 7_000))
}

/// Gentle backoff between consecutive background auto-reconnect attempts (`1.2s -> 2.0s -> 3.0s -> 4.5s`).
fn reconnect_retry_cooldown(attempts: u32) -> Duration {
    match attempts {
        0 | 1 => Duration::from_millis(1_200),
        2 => Duration::from_millis(2_000),
        3 => Duration::from_millis(3_000),
        _ => Duration::from_millis(4_500),
    }
}

/// Deterministic remote resolution cycle preset (`Ctrl+Alt+R`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionPreset {
    RestoreOriginal,
    MatchLocal(u16, u16),
    Fixed(u16, u16),
}

/// Advances the `Ctrl+Alt+R` preset ring, skipping entries matching the current `(cur_w, cur_h)`
/// and skipping `RestoreOriginal` unless the remote display resolution was previously modified.
fn next_resolution_preset(
    cycle_idx: &mut usize,
    local_w: u16,
    local_h: u16,
    cur_w: u16,
    cur_h: u16,
    remote_res_modified: bool,
) -> Option<ResolutionPreset> {
    let ring = [
        ResolutionPreset::MatchLocal(local_w, local_h),
        ResolutionPreset::Fixed(2560, 1440),
        ResolutionPreset::Fixed(1920, 1080),
        ResolutionPreset::Fixed(1600, 900),
        ResolutionPreset::Fixed(1280, 720),
        ResolutionPreset::RestoreOriginal,
    ];
    for _ in 0..ring.len() {
        let idx = *cycle_idx % ring.len();
        *cycle_idx = (idx + 1) % ring.len();
        match ring[idx] {
            ResolutionPreset::RestoreOriginal => {
                if remote_res_modified {
                    return Some(ResolutionPreset::RestoreOriginal);
                }
            }
            p @ (ResolutionPreset::MatchLocal(w, h) | ResolutionPreset::Fixed(w, h)) => {
                if w >= ControlReconfig::MIN_TARGET_WIDTH
                    && h >= ControlReconfig::MIN_TARGET_HEIGHT
                    && (w != cur_w || h != cur_h)
                {
                    return Some(p);
                }
            }
        }
    }
    None
}

struct PendingResolutionChange {
    target_w: u16,
    target_h: u16,
    is_restore: bool,
    prev_native_w: u16,
    prev_native_h: u16,
    sent_at: Instant,
    unchanged_display_list_at: Option<Instant>,
}

/// Minimum wait from request send before declaring an unchanged `DisplayList` as unsupported,
/// scaled by `rtt_ms + 250ms` so high-RTT GPU-scale fallback IDRs arrive before settling.
fn pending_resolution_settle_delay(rtt_ms: u32) -> Duration {
    Duration::from_millis(u64::from(rtt_ms.min(2_000)).saturating_add(250))
}

fn should_settle_unchanged_resolution(
    sent_elapsed: Duration,
    unchanged_dl_elapsed: Option<Duration>,
    rtt_ms: u32,
) -> bool {
    let Some(dl_elapsed) = unchanged_dl_elapsed else {
        return false;
    };
    sent_elapsed >= pending_resolution_settle_delay(rtt_ms)
        && dl_elapsed >= Duration::from_millis(250)
}

#[allow(clippy::too_many_arguments)]
async fn send_resolution_request(
    session: &EncryptedUdpSession,
    viewer: &mut NativeViewerWindow,
    pending_res: &mut Option<PendingResolutionChange>,
    target_w: u16,
    target_h: u16,
    is_restore: bool,
    label: &str,
    stream_w: u16,
    stream_h: u16,
    native_w: u16,
    native_h: u16,
) {
    let rc = ControlReconfig {
        force_keyframe: true,
        target_width: if is_restore { u16::MAX } else { target_w },
        target_height: if is_restore { u16::MAX } else { target_h },
        ..ControlReconfig::default()
    };
    let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
    rc.encode(&mut buf);
    let _ = session
        .send_packet(PacketKind::ControlReconfig, 0, &buf)
        .await;
    *pending_res = Some(PendingResolutionChange {
        target_w,
        target_h,
        is_restore,
        prev_native_w: native_w,
        prev_native_h: native_h,
        sent_at: Instant::now(),
        unchanged_display_list_at: None,
    });
    if is_restore {
        viewer.show_hud_toast("正在恢复远端原始分辨率...");
    } else {
        viewer.show_hud_toast(&format!(
            "正在切换远程分辨率至 {label}（当前 {stream_w}×{stream_h}）..."
        ));
    }
}

async fn handle_select_monitor(
    session: &EncryptedUdpSession,
    viewer: &mut NativeViewerWindow,
    display_list: &[DisplayInfo],
    active_display_index: u8,
    idx: u8,
) {
    if !display_list.is_empty() && !display_list.iter().any(|d| d.index == idx) {
        viewer.show_hud_toast(&format!(
            "未检测到 屏{}（当前共 {} 块屏）",
            usize::from(idx) + 1,
            display_list.len()
        ));
    } else if !display_list.is_empty() && idx == active_display_index {
        viewer.show_hud_toast(&format!("当前已在 屏{}", usize::from(idx) + 1));
    } else {
        let rc = ControlReconfig {
            force_keyframe: true,
            request_cursor_shape: true,
            monitor_index: idx,
            ..ControlReconfig::default()
        };
        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
        rc.encode(&mut buf);
        let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
        viewer.show_hud_toast(&format!("✓ 正在切换至 屏{}", usize::from(idx) + 1));
    }
}

async fn send_file_step(
    session: &EncryptedUdpSession,
    viewer: &mut Option<NativeViewerWindow>,
    ft_buf: &mut Vec<u8>,
    step: file_sender::FileSenderStep,
) {
    for pkt in step.packets {
        ft_buf.clear();
        pkt.encode(ft_buf);
        let _ = session.send_packet(PacketKind::FileTransfer, 0, ft_buf).await;
    }
    if let Some(msg) = step.toast {
        if let Some(v) = viewer.as_mut() {
            v.show_hud_toast(&msg);
        }
    }
}

async fn send_receiver_outcome(
    session: &EncryptedUdpSession,
    viewer: &mut Option<NativeViewerWindow>,
    ft_buf: &mut Vec<u8>,
    outcome: file_sender::FileReceiverOutcome,
) {
    for pkt in outcome.packets {
        ft_buf.clear();
        pkt.encode(ft_buf);
        let _ = session.send_packet(PacketKind::FileTransfer, 0, ft_buf).await;
    }
    if let Some(ev) = outcome.event {
        if let Some(v) = viewer.as_mut() {
            v.show_hud_toast(&file_sender::format_receiver_event_toast(&ev));
        }
    }
}

fn remote_action_toast(act: RemoteSystemAction) -> &'static str {
    match act {
        RemoteSystemAction::ShowDesktop => "✓ 已发送显示桌面 (Win+D)",
        RemoteSystemAction::AltTab => "✓ 已发送切换窗口 (Alt+Tab)",
        RemoteSystemAction::TaskManager => "✓ 已打开远程任务管理器",
        RemoteSystemAction::OpenExplorer => "✓ 已打开远程资源管理器",
        RemoteSystemAction::LockScreen => "✓ 已发送远程锁屏",
        RemoteSystemAction::CtrlAltDel => "✓ 已发送安全注意序列 (Ctrl+Alt+Del)",
        RemoteSystemAction::PullClipboardFiles => "📥 正在向远端请求拉取剪贴板文件...",
        RemoteSystemAction::TogglePrivacyCurtain => "正在切换远端防窥黑屏...",
        RemoteSystemAction::EnablePrivacyCurtain => "正在开启远端防窥黑屏...",
        RemoteSystemAction::DisablePrivacyCurtain => "正在关闭远端防窥黑屏...",
        _ => "✓ 快捷指令已发送",
    }
}

fn resolve_client_secret(cli_secret: &str) -> String {
    if !cli_secret.trim().is_empty() {
        return cli_secret.trim().to_string();
    }
    if let Ok(s) = std::env::var("SILKWARP_V5_SECRET") {
        if !s.trim().is_empty() {
            return s.trim().to_string();
        }
    }
    std::env::var("SILKWARP_NETWORK_SECRET")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn capture_backend_label_from_flags(flags: u16, display_is_gdi: bool) -> String {
    if (flags & frame_flags::CAPTURE_GDI_FALLBACK) != 0 || display_is_gdi {
        "GDI兼容".to_string()
    } else if (flags & frame_flags::CAPTURE_WGC_GPU) != 0 {
        "WGC零拷贝".to_string()
    } else {
        "DXGI零拷贝".to_string()
    }
}

fn build_hud_transfer_progress(
    sender: &file_sender::FileSender,
    receiver: &file_sender::FileReceiver,
) -> Option<HudFileTransferProgress> {
    let snap = sender
        .active_progress()
        .or_else(|| receiver.active_progress())?;
    Some(HudFileTransferProgress {
        file_name: snap.file_name,
        is_upload: snap.is_upload,
        progress_pct: snap.progress_pct,
        speed_mbps: snap.speed_mbps,
    })
}

/// Formats the viewer titlebar shortcut hint dynamically from user-configured `ResolvedHotkeys`.
fn format_title_hotkey_hint(hotkeys: &ResolvedHotkeys) -> String {
    match (
        hotkeys.combo_for("toggle_fullscreen"),
        hotkeys.combo_for("toggle_hud"),
    ) {
        (Some(fs), Some(hud)) => format!("{fs} 全屏 · {hud} 工具条"),
        (Some(fs), None) => format!("{fs} 全屏 · 顶部胶囊展开工具条"),
        (None, Some(hud)) => format!("{hud} 工具条"),
        (None, None) => "点击顶部悬浮工具条操作".to_string(),
    }
}

/// Formats the fullscreen enter confirmation toast (with toolbar exit guidance when disabled).
fn format_fullscreen_enter_toast(hotkeys: &ResolvedHotkeys) -> String {
    match hotkeys.combo_for("toggle_fullscreen") {
        Some(fs) => format!("✓ 已进入全屏 · {fs} 退出"),
        None => "✓ 已进入全屏 · 请点击顶部悬浮工具条「退出全屏」".to_string(),
    }
}

/// Formats the full-key passthrough enter confirmation toast and display duration
/// (4000ms lock-out-proof toolbar reminder when `toggle_passthrough` is disabled).
fn format_passthrough_enter_toast(hotkeys: &ResolvedHotkeys) -> (String, Duration) {
    match hotkeys.combo_for("toggle_passthrough") {
        Some(pt) => (
            format!("⚡ 已开启全键透传（除 {pt} 外全部透传远端）"),
            Duration::from_millis(2200),
        ),
        None => (
            "⚡ 已开启全键透传（热键已禁用，请点击顶部悬浮工具条退出）".to_string(),
            Duration::from_millis(4000),
        ),
    }
}

/// Formats the relative mouse enter confirmation toast and duration.
fn format_relative_mouse_enter_toast(hotkeys: &ResolvedHotkeys) -> (String, Duration) {
    match hotkeys.combo_for("toggle_relative_mouse") {
        Some(rel) => (
            format!("🎯 已开启 3D/游戏相对鼠标模式（{rel} 或 Alt+Tab 随时退出）"),
            Duration::from_millis(2600),
        ),
        None => (
            "🎯 已开启 3D/游戏相对鼠标模式（按 Alt+Tab / Win 键失焦随时退出）".to_string(),
            Duration::from_millis(4000),
        ),
    }
}

/// Formats the prominent titlebar prefix shown while relative mouse capture is active.
fn format_relative_mouse_title_prefix(hotkeys: &ResolvedHotkeys) -> String {
    match hotkeys.combo_for("toggle_relative_mouse") {
        Some(rel) => format!("🎯 相对鼠标锁定中 · 按 {rel} 释放 | "),
        None => "🎯 相对鼠标锁定中 · Alt+Tab 释放 | ".to_string(),
    }
}

/// Computes the `chroma_mode` field sent in the initial post-handshake `ControlReconfig`.
/// Explicitly requests `Yuv420` whenever local 4:4:4 decoder init failed and fell back to 4:2:0
/// so the host immediately downgrades instead of continuing to stream 4:4:4!
fn initial_control_reconfig_chroma(
    args_yuv444: bool,
    active_yuv444: bool,
    yuv444_fallback_requested: bool,
) -> ChromaModeRequest {
    if yuv444_fallback_requested {
        ChromaModeRequest::Yuv420
    } else if args_yuv444 && active_yuv444 {
        ChromaModeRequest::Yuv444
    } else {
        ChromaModeRequest::Unchanged
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DecoderRebuildPlan {
    res_changed: bool,
    chroma_changed: bool,
    codec_changed: bool,
}

impl DecoderRebuildPlan {
    fn needs_rebuild(self) -> bool {
        self.res_changed || self.chroma_changed || self.codec_changed
    }
}

/// Pure mid-session hardware decoder rebuild planner.
///
/// Compares `frame_is_yuv444` against `decoder_prefer_yuv444` (configured target), NEVER against
/// `decoder.is_yuv444()` (actual negotiated output), preventing permanent keyframe rebuild loops
/// and P-frame drop storms when a 4:4:4 host streams to a client whose MFT falls back to NV12.
/// Also tracks live `frame_codec != active_codec` transitions (e.g., host AV1 -> HEVC/H.264 fallback).
#[allow(clippy::too_many_arguments)]
fn plan_decoder_rebuild(
    frame_codec: VideoCodec,
    active_codec: VideoCodec,
    frame_is_yuv444: bool,
    decoder_prefer_yuv444: bool,
    frame_w: u16,
    frame_h: u16,
    stream_w: u16,
    stream_h: u16,
) -> DecoderRebuildPlan {
    let codec_changed = frame_codec != active_codec;
    let chroma_changed = frame_is_yuv444 != decoder_prefer_yuv444;
    let res_changed =
        frame_w >= 64 && frame_h >= 64 && (frame_w != stream_w || frame_h != stream_h);
    DecoderRebuildPlan {
        res_changed,
        chroma_changed,
        codec_changed,
    }
}

/// Dedicated background WASAPI microphone capture worker for zero-jitter main-loop isolation.
/// Uses bounded `sync_channel(8)` + `try_send` so network bursts never stall capture and capture
/// never stalls 0ms input/render; preserves monotonic session-wide `mic_seq` across mute/unmute
/// toggles and unconditionally stops & joins on `stop_and_join()` or `Drop`.
struct ClientMicWorker {
    device_name: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    rx: std::sync::mpsc::Receiver<Result<Vec<u8>, String>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ClientMicWorker {
    fn start(
        device_id: Option<String>,
        seq_counter: std::sync::Arc<std::sync::atomic::AtomicU32>,
    ) -> Result<Self> {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = stop.clone();
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<String, String>>(1);
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<Vec<u8>, String>>(8);
        let handle = std::thread::spawn(move || {
            let mut cap = match WasapiMicCapture::new_for_device(device_id.as_deref()) {
                Ok(mut c) => {
                    c.set_initial_seq(seq_counter.load(std::sync::atomic::Ordering::Relaxed));
                    let _ = init_tx.send(Ok(c.device_name().to_string()));
                    c
                }
                Err(err) => {
                    let _ = init_tx.send(Err(err.to_string()));
                    return;
                }
            };
            let mut pkt_buf = Vec::with_capacity(512);
            while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                match cap.poll_packets() {
                    Ok(packets) => {
                        if !packets.is_empty() {
                            seq_counter.store(
                                cap.current_seq(),
                                std::sync::atomic::Ordering::Relaxed,
                            );
                        }
                        for apkt in packets {
                            pkt_buf.clear();
                            apkt.encode(&mut pkt_buf);
                            let _ = tx.try_send(Ok(pkt_buf.clone()));
                        }
                    }
                    Err(err) => {
                        seq_counter.store(
                            cap.current_seq(),
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        let _ = tx.try_send(Err(err.to_string()));
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            seq_counter.store(cap.current_seq(), std::sync::atomic::Ordering::Relaxed);
            drop(cap);
        });
        match init_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(device_name)) => Ok(Self {
                device_name,
                stop,
                rx,
                handle: Some(handle),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(anyhow::anyhow!(err))
            }
            Err(_) => {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                let _ = handle.join();
                Err(anyhow::anyhow!("timed out initializing WASAPI microphone capture"))
            }
        }
    }

    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn stop_and_join(mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ClientMicWorker {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Saturating accumulator for coalescing high-polling-rate (1000Hz) relative mouse deltas
/// within one event pump iteration without dropping counts or overflowing `i16`.
fn accumulate_rel_mouse_delta(acc: &mut Option<(i16, i16)>, dx: i16, dy: i16) {
    if dx == 0 && dy == 0 {
        return;
    }
    match acc {
        Some((ax, ay)) => {
            *ax = ax.saturating_add(dx);
            *ay = ay.saturating_add(dy);
        }
        None => {
            *acc = Some((dx, dy));
        }
    }
}

/// Resolves `--mic-device` selector (exact endpoint ID or case-insensitive friendly-name substring)
/// against active WASAPI capture endpoints (`None` = system default microphone).
fn resolve_mic_input_device_id(selector: &str, devices: &[AudioInputDevice]) -> Option<String> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(exact) = devices.iter().find(|d| d.id.eq_ignore_ascii_case(trimmed)) {
        return Some(exact.id.clone());
    }
    let needle = trimmed.to_ascii_lowercase();
    devices
        .iter()
        .find(|d| d.name.to_ascii_lowercase().contains(&needle))
        .map(|d| d.id.clone())
}

#[cfg(windows)]
struct HighResTimerGuard;

#[cfg(windows)]
impl HighResTimerGuard {
    fn acquire() -> Self {
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(uperiod: u32) -> u32;
        }
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self
    }
}

#[cfg(windows)]
impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        #[link(name = "winmm")]
        extern "system" {
            fn timeEndPeriod(uperiod: u32) -> u32;
        }
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}

// CRITICAL on Windows: Win32 HWND message queues (`PeekMessageW`) and `ACTIVE_STATE` thread_local
// MUST stay on the exact OS thread that created the window across every `.await`!
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    // Anti-lockout path #9: unconditionally release any active ClipCursor on panic!
    {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            emergency_release_cursor_clip();
            prev_hook(info);
        }));
    }

    #[cfg(windows)]
    let _timer_guard = HighResTimerGuard::acquire();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let requested_codec = match args.codec.to_ascii_lowercase().as_str() {
        "av1" => VideoCodec::Av1,
        "h264" | "avc" => VideoCodec::H264,
        _ => VideoCodec::Hevc,
    };
    // Auto-fallback codec chain: AV1 (strictly HW/D3D11VA) -> HEVC -> H.264.
    let codec = match requested_codec {
        VideoCodec::Av1 => {
            if MfHardwareDecoder::is_codec_supported(VideoCodec::Av1) {
                VideoCodec::Av1
            } else if MfHardwareDecoder::is_codec_supported(VideoCodec::Hevc) {
                tracing::warn!("Local Windows AV1 hardware decoder unavailable; negotiating HEVC automatically");
                VideoCodec::Hevc
            } else {
                tracing::warn!("Local Windows AV1 & HEVC decoders unavailable; negotiating H.264 automatically");
                VideoCodec::H264
            }
        }
        VideoCodec::Hevc => {
            if MfHardwareDecoder::is_codec_supported(VideoCodec::Hevc) {
                VideoCodec::Hevc
            } else {
                tracing::warn!("Local Windows HEVC Media Foundation decoder unavailable; negotiating H.264 automatically");
                VideoCodec::H264
            }
        }
        VideoCodec::H264 => VideoCodec::H264,
    };

    let raw_direct_list: Vec<String> = args.connect.iter().cloned().collect();
    let mut direct_addrs: Vec<SocketAddr> = resolve_endpoints_dual_stack(&raw_direct_list).await;
    let relay_addrs: Vec<SocketAddr> = resolve_ipv4_endpoints(&args.relay).await;
    if direct_addrs.is_empty() && relay_addrs.is_empty() {
        direct_addrs.push("127.0.0.1:19850".parse()?);
    }

    let effective_secret = resolve_client_secret(&args.secret);
    let requested_fps = sw_proto::clamp_target_fps(args.fps);
    let t0 = Instant::now();
    let mut session = connect_client_smart_with_options(
        &direct_addrs,
        &relay_addrs,
        args.host_id.trim(),
        &effective_secret,
        args.force_relay,
        codec,
        3840,
        2160,
        requested_fps,
        args.bitrate_kbps,
        args.yuv444,
        Duration::from_secs(6),
        None,
    )
    .await?;
    let handshake_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let neg = session.negotiated.clone();
    let mut active_codec = neg.preferred_codec;
    let mut active_yuv444 = neg.prefer_yuv444;
    let format_codec_badge = |c: VideoCodec, yuv444: bool| -> String {
        format!(
            "{} {}",
            c.name().to_ascii_uppercase(),
            if yuv444 { "4:4:4" } else { "4:2:0" }
        )
    };
    let mut active_codec_label = format_codec_badge(active_codec, active_yuv444);
    tracing::info!(
        host = %session.peer_addr(),
        route = session.route_mode().label(),
        handshake_ms = format!("{handshake_ms:.2}"),
        width = neg.max_width,
        height = neg.max_height,
        codec = active_codec.name(),
        yuv444 = active_yuv444,
        fps = neg.target_fps,
        bitrate_kbps = neg.target_bitrate_kbps,
        psk_auth = !effective_secret.is_empty(),
        "Connected via SilkWarp v5 AEAD UDP"
    );

    let mut route_cn = match session.route_mode() {
        sw_transport::RouteMode::DirectLan => "局域网直连",
        sw_transport::RouteMode::PublicP2P => "公网P2P",
        sw_transport::RouteMode::PublicRelay => "公网中继",
    };

    let mut audio_volume: u8 = args.audio_volume.min(150);
    let mut audio_device_id: Option<String> = Some(args.audio_device.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut audio_player = if args.bench_seconds == 0 && !args.no_audio {
        WasapiAudioPlayer::new_for_device(audio_device_id.as_deref(), audio_volume)
            .or_else(|_| WasapiAudioPlayer::new_for_device(None, audio_volume))
            .ok()
    } else {
        None
    };
    if let Some(id) = audio_player
        .as_ref()
        .map(|p| p.device_id())
        .filter(|s| !s.is_empty())
    {
        audio_device_id = Some(id.to_string());
    }
    let mut audio_device_label = audio_player
        .as_ref()
        .map(|p| p.device_name().to_string())
        .unwrap_or_else(|| {
            if args.no_audio {
                "已禁用音频".to_string()
            } else {
                "默认输出".to_string()
            }
        });

    let hk_overrides = if args.bench_seconds == 0 {
        load_hotkey_overrides()
    } else {
        HotkeyOverrides::default()
    };
    let mut resolved_hotkeys = ResolvedHotkeys::from_overrides(&hk_overrides);
    let mut hotkey_watcher = HotkeyFileWatcher::new(resolved_hotkeys.clone());
    let mut last_hotkey_watch = Instant::now();
    let mut title_hotkey_hint = format_title_hotkey_hint(&resolved_hotkeys);

    let mut startup_hotkey_conflict = false;
    let (mut viewer, mut yuv444_downgrade_toast_shown) = if args.bench_seconds == 0 {
        // Preserve remote display aspect ratio while fitting cleanly inside 1600x900 initially
        let src_w = f64::from(neg.max_width.max(640));
        let src_h = f64::from(neg.max_height.max(400));
        let scale = (1600.0 / src_w).min(900.0 / src_h).min(1.0);
        let init_w = ((src_w * scale).round() as u32).max(640);
        let init_h = ((src_h * scale).round() as u32).max(400);
        let mut win = NativeViewerWindow::new_with_hotkeys(
            &format!(
                "SilkWarp v5 | {} {}x{} {} | {}",
                route_cn,
                neg.max_width,
                neg.max_height,
                neg.preferred_codec.name(),
                title_hotkey_hint
            ),
            init_w,
            init_h,
            resolved_hotkeys.clone(),
        )?;
        win.update_hud_telemetry(HudTelemetry {
            route_label: route_cn.to_string(),
            rtt_ms: 0.0,
            fps: 0.0,
            bitrate_kbps: neg.target_bitrate_kbps,
            is_fullscreen: false,
            host_muted: false,
            local_volume_pct: audio_volume,
            audio_device_label: audio_device_label.clone(),
            stream_width: neg.max_width,
            stream_height: neg.max_height,
            ars_scale_pct: 100,
            scale_reason: StreamScaleReason::None,
            passthrough_active: false,
            resolution_overridden: false,
            loss_permille: 0,
            nack_recovered: 0,
            fec_recovered: 0,
            codec_name: active_codec_label.clone(),
            capture_backend_tag: "DXGI零拷贝".to_string(),
            rx_bitrate_kbps: 0,
            privacy_curtain_active: false,
            relative_mouse_active: false,
            mic_active: false,
            file_transfer: None,
        });
        let hk_report = probe_hotkey_conflicts_with_overrides(&hk_overrides);
        if hk_report.conflict_count > 0 {
            if let Some(short_list) = format_conflict_summary(&hk_report, 3) {
                tracing::warn!(
                    conflicts = hk_report.conflict_count,
                    summary = %short_list,
                    "Local OS hotkey conflicts detected at viewer startup"
                );
                win.set_hotkey_conflicts(Some(short_list.clone()));
                win.show_hud_toast_for(
                    &format!(
                        "⚠ {} 个快捷键被本机其他软件占用（{}），可在控制台修改或用工具条",
                        hk_report.conflict_count, short_list
                    ),
                    Duration::from_millis(5000),
                );
                startup_hotkey_conflict = true;
            }
        }
        let mut yuv444_init_toast_shown = false;
        if !startup_hotkey_conflict {
            if requested_codec == VideoCodec::Av1 && codec != VideoCodec::Av1 {
                win.show_hud_toast_for(
                    &format!(
                        "ℹ 本机无 AV1 硬解，已自动切换 {}",
                        codec.name().to_ascii_uppercase()
                    ),
                    Duration::from_millis(4000),
                );
            } else if codec == VideoCodec::Av1 && active_codec != VideoCodec::Av1 {
                win.show_hud_toast_for(
                    &format!(
                        "ℹ 远端暂不支持 AV1 硬编，已自动使用 {}",
                        active_codec.name().to_ascii_uppercase()
                    ),
                    Duration::from_millis(4000),
                );
            } else if args.yuv444 && !active_yuv444 {
                win.show_hud_toast_for(
                    "ℹ 当前显卡/驱动不支持 4:4:4，已自动使用 BT.709 4:2:0",
                    Duration::from_millis(4000),
                );
                yuv444_init_toast_shown = true;
            }
        }
        (Some(win), yuv444_init_toast_shown)
    } else {
        (None, false)
    };

    let headless_dev = if viewer.is_none() {
        create_hardware_d3d11_device().ok()
    } else {
        None
    };
    let mut yuv444_fallback_requested = false;
    let mut force_hud_refresh = false;
    let mut decoder = match MfHardwareDecoder::new_with_chroma(
        viewer.as_ref().map(|v| v.device()).or(headless_dev.as_ref()),
        active_codec,
        u32::from(neg.max_width),
        u32::from(neg.max_height),
        active_yuv444,
    ) {
        Ok(d) => d,
        Err(err) if active_yuv444 => {
            tracing::warn!(%err, "Initial YUV 4:4:4 decoder init failed; falling back to 4:2:0");
            active_yuv444 = false;
            yuv444_fallback_requested = true;
            active_codec_label = format_codec_badge(active_codec, active_yuv444);
            force_hud_refresh = true;
            if !startup_hotkey_conflict && !yuv444_downgrade_toast_shown {
                yuv444_downgrade_toast_shown = true;
                if let Some(v) = viewer.as_mut() {
                    v.show_hud_toast_for(
                        "ℹ 当前显卡/驱动不支持 4:4:4，已自动使用 BT.709 4:2:0",
                        Duration::from_millis(4000),
                    );
                }
            }
            MfHardwareDecoder::new_with_chroma(
                viewer.as_ref().map(|v| v.device()).or(headless_dev.as_ref()),
                active_codec,
                u32::from(neg.max_width),
                u32::from(neg.max_height),
                false,
            )?
        }
        Err(err) => return Err(err),
    };

    let mut assembler = FecFrameAssembler::new(32);
    let mut telemetry = ReceiverTelemetry::new();
    // Use exact 1-RTT measured inside `perform_client_handshake_on_route` (excludes local GUI/D3D11/MF
    // init and LAN broadcast wait so low-latency LAN never gets misclassified as high-RTT!).
    let init_rtt_us = session.initial_rtt_us().clamp(4_000, 1_500_000);
    telemetry.seed_rtt_us(init_rtt_us);
    assembler.set_rtt_ms((init_rtt_us / 1000).max(4));
    let mut rx_buf = vec![0u8; 65536];

    // Flush stale VideoShard/AudioFrame packets that queued during GUI window / D3D11 / decoder init (~300-800ms),
    // while preserving initial DisplayList & CursorShape/CursorState metadata!
    let mut initial_display_list: Option<DisplayListPacket> = None;
    while let Some((hdr, body)) = session.try_recv_packet(&mut rx_buf) {
        match hdr.kind {
            PacketKind::DisplayList => {
                if let Ok(dl) = DisplayListPacket::decode(&body) {
                    initial_display_list = Some(dl);
                }
            }
            PacketKind::CursorShape => {
                if let Ok(shape) = CursorShape::decode(&body) {
                    if let Some(v) = viewer.as_ref() {
                        v.update_cursor_shape(&shape);
                    }
                }
            }
            PacketKind::CursorState => {
                if let Ok(cs) = CursorState::decode(&body) {
                    if let Some(v) = viewer.as_ref() {
                        v.update_cursor_state(cs.shape_id, cs.visible);
                    }
                }
            }
            _ => {}
        }
    }
    let mut display_list: Vec<DisplayInfo> = Vec::new();
    let mut active_display_index: u8 = 0;
    let mut native_w: u16 = neg.max_width;
    let mut native_h: u16 = neg.max_height;
    let mut initial_display_count: usize = 0;
    if let Some(dl) = initial_display_list {
        initial_display_count = dl.displays.len();
        active_display_index = dl.active_index;
        display_list = dl.displays.clone();
        if let Some(active_d) = display_list
            .iter()
            .find(|d| d.index == active_display_index)
            .or_else(|| display_list.first())
        {
            if active_d.width >= 64 && active_d.height >= 64 {
                native_w = active_d.width;
                native_h = active_d.height;
            }
        }
        let uipi = display_list.iter().any(|d| d.name.contains("[UIPI]"));
        tracing::info!(
            active = active_display_index,
            displays = display_list.len(),
            details = ?display_list,
            "Received initial host multi-monitor display list"
        );
        if let Some(v) = viewer.as_mut() {
            v.set_displays(&display_list, active_display_index);
            if uipi && !startup_hotkey_conflict {
                v.show_hud_toast("⚠ 远端前景窗口为管理员权限，请在被控端开启「管理员权限受控」");
            }
        }
    }
    let mut session_clarity_lock = args.no_ars;
    {
        let init_rc = ControlReconfig {
            force_keyframe: true,
            request_cursor_shape: true,
            ars_mode: if session_clarity_lock {
                ArsModeRequest::ClarityLockNative as u8
            } else {
                ArsModeRequest::Unchanged as u8
            },
            chroma_mode: initial_control_reconfig_chroma(
                args.yuv444,
                active_yuv444,
                yuv444_fallback_requested,
            ) as u8,
            ..ControlReconfig::default()
        };
        let mut init_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
        init_rc.encode(&mut init_buf);
        let _ = session
            .send_packet(PacketKind::ControlReconfig, 0, &init_buf)
            .await;
        // Seed host pacing immediately with the measured 1-RTT handshake duration + fire immediate Ping
        // so high-RTT Mesh/VPN routes engage smooth token-bucket pacing from frame #1!
        let init_fb = telemetry.build_report(0, false);
        let mut init_fb_buf = Vec::with_capacity(32);
        init_fb.encode(&mut init_fb_buf);
        let _ = session
            .send_packet(PacketKind::FeedbackReport, 0, &init_fb_buf)
            .await;
        let _ = session
            .send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes())
            .await;
    }

    let started = Instant::now();
    let mut session_started_at = Instant::now();
    let mut last_feedback = Instant::now();
    let mut last_ping = Instant::now();
    let mut last_title_update = Instant::now();
    let mut last_pli_sent: Option<Instant> = None;
    let mut last_rx_packet_at = Instant::now();
    let mut last_video_frame_at = Instant::now();
    let mut clipboard_sync = ClipboardSync::new();
    let mut clip_img_asm = ClipboardImageAssembler::new();
    let mut clip_img_tx = ClipboardImageTxQueue::new();
    let mut clip_img_buf: Vec<u8> = Vec::with_capacity(1100);
    let mut last_clipboard_poll = Instant::now();
    let mut last_loss_permille: u16 = 0;
    let mut privacy_curtain_active = false;
    let mut pending_curtain_enable_at: Option<Instant> = None;
    let mut last_transfer_hud_refresh = Instant::now();
    let mut last_transfer_active_hud = false;
    let mut awaiting_keyframe = false;
    let mut awaiting_keyframe_since: Option<Instant> = None;
    let mut consecutive_decode_errors: u32 = 0;
    let mut reconnect_rx: Option<
        std::sync::mpsc::Receiver<Result<sw_transport::EncryptedUdpSession>>,
    > = None;
    let mut last_reconnect_attempt: Option<Instant> = None;
    let mut consecutive_reconnect_attempts: u32 = 0;
    let mut last_failed_relay: Option<SocketAddr> = None;
    let mut frames_since_reconnect: u64 = 0;
    let mut active_bitrate_kbps = neg.target_bitrate_kbps;
    let mut stream_w: u16 = neg.max_width;
    let mut stream_h: u16 = neg.max_height;
    let mut last_frame_flags: u16 = 0;
    let mut remote_res_modified = false;
    let mut resolution_cycle_idx: usize = 0;
    let mut pending_res: Option<PendingResolutionChange> = None;
    let mut passthrough_mode = false;
    let mut relative_mouse_mode = false;
    // Bidirectional voice: strictly default MUTED (zero mic handle, zero traffic until user opts in!)
    // Session-level monotonic `mic_seq` persists across mute/unmute toggles so host audio reorder
    // buffer never sees a reset-to-zero drop storm.
    let mut mic_enabled = false;
    let mut mic_worker: Option<ClientMicWorker> = None;
    let mic_seq = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    // Background mid-session Relay -> Direct seamless upgrade state machine (30s -> 60s -> 120s backoff)
    let mut upgrade_failures: u32 = 0;
    let mut last_upgrade_attempt: Option<Instant> = None;
    let mut upgrade_rx: Option<std::sync::mpsc::Receiver<Option<DirectUpgradeResult>>> = None;
    let mut wake_toast_shown = false;
    let mut host_muted = false;
    let mut window_frames_in_period: u64 = 0;
    let mut acked_frame_id: u32 = 0;
    let mut pending_pli = false;
    let mut decoded_frames: u64 = 0;
    let mut audio_frames_rx: u64 = 0;
    let mut display_count: usize = initial_display_count;
    let mut cursor_separated_frames: u64 = 0;
    let mut cursor_shapes_received: u64 = 0;
    let mut cursor_states_received: u64 = 0;
    let mut total_decode_us: u64 = 0;
    let mut total_e2e_us: u64 = 0;
    let mut mid_bench_reconfig_sent = false;
    let mut current_rx_kbps: u32 = 0;
    let mut input_buf: Vec<u8> = Vec::with_capacity(16);
    let mut nack_buf: Vec<u8> = Vec::with_capacity(64);
    let mut fb_buf: Vec<u8> = Vec::with_capacity(32);
    let mut ft_buf: Vec<u8> = Vec::with_capacity(1200);
    let mut file_sender = file_sender::FileSender::new(TransferDirection::ClientToHost, "远端桌面");
    let mut file_receiver = file_sender::FileReceiver::new_with_resolver(Box::new(
        file_sender::resolve_downloads_silkwarp_dir,
    ));
    let mut last_ft_rx_idle_check = Instant::now();

    loop {
        if args.bench_seconds > 0 {
            let elapsed = started.elapsed();
            if !mid_bench_reconfig_sent
                && elapsed >= Duration::from_secs(args.bench_seconds / 2).max(Duration::from_secs(1))
            {
                mid_bench_reconfig_sent = true;
                let rc = ControlReconfig {
                    target_bitrate_kbps: (args.bitrate_kbps / 2).max(6_000),
                    force_keyframe: true,
                    request_cursor_shape: true,
                    ..ControlReconfig::default()
                };
                let mut buf = Vec::new();
                rc.encode(&mut buf);
                let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
                tracing::info!(
                    new_bitrate_kbps = rc.target_bitrate_kbps,
                    "Sent mid-stream live bitrate reconfigure (zero restart test)"
                );
            }
            if elapsed >= Duration::from_secs(args.bench_seconds) {
                break;
            }
        }

        let mut dropped_files_batch: Vec<std::path::PathBuf> = Vec::new();
        if let Some(v) = viewer.as_mut() {
            // 1. Handle floating HUD toolbar mouse actions (works even when remote app steals hotkeys!)
            let hud_actions = v.poll_hud_actions();
            let mut hud_needs_refresh = std::mem::take(&mut force_hud_refresh);
            for hact in hud_actions {
                match hact {
                    HudAction::ToggleFullscreen => {
                        let fs = v.toggle_fullscreen();
                        if !fs && relative_mouse_mode {
                            relative_mouse_mode = v.is_relative_mouse_mode();
                        }
                        if fs {
                            v.show_hud_toast(&format_fullscreen_enter_toast(&resolved_hotkeys));
                        } else {
                            v.show_hud_toast("✓ 已退出全屏");
                        }
                        hud_needs_refresh = true;
                    }
                    HudAction::CycleBitrate => {
                        active_bitrate_kbps = if active_bitrate_kbps <= 6_000 {
                            10_000
                        } else if active_bitrate_kbps <= 14_000 {
                            20_000
                        } else if active_bitrate_kbps <= 26_000 {
                            35_000
                        } else {
                            5_000
                        };
                        let rc = ControlReconfig {
                            target_bitrate_kbps: active_bitrate_kbps,
                            ..ControlReconfig::default()
                        };
                        let mut buf = Vec::new();
                        rc.encode(&mut buf);
                        let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
                        v.show_hud_toast(&format!("✓ 画质切换 {}M", active_bitrate_kbps / 1000));
                        hud_needs_refresh = true;
                    }
                    HudAction::SwitchNextMonitor => {
                        remote_res_modified = false;
                        pending_res = None;
                        let _ = session
                            .send_packet(
                                PacketKind::SystemAction,
                                0,
                                &[RemoteSystemAction::SwitchNextMonitor as u8],
                            )
                            .await;
                        v.show_hud_toast("✓ 已切换远程显示器");
                        hud_needs_refresh = true;
                    }
                    HudAction::SelectMonitor(idx) => {
                        if idx != active_display_index {
                            remote_res_modified = false;
                            pending_res = None;
                            hud_needs_refresh = true;
                        }
                        handle_select_monitor(&session, v, &display_list, active_display_index, idx)
                            .await;
                    }
                    HudAction::ToggleHostMute => {
                        host_muted = !host_muted;
                        let _ = session
                            .send_packet(
                                PacketKind::SystemAction,
                                0,
                                &[RemoteSystemAction::ToggleHostMute as u8],
                            )
                            .await;
                        v.show_hud_toast(if host_muted {
                            "✓ 已开启远程防打扰静音"
                        } else {
                            "✓ 已恢复远程声音"
                        });
                        hud_needs_refresh = true;
                    }
                    HudAction::VolumeStep(delta) => {
                        audio_volume = step_local_volume(audio_volume, delta);
                        if let Some(player) = audio_player.as_mut() {
                            player.set_volume_percent(audio_volume);
                        }
                        v.show_hud_toast(&format!("🔊 本地音量：{}%", audio_volume));
                        hud_needs_refresh = true;
                    }
                    HudAction::SetLocalVolume(vol) => {
                        audio_volume = vol.min(150);
                        if let Some(player) = audio_player.as_mut() {
                            player.set_volume_percent(audio_volume);
                        }
                        if audio_volume == 0 {
                            v.show_hud_toast("🔇 本地音频已静音（点击恢复 100%）");
                        } else {
                            v.show_hud_toast(&format!("🔊 本地音量已恢复 {}%", audio_volume));
                        }
                        hud_needs_refresh = true;
                    }
                    HudAction::CycleAudioDevice => {
                        if args.no_audio {
                            v.show_hud_toast("当前会话已禁用音频播放");
                        } else {
                            let devices = list_audio_output_devices();
                            if devices.is_empty() {
                                v.show_hud_toast("未检测到可用音频输出设备");
                            } else if devices.len() == 1 && audio_player.is_some() {
                                v.show_hud_toast("当前仅检测到 1 个可用音频输出设备");
                            } else {
                                let cur_idx = audio_device_id
                                    .as_deref()
                                    .and_then(|id| devices.iter().position(|d| d.id == id))
                                    .or_else(|| {
                                        devices.iter().position(|d| d.name == audio_device_label)
                                    })
                                    .unwrap_or(0);
                                let next_dev = &devices[(cur_idx + 1) % devices.len()];
                                // Drop old WASAPI render client BEFORE opening the new endpoint (no reconnect!).
                                drop(audio_player.take());
                                match WasapiAudioPlayer::new_for_device(
                                    Some(&next_dev.id),
                                    audio_volume,
                                ) {
                                    Ok(player) => {
                                        audio_device_id = if player.device_id().is_empty() {
                                            Some(next_dev.id.clone())
                                        } else {
                                            Some(player.device_id().to_string())
                                        };
                                        audio_device_label = player.device_name().to_string();
                                        audio_player = Some(player);
                                        v.show_hud_toast(&format!(
                                            "🎧 已切换输出：{}（{}%）",
                                            audio_device_label, audio_volume
                                        ));
                                    }
                                    Err(err) => {
                                        tracing::warn!(%err, device = %next_dev.name, "Failed to switch WASAPI output device; restoring default");
                                        audio_player =
                                            WasapiAudioPlayer::new_for_device(None, audio_volume)
                                                .ok();
                                        audio_device_id = audio_player
                                            .as_ref()
                                            .map(|p| p.device_id())
                                            .filter(|s| !s.is_empty())
                                            .map(str::to_string);
                                        audio_device_label = audio_player
                                            .as_ref()
                                            .map(|p| p.device_name().to_string())
                                            .unwrap_or_else(|| "默认输出".to_string());
                                        v.show_hud_toast(&format!(
                                            "⚠ 切换失败，已回退：{}",
                                            audio_device_label
                                        ));
                                    }
                                }
                                hud_needs_refresh = true;
                            }
                        }
                    }
                    HudAction::RestoreResolution => {
                        let (cur_scale_reason, cur_scale_pct) = classify_stream_scale(
                            last_frame_flags,
                            stream_w,
                            native_w,
                            remote_res_modified,
                            is_active_display_gdi(&display_list, active_display_index),
                        );
                        if !remote_res_modified
                            && cur_scale_reason == StreamScaleReason::NetworkArs
                            && cur_scale_pct < 100
                        {
                            // User clicked "原屏" while downscaled by network ARS: lock native 100% clarity for this session!
                            session_clarity_lock = true;
                            let rc = ControlReconfig {
                                force_keyframe: true,
                                ars_mode: ArsModeRequest::ClarityLockNative as u8,
                                ..ControlReconfig::default()
                            };
                            let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                            rc.encode(&mut buf);
                            let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
                            v.show_hud_toast("✓ 已恢复并锁定原画 100% 清晰度...");
                        } else if !remote_res_modified && stream_w == native_w && stream_h == native_h {
                            v.show_hud_toast(&format!(
                                "当前已是远端原始分辨率 {stream_w}×{stream_h}"
                            ));
                        } else {
                            send_resolution_request(
                                &session,
                                v,
                                &mut pending_res,
                                0,
                                0,
                                true,
                                "原屏",
                                stream_w,
                                stream_h,
                                native_w,
                                native_h,
                            )
                            .await;
                        }
                    }
                    HudAction::MatchLocalResolution => {
                        let (lw, lh) = v.local_monitor_resolution();
                        let lbl = format!("本机 {lw}×{lh}");
                        send_resolution_request(
                            &session,
                            v,
                            &mut pending_res,
                            lw,
                            lh,
                            false,
                            &lbl,
                            stream_w,
                            stream_h,
                            native_w,
                            native_h,
                        )
                        .await;
                    }
                    HudAction::SetResolution(tw, th) => {
                        let lbl = format!("{tw}×{th}");
                        send_resolution_request(
                            &session,
                            v,
                            &mut pending_res,
                            tw,
                            th,
                            false,
                            &lbl,
                            stream_w,
                            stream_h,
                            native_w,
                            native_h,
                        )
                        .await;
                    }
                    HudAction::TogglePassthrough => {
                        passthrough_mode = !passthrough_mode;
                        v.set_passthrough_mode(passthrough_mode);
                        if passthrough_mode {
                            let (msg, dur) = format_passthrough_enter_toast(&resolved_hotkeys);
                            v.show_hud_toast_for(&msg, dur);
                        } else {
                            v.show_hud_toast("✓ 已退出全键透传，恢复本地快捷键");
                        }
                        hud_needs_refresh = true;
                    }
                    HudAction::ToggleRelativeMouse => {
                        let next_rel = !relative_mouse_mode;
                        relative_mouse_mode = v.set_relative_mouse_mode(next_rel);
                        if relative_mouse_mode {
                            let (msg, dur) = format_relative_mouse_enter_toast(&resolved_hotkeys);
                            v.show_hud_toast_for(&msg, dur);
                        } else if next_rel {
                            v.show_hud_toast("⚠ 无法锁定鼠标光标，已保持普通指针模式");
                        } else {
                            v.show_hud_toast("✓ 已退出相对鼠标模式，恢复本地指针");
                        }
                        hud_needs_refresh = true;
                    }
                    HudAction::ToggleMic => {
                        if mic_enabled {
                            if let Some(w) = mic_worker.take() {
                                w.stop_and_join();
                            }
                            mic_enabled = false;
                            v.show_hud_toast("🔇 已闭麦（麦克风已释放）");
                        } else {
                            let mic_dev_id = resolve_mic_input_device_id(
                                &args.mic_device,
                                &list_audio_input_devices(),
                            );
                            match ClientMicWorker::start(mic_dev_id, mic_seq.clone()) {
                                Ok(worker) => {
                                    let dev_name = worker.device_name().to_string();
                                    mic_worker = Some(worker);
                                    mic_enabled = true;
                                    v.show_hud_toast(&format!(
                                        "🎙 已开麦：{}（静音自动省流）",
                                        dev_name
                                    ));
                                }
                                Err(err) => {
                                    tracing::warn!(%err, "Failed to open WASAPI microphone for bidirectional voice");
                                    mic_worker = None;
                                    mic_enabled = false;
                                    v.show_hud_toast("⚠ 未检测到可用麦克风或系统麦克风权限被拒绝");
                                }
                            }
                        }
                        hud_needs_refresh = true;
                    }
                    HudAction::SendClipboard => {
                        match clipboard_sync.capture_current_payload_now() {
                            Some(ClipboardPayload::Text(cp)) => {
                                let mut cp_buf = Vec::with_capacity(cp.text.len() + 12);
                                cp.encode(&mut cp_buf);
                                let _ = session
                                    .send_packet(PacketKind::ClipboardText, 0, &cp_buf)
                                    .await;
                                v.show_hud_toast("✓ 已推送剪贴板文字至远程");
                            }
                            Some(ClipboardPayload::Image {
                                image_id,
                                png_bytes,
                                ..
                            }) => {
                                let chunks = clip_img_tx.enqueue(image_id, &png_bytes);
                                if chunks > 0 {
                                    v.show_hud_toast(&format!(
                                        "✓ 正在推送剪贴板图片（{} KB）至远程",
                                        (png_bytes.len() / 1024).max(1)
                                    ));
                                } else {
                                    v.show_hud_toast("⚠ 剪贴板图片超过 4MB 上限，无法推送");
                                }
                            }
                            None => {
                                v.show_hud_toast("当前剪贴板无文字或图片内容");
                            }
                        }
                    }
                    HudAction::TogglePrivacyCurtain => {
                        let gdi_now = (last_frame_flags & frame_flags::CAPTURE_GDI_FALLBACK) != 0
                            || is_active_display_gdi(&display_list, active_display_index);
                        if !privacy_curtain_active && gdi_now {
                            pending_curtain_enable_at = None;
                            v.show_hud_toast(
                                "⚠ 远端为 GDI 兼容采集或系统不支持防窥黑屏，已安全拒绝开启",
                            );
                        } else {
                            let target_act = if privacy_curtain_active {
                                pending_curtain_enable_at = None;
                                RemoteSystemAction::DisablePrivacyCurtain
                            } else {
                                pending_curtain_enable_at = Some(Instant::now());
                                RemoteSystemAction::EnablePrivacyCurtain
                            };
                            let _ = session
                                .send_packet(PacketKind::SystemAction, 0, &[target_act as u8])
                                .await;
                            v.show_hud_toast(if privacy_curtain_active {
                                "正在关闭远端防窥黑屏..."
                            } else {
                                "正在开启远端防窥黑屏..."
                            });
                        }
                    }
                    HudAction::CancelFileTransfer => {
                        let mut cancelled = false;
                        if let Some(cancel) = file_sender.cancel_all() {
                            ft_buf.clear();
                            cancel.encode(&mut ft_buf);
                            let _ = session
                                .send_packet(PacketKind::FileTransfer, 0, &ft_buf)
                                .await;
                            cancelled = true;
                        }
                        if let Some(cancel) = file_receiver.cancel_active() {
                            ft_buf.clear();
                            cancel.encode(&mut ft_buf);
                            let _ = session
                                .send_packet(PacketKind::FileTransfer, 0, &ft_buf)
                                .await;
                            cancelled = true;
                        }
                        if cancelled {
                            v.show_hud_toast("✓ 已取消当前文件传输");
                            hud_needs_refresh = true;
                        }
                    }
                    HudAction::RemoteAction(act) => {
                        let _ = session
                            .send_packet(PacketKind::SystemAction, 0, &[act as u8])
                            .await;
                        v.show_hud_toast(remote_action_toast(act));
                    }
                    HudAction::Disconnect => {
                        if relative_mouse_mode {
                            let _ = v.set_relative_mouse_mode(false);
                        }
                        if let Some(w) = mic_worker.take() {
                            w.stop_and_join();
                        }
                        emergency_release_cursor_clip();
                        if let Some(cancel) = file_sender.cancel_all() {
                            ft_buf.clear();
                            cancel.encode(&mut ft_buf);
                            let _ = session.send_packet(PacketKind::FileTransfer, 0, &ft_buf).await;
                        }
                        if let Some(cancel) = file_receiver.cancel_active() {
                            ft_buf.clear();
                            cancel.encode(&mut ft_buf);
                            let _ = session.send_packet(PacketKind::FileTransfer, 0, &ft_buf).await;
                        }
                        let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;
                        return Ok(());
                    }
                    HudAction::Expand | HudAction::Collapse | HudAction::ToggleShortcuts => {}
                }
            }

            // 2. Drain Win32 events with MouseMoveAbs coalescing & MouseMoveRel saturating accumulation
            //    (prevents 1000Hz gaming mouse UDP flood while preserving 100% raw relative motion!)
            let mut latest_mouse_move: Option<InputEvent> = None;
            let mut pending_rel_move: Option<(i16, i16)> = None;
            for ev in v.pump_events() {
                match ev {
                    ViewerEvent::Input(inp @ InputEvent::MouseMoveAbs { .. }) => {
                        latest_mouse_move = Some(inp);
                    }
                    ViewerEvent::Input(InputEvent::MouseMoveRel { dx, dy }) => {
                        accumulate_rel_mouse_delta(&mut pending_rel_move, dx, dy);
                    }
                    ViewerEvent::Input(inp) => {
                        if reconnect_rx.is_none() {
                            // Flush latest cursor position / accumulated relative delta right before any click/wheel/key!
                            if let Some(mv) = latest_mouse_move.take() {
                                input_buf.clear();
                                mv.encode(&mut input_buf);
                                let _ = session.send_packet(PacketKind::InputEvent, 0, &input_buf).await;
                            }
                            if let Some((rx, ry)) = pending_rel_move.take() {
                                input_buf.clear();
                                InputEvent::MouseMoveRel { dx: rx, dy: ry }.encode(&mut input_buf);
                                let _ = session.send_packet(PacketKind::InputEvent, 0, &input_buf).await;
                            }
                            input_buf.clear();
                            inp.encode(&mut input_buf);
                            let _ = session.send_packet(PacketKind::InputEvent, 0, &input_buf).await;
                        } else {
                            latest_mouse_move = None;
                            pending_rel_move = None;
                        }
                    }
                    ViewerEvent::LiveBitrateKbps(kbps) => {
                        active_bitrate_kbps = kbps;
                        let rc = ControlReconfig {
                            target_bitrate_kbps: kbps,
                            ..ControlReconfig::default()
                        };
                        let mut buf = Vec::new();
                        rc.encode(&mut buf);
                        let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
                        hud_needs_refresh = true;
                    }
                    ViewerEvent::ToggleHostMute => {
                        host_muted = !host_muted;
                        let _ = session
                            .send_packet(
                                PacketKind::SystemAction,
                                0,
                                &[RemoteSystemAction::ToggleHostMute as u8],
                            )
                            .await;
                        hud_needs_refresh = true;
                    }
                    ViewerEvent::SwitchNextMonitor => {
                        remote_res_modified = false;
                        pending_res = None;
                        let _ = session
                            .send_packet(
                                PacketKind::SystemAction,
                                0,
                                &[RemoteSystemAction::SwitchNextMonitor as u8],
                            )
                            .await;
                        hud_needs_refresh = true;
                    }
                    ViewerEvent::SelectMonitor(idx) => {
                        if idx != active_display_index {
                            remote_res_modified = false;
                            pending_res = None;
                            hud_needs_refresh = true;
                        }
                        handle_select_monitor(&session, v, &display_list, active_display_index, idx)
                            .await;
                    }
                    ViewerEvent::CycleResolutionPreset => {
                        let (lw, lh) = v.local_monitor_resolution();
                        match next_resolution_preset(
                            &mut resolution_cycle_idx,
                            lw,
                            lh,
                            stream_w,
                            stream_h,
                            remote_res_modified,
                        ) {
                            Some(ResolutionPreset::RestoreOriginal) => {
                                send_resolution_request(
                                    &session,
                                    v,
                                    &mut pending_res,
                                    0,
                                    0,
                                    true,
                                    "原屏",
                                    stream_w,
                                    stream_h,
                                    native_w,
                                    native_h,
                                )
                                .await;
                            }
                            Some(ResolutionPreset::MatchLocal(tw, th)) => {
                                let lbl = format!("本机 {tw}×{th}");
                                send_resolution_request(
                                    &session,
                                    v,
                                    &mut pending_res,
                                    tw,
                                    th,
                                    false,
                                    &lbl,
                                    stream_w,
                                    stream_h,
                                    native_w,
                                    native_h,
                                )
                                .await;
                            }
                            Some(ResolutionPreset::Fixed(tw, th)) => {
                                let lbl = format!("{tw}×{th}");
                                send_resolution_request(
                                    &session,
                                    v,
                                    &mut pending_res,
                                    tw,
                                    th,
                                    false,
                                    &lbl,
                                    stream_w,
                                    stream_h,
                                    native_w,
                                    native_h,
                                )
                                .await;
                            }
                            None => {
                                v.show_hud_toast(&format!(
                                    "当前已是远端原始分辨率 {stream_w}×{stream_h}"
                                ));
                            }
                        }
                    }
                    ViewerEvent::TogglePassthrough => {
                        passthrough_mode = !passthrough_mode;
                        v.set_passthrough_mode(passthrough_mode);
                        if passthrough_mode {
                            let (msg, dur) = format_passthrough_enter_toast(&resolved_hotkeys);
                            v.show_hud_toast_for(&msg, dur);
                        } else {
                            v.show_hud_toast("✓ 已退出全键透传，恢复本地快捷键");
                        }
                        hud_needs_refresh = true;
                    }
                    ViewerEvent::ToggleRelativeMouse => {
                        let next_rel = !relative_mouse_mode;
                        relative_mouse_mode = v.set_relative_mouse_mode(next_rel);
                        if relative_mouse_mode {
                            let (msg, dur) = format_relative_mouse_enter_toast(&resolved_hotkeys);
                            v.show_hud_toast_for(&msg, dur);
                        } else if next_rel {
                            v.show_hud_toast("⚠ 无法锁定鼠标光标，已保持普通指针模式");
                        } else {
                            v.show_hud_toast("✓ 已退出相对鼠标模式，恢复本地指针");
                        }
                        hud_needs_refresh = true;
                    }
                    ViewerEvent::RelativeMouseReleasedByOs => {
                        if relative_mouse_mode {
                            relative_mouse_mode = false;
                            v.show_hud_toast("✓ 窗口失焦，已自动退出相对鼠标模式");
                            hud_needs_refresh = true;
                        }
                    }
                    ViewerEvent::ToggleFullscreen => {
                        let fs = v.toggle_fullscreen();
                        if !fs && relative_mouse_mode {
                            relative_mouse_mode = v.is_relative_mouse_mode();
                        }
                        if fs {
                            v.show_hud_toast(&format_fullscreen_enter_toast(&resolved_hotkeys));
                        } else {
                            v.show_hud_toast("✓ 已退出全屏");
                        }
                        hud_needs_refresh = true;
                    }
                    ViewerEvent::ToggleHud => {
                        v.toggle_hud_expanded();
                    }
                    ViewerEvent::RemoteAction(act) => {
                        if act == RemoteSystemAction::TogglePrivacyCurtain {
                            let gdi_now = (last_frame_flags & frame_flags::CAPTURE_GDI_FALLBACK) != 0
                                || is_active_display_gdi(&display_list, active_display_index);
                            if !privacy_curtain_active && gdi_now {
                                pending_curtain_enable_at = None;
                                v.show_hud_toast(
                                    "⚠ 远端为 GDI 兼容采集或系统不支持防窥黑屏，已安全拒绝开启",
                                );
                            } else {
                                let target_act = if privacy_curtain_active {
                                    pending_curtain_enable_at = None;
                                    RemoteSystemAction::DisablePrivacyCurtain
                                } else {
                                    pending_curtain_enable_at = Some(Instant::now());
                                    RemoteSystemAction::EnablePrivacyCurtain
                                };
                                let _ = session
                                    .send_packet(PacketKind::SystemAction, 0, &[target_act as u8])
                                    .await;
                                v.show_hud_toast(if privacy_curtain_active {
                                    "正在关闭远端防窥黑屏..."
                                } else {
                                    "正在开启远端防窥黑屏..."
                                });
                            }
                        } else {
                            let _ = session
                                .send_packet(PacketKind::SystemAction, 0, &[act as u8])
                                .await;
                            v.show_hud_toast(remote_action_toast(act));
                        }
                    }
                    ViewerEvent::DropFiles(paths) => {
                        dropped_files_batch.extend(paths);
                    }
                    ViewerEvent::Closed => {
                        if relative_mouse_mode {
                            let _ = v.set_relative_mouse_mode(false);
                        }
                        if let Some(w) = mic_worker.take() {
                            w.stop_and_join();
                        }
                        emergency_release_cursor_clip();
                        if let Some(cancel) = file_sender.cancel_all() {
                            ft_buf.clear();
                            cancel.encode(&mut ft_buf);
                            let _ = session.send_packet(PacketKind::FileTransfer, 0, &ft_buf).await;
                        }
                        if let Some(cancel) = file_receiver.cancel_active() {
                            ft_buf.clear();
                            cancel.encode(&mut ft_buf);
                            let _ = session.send_packet(PacketKind::FileTransfer, 0, &ft_buf).await;
                        }
                        let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;
                        return Ok(());
                    }
                }
            }
            if reconnect_rx.is_none() {
                if let Some(mv) = latest_mouse_move.take() {
                    input_buf.clear();
                    mv.encode(&mut input_buf);
                    let _ = session.send_packet(PacketKind::InputEvent, 0, &input_buf).await;
                }
                if let Some((rx, ry)) = pending_rel_move.take() {
                    input_buf.clear();
                    InputEvent::MouseMoveRel { dx: rx, dy: ry }.encode(&mut input_buf);
                    let _ = session.send_packet(PacketKind::InputEvent, 0, &input_buf).await;
                }
            }
            // Mid-stream lock-free hot reload of %APPDATA%\SilkWarpV5\hotkeys.json every 1.5s
            if last_hotkey_watch.elapsed() >= Duration::from_millis(1500) {
                last_hotkey_watch = Instant::now();
                if let Some((new_overrides, new_hotkeys)) =
                    hotkey_watcher.poll_if_changed_with_overrides()
                {
                    let exited_passthrough =
                        passthrough_mode && !new_hotkeys.has_passthrough_toggle_binding();
                    if exited_passthrough {
                        passthrough_mode = false;
                        v.set_passthrough_mode(false);
                    }
                    resolved_hotkeys = new_hotkeys.clone();
                    title_hotkey_hint = format_title_hotkey_hint(&resolved_hotkeys);
                    v.set_hotkeys(new_hotkeys);
                    let hk_report = probe_hotkey_conflicts_with_overrides(&new_overrides);
                    v.set_hotkey_conflicts(format_conflict_summary(&hk_report, 3));
                    let rtt_ms = telemetry.last_rtt_us as f64 / 1000.0;
                    let gdi_disp = is_active_display_gdi(&display_list, active_display_index);
                    let (scale_reason, scale_pct) = if decoded_frames > 0 {
                        classify_stream_scale(
                            last_frame_flags,
                            stream_w,
                            native_w,
                            remote_res_modified,
                            gdi_disp,
                        )
                    } else {
                        (StreamScaleReason::None, 100)
                    };
                    let scale_tag = format_title_scale_tag(scale_reason, scale_pct);
                    let fps_now = (window_frames_in_period as f64)
                        / last_title_update.elapsed().as_secs_f64().max(0.1);
                    let rel_prefix = if relative_mouse_mode {
                        format_relative_mouse_title_prefix(&resolved_hotkeys)
                    } else {
                        String::new()
                    };
                    v.set_title(&format!(
                        "{rel_prefix}SilkWarp v5 | {} {}x{}{} | {:.0} FPS | {:.1} Mbps | RTT {:.0}ms | {}",
                        route_cn,
                        stream_w,
                        stream_h,
                        scale_tag,
                        fps_now.min(144.0),
                        current_rx_kbps as f64 / 1000.0,
                        rtt_ms,
                        title_hotkey_hint
                    ));
                    v.show_hud_toast(if exited_passthrough {
                        "✓ 快捷键已热更新 · 透传热键已禁用，已自动退出全键透传"
                    } else {
                        "✓ 快捷键配置已热更新"
                    });
                    hud_needs_refresh = true;
                }
            }
            let transfer_active_now = file_sender.is_active_or_queued() || file_receiver.is_active();
            if transfer_active_now != last_transfer_active_hud {
                last_transfer_active_hud = transfer_active_now;
                last_transfer_hud_refresh = Instant::now();
                hud_needs_refresh = true;
            } else if transfer_active_now
                && last_transfer_hud_refresh.elapsed() >= Duration::from_millis(250)
            {
                last_transfer_hud_refresh = Instant::now();
                hud_needs_refresh = true;
            }
            if hud_needs_refresh {
                let rtt_ms = telemetry.last_rtt_us as f64 / 1000.0;
                let fps_now = (window_frames_in_period as f64)
                    / last_title_update.elapsed().as_secs_f64().max(0.1);
                let gdi_disp = is_active_display_gdi(&display_list, active_display_index);
                let (scale_reason, scale_pct) = if decoded_frames > 0 {
                    classify_stream_scale(
                        last_frame_flags,
                        stream_w,
                        native_w,
                        remote_res_modified,
                        gdi_disp,
                    )
                } else {
                    (StreamScaleReason::None, 100)
                };
                v.update_hud_telemetry(HudTelemetry {
                    route_label: route_cn.to_string(),
                    rtt_ms,
                    fps: fps_now.min(144.0),
                    bitrate_kbps: active_bitrate_kbps,
                    is_fullscreen: v.is_fullscreen(),
                    host_muted,
                    local_volume_pct: audio_volume,
                    audio_device_label: audio_device_label.clone(),
                    stream_width: stream_w,
                    stream_height: stream_h,
                    ars_scale_pct: scale_pct,
                    scale_reason,
                    passthrough_active: passthrough_mode,
                    resolution_overridden: remote_res_modified,
                    loss_permille: last_loss_permille,
                    nack_recovered: assembler.nack_recovered_frames,
                    fec_recovered: assembler.total_recovered_shards,
                    codec_name: active_codec_label.clone(),
                    capture_backend_tag: capture_backend_label_from_flags(
                        last_frame_flags,
                        gdi_disp,
                    ),
                    rx_bitrate_kbps: current_rx_kbps,
                    privacy_curtain_active,
                    relative_mouse_active: relative_mouse_mode,
                    mic_active: mic_enabled,
                    file_transfer: build_hud_transfer_progress(&file_sender, &file_receiver),
                });
            }
            if v.is_closed() {
                if relative_mouse_mode {
                    let _ = v.set_relative_mouse_mode(false);
                }
                break;
            }
        }
        // Bidirectional client microphone worker drain (non-blocking bounded sync_channel(8), zero loop jitter)
        if args.bench_seconds == 0 && mic_enabled {
            let mut mic_failed = false;
            if let Some(worker) = mic_worker.as_ref() {
                loop {
                    match worker.rx.try_recv() {
                        Ok(Ok(pkt_bytes)) => {
                            if reconnect_rx.is_none() {
                                let _ = session
                                    .send_packet(PacketKind::MicAudioFrame, 0, &pkt_bytes)
                                    .await;
                            }
                        }
                        Ok(Err(err)) => {
                            tracing::warn!(%err, "Client WASAPI microphone capture error; muting safely");
                            mic_failed = true;
                            break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            tracing::warn!("Client WASAPI microphone worker disconnected; muting safely");
                            mic_failed = true;
                            break;
                        }
                    }
                }
            }
            if mic_failed {
                if let Some(w) = mic_worker.take() {
                    w.stop_and_join();
                }
                mic_enabled = false;
                force_hud_refresh = true;
                if let Some(v) = viewer.as_mut() {
                    v.show_hud_toast("⚠ 麦克风设备已断开，已自动闭麦");
                }
            }
        }
        // Pending resolution feedback timeout & delayed unchanged-DisplayList evaluation
        if let Some(p) = pending_res.as_ref() {
            let rtt_ms = (telemetry.last_rtt_us / 1000).max(4);
            let expire_limit = Duration::from_millis(3000)
                .max(pending_resolution_settle_delay(rtt_ms) + Duration::from_millis(1500));
            if p.sent_at.elapsed() >= expire_limit {
                pending_res = None;
            } else if should_settle_unchanged_resolution(
                p.sent_at.elapsed(),
                p.unchanged_display_list_at.map(|t| t.elapsed()),
                rtt_ms,
            ) {
                let p = pending_res.take().unwrap();
                if let Some(v) = viewer.as_mut() {
                    if p.is_restore {
                        remote_res_modified = false;
                        v.show_hud_toast(&format!(
                            "✓ 已恢复远端原始分辨率 {native_w}×{native_h}"
                        ));
                    } else if native_w == p.target_w && native_h == p.target_h {
                        v.show_hud_toast(&format!("当前已是 {native_w}×{native_h}"));
                    } else if stream_w != native_w || stream_h != native_h {
                        remote_res_modified = true;
                        v.show_hud_toast(&format!(
                            "⚠ 远端不支持系统切换，已自动启用 GPU 缩放 {stream_w}×{stream_h}"
                        ));
                    } else {
                        v.show_hud_toast(&format!(
                            "⚠ 远端屏幕不支持 {}×{}，保持当前 {native_w}×{native_h}",
                            p.target_w, p.target_h
                        ));
                    }
                }
            }
        }
        if !dropped_files_batch.is_empty() {
            let step = file_sender.enqueue_files(dropped_files_batch);
            send_file_step(&session, &mut viewer, &mut ft_buf, step).await;
        }
        if args.bench_seconds == 0 && reconnect_rx.is_none() && file_sender.is_active_or_queued() {
            let rtt_ms = (telemetry.last_rtt_us / 1000).max(4);
            let video_congested =
                awaiting_keyframe || (current_rx_kbps > 0 && current_rx_kbps < 2_500);
            let step = file_sender.poll_outbound(
                Instant::now(),
                session.route_mode(),
                rtt_ms,
                video_congested,
            );
            send_file_step(&session, &mut viewer, &mut ft_buf, step).await;
        }
        if args.bench_seconds == 0
            && reconnect_rx.is_none()
            && file_receiver.is_active()
            && last_ft_rx_idle_check.elapsed() >= Duration::from_secs(2)
        {
            last_ft_rx_idle_check = Instant::now();
            let outcome = file_receiver.poll_idle_timeout();
            send_receiver_outcome(&session, &mut viewer, &mut ft_buf, outcome).await;
        }

        // Automatic bidirectional local -> remote UTF-8 text & PNG image clipboard sync (loop-free)
        if args.bench_seconds == 0
            && reconnect_rx.is_none()
            && last_clipboard_poll.elapsed() >= Duration::from_millis(450)
        {
            last_clipboard_poll = Instant::now();
            clip_img_asm.gc_expired(Instant::now());
            if let Some(payload) = clipboard_sync.poll_local_payload() {
                match payload {
                    ClipboardPayload::Text(cp) => {
                        let mut cp_buf = Vec::with_capacity(cp.text.len() + 12);
                        cp.encode(&mut cp_buf);
                        let _ = session
                            .send_packet(PacketKind::ClipboardText, 0, &cp_buf)
                            .await;
                    }
                    ClipboardPayload::Image {
                        image_id,
                        png_bytes,
                        ..
                    } => {
                        let chunks = clip_img_tx.enqueue(image_id, &png_bytes);
                        tracing::info!(
                            image_id,
                            bytes = png_bytes.len(),
                            chunks,
                            "Queued local client clipboard PNG image for paced sync"
                        );
                    }
                }
            }
        }
        // Non-blocking route- & congestion-aware paced outbound clipboard image chunks (never stalls 0ms input/video!)
        if args.bench_seconds == 0 && reconnect_rx.is_none() && !clip_img_tx.is_empty() {
            let video_congested =
                awaiting_keyframe || (current_rx_kbps > 0 && current_rx_kbps < 2_500);
            for chunk in clip_img_tx.drain_paced_for_route(
                Instant::now(),
                session.route_mode(),
                video_congested,
            ) {
                clip_img_buf.clear();
                chunk.encode(&mut clip_img_buf);
                let _ = session
                    .send_packet(PacketKind::ClipboardImage, 0, &clip_img_buf)
                    .await;
            }
        }

        // Non-blocking background auto-reconnect: NEVER blocks Win32 message pump / HUD / input!
        if args.bench_seconds == 0 {
            if let Some(rx) = reconnect_rx.as_ref() {
                match rx.try_recv() {
                    Ok(Ok(new_sess)) => {
                        reconnect_rx = None;
                        session = new_sess;
                        route_cn = match session.route_mode() {
                            sw_transport::RouteMode::DirectLan => "局域网直连",
                            sw_transport::RouteMode::PublicP2P => "公网P2P",
                            sw_transport::RouteMode::PublicRelay => "公网中继",
                        };
                        let new_neg = session.negotiated.clone();
                        let codec_or_chroma_changed = new_neg.preferred_codec != active_codec
                            || new_neg.prefer_yuv444 != decoder.prefer_yuv444();
                        active_codec = new_neg.preferred_codec;
                        active_yuv444 = new_neg.prefer_yuv444;
                        let mut reconnect_yuv444_fallback = false;
                        upgrade_rx = None;
                        upgrade_failures = 0;
                        last_upgrade_attempt = None;
                        if new_neg.max_width >= 64
                            && new_neg.max_height >= 64
                            && (new_neg.max_width != stream_w
                                || new_neg.max_height != stream_h
                                || codec_or_chroma_changed)
                        {
                            match MfHardwareDecoder::new_with_chroma(
                                viewer.as_ref().map(|v| v.device()).or(headless_dev.as_ref()),
                                active_codec,
                                u32::from(new_neg.max_width),
                                u32::from(new_neg.max_height),
                                active_yuv444,
                            ) {
                                Ok(rebuilt) => {
                                    decoder = rebuilt;
                                    stream_w = new_neg.max_width;
                                    stream_h = new_neg.max_height;
                                }
                                Err(err) if active_yuv444 => {
                                    tracing::warn!(%err, "Reconnect YUV 4:4:4 decoder init failed; falling back to 4:2:0");
                                    active_yuv444 = false;
                                    yuv444_fallback_requested = true;
                                    reconnect_yuv444_fallback = true;
                                    if let Ok(rebuilt) = MfHardwareDecoder::new_with_chroma(
                                        viewer.as_ref().map(|v| v.device()).or(headless_dev.as_ref()),
                                        active_codec,
                                        u32::from(new_neg.max_width),
                                        u32::from(new_neg.max_height),
                                        false,
                                    ) {
                                        decoder = rebuilt;
                                        stream_w = new_neg.max_width;
                                        stream_h = new_neg.max_height;
                                    }
                                }
                                Err(err) => {
                                    tracing::warn!(%err, "Reconnect decoder rebuild failed; flushing existing decoder");
                                    decoder.flush();
                                }
                            }
                        } else {
                            decoder.flush();
                        }
                        active_codec_label = format_codec_badge(active_codec, active_yuv444);
                        assembler = FecFrameAssembler::new(32);
                        telemetry = ReceiverTelemetry::new();
                        let clamped_rtt_us = session.initial_rtt_us().clamp(4_000, 1_500_000);
                        telemetry.seed_rtt_us(clamped_rtt_us);
                        assembler.set_rtt_ms((clamped_rtt_us / 1000).max(4));
                        awaiting_keyframe = false;
                        awaiting_keyframe_since = None;
                        consecutive_decode_errors = 0;
                        session_started_at = Instant::now();
                        frames_since_reconnect = 0;
                        last_rx_packet_at = Instant::now();
                        last_video_frame_at = Instant::now();
                        // Keep `target_bitrate_kbps: 0` so the host's gentle slow-start protects the
                        // first IDR after weak-link reconnect (ceiling is already in HandshakeHello).
                        clip_img_asm = ClipboardImageAssembler::new();
                        clip_img_tx.clear();
                        privacy_curtain_active = false;
                        pending_curtain_enable_at = None;
                        force_hud_refresh = true;
                        let rc = ControlReconfig {
                            force_keyframe: true,
                            request_cursor_shape: true,
                            ars_mode: if session_clarity_lock {
                                ArsModeRequest::ClarityLockNative as u8
                            } else {
                                ArsModeRequest::Unchanged as u8
                            },
                            chroma_mode: if reconnect_yuv444_fallback {
                                ChromaModeRequest::Yuv420 as u8
                            } else {
                                ChromaModeRequest::Unchanged as u8
                            },
                            ..ControlReconfig::default()
                        };
                        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                        rc.encode(&mut buf);
                        let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
                        let init_fb = telemetry.build_report(0, false);
                        fb_buf.clear();
                        init_fb.encode(&mut fb_buf);
                        let _ = session
                            .send_packet(PacketKind::FeedbackReport, 0, &fb_buf)
                            .await;
                        let _ = session
                            .send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes())
                            .await;
                        if let Some(v) = viewer.as_mut() {
                            v.show_hud_toast(&format!("✓ 已自动恢复重连（{route_cn}）"));
                        }
                        tracing::info!(
                            route = session.route_mode().label(),
                            rtt_ms = clamped_rtt_us / 1000,
                            "Auto-reconnected SilkWarp v5 session cleanly"
                        );
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "Background auto-reconnect attempt failed; will retry");
                        reconnect_rx = None;
                        last_reconnect_attempt = Some(Instant::now());
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        reconnect_rx = None;
                        last_reconnect_attempt = Some(Instant::now());
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }
            }

            // First-frame wake guard: if connected cleanly yet 0 frames decoded after 1.6s (remote display waking up /
            // UU 超级屏 switching), show reassuring HUD status & re-request IDR every 1s until first frame arrives!
            if decoded_frames == 0
                && reconnect_rx.is_none()
                && session_started_at.elapsed() >= Duration::from_millis(1600)
                && last_pli_sent.is_none_or(|t| t.elapsed() >= Duration::from_millis(1200))
            {
                last_pli_sent = Some(Instant::now());
                if !wake_toast_shown {
                    wake_toast_shown = true;
                    if let Some(v) = viewer.as_mut() {
                        v.show_hud_toast("正在唤醒远程屏幕，请稍候...");
                    }
                }
                let rc = ControlReconfig {
                    force_keyframe: true,
                    request_cursor_shape: true,
                    ..ControlReconfig::default()
                };
                let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                rc.encode(&mut pli_buf);
                let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
            }

            let live_rtt_ms_pre = (telemetry.last_rtt_us / 1000).max(4);
            let net_stalled =
                last_rx_packet_at.elapsed() >= rtt_scaled_net_stall_timeout(live_rtt_ms_pre);
            let video_stalled = decoded_frames > 0
                && last_video_frame_at.elapsed()
                    >= rtt_scaled_video_reconnect_timeout(live_rtt_ms_pre);
            let first_frame_stalled =
                decoded_frames == 0 && session_started_at.elapsed() >= Duration::from_millis(8500);
            if (net_stalled || video_stalled || first_frame_stalled)
                && reconnect_rx.is_none()
                && last_reconnect_attempt
                    .is_none_or(|t| t.elapsed() >= reconnect_retry_cooldown(consecutive_reconnect_attempts))
            {
                last_reconnect_attempt = Some(Instant::now());
                consecutive_reconnect_attempts = consecutive_reconnect_attempts.saturating_add(1);
                if let Some(bad_relay) = session.active_relay_addr() {
                    last_failed_relay = Some(bad_relay);
                }
                if let Some(cancel) = file_sender.cancel_all() {
                    ft_buf.clear();
                    cancel.encode(&mut ft_buf);
                    let _ = session.send_packet(PacketKind::FileTransfer, 0, &ft_buf).await;
                }
                if let Some(cancel) = file_receiver.cancel_active() {
                    ft_buf.clear();
                    cancel.encode(&mut ft_buf);
                    let _ = session.send_packet(PacketKind::FileTransfer, 0, &ft_buf).await;
                }
                // CRITICAL: notify the old host session to tear down immediately so BOTH upgraded
                // hosts (active preemption) and legacy v5 hosts release the old session in 1 RTT
                // instead of remaining deadlocked for 10 seconds!
                let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;
                if let Some(v) = viewer.as_mut() {
                    v.show_hud_toast("网络波动，后台自动重连中...");
                    v.set_title("SilkWarp v5 | 网络波动，后台自动重连中...");
                }
                let (rtx, rrx) = std::sync::mpsc::channel();
                let raw_direct: Vec<String> = args.connect.iter().cloned().collect();
                let raw_relays = args.relay.clone();
                let d_addrs_fallback = direct_addrs.clone();
                let r_addrs_fallback = relay_addrs.clone();
                let hid = args.host_id.trim().to_string();
                let sec = effective_secret.trim().to_string();
                // If direct/Mesh route stalls repeatedly while relays exist, alternate trying relay
                // on even attempts so a blackholed/high-loss VPN tunnel heals automatically!
                let f_relay = args.force_relay
                    || (!r_addrs_fallback.is_empty()
                        && consecutive_reconnect_attempts >= 2
                        && (consecutive_reconnect_attempts & 1) == 0);
                let demoted_relay = last_failed_relay;
                let fps_arg = requested_fps;
                let br_arg = active_bitrate_kbps;
                let want_yuv444 = (args.yuv444 || active_yuv444) && !yuv444_fallback_requested;
                upgrade_rx = None;
                std::thread::spawn(move || {
                    let res = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(anyhow::Error::from)
                        .and_then(|rt| {
                            rt.block_on(async move {
                                // Re-resolve DDNS dual-stack (IPv6+IPv4) hostnames dynamically on reconnect;
                                // sw-relay endpoints remain strictly IPv4-only to avoid polluting 0.0.0.0:0.
                                let fresh_direct = resolve_endpoints_dual_stack(&raw_direct).await;
                                let fresh_relays = resolve_ipv4_endpoints(&raw_relays).await;
                                let d_addrs = if fresh_direct.is_empty() {
                                    d_addrs_fallback
                                } else {
                                    fresh_direct
                                };
                                let r_addrs = if fresh_relays.is_empty() {
                                    r_addrs_fallback
                                } else {
                                    fresh_relays
                                };
                                connect_client_smart_with_options(
                                    &d_addrs,
                                    &r_addrs,
                                    &hid,
                                    &sec,
                                    f_relay,
                                    codec,
                                    3840,
                                    2160,
                                    fps_arg,
                                    br_arg,
                                    want_yuv444,
                                    Duration::from_millis(4000),
                                    demoted_relay,
                                )
                                .await
                            })
                        });
                    let _ = rtx.send(res);
                });
                reconnect_rx = Some(rrx);
            }

            // Mid-session background Relay -> Direct seamless upgrade:
            //   1. Never preempts blindly: Stage 1 sends 29B stateless PSK-HMAC SW5U probes first!
            //   2. Only dials & preempts host when Stage 1 direct RTT clearly beats current relay RTT.
            //   3. Exponential backoff 30s -> 60s -> 120s on probe/connect failure; zero side effect on live relay stream!
            if let Some(urx) = upgrade_rx.as_ref() {
                match urx.try_recv() {
                    Ok(Some(upgraded)) => {
                        upgrade_rx = None;
                        upgrade_failures = 0;
                        last_upgrade_attempt = Some(Instant::now());
                        let old_route = route_cn;
                        session = upgraded.session;
                        route_cn = match session.route_mode() {
                            RouteMode::DirectLan => "局域网直连",
                            RouteMode::PublicP2P => "公网P2P",
                            RouteMode::PublicRelay => "公网中继",
                        };
                        let new_neg = session.negotiated.clone();
                        let codec_or_chroma_changed = new_neg.preferred_codec != active_codec
                            || new_neg.prefer_yuv444 != decoder.prefer_yuv444();
                        active_codec = new_neg.preferred_codec;
                        active_yuv444 = new_neg.prefer_yuv444;
                        let mut upgrade_yuv444_fallback = false;
                        if new_neg.max_width >= 64
                            && new_neg.max_height >= 64
                            && (new_neg.max_width != stream_w
                                || new_neg.max_height != stream_h
                                || codec_or_chroma_changed)
                        {
                            match MfHardwareDecoder::new_with_chroma(
                                viewer.as_ref().map(|v| v.device()).or(headless_dev.as_ref()),
                                active_codec,
                                u32::from(new_neg.max_width),
                                u32::from(new_neg.max_height),
                                active_yuv444,
                            ) {
                                Ok(rebuilt) => {
                                    decoder = rebuilt;
                                    stream_w = new_neg.max_width;
                                    stream_h = new_neg.max_height;
                                }
                                Err(err) if active_yuv444 => {
                                    tracing::warn!(%err, "Direct-upgrade YUV 4:4:4 decoder init failed; falling back to 4:2:0");
                                    active_yuv444 = false;
                                    yuv444_fallback_requested = true;
                                    upgrade_yuv444_fallback = true;
                                    if let Ok(rebuilt) = MfHardwareDecoder::new_with_chroma(
                                        viewer.as_ref().map(|v| v.device()).or(headless_dev.as_ref()),
                                        active_codec,
                                        u32::from(new_neg.max_width),
                                        u32::from(new_neg.max_height),
                                        false,
                                    ) {
                                        decoder = rebuilt;
                                        stream_w = new_neg.max_width;
                                        stream_h = new_neg.max_height;
                                    }
                                }
                                Err(err) => {
                                    tracing::warn!(%err, "Direct-upgrade decoder rebuild failed; flushing existing decoder");
                                    decoder.flush();
                                }
                            }
                        } else {
                            decoder.flush();
                        }
                        active_codec_label = format_codec_badge(active_codec, active_yuv444);
                        assembler = FecFrameAssembler::new(32);
                        let clamped_rtt_us = session.initial_rtt_us().clamp(2_000, 1_500_000);
                        telemetry.seed_rtt_us(clamped_rtt_us);
                        assembler.set_rtt_ms((clamped_rtt_us / 1000).max(2));
                        awaiting_keyframe = false;
                        awaiting_keyframe_since = None;
                        consecutive_decode_errors = 0;
                        last_rx_packet_at = Instant::now();
                        last_video_frame_at = Instant::now();
                        force_hud_refresh = true;
                        let rc = ControlReconfig {
                            force_keyframe: true,
                            request_cursor_shape: true,
                            ars_mode: if session_clarity_lock {
                                ArsModeRequest::ClarityLockNative as u8
                            } else {
                                ArsModeRequest::Unchanged as u8
                            },
                            chroma_mode: if upgrade_yuv444_fallback {
                                ChromaModeRequest::Yuv420 as u8
                            } else if active_yuv444 {
                                ChromaModeRequest::Yuv444 as u8
                            } else {
                                ChromaModeRequest::Unchanged as u8
                            },
                            ..ControlReconfig::default()
                        };
                        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                        rc.encode(&mut buf);
                        let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
                        let upg_fb = telemetry.build_report(acked_frame_id, false);
                        fb_buf.clear();
                        upg_fb.encode(&mut fb_buf);
                        let _ = session.send_packet(PacketKind::FeedbackReport, 0, &fb_buf).await;
                        let _ = session
                            .send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes())
                            .await;
                        let display_rtt_ms = upgraded.direct_rtt_ms.max(1);
                        tracing::info!(
                            from = old_route,
                            to = route_cn,
                            peer = %session.peer_addr(),
                            rtt_ms = display_rtt_ms,
                            "Background mid-session Relay -> Direct upgrade committed seamlessly"
                        );
                        if let Some(v) = viewer.as_mut() {
                            v.show_hud_toast(&format!(
                                "⚡ 已后台无感升级至直连（RTT {}ms）",
                                display_rtt_ms
                            ));
                        }
                    }
                    Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        upgrade_rx = None;
                        upgrade_failures = upgrade_failures.saturating_add(1);
                        last_upgrade_attempt = Some(Instant::now());
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }
            }
            if !args.force_relay
                && !args.no_direct_upgrade
                && session.route_mode() == RouteMode::PublicRelay
                && reconnect_rx.is_none()
                && upgrade_rx.is_none()
                && (!direct_addrs.is_empty()
                    || args.connect.is_some()
                    || !args.host_id.trim().is_empty())
                && decoded_frames >= 30
                && !file_sender.is_active_or_queued()
                && !file_receiver.is_active()
                && session_started_at.elapsed() >= Duration::from_secs(30)
                && last_upgrade_attempt
                    .is_none_or(|t| t.elapsed() >= direct_upgrade_backoff(upgrade_failures))
            {
                last_upgrade_attempt = Some(Instant::now());
                let (utx, urx) = std::sync::mpsc::channel();
                let raw_direct: Vec<String> = args.connect.iter().cloned().collect();
                let d_addrs_fallback = direct_addrs.clone();
                let hid = args.host_id.trim().to_string();
                let sec = effective_secret.trim().to_string();
                let relay_rtt_ms = if telemetry.last_rtt_us > 0 {
                    telemetry.last_rtt_us / 1000
                } else {
                    session.initial_rtt_us() / 1000
                };
                let fps_arg = requested_fps;
                let br_arg = active_bitrate_kbps;
                let want_yuv444 = (args.yuv444 || active_yuv444) && !yuv444_fallback_requested;
                std::thread::spawn(move || {
                    let upgraded = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .ok()
                        .and_then(|rt| {
                            rt.block_on(async move {
                                let fresh_direct = resolve_endpoints_dual_stack(&raw_direct).await;
                                let candidates = if fresh_direct.is_empty() {
                                    d_addrs_fallback
                                } else {
                                    fresh_direct
                                };
                                probe_direct_upgrade_session(
                                    &candidates,
                                    &hid,
                                    &sec,
                                    relay_rtt_ms,
                                    codec,
                                    3840,
                                    2160,
                                    fps_arg,
                                    br_arg,
                                    want_yuv444,
                                )
                                .await
                                .ok()
                                .flatten()
                            })
                        });
                    let _ = utx.send(upgraded);
                });
                upgrade_rx = Some(urx);
            }
        }

        let live_rtt_ms = (telemetry.last_rtt_us / 1000).max(4);
        let pli_cooldown = rtt_scaled_pli_cooldown(live_rtt_ms);
        let kf_wait_limit = rtt_scaled_keyframe_wait(live_rtt_ms);
        let stall_watchdog = rtt_scaled_video_stall_watchdog(live_rtt_ms);

        // Continuous PLI keep-pumping while awaiting a recovery IDR (active in both GUI & bench modes!)
        if awaiting_keyframe && reconnect_rx.is_none() {
            if awaiting_keyframe_since.is_some_and(|t| t.elapsed() >= kf_wait_limit) {
                decoder.flush();
                awaiting_keyframe = false;
                awaiting_keyframe_since = None;
            } else if last_pli_sent.is_none_or(|t| t.elapsed() >= pli_cooldown) {
                last_pli_sent = Some(Instant::now());
                let rc = ControlReconfig {
                    force_keyframe: true,
                    ..ControlReconfig::default()
                };
                let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                rc.encode(&mut pli_buf);
                let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
                let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
            }
        }

        // Video-stall watchdog: recover frozen frames in ~0.65s on LAN and ~1.15s on 270ms WAN/Mesh!
        if decoded_frames > 0
            && reconnect_rx.is_none()
            && last_video_frame_at.elapsed() >= stall_watchdog
            && last_pli_sent.is_none_or(|t| t.elapsed() >= pli_cooldown)
        {
            last_pli_sent = Some(Instant::now());
            if last_video_frame_at.elapsed() >= stall_watchdog + Duration::from_millis(750) {
                decoder.flush();
            }
            awaiting_keyframe = false;
            awaiting_keyframe_since = None;
            let rc = ControlReconfig {
                force_keyframe: true,
                ..ControlReconfig::default()
            };
            let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
            rc.encode(&mut pli_buf);
            let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
            let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
        }

        // CRITICAL: pause old-session Ping & FeedbackReport while background auto-reconnect is in flight
        // so we NEVER keep resetting the old session's host idle timeout during reconnect!
        // Proactive fast keepalive (200ms) when RX has been silent >=1.5s probes NAT mappings and
        // heals transient Wi-Fi micro-hiccups before the stall threshold ever triggers reconnect!
        let ping_interval = if last_rx_packet_at.elapsed() >= Duration::from_millis(1500) {
            Duration::from_millis(200)
        } else {
            Duration::from_millis(250)
        };
        if reconnect_rx.is_none() && last_ping.elapsed() >= ping_interval {
            last_ping = Instant::now();
            let _ = session.send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes()).await;
        }

        if reconnect_rx.is_none() && last_feedback.elapsed() >= Duration::from_millis(100) {
            last_feedback = Instant::now();
            let report = telemetry.build_report(acked_frame_id, pending_pli);
            current_rx_kbps = report.rx_bitrate_kbps;
            last_loss_permille = report.loss_permille;
            pending_pli = false;
            tracing::debug!(
                acked = report.acked_frame_id,
                loss_pm = report.loss_permille,
                grad_us = report.delay_gradient_us,
                rx_kbps = report.rx_bitrate_kbps,
                dropped = assembler.dropped_frames,
                nacks = assembler.total_nacks_sent,
                nack_ok = assembler.nack_recovered_frames,
                await_kf = awaiting_keyframe,
                decoded = decoded_frames,
                "rx telemetry tick"
            );
            fb_buf.clear();
            report.encode(&mut fb_buf);
            let _ = session.send_packet(PacketKind::FeedbackReport, 0, &fb_buf).await;
        }

        if let Some(v) = viewer.as_mut() {
            if reconnect_rx.is_none() && last_title_update.elapsed() >= Duration::from_millis(500) {
                let dt = last_title_update.elapsed().as_secs_f64().max(0.1);
                let fps_recent = window_frames_in_period as f64 / dt;
                window_frames_in_period = 0;
                last_title_update = Instant::now();
                let rtt_ms = telemetry.last_rtt_us as f64 / 1000.0;
                let gdi_disp = is_active_display_gdi(&display_list, active_display_index);
                let (scale_reason, scale_pct) = if decoded_frames > 0 {
                    classify_stream_scale(
                        last_frame_flags,
                        stream_w,
                        native_w,
                        remote_res_modified,
                        gdi_disp,
                    )
                } else {
                    (StreamScaleReason::None, 100)
                };
                let scale_tag = format_title_scale_tag(scale_reason, scale_pct);
                let rel_prefix = if relative_mouse_mode {
                    format_relative_mouse_title_prefix(&resolved_hotkeys)
                } else {
                    String::new()
                };
                v.set_title(&format!(
                    "{rel_prefix}SilkWarp v5 | {} {}x{}{} | {:.0} FPS | {:.1} Mbps | RTT {:.0}ms | {}",
                    route_cn,
                    stream_w,
                    stream_h,
                    scale_tag,
                    fps_recent,
                    current_rx_kbps as f64 / 1000.0,
                    rtt_ms,
                    title_hotkey_hint
                ));
                v.update_hud_telemetry(HudTelemetry {
                    route_label: route_cn.to_string(),
                    rtt_ms,
                    fps: fps_recent,
                    bitrate_kbps: active_bitrate_kbps,
                    is_fullscreen: v.is_fullscreen(),
                    host_muted,
                    local_volume_pct: audio_volume,
                    audio_device_label: audio_device_label.clone(),
                    stream_width: stream_w,
                    stream_height: stream_h,
                    ars_scale_pct: scale_pct,
                    scale_reason,
                    passthrough_active: passthrough_mode,
                    resolution_overridden: remote_res_modified,
                    loss_permille: last_loss_permille,
                    nack_recovered: assembler.nack_recovered_frames,
                    fec_recovered: assembler.total_recovered_shards,
                    codec_name: active_codec_label.clone(),
                    capture_backend_tag: capture_backend_label_from_flags(
                        last_frame_flags,
                        gdi_disp,
                    ),
                    rx_bitrate_kbps: current_rx_kbps,
                    privacy_curtain_active,
                    relative_mouse_active: relative_mouse_mode,
                    mic_active: mic_enabled,
                    file_transfer: build_hud_transfer_progress(&file_sender, &file_receiver),
                });
            }
        }

        // Batch-drain UDP receive queue: await first packet (4ms max), then drain up to 256 queued shards
        // immediately so post-fluctuation burst deliveries never build up latency in OS UDP buffers!
        let first_pkt =
            match tokio::time::timeout(Duration::from_millis(4), session.recv_packet(&mut rx_buf)).await {
                Ok(Ok(pkt)) => Some(pkt),
                _ => None,
            };

        let mut next_pkt = first_pkt;
        let mut drained_count = 0usize;
        let prev_drops_batch = assembler.dropped_frames;
        let prev_kf_drops_batch = assembler.dropped_keyframes;
        let mut ready_batch: Vec<ReassembledFrame> = Vec::new();
        let mut ft_rx_batch: Vec<FileTransferPacket> = Vec::new();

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
                        audio_frames_rx += 1;
                        if let Some(player) = audio_player.as_mut() {
                            let _ = player.play_packet(&apkt);
                        } else if apkt.codec == AudioCodec::ImaAdpcm {
                            let _ = decode_ima_adpcm(
                                &apkt.payload,
                                apkt.channels,
                                apkt.samples_per_channel,
                            );
                        }
                    }
                }
                PacketKind::DisplayList => {
                    if let Ok(dl) = DisplayListPacket::decode(&body) {
                        display_count = dl.displays.len();
                        active_display_index = dl.active_index;
                        display_list = dl.displays.clone();
                        let mut new_active_dims: Option<(u16, u16)> = None;
                        if let Some(active_d) = display_list
                            .iter()
                            .find(|d| d.index == active_display_index)
                            .or_else(|| display_list.first())
                        {
                            if active_d.width >= 64 && active_d.height >= 64 {
                                native_w = active_d.width;
                                native_h = active_d.height;
                                new_active_dims = Some((active_d.width, active_d.height));
                            }
                        }
                        let uipi = display_list.iter().any(|d| d.name.contains("[UIPI]"));
                        tracing::info!(
                            active = active_display_index,
                            displays = display_count,
                            details = ?display_list,
                            "Received host multi-monitor display list"
                        );
                        if let Some(v) = viewer.as_mut() {
                            v.set_displays(&display_list, active_display_index);
                            let mut handled_res_toast = false;
                            if let Some((new_w, new_h)) = new_active_dims {
                                if let Some(p) = pending_res.as_mut() {
                                    if (new_w, new_h) != (p.prev_native_w, p.prev_native_h) {
                                        let p = pending_res.take().unwrap();
                                        remote_res_modified = !p.is_restore;
                                        handled_res_toast = true;
                                        if p.is_restore {
                                            v.show_hud_toast(&format!(
                                                "✓ 已恢复远端原始分辨率 {new_w}×{new_h}"
                                            ));
                                        } else if new_w == p.target_w && new_h == p.target_h {
                                            v.show_hud_toast(&format!(
                                                "✓ 远程分辨率已切换至 {new_w}×{new_h}（断开自动恢复）"
                                            ));
                                        } else {
                                            v.show_hud_toast(&format!(
                                                "✓ 已切换至最接近支持分辨率 {new_w}×{new_h}（断开自动恢复）"
                                            ));
                                        }
                                        let rtt_ms = telemetry.last_rtt_us as f64 / 1000.0;
                                        let gdi_disp = is_active_display_gdi(
                                            &display_list,
                                            active_display_index,
                                        );
                                        let (dl_scale_reason, dl_scale_pct) =
                                            classify_stream_scale(
                                                last_frame_flags,
                                                new_w,
                                                new_w,
                                                remote_res_modified,
                                                gdi_disp,
                                            );
                                        v.update_hud_telemetry(HudTelemetry {
                                            route_label: route_cn.to_string(),
                                            rtt_ms,
                                            fps: (window_frames_in_period as f64)
                                                / last_title_update
                                                    .elapsed()
                                                    .as_secs_f64()
                                                    .max(0.1),
                                            bitrate_kbps: active_bitrate_kbps,
                                            is_fullscreen: v.is_fullscreen(),
                                            host_muted,
                                            local_volume_pct: audio_volume,
                                            audio_device_label: audio_device_label.clone(),
                                            stream_width: new_w,
                                            stream_height: new_h,
                                            ars_scale_pct: dl_scale_pct,
                                            scale_reason: dl_scale_reason,
                                            passthrough_active: passthrough_mode,
                                            resolution_overridden: remote_res_modified,
                                            loss_permille: last_loss_permille,
                                            nack_recovered: assembler.nack_recovered_frames,
                                            fec_recovered: assembler.total_recovered_shards,
                                            codec_name: active_codec_label.clone(),
                                            capture_backend_tag: capture_backend_label_from_flags(
                                                last_frame_flags,
                                                gdi_disp,
                                            ),
                                            rx_bitrate_kbps: current_rx_kbps,
                                            privacy_curtain_active,
                                            relative_mouse_active: relative_mouse_mode,
                                            mic_active: mic_enabled,
                                            file_transfer: build_hud_transfer_progress(
                                                &file_sender,
                                                &file_receiver,
                                            ),
                                        });
                                    } else {
                                        let rtt_ms = (telemetry.last_rtt_us / 1000).max(4);
                                        let dl_at = *p
                                            .unchanged_display_list_at
                                            .get_or_insert_with(Instant::now);
                                        if should_settle_unchanged_resolution(
                                            p.sent_at.elapsed(),
                                            Some(dl_at.elapsed()),
                                            rtt_ms,
                                        ) {
                                            let p = pending_res.take().unwrap();
                                            handled_res_toast = true;
                                            if p.is_restore {
                                                remote_res_modified = false;
                                                v.show_hud_toast(&format!(
                                                    "✓ 已恢复远端原始分辨率 {new_w}×{new_h}"
                                                ));
                                            } else if new_w == p.target_w && new_h == p.target_h {
                                                v.show_hud_toast(&format!(
                                                    "当前已是 {new_w}×{new_h}"
                                                ));
                                            } else if stream_w != new_w || stream_h != new_h {
                                                remote_res_modified = true;
                                                v.show_hud_toast(&format!(
                                                    "⚠ 远端不支持系统切换，已自动启用 GPU 缩放 {stream_w}×{stream_h}"
                                                ));
                                            } else {
                                                v.show_hud_toast(&format!(
                                                    "⚠ 远端屏幕不支持 {}×{}，保持当前 {new_w}×{new_h}",
                                                    p.target_w, p.target_h
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                            if uipi && !handled_res_toast {
                                v.show_hud_toast("⚠ 远端前景窗口为管理员权限，请在被控端开启「管理员权限受控」");
                            }
                        }
                    }
                }
                PacketKind::CursorShape => {
                    if let Ok(shape) = CursorShape::decode(&body) {
                        cursor_shapes_received += 1;
                        if let Some(v) = viewer.as_ref() {
                            v.update_cursor_shape(&shape);
                        }
                    }
                }
                PacketKind::CursorState => {
                    if let Ok(cs) = CursorState::decode(&body) {
                        cursor_states_received += 1;
                        if let Some(v) = viewer.as_ref() {
                            v.update_cursor_state(cs.shape_id, cs.visible);
                        }
                    }
                }
                PacketKind::ClipboardText => {
                    if args.bench_seconds == 0 {
                        if let Ok(cp) = ClipboardTextPacket::decode(&body) {
                            if clipboard_sync.apply_remote(&cp.text) {
                                if let Some(v) = viewer.as_mut() {
                                    v.show_hud_toast("✓ 已同步远程剪贴板");
                                }
                            }
                        }
                    }
                }
                PacketKind::ClipboardImage => {
                    if args.bench_seconds == 0 {
                        if let Ok(chunk) = ClipboardImageChunk::decode(&body) {
                            match clip_img_asm.push_chunk(&chunk) {
                                Ok(Some(img)) => {
                                    if clipboard_sync.apply_remote_image(&img.png_bytes) {
                                        if let Some(v) = viewer.as_mut() {
                                            v.show_hud_toast(&format!(
                                                "✓ 已同步远程剪贴板图片（{} KB）",
                                                (img.png_bytes.len() / 1024).max(1)
                                            ));
                                        }
                                    }
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    tracing::debug!(%err, "Dropped malformed incoming clipboard image chunk");
                                }
                            }
                        }
                    }
                }
                PacketKind::FileTransfer => {
                    if args.bench_seconds == 0 {
                        if let Ok(fp) = FileTransferPacket::decode(&body) {
                            ft_rx_batch.push(fp);
                        }
                    }
                }
                PacketKind::Pong => {
                    if body.len() >= 8 {
                        let sent = u64::from_le_bytes(body[0..8].try_into().unwrap());
                        let rtt = now_us().saturating_sub(sent);
                        if rtt < 5_000_000 {
                            telemetry.update_rtt_ewma(rtt as u32);
                            assembler.set_rtt_ms((telemetry.last_rtt_us / 1000).max(4));
                        }
                    }
                }
                _ => {}
            }

            if drained_count < 256 {
                drained_count += 1;
                next_pkt = session.try_recv_packet(&mut rx_buf);
            } else {
                next_pkt = None;
            }
        }

        if !ft_rx_batch.is_empty() {
            let rtt_ms = (telemetry.last_rtt_us / 1000).max(4);
            let now_ft = Instant::now();
            for fp in ft_rx_batch {
                match &fp {
                    FileTransferPacket::Offer { transfer_id, .. }
                    | FileTransferPacket::Chunk { transfer_id, .. } => {
                        if is_host_originated(*transfer_id) {
                            let outcome = file_receiver.handle_packet(fp);
                            send_receiver_outcome(&session, &mut viewer, &mut ft_buf, outcome)
                                .await;
                        }
                    }
                    FileTransferPacket::Cancel { transfer_id } => {
                        if is_host_originated(*transfer_id) {
                            let outcome = file_receiver.handle_packet(fp);
                            send_receiver_outcome(&session, &mut viewer, &mut ft_buf, outcome)
                                .await;
                        } else {
                            let step = file_sender.on_packet(fp, now_ft, rtt_ms);
                            send_file_step(&session, &mut viewer, &mut ft_buf, step).await;
                        }
                    }
                    FileTransferPacket::Ack {
                        transfer_id,
                        status,
                        ..
                    } => {
                        if *transfer_id == TRANSFER_ID_HOST_BIT
                            || *status == FileTransferStatus::NoClipboardFiles
                        {
                            let msg = match status {
                                FileTransferStatus::NoClipboardFiles => {
                                    "远端剪贴板暂无可拉取的文件或文件夹"
                                }
                                FileTransferStatus::RejectTooLarge => {
                                    "⚠ 远端剪贴板文件/文件夹超过 512 MB 上限"
                                }
                                _ => "⚠ 远端剪贴板拉取请求未能启动",
                            };
                            if let Some(v) = viewer.as_mut() {
                                v.show_hud_toast(msg);
                            }
                        } else if !is_host_originated(*transfer_id) {
                            let step = file_sender.on_packet(fp, now_ft, rtt_ms);
                            send_file_step(&session, &mut viewer, &mut ft_buf, step).await;
                        }
                    }
                }
            }
        }

        // 1. Emit selective 1-RTT NACK requests for any gapped/stalled partial frames before evicting!
        let now_tick = Instant::now();
        let nacks = assembler.poll_nacks(now_tick);
        if reconnect_rx.is_none() {
            for nack in nacks {
                nack_buf.clear();
                nack.encode(&mut nack_buf);
                let _ = session.send_packet(PacketKind::Nack, 0, &nack_buf).await;
            }
        }

        // 2. Evict only genuinely expired partial frames and drain newly unblocked ordered frames!
        ready_batch.extend(assembler.drain_ready(now_tick));

        // 3. If a frame genuinely expired even after FEC + NACK, trigger immediate compact PLI!
        let batch_has_kf = ready_batch
            .iter()
            .any(|f| (f.frame_flags & frame_flags::KEYFRAME) != 0);
        if assembler.dropped_frames > prev_drops_batch && !batch_has_kf {
            let new_drops = assembler.dropped_frames - prev_drops_batch;
            let new_kf_drops = assembler.dropped_keyframes - prev_kf_drops_batch;
            pending_pli = true;
            if new_kf_drops > 0 || new_drops >= 3 {
                awaiting_keyframe = true;
                awaiting_keyframe_since.get_or_insert_with(Instant::now);
            }
            if reconnect_rx.is_none() && last_pli_sent.is_none_or(|t| t.elapsed() >= pli_cooldown) {
                last_pli_sent = Some(Instant::now());
                let rc = ControlReconfig {
                    force_keyframe: true,
                    ..ControlReconfig::default()
                };
                let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                rc.encode(&mut pli_buf);
                let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
            }
        }

        // 4. Decode & present all ready frames in strict frame order
        let batch_len = ready_batch.len();
        for (batch_idx, frame) in ready_batch.into_iter().enumerate() {
            acked_frame_id = frame.frame_id;
            let prev_frame_flags = last_frame_flags;
            last_frame_flags = frame.frame_flags;
            let curtain_now = (frame.frame_flags & frame_flags::PRIVACY_CURTAIN_ACTIVE) != 0;
            if curtain_now {
                pending_curtain_enable_at = None;
            } else if pending_curtain_enable_at
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(800))
            {
                pending_curtain_enable_at = None;
                if let Some(v) = viewer.as_mut() {
                    v.show_hud_toast(
                        "⚠ 远端为 GDI 兼容采集或系统不支持防窥黑屏，已安全拒绝开启",
                    );
                }
            }
            if curtain_now != privacy_curtain_active {
                privacy_curtain_active = curtain_now;
                force_hud_refresh = true;
                if let Some(v) = viewer.as_mut() {
                    v.show_hud_toast(if privacy_curtain_active {
                        "🛡 已开启远端防窥黑屏（物理屏已遮蔽，断开自动恢复）"
                    } else {
                        "✓ 已关闭远端防窥黑屏"
                    });
                }
            }
            let is_kf = (frame.frame_flags & frame_flags::KEYFRAME) != 0;
            let frame_is_yuv444 = (frame.frame_flags & frame_flags::YUV444) != 0;
            if frame_is_yuv444 != active_yuv444 {
                active_yuv444 = frame_is_yuv444;
                active_codec_label = format_codec_badge(active_codec, active_yuv444);
                force_hud_refresh = true;
            }
            if args.yuv444 && !frame_is_yuv444 && !yuv444_downgrade_toast_shown {
                yuv444_downgrade_toast_shown = true;
                if let Some(v) = viewer.as_mut() {
                    v.show_hud_toast_for(
                        "ℹ 当前显卡/驱动不支持 4:4:4，已自动使用 BT.709 4:2:0",
                        Duration::from_millis(4000),
                    );
                }
            }
            if (frame.frame_flags & frame_flags::CURSOR_SEPARATED) != 0 {
                cursor_separated_frames += 1;
            }
            if awaiting_keyframe {
                let timed_out = awaiting_keyframe_since.is_some_and(|t| t.elapsed() >= kf_wait_limit);
                if is_kf || timed_out {
                    decoder.flush();
                    awaiting_keyframe = false;
                    awaiting_keyframe_since = None;
                } else {
                    continue;
                }
            }
            // Live mid-session resolution, chroma subsampling (4:4:4 <-> 4:2:0), or codec switch:
            // Wait for an IDR keyframe before rebuilding the hardware decoder so we never feed
            // a P-frame of the new format into a freshly reset MFT!
            // CRITICAL: compare `frame_is_yuv444` against `decoder.prefer_yuv444()` (target config),
            // NOT `decoder.is_yuv444()` (negotiated output), so a 4:4:4 host streaming to an NV12-fallback
            // client never enters a keyframe rebuild / P-frame drop infinite loop and allows
            // `consecutive_decode_errors >= 2` to cleanly request `ChromaModeRequest::Yuv420`.
            let rebuild_plan = plan_decoder_rebuild(
                frame.codec,
                active_codec,
                frame_is_yuv444,
                decoder.prefer_yuv444(),
                frame.width,
                frame.height,
                stream_w,
                stream_h,
            );
            if rebuild_plan.needs_rebuild() {
                if !is_kf {
                    awaiting_keyframe = true;
                    awaiting_keyframe_since.get_or_insert_with(Instant::now);
                    pending_pli = true;
                    continue;
                }
                let target_w = if frame.width >= 64 { frame.width } else { stream_w };
                let target_h = if frame.height >= 64 { frame.height } else { stream_h };
                let target_codec = frame.codec;
                tracing::info!(
                    old_w = stream_w,
                    old_h = stream_h,
                    new_w = target_w,
                    new_h = target_h,
                    old_codec = active_codec.name(),
                    new_codec = target_codec.name(),
                    native_w,
                    yuv444 = frame_is_yuv444,
                    "Remote host resolution/chroma/codec changed mid-session; rebuilding hardware decoder on keyframe"
                );
                match MfHardwareDecoder::new_with_chroma(
                    viewer.as_ref().map(|v| v.device()).or(headless_dev.as_ref()),
                    target_codec,
                    u32::from(target_w),
                    u32::from(target_h),
                    frame_is_yuv444,
                ) {
                    Ok(rebuilt) => {
                        let gdi_display =
                            is_active_display_gdi(&display_list, active_display_index);
                        let (prev_reason, prev_pct) = classify_stream_scale(
                            prev_frame_flags,
                            stream_w,
                            native_w,
                            remote_res_modified,
                            gdi_display,
                        );
                        decoder = rebuilt;
                        stream_w = target_w;
                        stream_h = target_h;
                        if rebuild_plan.codec_changed {
                            active_codec = target_codec;
                            active_codec_label = format_codec_badge(active_codec, active_yuv444);
                            force_hud_refresh = true;
                        }
                        consecutive_decode_errors = 0;
                        let (new_reason, new_pct) = classify_stream_scale(
                            last_frame_flags,
                            stream_w,
                            native_w,
                            remote_res_modified,
                            gdi_display,
                        );
                        if let Some(v) = viewer.as_mut() {
                            let gpu_fallback_res = pending_res.as_ref().is_some_and(|p| {
                                !p.is_restore && (stream_w != native_w || stream_h != native_h)
                            });
                            if rebuild_plan.res_changed && gpu_fallback_res {
                                pending_res = None;
                                remote_res_modified = true;
                                v.show_hud_toast(&format!(
                                    "⚠ 远端不支持系统切换，已自动启用 GPU 缩放 {stream_w}×{stream_h}"
                                ));
                            } else if rebuild_plan.res_changed
                                && new_reason == StreamScaleReason::NetworkArs
                                && new_pct < 100
                                && !remote_res_modified
                            {
                                v.show_hud_toast(&format!(
                                    "⚡ 弱网自适应流畅模式：{stream_w}×{stream_h}（{new_pct}%）"
                                ));
                            } else if rebuild_plan.res_changed
                                && new_reason == StreamScaleReason::GdiFallback
                                && !remote_res_modified
                            {
                                v.show_hud_toast(&format!(
                                    "ℹ 远端切换至兼容采集模式：{stream_w}×{stream_h}"
                                ));
                            } else if rebuild_plan.res_changed
                                && prev_reason == StreamScaleReason::NetworkArs
                                && prev_pct < 100
                                && !remote_res_modified
                            {
                                v.show_hud_toast(&format!(
                                    "✓ 网络恢复，已切回原生 {stream_w}×{stream_h}"
                                ));
                            } else if rebuild_plan.res_changed && pending_res.is_none() {
                                v.show_hud_toast(&format!("✓ 远程画面已自适应 {stream_w}×{stream_h}"));
                            }
                            let rtt_ms = telemetry.last_rtt_us as f64 / 1000.0;
                            v.update_hud_telemetry(HudTelemetry {
                                route_label: route_cn.to_string(),
                                rtt_ms,
                                fps: (window_frames_in_period as f64)
                                    / last_title_update.elapsed().as_secs_f64().max(0.1),
                                bitrate_kbps: active_bitrate_kbps,
                                is_fullscreen: v.is_fullscreen(),
                                host_muted,
                                local_volume_pct: audio_volume,
                                audio_device_label: audio_device_label.clone(),
                                stream_width: stream_w,
                                stream_height: stream_h,
                                ars_scale_pct: new_pct,
                                scale_reason: new_reason,
                                passthrough_active: passthrough_mode,
                                resolution_overridden: remote_res_modified,
                                loss_permille: last_loss_permille,
                                nack_recovered: assembler.nack_recovered_frames,
                                fec_recovered: assembler.total_recovered_shards,
                                codec_name: active_codec_label.clone(),
                                capture_backend_tag: capture_backend_label_from_flags(
                                    last_frame_flags,
                                    gdi_display,
                                ),
                                rx_bitrate_kbps: current_rx_kbps,
                                privacy_curtain_active,
                                relative_mouse_active: relative_mouse_mode,
                                mic_active: mic_enabled,
                                file_transfer: build_hud_transfer_progress(
                                    &file_sender,
                                    &file_receiver,
                                ),
                            });
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            old_w = stream_w,
                            old_h = stream_h,
                            new_w = target_w,
                            new_h = target_h,
                            old_codec = active_codec.name(),
                            new_codec = target_codec.name(),
                            yuv444 = frame_is_yuv444,
                            "Failed to rebuild hardware decoder on mid-session switch; requesting recovery keyframe"
                        );
                        if frame_is_yuv444 && !yuv444_fallback_requested {
                            yuv444_fallback_requested = true;
                            active_yuv444 = false;
                            active_codec_label = format_codec_badge(active_codec, active_yuv444);
                            force_hud_refresh = true;
                            let rc = ControlReconfig {
                                force_keyframe: true,
                                chroma_mode: ChromaModeRequest::Yuv420 as u8,
                                ..ControlReconfig::default()
                            };
                            let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                            rc.encode(&mut buf);
                            let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
                            if let Some(v) = viewer.as_mut() {
                                v.show_hud_toast("⚠ 本机解码不支持 YUV 4:4:4，已自动降级为 4:2:0");
                            }
                        }
                        pending_pli = true;
                        awaiting_keyframe = true;
                        awaiting_keyframe_since.get_or_insert_with(Instant::now);
                        continue;
                    }
                }
            }
            let dec_t0 = Instant::now();
            match decoder.decode(&frame.bytes) {
                Ok(nv12_frames) => {
                    consecutive_decode_errors = 0;
                    let dec_us = dec_t0.elapsed().as_micros() as u64;
                    let is_latest_in_burst = batch_idx + 1 == batch_len;
                    for nv12 in nv12_frames {
                        decoded_frames += 1;
                        frames_since_reconnect = frames_since_reconnect.saturating_add(1);
                        consecutive_reconnect_attempts = 0;
                        if last_failed_relay.is_some()
                            && (frames_since_reconnect >= 30
                                || session_started_at.elapsed() >= Duration::from_secs(10))
                        {
                            last_failed_relay = None;
                        }
                        window_frames_in_period += 1;
                        last_video_frame_at = Instant::now();
                        total_decode_us += dec_us;
                        let e2e = now_us().saturating_sub(frame.capture_ts_us);
                        if e2e < 2_000_000 {
                            total_e2e_us += e2e;
                        }
                        // If a burst delivered multiple frames at once, decode all (keeping references intact)
                        // and present the freshest frame immediately so we never display stale queued frames!
                        if is_latest_in_burst || batch_len <= 2 {
                            if let Some(v) = viewer.as_mut() {
                                if let Err(err) = v.present_nv12(&nv12) {
                                    tracing::warn!(%err, width = nv12.width, height = nv12.height, chroma = ?nv12.chroma, "present_nv12 frame error");
                                    if frame_is_yuv444 && !yuv444_fallback_requested {
                                        yuv444_fallback_requested = true;
                                        active_yuv444 = false;
                                        active_codec_label =
                                            format_codec_badge(active_codec, active_yuv444);
                                        force_hud_refresh = true;
                                        let rc = ControlReconfig {
                                            force_keyframe: true,
                                            chroma_mode: ChromaModeRequest::Yuv420 as u8,
                                            ..ControlReconfig::default()
                                        };
                                        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                                        rc.encode(&mut buf);
                                        let _ = session
                                            .send_packet(PacketKind::ControlReconfig, 0, &buf)
                                            .await;
                                        v.show_hud_toast(
                                            "⚠ 本机显卡呈现不支持 YUV 4:4:4，已自动降级为 4:2:0",
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    consecutive_decode_errors = consecutive_decode_errors.saturating_add(1);
                    tracing::warn!(%err, frame_id = frame.frame_id, bytes = frame.bytes.len(), is_kf, consecutive_decode_errors, "decoder.decode error");
                    if frame_is_yuv444
                        && consecutive_decode_errors >= 2
                        && !yuv444_fallback_requested
                    {
                        yuv444_fallback_requested = true;
                        active_yuv444 = false;
                        active_codec_label = format_codec_badge(active_codec, active_yuv444);
                        force_hud_refresh = true;
                        let rc = ControlReconfig {
                            force_keyframe: true,
                            chroma_mode: ChromaModeRequest::Yuv420 as u8,
                            ..ControlReconfig::default()
                        };
                        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                        rc.encode(&mut buf);
                        let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
                        if let Some(v) = viewer.as_mut() {
                            v.show_hud_toast("⚠ 本机解码 YUV 4:4:4 异常，已自动降级为 4:2:0");
                        }
                    }
                    if consecutive_decode_errors >= 2 {
                        pending_pli = true;
                        if consecutive_decode_errors >= 3 {
                            let rebuild_yuv444 = active_yuv444 && !yuv444_fallback_requested;
                            match MfHardwareDecoder::new_with_chroma(
                                viewer.as_ref().map(|v| v.device()).or(headless_dev.as_ref()),
                                active_codec,
                                u32::from(stream_w),
                                u32::from(stream_h),
                                rebuild_yuv444,
                            ) {
                                Ok(rebuilt) => {
                                    decoder = rebuilt;
                                    consecutive_decode_errors = 0;
                                }
                                Err(rebuild_err) => {
                                    tracing::warn!(
                                        %rebuild_err,
                                        stream_w,
                                        stream_h,
                                        "Failed to rebuild hardware decoder after consecutive decode errors"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Anti-lockout & resource cleanup: unconditionally release cursor clip & drop mic handle on exit!
    if let Some(v) = viewer.as_mut() {
        let _ = v.set_relative_mouse_mode(false);
    }
    if let Some(w) = mic_worker.take() {
        w.stop_and_join();
    }
    emergency_release_cursor_clip();

    // Cancel any in-flight file transfer before disconnecting so both sides clean `.swpart`/`.swzip.tmp` immediately.
    if let Some(cancel) = file_sender.cancel_all() {
        ft_buf.clear();
        cancel.encode(&mut ft_buf);
        let _ = session.send_packet(PacketKind::FileTransfer, 0, &ft_buf).await;
    }
    if let Some(cancel) = file_receiver.cancel_active() {
        ft_buf.clear();
        cancel.encode(&mut ft_buf);
        let _ = session.send_packet(PacketKind::FileTransfer, 0, &ft_buf).await;
    }
    // Notify host immediately so subsequent reconnects take <50ms instead of waiting for idle timeout.
    let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;

    if args.bench_seconds > 0 {
        let secs = started.elapsed().as_secs_f64().max(0.1);
        let avg_fps = decoded_frames as f64 / secs;
        let avg_dec_ms = if decoded_frames > 0 {
            (total_decode_us as f64 / decoded_frames as f64) / 1000.0
        } else {
            0.0
        };
        let avg_e2e_ms = if decoded_frames > 0 {
            (total_e2e_us as f64 / decoded_frames as f64) / 1000.0
        } else {
            0.0
        };
        println!("=== SILKWARP V5 NATIVE LOOPBACK BENCHMARK ===");
        println!("HANDSHAKE_MS={handshake_ms:.2}");
        println!("RESOLUTION={}x{}", neg.max_width, neg.max_height);
        println!("CODEC={}", active_codec.name());
        println!("YUV444={active_yuv444}");
        println!("DISPLAYS_DETECTED={display_count}");
        println!("DECODED_FRAMES={decoded_frames}");
        println!("AUDIO_FRAMES_RX={audio_frames_rx}");
        println!("AVG_FPS={avg_fps:.2}");
        println!("AVG_DECODE_MS={avg_dec_ms:.2}");
        println!("AVG_E2E_MS={avg_e2e_ms:.2}");
        println!("CURSOR_SEPARATED_FRAMES={cursor_separated_frames}");
        println!("CURSOR_SHAPES_RX={cursor_shapes_received}");
        println!("CURSOR_STATES_RX={cursor_states_received}");
        println!("FEC_RECOVERED_SHARDS={}", assembler.total_recovered_shards);
        println!("NACK_SENT={}", assembler.total_nacks_sent);
        println!("NACK_RECOVERED_FRAMES={}", assembler.nack_recovered_frames);
        println!("DROPPED_FRAMES={}", assembler.dropped_frames);
        println!("LIVE_RECONFIG_SENT={mid_bench_reconfig_sent}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_ars_scale_pct_classifies_native_medium_and_low_tiers() {
        assert_eq!(derive_ars_scale_pct(2560, 2560), 100);
        assert_eq!(derive_ars_scale_pct(1920, 2560), 75);
        assert_eq!(derive_ars_scale_pct(1280, 2560), 50);
        assert_eq!(derive_ars_scale_pct(1440, 1920), 75);
        assert_eq!(derive_ars_scale_pct(960, 1920), 50);
        assert_eq!(derive_ars_scale_pct(1920, 0), 100);
        assert_eq!(derive_ars_scale_pct(3840, 2560), 100);
    }

    #[test]
    fn step_local_volume_clamps_strictly_within_0_to_150() {
        assert_eq!(step_local_volume(100, 10), 110);
        assert_eq!(step_local_volume(145, 10), 150);
        assert_eq!(step_local_volume(150, 10), 150);
        assert_eq!(step_local_volume(5, -10), 0);
        assert_eq!(step_local_volume(0, -10), 0);
    }

    #[test]
    fn client_cli_parses_audio_device_and_audio_volume_flags() {
        let def = Args::try_parse_from(["sw-client"]).expect("default args");
        assert!(def.audio_device.is_empty());
        assert_eq!(def.audio_volume, 100);
        assert!(!def.no_ars);

        let custom = Args::try_parse_from([
            "sw-client",
            "--audio-device",
            "{0.0.0.00000000}.{abc-123}",
            "--audio-volume",
            "135",
            "--no-ars",
        ])
        .expect("audio args");
        assert_eq!(custom.audio_device, "{0.0.0.00000000}.{abc-123}");
        assert_eq!(custom.audio_volume, 135);
        assert!(custom.no_ars);
    }

    #[test]
    fn classify_stream_scale_and_title_tag_distinguish_ars_gdi_manual_and_legacy() {
        // 1. Native DXGI 100% -> None
        assert_eq!(
            classify_stream_scale(frame_flags::CURSOR_SEPARATED, 3840, 3840, false, false),
            (StreamScaleReason::None, 100)
        );
        assert_eq!(format_title_scale_tag(StreamScaleReason::None, 100), "");

        // 2. Genuine network ARS 75% -> NetworkArs
        assert_eq!(
            classify_stream_scale(frame_flags::ARS_SCALED, 2880, 3840, false, false),
            (StreamScaleReason::NetworkArs, 75)
        );
        assert_eq!(
            format_title_scale_tag(StreamScaleReason::NetworkArs, 75),
            " [ARS 75%]"
        );

        // 3. GDI fallback native 100% (4K) -> GdiFallback(100), never ARS!
        assert_eq!(
            classify_stream_scale(frame_flags::CAPTURE_GDI_FALLBACK, 3840, 3840, false, false),
            (StreamScaleReason::GdiFallback, 100)
        );
        assert_eq!(
            format_title_scale_tag(StreamScaleReason::GdiFallback, 100),
            " [GDI 原生]"
        );

        // 4. GDI fallback >4K capped (5K -> 4K = 75%) -> GdiFallback(75), NEVER NetworkArs!
        assert_eq!(
            classify_stream_scale(frame_flags::CAPTURE_GDI_FALLBACK, 3840, 5120, false, false),
            (StreamScaleReason::GdiFallback, 75)
        );
        assert_eq!(
            format_title_scale_tag(StreamScaleReason::GdiFallback, 75),
            " [GDI 兼容 75%]"
        );

        // 5. Legacy host (no new flag bits) reporting `[gdi_gpu_fallback]` in DisplayInfo name -> GdiFallback
        assert_eq!(
            classify_stream_scale(0, 1920, 3840, false, true),
            (StreamScaleReason::GdiFallback, 50)
        );

        // 6. Legacy host without new flag bits and without GDI display name -> backward-compatible NetworkArs
        assert_eq!(
            classify_stream_scale(0, 1920, 3840, false, false),
            (StreamScaleReason::NetworkArs, 50)
        );

        // 7. User manual GPU-scaled resolution -> ManualGpuScale (never ARS!)
        assert_eq!(
            classify_stream_scale(frame_flags::MANUAL_GPU_SCALED, 1920, 3840, false, false),
            (StreamScaleReason::ManualGpuScale, 50)
        );
        assert_eq!(
            classify_stream_scale(0, 1920, 3840, true, false),
            (StreamScaleReason::ManualGpuScale, 50)
        );
        assert_eq!(
            format_title_scale_tag(StreamScaleReason::ManualGpuScale, 50),
            " [GPU缩放]"
        );
    }

    #[test]
    fn high_rtt_pli_and_watchdog_timings_scale_above_270ms_rtt() {
        // LAN (10ms RTT) remains ultra-snappy
        assert_eq!(rtt_scaled_pli_cooldown(10), Duration::from_millis(180));
        assert_eq!(rtt_scaled_keyframe_wait(10), Duration::from_millis(750));
        assert_eq!(rtt_scaled_video_stall_watchdog(10), Duration::from_millis(650));

        // 270ms Mesh/WAN never double-fires PLI inside 1 RTT or flushes mid-IDR!
        assert!(rtt_scaled_pli_cooldown(270) > Duration::from_millis(540));
        assert!(rtt_scaled_keyframe_wait(270) > Duration::from_millis(1000));
        assert!(rtt_scaled_video_stall_watchdog(270) > Duration::from_millis(1000));

        // Reconnect stall thresholds absorb transient Wi-Fi/Mesh jitter without false reconnect storms
        assert_eq!(rtt_scaled_net_stall_timeout(10), Duration::from_millis(4530));
        assert!(rtt_scaled_net_stall_timeout(270) >= Duration::from_millis(5300));
        assert!(rtt_scaled_video_reconnect_timeout(270) >= Duration::from_millis(6300));
    }

    #[test]
    fn resolution_preset_cycle_and_reconnect_retry_backoff() {
        // 1. Reconnect cooldown backoff schedule: 1.2s / 1.2s / 2.0s / 3.0s / 4.5s+
        assert_eq!(reconnect_retry_cooldown(0), Duration::from_millis(1_200));
        assert_eq!(reconnect_retry_cooldown(1), Duration::from_millis(1_200));
        assert_eq!(reconnect_retry_cooldown(2), Duration::from_millis(2_000));
        assert_eq!(reconnect_retry_cooldown(3), Duration::from_millis(3_000));
        assert_eq!(reconnect_retry_cooldown(4), Duration::from_millis(4_500));
        assert_eq!(reconnect_retry_cooldown(10), Duration::from_millis(4_500));

        // 2. Preset cycling skips duplicate current resolution and includes RestoreOriginal once modified
        let mut idx = 0usize;
        // Remote is 2560x1440, local is 1920x1080, not yet modified -> MatchLocal(1920, 1080)
        assert_eq!(
            next_resolution_preset(&mut idx, 1920, 1080, 2560, 1440, false),
            Some(ResolutionPreset::MatchLocal(1920, 1080))
        );
        // After switching to 1920x1080 (modified=true), next is Fixed(2560, 1440)
        assert_eq!(
            next_resolution_preset(&mut idx, 1920, 1080, 1920, 1080, true),
            Some(ResolutionPreset::Fixed(2560, 1440))
        );
        // Next skips duplicate if current is 1920x1080 -> Fixed(1600, 900)
        assert_eq!(
            next_resolution_preset(&mut idx, 1920, 1080, 1920, 1080, true),
            Some(ResolutionPreset::Fixed(1600, 900))
        );
        // Next -> Fixed(1280, 720)
        assert_eq!(
            next_resolution_preset(&mut idx, 1920, 1080, 1600, 900, true),
            Some(ResolutionPreset::Fixed(1280, 720))
        );
        // Next -> RestoreOriginal (since remote_res_modified == true)
        assert_eq!(
            next_resolution_preset(&mut idx, 1920, 1080, 1280, 720, true),
            Some(ResolutionPreset::RestoreOriginal)
        );
        // When NOT modified, RestoreOriginal is skipped cleanly
        let mut idx_unmod = 5usize;
        assert_eq!(
            next_resolution_preset(&mut idx_unmod, 1920, 1080, 1920, 1080, false),
            Some(ResolutionPreset::Fixed(2560, 1440))
        );
    }

    #[test]
    fn high_rtt_unchanged_display_list_waits_for_rtt_plus_250ms_before_settling() {
        assert_eq!(pending_resolution_settle_delay(10), Duration::from_millis(260));
        assert_eq!(pending_resolution_settle_delay(300), Duration::from_millis(550));
        assert_eq!(pending_resolution_settle_delay(5_000), Duration::from_millis(2_250));

        // High RTT (300ms): DisplayList arrives at 320ms (>250ms) before GPU-scaled IDR arrives at ~360ms.
        // Must NOT settle prematurely!
        assert!(!should_settle_unchanged_resolution(
            Duration::from_millis(320),
            Some(Duration::from_millis(0)),
            300
        ));
        assert!(!should_settle_unchanged_resolution(
            Duration::from_millis(540),
            Some(Duration::from_millis(220)),
            300
        ));
        // Even if sent_elapsed >= rtt+250ms (560ms), wait full 250ms after DisplayList arrival
        // in case host driver preflight took extra time before sending scaled IDR.
        assert!(!should_settle_unchanged_resolution(
            Duration::from_millis(560),
            Some(Duration::from_millis(240)),
            300
        ));
        // Once both sent_elapsed >= rtt+250ms AND >=250ms elapsed since DisplayList, settles cleanly.
        assert!(should_settle_unchanged_resolution(
            Duration::from_millis(570),
            Some(Duration::from_millis(250)),
            300
        ));
        // Never settles when no unchanged DisplayList was observed.
        assert!(!should_settle_unchanged_resolution(
            Duration::from_millis(2_000),
            None,
            10
        ));
    }

    #[test]
    fn t_cl_01_title_and_toast_hotkey_hints_adapt_to_custom_and_disabled() {
        // 1. Default bindings
        let defaults = ResolvedHotkeys::defaults();
        assert_eq!(
            format_title_hotkey_hint(&defaults),
            "Alt+Enter 全屏 · Ctrl+Alt+T 工具条"
        );
        assert_eq!(
            format_fullscreen_enter_toast(&defaults),
            "✓ 已进入全屏 · Alt+Enter 退出"
        );
        let (pt_def_msg, pt_def_dur) = format_passthrough_enter_toast(&defaults);
        assert_eq!(
            pt_def_msg,
            "⚡ 已开启全键透传（除 Ctrl+Alt+P 外全部透传远端）"
        );
        assert_eq!(pt_def_dur, Duration::from_millis(2200));

        // 2. Custom bindings
        let mut custom_ov = HotkeyOverrides::default();
        custom_ov
            .overrides
            .insert("toggle_fullscreen".to_string(), "Ctrl+Alt+F".to_string());
        custom_ov
            .overrides
            .insert("toggle_hud".to_string(), "Ctrl+Alt+Shift+T".to_string());
        custom_ov
            .overrides
            .insert("toggle_passthrough".to_string(), "Ctrl+Alt+Shift+P".to_string());
        let custom = ResolvedHotkeys::from_overrides(&custom_ov);
        assert_eq!(
            format_title_hotkey_hint(&custom),
            "Ctrl+Alt+F 全屏 · Ctrl+Alt+Shift+T 工具条"
        );
        assert_eq!(
            format_fullscreen_enter_toast(&custom),
            "✓ 已进入全屏 · Ctrl+Alt+F 退出"
        );
        let (pt_custom_msg, pt_custom_dur) = format_passthrough_enter_toast(&custom);
        assert_eq!(
            pt_custom_msg,
            "⚡ 已开启全键透传（除 Ctrl+Alt+Shift+P 外全部透传远端）"
        );
        assert_eq!(pt_custom_dur, Duration::from_millis(2200));

        // 3. Single-disabled title states (fs-only & hud-only)
        let mut hud_disabled_ov = HotkeyOverrides::default();
        hud_disabled_ov
            .overrides
            .insert("toggle_hud".to_string(), String::new());
        assert_eq!(
            format_title_hotkey_hint(&ResolvedHotkeys::from_overrides(&hud_disabled_ov)),
            "Alt+Enter 全屏 · 顶部胶囊展开工具条"
        );

        let mut fs_disabled_ov = HotkeyOverrides::default();
        fs_disabled_ov
            .overrides
            .insert("toggle_fullscreen".to_string(), String::new());
        let fs_dis = ResolvedHotkeys::from_overrides(&fs_disabled_ov);
        assert_eq!(format_title_hotkey_hint(&fs_dis), "Ctrl+Alt+T 工具条");
        assert_eq!(
            format_fullscreen_enter_toast(&fs_dis),
            "✓ 已进入全屏 · 请点击顶部悬浮工具条「退出全屏」"
        );

        // 4. Both disabled + passthrough disabled (lock-out-proof 4000ms toolbar reminder)
        let mut all_dis_ov = HotkeyOverrides::default();
        all_dis_ov
            .overrides
            .insert("toggle_fullscreen".to_string(), String::new());
        all_dis_ov
            .overrides
            .insert("toggle_hud".to_string(), String::new());
        all_dis_ov
            .overrides
            .insert("toggle_passthrough".to_string(), String::new());
        let all_dis = ResolvedHotkeys::from_overrides(&all_dis_ov);
        assert_eq!(
            format_title_hotkey_hint(&all_dis),
            "点击顶部悬浮工具条操作"
        );
        let (pt_dis_msg, pt_dis_dur) = format_passthrough_enter_toast(&all_dis);
        assert_eq!(
            pt_dis_msg,
            "⚡ 已开启全键透传（热键已禁用，请点击顶部悬浮工具条退出）"
        );
        assert_eq!(pt_dis_dur, Duration::from_millis(4000));
    }

    #[test]
    fn relative_mouse_toast_and_delta_coalescing_helpers() {
        // 1. Default Ctrl+Alt+G relative mouse toast
        let defaults = ResolvedHotkeys::defaults();
        let (msg_def, dur_def) = format_relative_mouse_enter_toast(&defaults);
        assert!(msg_def.contains("Ctrl+Alt+G"), "got {msg_def}");
        assert_eq!(dur_def, Duration::from_millis(2600));

        // 2. Disabled relative mouse hotkey falls back to Alt+Tab / focus-loss reminder
        let mut dis_ov = HotkeyOverrides::default();
        dis_ov
            .overrides
            .insert("toggle_relative_mouse".to_string(), String::new());
        let (msg_dis, dur_dis) =
            format_relative_mouse_enter_toast(&ResolvedHotkeys::from_overrides(&dis_ov));
        assert!(msg_dis.contains("Alt+Tab"), "got {msg_dis}");
        assert_eq!(dur_dis, Duration::from_millis(4000));

        // 3. Relative mouse delta coalescing sums counts with saturating bounds
        let mut acc: Option<(i16, i16)> = None;
        accumulate_rel_mouse_delta(&mut acc, 0, 0);
        assert_eq!(acc, None);
        accumulate_rel_mouse_delta(&mut acc, 10, -5);
        accumulate_rel_mouse_delta(&mut acc, 15, -3);
        assert_eq!(acc, Some((25, -8)));
        accumulate_rel_mouse_delta(&mut acc, i16::MAX, i16::MIN);
        assert_eq!(acc, Some((i16::MAX, i16::MIN)));

        // 4. Client mic input device resolution (exact ID, case-insensitive name substring, empty)
        let inputs = vec![
            AudioInputDevice {
                id: "{0.0.1.00000000}.{aaaa}".to_string(),
                name: "Microphone (USB Audio Device)".to_string(),
                is_default: true,
            },
            AudioInputDevice {
                id: "{0.0.1.00000000}.{bbbb}".to_string(),
                name: "Headset Mic (Bluetooth Hands-Free)".to_string(),
                is_default: false,
            },
        ];
        assert_eq!(resolve_mic_input_device_id("", &inputs), None);
        assert_eq!(
            resolve_mic_input_device_id("bluetooth", &inputs),
            Some("{0.0.1.00000000}.{bbbb}".to_string())
        );
        assert_eq!(
            resolve_mic_input_device_id("{0.0.1.00000000}.{AAAA}", &inputs),
            Some("{0.0.1.00000000}.{aaaa}".to_string())
        );
    }

    #[test]
    fn decoder_rebuild_plan_avoids_yuv444_nv12_fallback_loop_and_switches_on_codec_change() {
        // 1. 4:4:4 host streaming to a client whose MFT fell back to NV12 output:
        //    `decoder.prefer_yuv444() == true` (even though `decoder.is_yuv444() == false`).
        //    Comparing against `prefer_yuv444()` MUST produce ZERO rebuild triggers on both IDRs
        //    and P-frames so `consecutive_decode_errors >= 2` can trigger `ChromaModeRequest::Yuv420`!
        let p_no_loop = plan_decoder_rebuild(
            VideoCodec::Hevc,
            VideoCodec::Hevc,
            true,  // frame_is_yuv444 from 4:4:4 host
            true,  // decoder.prefer_yuv444()
            2560,
            1440,
            2560,
            1440,
        );
        assert!(!p_no_loop.chroma_changed);
        assert!(!p_no_loop.codec_changed);
        assert!(!p_no_loop.res_changed);
        assert!(!p_no_loop.needs_rebuild());

        // 2. Once host receives ControlReconfig::Yuv420 and emits a 4:2:0 IDR,
        //    `frame_is_yuv444 (false) != decoder_prefer_yuv444 (true)` triggers clean rebuild to 4:2:0.
        let p_downgrade = plan_decoder_rebuild(
            VideoCodec::Hevc,
            VideoCodec::Hevc,
            false,
            true,
            2560,
            1440,
            2560,
            1440,
        );
        assert!(p_downgrade.chroma_changed);
        assert!(!p_downgrade.codec_changed);
        assert!(p_downgrade.needs_rebuild());

        // 3. Runtime `frame.codec` change (e.g. host negotiated AV1, fell back to HEVC or H.264)
        //    MUST trigger decoder switch even when resolution and chroma are unchanged!
        let p_codec_switch = plan_decoder_rebuild(
            VideoCodec::Hevc,
            VideoCodec::Av1,
            false,
            false,
            2560,
            1440,
            2560,
            1440,
        );
        assert!(p_codec_switch.codec_changed);
        assert!(!p_codec_switch.chroma_changed);
        assert!(!p_codec_switch.res_changed);
        assert!(p_codec_switch.needs_rebuild());

        // 4. Initial ControlReconfig chroma mode:
        //    - When initial 4:4:4 decoder init returned Err and fell back to 4:2:0,
        //      MUST explicitly send ChromaModeRequest::Yuv420 (not Unchanged)!
        assert_eq!(
            initial_control_reconfig_chroma(true, false, true),
            ChromaModeRequest::Yuv420
        );
        //    - When 4:4:4 succeeded, requests Yuv444
        assert_eq!(
            initial_control_reconfig_chroma(true, true, false),
            ChromaModeRequest::Yuv444
        );
        //    - When 4:4:4 wasn't requested or host already negotiated 4:2:0, sends Unchanged
        assert_eq!(
            initial_control_reconfig_chroma(false, false, false),
            ChromaModeRequest::Unchanged
        );
        assert_eq!(
            initial_control_reconfig_chroma(true, false, false),
            ChromaModeRequest::Unchanged
        );
    }
}
