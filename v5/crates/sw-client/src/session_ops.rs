//! Client session timing/resolution helpers, decoder rebuild planning, bidirectional microphone
//! capture worker, and extracted main-loop HUD / Win32 input / auto-reconnect + SW5U upgrade ops.

use crate::cli::{
    capture_backend_label_from_flags, classify_stream_scale, format_codec_badge,
    format_title_scale_tag, is_active_display_gdi, resolve_mic_input_device_id, step_local_volume,
    Args,
};
use crate::file_sender;
use anyhow::Result;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use sw_audio_win::{
    list_audio_input_devices, list_audio_output_devices, WasapiAudioPlayer, WasapiMicCapture,
};
use sw_codec_win::MfHardwareDecoder;
use sw_proto::{
    clipboard_image::ClipboardImageAssembler,
    fec::FecFrameAssembler,
    frame_flags, ArsModeRequest, ChromaModeRequest, ControlReconfig, DisplayInfo, InputEvent,
    PacketKind, RemoteSystemAction, VideoCodec,
};
use sw_render_win::{
    emergency_release_cursor_clip,
    hotkeys::{
        format_conflict_summary, probe_hotkey_conflicts_with_overrides, HotkeyFileWatcher,
        HotkeyOverrides, ResolvedHotkeys,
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

/// Minimum interval between PLI (force-keyframe) requests scaled to live RTT so a high-RTT link
/// (e.g. 270ms Mesh/WAN) never fires duplicate overlapping IDR bursts before 1 full RTT elapses.
pub(crate) fn rtt_scaled_pli_cooldown(rtt_ms: u32) -> Duration {
    Duration::from_millis((u64::from(rtt_ms) * 2 + 100).clamp(180, 900))
}

/// Maximum time to stay in `awaiting_keyframe` before flushing the decoder, scaled to >2 RTTs
/// so a 270ms RTT IDR keyframe + 1-RTT NACK reply is never aborted mid-flight.
pub(crate) fn rtt_scaled_keyframe_wait(rtt_ms: u32) -> Duration {
    Duration::from_millis((u64::from(rtt_ms) * 3 + 350).clamp(750, 1800))
}

/// Video-stall watchdog threshold scaled to live RTT so LAN recovers in 650ms while a 270ms link
/// gives 1-RTT NACK keyframe recovery ~1.15s before forcing a new IDR.
pub(crate) fn rtt_scaled_video_stall_watchdog(rtt_ms: u32) -> Duration {
    Duration::from_millis((u64::from(rtt_ms) * 3 + 350).clamp(650, 1800))
}

/// Network-silence reconnect threshold scaled with RTT so brief 1-2s Wi-Fi/routing micro-blips
/// self-heal in-place via proactive Ping probes without flashing a reconnect storm!
pub(crate) fn rtt_scaled_net_stall_timeout(rtt_ms: u32) -> Duration {
    Duration::from_millis((4_500 + u64::from(rtt_ms) * 3).clamp(4_500, 6_000))
}

/// Video-silence reconnect threshold scaled with RTT (gives RTT-scaled PLIs multiple rounds to heal).
pub(crate) fn rtt_scaled_video_reconnect_timeout(rtt_ms: u32) -> Duration {
    Duration::from_millis((5_500 + u64::from(rtt_ms) * 3).clamp(5_500, 7_000))
}

/// Gentle backoff between consecutive background auto-reconnect attempts (`1.2s -> 2.0s -> 3.0s -> 4.5s`).
pub(crate) fn reconnect_retry_cooldown(attempts: u32) -> Duration {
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
pub(crate) fn next_resolution_preset(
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

pub(crate) struct PendingResolutionChange {
    pub(crate) target_w: u16,
    pub(crate) target_h: u16,
    pub(crate) is_restore: bool,
    pub(crate) prev_native_w: u16,
    pub(crate) prev_native_h: u16,
    pub(crate) sent_at: Instant,
    pub(crate) unchanged_display_list_at: Option<Instant>,
}

/// Minimum wait from request send before declaring an unchanged `DisplayList` as unsupported,
/// scaled by `rtt_ms + 250ms` so high-RTT GPU-scale fallback IDRs arrive before settling.
pub(crate) fn pending_resolution_settle_delay(rtt_ms: u32) -> Duration {
    Duration::from_millis(u64::from(rtt_ms.min(2_000)).saturating_add(250))
}

pub(crate) fn should_settle_unchanged_resolution(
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
pub(crate) async fn send_resolution_request(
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
    send_control_reconfig(session, ControlReconfig {
        force_keyframe: true,
        target_width: if is_restore { u16::MAX } else { target_w },
        target_height: if is_restore { u16::MAX } else { target_h },
        ..ControlReconfig::default()
    }).await;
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

pub(crate) async fn handle_select_monitor(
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
        send_control_reconfig(session, ControlReconfig {
            force_keyframe: true,
            request_cursor_shape: true,
            monitor_index: idx,
            ..ControlReconfig::default()
        }).await;
        viewer.show_hud_toast(&format!("✓ 正在切换至 屏{}", usize::from(idx) + 1));
    }
}

pub(crate) async fn send_file_step(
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

pub(crate) async fn send_receiver_outcome(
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

pub(crate) fn remote_action_toast(act: RemoteSystemAction) -> &'static str {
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


pub(crate) fn build_hud_transfer_progress(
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
pub(crate) fn format_title_hotkey_hint(hotkeys: &ResolvedHotkeys) -> String {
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
pub(crate) fn format_fullscreen_enter_toast(hotkeys: &ResolvedHotkeys) -> String {
    match hotkeys.combo_for("toggle_fullscreen") {
        Some(fs) => format!("✓ 已进入全屏 · {fs} 退出"),
        None => "✓ 已进入全屏 · 请点击顶部悬浮工具条「退出全屏」".to_string(),
    }
}

/// Formats the full-key passthrough enter confirmation toast and display duration
/// (4000ms lock-out-proof toolbar reminder when `toggle_passthrough` is disabled).
pub(crate) fn format_passthrough_enter_toast(hotkeys: &ResolvedHotkeys) -> (String, Duration) {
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
pub(crate) fn format_relative_mouse_enter_toast(hotkeys: &ResolvedHotkeys) -> (String, Duration) {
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
pub(crate) fn format_relative_mouse_title_prefix(hotkeys: &ResolvedHotkeys) -> String {
    match hotkeys.combo_for("toggle_relative_mouse") {
        Some(rel) => format!("🎯 相对鼠标锁定中 · 按 {rel} 释放 | "),
        None => "🎯 相对鼠标锁定中 · Alt+Tab 释放 | ".to_string(),
    }
}

/// Computes the `chroma_mode` field sent in the initial post-handshake `ControlReconfig`.
/// Explicitly requests `Yuv420` whenever local 4:4:4 decoder init failed and fell back to 4:2:0
/// so the host immediately downgrades instead of continuing to stream 4:4:4!
pub(crate) fn initial_control_reconfig_chroma(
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
pub(crate) struct DecoderRebuildPlan {
    pub(crate) res_changed: bool,
    pub(crate) chroma_changed: bool,
    pub(crate) codec_changed: bool,
}

impl DecoderRebuildPlan {
    pub(crate) fn needs_rebuild(self) -> bool {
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
pub(crate) fn plan_decoder_rebuild(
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
pub(crate) struct ClientMicWorker {
    pub(crate) device_name: String,
    pub(crate) stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(crate) rx: std::sync::mpsc::Receiver<Result<Vec<u8>, String>>,
    pub(crate) handle: Option<std::thread::JoinHandle<()>>,
}

impl ClientMicWorker {
    pub(crate) fn start(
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

    pub(crate) fn device_name(&self) -> &str {
        &self.device_name
    }

    pub(crate) fn stop_and_join(mut self) {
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
pub(crate) fn accumulate_rel_mouse_delta(acc: &mut Option<(i16, i16)>, dx: i16, dy: i16) {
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

async fn send_control_reconfig(session: &EncryptedUdpSession, rc: ControlReconfig) {
    let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
    rc.encode(&mut buf);
    let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
}

async fn request_resolution_ctx(
    v: &mut NativeViewerWindow, ctx: &mut ViewerEventCtx<'_>,
    target_w: u16, target_h: u16, is_restore: bool, label: &str,
) {
    send_resolution_request(
        ctx.session, v, ctx.pending_res, target_w, target_h, is_restore, label,
        *ctx.stream_w, *ctx.stream_h, *ctx.native_w, *ctx.native_h,
    )
    .await;
}

async fn disconnect_and_cleanup_viewer(
    v: &mut NativeViewerWindow,
    session: &EncryptedUdpSession,
    relative_mouse_mode: bool,
    mic_worker: &mut Option<ClientMicWorker>,
    file_sender: &mut file_sender::FileSender,
    file_receiver: &mut file_sender::FileReceiver,
    ft_buf: &mut Vec<u8>,
) {
    if relative_mouse_mode {
        let _ = v.set_relative_mouse_mode(false);
    }
    if let Some(w) = mic_worker.take() {
        w.stop_and_join();
    }
    emergency_release_cursor_clip();
    if let Some(cancel) = file_sender.cancel_all() {
        ft_buf.clear();
        cancel.encode(ft_buf);
        let _ = session.send_packet(PacketKind::FileTransfer, 0, ft_buf).await;
    }
    if let Some(cancel) = file_receiver.cancel_active() {
        ft_buf.clear();
        cancel.encode(ft_buf);
        let _ = session.send_packet(PacketKind::FileTransfer, 0, ft_buf).await;
    }
    let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;
}

fn rebuild_decoder_on_switch<F>(
    ctx: &mut ReconnectUpgradeCtx<'_>,
    rebuild_decoder: &F,
    new_w: u16,
    new_h: u16,
    codec_or_chroma_changed: bool,
    tag: &str,
) -> bool
where
    F: Fn(Option<&NativeViewerWindow>, VideoCodec, u32, u32, bool) -> Result<MfHardwareDecoder>,
{
    let mut yuv444_fallback = false;
    if new_w >= 64
        && new_h >= 64
        && (new_w != *ctx.stream_w || new_h != *ctx.stream_h || codec_or_chroma_changed)
    {
        match rebuild_decoder(
            ctx.viewer.as_ref(),
            *ctx.active_codec,
            u32::from(new_w),
            u32::from(new_h),
            *ctx.active_yuv444,
        ) {
            Ok(rebuilt) => {
                *ctx.decoder = rebuilt;
                *ctx.stream_w = new_w;
                *ctx.stream_h = new_h;
            }
            Err(err) if *ctx.active_yuv444 => {
                tracing::warn!(%err, "{tag} YUV 4:4:4 decoder init failed; falling back to 4:2:0");
                *ctx.active_yuv444 = false;
                *ctx.yuv444_fallback_requested = true;
                yuv444_fallback = true;
                if let Ok(rebuilt) = rebuild_decoder(
                    ctx.viewer.as_ref(),
                    *ctx.active_codec,
                    u32::from(new_w),
                    u32::from(new_h),
                    false,
                ) {
                    *ctx.decoder = rebuilt;
                    *ctx.stream_w = new_w;
                    *ctx.stream_h = new_h;
                }
            }
            Err(err) => {
                tracing::warn!(%err, "{tag} decoder rebuild failed; flushing existing decoder");
                ctx.decoder.flush();
            }
        }
    } else {
        ctx.decoder.flush();
    }
    yuv444_fallback
}


fn toggle_fullscreen_action(
    v: &mut NativeViewerWindow,
    ctx: &mut ViewerEventCtx<'_>,
    hud_needs_refresh: &mut bool,
) {
    let fs = v.toggle_fullscreen();
    if !fs && *ctx.relative_mouse_mode {
        *ctx.relative_mouse_mode = v.is_relative_mouse_mode();
    }
    if fs {
        v.show_hud_toast(&format_fullscreen_enter_toast(ctx.resolved_hotkeys));
    } else {
        v.show_hud_toast("✓ 已退出全屏");
    }
    *hud_needs_refresh = true;
}

fn toggle_passthrough_action(
    v: &mut NativeViewerWindow,
    ctx: &mut ViewerEventCtx<'_>,
    hud_needs_refresh: &mut bool,
) {
    *ctx.passthrough_mode = !*ctx.passthrough_mode;
    v.set_passthrough_mode(*ctx.passthrough_mode);
    if *ctx.passthrough_mode {
        let (msg, dur) = format_passthrough_enter_toast(ctx.resolved_hotkeys);
        v.show_hud_toast_for(&msg, dur);
    } else {
        v.show_hud_toast("✓ 已退出全键透传，恢复本地快捷键");
    }
    *hud_needs_refresh = true;
}

fn toggle_relative_mouse_action(
    v: &mut NativeViewerWindow,
    ctx: &mut ViewerEventCtx<'_>,
    hud_needs_refresh: &mut bool,
) {
    let next_rel = !*ctx.relative_mouse_mode;
    *ctx.relative_mouse_mode = v.set_relative_mouse_mode(next_rel);
    if *ctx.relative_mouse_mode {
        let (msg, dur) = format_relative_mouse_enter_toast(ctx.resolved_hotkeys);
        v.show_hud_toast_for(&msg, dur);
    } else if next_rel {
        v.show_hud_toast("⚠ 无法锁定鼠标光标，已保持普通指针模式");
    } else {
        v.show_hud_toast("✓ 已退出相对鼠标模式，恢复本地指针");
    }
    *hud_needs_refresh = true;
}

async fn toggle_privacy_curtain_action(v: &mut NativeViewerWindow, ctx: &mut ViewerEventCtx<'_>) {
    let gdi_now = (ctx.last_frame_flags & frame_flags::CAPTURE_GDI_FALLBACK) != 0
        || is_active_display_gdi(ctx.display_list, *ctx.active_display_index);
    if !*ctx.privacy_curtain_active && gdi_now {
        *ctx.pending_curtain_enable_at = None;
        v.show_hud_toast("⚠ 远端为 GDI 兼容采集或系统不支持防窥黑屏，已安全拒绝开启");
    } else {
        let target_act = if *ctx.privacy_curtain_active {
            *ctx.pending_curtain_enable_at = None;
            RemoteSystemAction::DisablePrivacyCurtain
        } else {
            *ctx.pending_curtain_enable_at = Some(Instant::now());
            RemoteSystemAction::EnablePrivacyCurtain
        };
        let _ = ctx
            .session
            .send_packet(PacketKind::SystemAction, 0, &[target_act as u8])
            .await;
        v.show_hud_toast(if *ctx.privacy_curtain_active {
            "正在关闭远端防窥黑屏..."
        } else {
            "正在开启远端防窥黑屏..."
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_hud_telemetry(
    route_cn: &str, rtt_ms: f64, fps: f64, bitrate_kbps: u32, is_fullscreen: bool,
    host_muted: bool, local_volume_pct: u8, audio_device_label: &str,
    stream_width: u16, stream_height: u16, ars_scale_pct: u8, scale_reason: StreamScaleReason,
    passthrough_active: bool, resolution_overridden: bool, loss_permille: u16,
    assembler: &FecFrameAssembler, codec_name: &str, last_frame_flags: u16, gdi_disp: bool,
    rx_bitrate_kbps: u32, privacy_curtain_active: bool, relative_mouse_active: bool,
    mic_active: bool, file_sender: &file_sender::FileSender, file_receiver: &file_sender::FileReceiver,
) -> HudTelemetry {
    HudTelemetry {
        route_label: route_cn.to_string(), rtt_ms, fps, bitrate_kbps, is_fullscreen, host_muted,
        local_volume_pct, audio_device_label: audio_device_label.to_string(),
        stream_width, stream_height, ars_scale_pct, scale_reason, passthrough_active,
        resolution_overridden, loss_permille,
        nack_recovered: assembler.nack_recovered_frames,
        fec_recovered: assembler.total_recovered_shards,
        codec_name: codec_name.to_string(),
        capture_backend_tag: capture_backend_label_from_flags(last_frame_flags, gdi_disp),
        rx_bitrate_kbps, privacy_curtain_active, relative_mouse_active, mic_active,
        file_transfer: build_hud_transfer_progress(file_sender, file_receiver),
    }
}

pub(crate) enum ViewerControlFlow {
    Continue,
    BreakLoop,
    ExitOk,
}

pub(crate) struct ViewerEventCtx<'a> {
    pub(crate) args: &'a Args,
    pub(crate) session: &'a mut EncryptedUdpSession,
    pub(crate) active_codec_label: &'a str,
    pub(crate) route_cn: &'static str,
    pub(crate) audio_volume: &'a mut u8,
    pub(crate) audio_device_id: &'a mut Option<String>,
    pub(crate) audio_player: &'a mut Option<WasapiAudioPlayer>,
    pub(crate) audio_device_label: &'a mut String,
    pub(crate) resolved_hotkeys: &'a mut ResolvedHotkeys,
    pub(crate) hotkey_watcher: &'a mut HotkeyFileWatcher,
    pub(crate) last_hotkey_watch: &'a mut Instant,
    pub(crate) title_hotkey_hint: &'a mut String,
    pub(crate) force_hud_refresh: &'a mut bool,
    pub(crate) assembler: &'a FecFrameAssembler,
    pub(crate) telemetry: &'a ReceiverTelemetry,
    pub(crate) display_list: &'a mut Vec<DisplayInfo>,
    pub(crate) active_display_index: &'a mut u8,
    pub(crate) native_w: &'a mut u16,
    pub(crate) native_h: &'a mut u16,
    pub(crate) session_clarity_lock: &'a mut bool,
    pub(crate) clipboard_sync: &'a mut ClipboardSync,
    pub(crate) clip_img_tx: &'a mut ClipboardImageTxQueue,
    pub(crate) last_title_update: &'a mut Instant,
    pub(crate) last_loss_permille: u16,
    pub(crate) privacy_curtain_active: &'a mut bool,
    pub(crate) pending_curtain_enable_at: &'a mut Option<Instant>,
    pub(crate) last_transfer_hud_refresh: &'a mut Instant,
    pub(crate) last_transfer_active_hud: &'a mut bool,
    pub(crate) reconnect_rx: &'a Option<std::sync::mpsc::Receiver<Result<EncryptedUdpSession>>>,
    pub(crate) active_bitrate_kbps: &'a mut u32,
    pub(crate) stream_w: &'a mut u16,
    pub(crate) stream_h: &'a mut u16,
    pub(crate) last_frame_flags: u16,
    pub(crate) remote_res_modified: &'a mut bool,
    pub(crate) resolution_cycle_idx: &'a mut usize,
    pub(crate) pending_res: &'a mut Option<PendingResolutionChange>,
    pub(crate) passthrough_mode: &'a mut bool,
    pub(crate) relative_mouse_mode: &'a mut bool,
    pub(crate) mic_enabled: &'a mut bool,
    pub(crate) mic_worker: &'a mut Option<ClientMicWorker>,
    pub(crate) mic_seq: &'a std::sync::Arc<std::sync::atomic::AtomicU32>,
    pub(crate) host_muted: &'a mut bool,
    pub(crate) window_frames_in_period: &'a mut u64,
    pub(crate) decoded_frames: u64,
    pub(crate) current_rx_kbps: u32,
    pub(crate) input_buf: &'a mut Vec<u8>,
    pub(crate) ft_buf: &'a mut Vec<u8>,
    pub(crate) file_sender: &'a mut file_sender::FileSender,
    pub(crate) file_receiver: &'a mut file_sender::FileReceiver,
    pub(crate) dropped_files_batch: &'a mut Vec<std::path::PathBuf>,
}

/// Dispatches floating HUD toolbar mouse actions (works even when remote apps intercept hotkeys).
pub(crate) async fn dispatch_hud_actions(
    v: &mut NativeViewerWindow,
    ctx: &mut ViewerEventCtx<'_>,
    hud_needs_refresh: &mut bool,
) -> ViewerControlFlow {
    let hud_actions = v.poll_hud_actions();
    *hud_needs_refresh = std::mem::take(ctx.force_hud_refresh);
    for hact in hud_actions {
        match hact {
            HudAction::ToggleFullscreen => toggle_fullscreen_action(v, ctx, hud_needs_refresh),
            HudAction::CycleBitrate => {
                *ctx.active_bitrate_kbps = if *ctx.active_bitrate_kbps <= 6_000 {
                    10_000
                } else if *ctx.active_bitrate_kbps <= 14_000 {
                    20_000
                } else if *ctx.active_bitrate_kbps <= 26_000 {
                    35_000
                } else {
                    5_000
                };
                send_control_reconfig(ctx.session, ControlReconfig {
                    target_bitrate_kbps: *ctx.active_bitrate_kbps,
                    ..ControlReconfig::default()
                }).await;
                v.show_hud_toast(&format!("✓ 画质切换 {}M", *ctx.active_bitrate_kbps / 1000));
                *hud_needs_refresh = true;
            }
            HudAction::SwitchNextMonitor => {
                *ctx.remote_res_modified = false;
                *ctx.pending_res = None;
                let _ = ctx.session.send_packet(PacketKind::SystemAction, 0, &[RemoteSystemAction::SwitchNextMonitor as u8]).await;
                v.show_hud_toast("✓ 已切换远程显示器");
                *hud_needs_refresh = true;
            }
            HudAction::SelectMonitor(idx) => {
                if idx != *ctx.active_display_index {
                    *ctx.remote_res_modified = false;
                    *ctx.pending_res = None;
                    *hud_needs_refresh = true;
                }
                handle_select_monitor(&*ctx.session, v, &*ctx.display_list, *ctx.active_display_index, idx)
                    .await;
            }
            HudAction::ToggleHostMute => {
                *ctx.host_muted = !*ctx.host_muted;
                let _ = ctx.session.send_packet(PacketKind::SystemAction, 0, &[RemoteSystemAction::ToggleHostMute as u8]).await;
                v.show_hud_toast(if *ctx.host_muted {
                    "✓ 已开启远程防打扰静音"
                } else {
                    "✓ 已恢复远程声音"
                });
                *hud_needs_refresh = true;
            }
            HudAction::VolumeStep(delta) => {
                *ctx.audio_volume = step_local_volume(*ctx.audio_volume, delta);
                if let Some(player) = ctx.audio_player.as_mut() {
                    player.set_volume_percent(*ctx.audio_volume);
                }
                v.show_hud_toast(&format!("🔊 本地音量：{}%", *ctx.audio_volume));
                *hud_needs_refresh = true;
            }
            HudAction::SetLocalVolume(vol) => {
                *ctx.audio_volume = vol.min(150);
                if let Some(player) = ctx.audio_player.as_mut() {
                    player.set_volume_percent(*ctx.audio_volume);
                }
                if *ctx.audio_volume == 0 {
                    v.show_hud_toast("🔇 本地音频已静音（点击恢复 100%）");
                } else {
                    v.show_hud_toast(&format!("🔊 本地音量已恢复 {}%", *ctx.audio_volume));
                }
                *hud_needs_refresh = true;
            }
            HudAction::CycleAudioDevice => {
                if ctx.args.no_audio {
                    v.show_hud_toast("当前会话已禁用音频播放");
                } else {
                    let devices = list_audio_output_devices();
                    if devices.is_empty() {
                        v.show_hud_toast("未检测到可用音频输出设备");
                    } else if devices.len() == 1 && ctx.audio_player.is_some() {
                        v.show_hud_toast("当前仅检测到 1 个可用音频输出设备");
                    } else {
                        let cur_idx = ctx.audio_device_id
                            .as_deref()
                            .and_then(|id| devices.iter().position(|d| d.id == id))
                            .or_else(|| {
                                devices.iter().position(|d| d.name == *ctx.audio_device_label)
                            })
                            .unwrap_or(0);
                        let next_dev = &devices[(cur_idx + 1) % devices.len()];
                        // Drop old WASAPI render client BEFORE opening the new endpoint (no reconnect!).
                        drop(ctx.audio_player.take());
                        match WasapiAudioPlayer::new_for_device(
                            Some(&next_dev.id),
                            *ctx.audio_volume,
                        ) {
                            Ok(player) => {
                                *ctx.audio_device_id = if player.device_id().is_empty() {
                                    Some(next_dev.id.clone())
                                } else {
                                    Some(player.device_id().to_string())
                                };
                                *ctx.audio_device_label = player.device_name().to_string();
                                *ctx.audio_player = Some(player);
                                v.show_hud_toast(&format!(
                                    "🎧 已切换输出：{}（{}%）",
                                    *ctx.audio_device_label, *ctx.audio_volume
                                ));
                            }
                            Err(err) => {
                                tracing::warn!(%err, device = %next_dev.name, "Failed to switch WASAPI output device; restoring default");
                                *ctx.audio_player =
                                    WasapiAudioPlayer::new_for_device(None, *ctx.audio_volume)
                                        .ok();
                                *ctx.audio_device_id = ctx.audio_player
                                    .as_ref()
                                    .map(|p| p.device_id())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string);
                                *ctx.audio_device_label = ctx.audio_player
                                    .as_ref()
                                    .map(|p| p.device_name().to_string())
                                    .unwrap_or_else(|| "默认输出".to_string());
                                v.show_hud_toast(&format!(
                                    "⚠ 切换失败，已回退：{}",
                                    *ctx.audio_device_label
                                ));
                            }
                        }
                        *hud_needs_refresh = true;
                    }
                }
            }
            HudAction::RestoreResolution => {
                let (cur_scale_reason, cur_scale_pct) = classify_stream_scale(
                    ctx.last_frame_flags,
                    *ctx.stream_w,
                    *ctx.native_w,
                    *ctx.remote_res_modified,
                    is_active_display_gdi(&*ctx.display_list, *ctx.active_display_index),
                );
                if !*ctx.remote_res_modified
                    && cur_scale_reason == StreamScaleReason::NetworkArs
                    && cur_scale_pct < 100
                {
                    // User clicked "原屏" while downscaled by network ARS: lock native 100% clarity for this session!
                    *ctx.session_clarity_lock = true;
                    send_control_reconfig(ctx.session, ControlReconfig {
                        force_keyframe: true,
                        ars_mode: ArsModeRequest::ClarityLockNative as u8,
                        ..ControlReconfig::default()
                    }).await;
                    v.show_hud_toast("✓ 已恢复并锁定原画 100% 清晰度...");
                } else if !*ctx.remote_res_modified && *ctx.stream_w == *ctx.native_w && *ctx.stream_h == *ctx.native_h {
                    v.show_hud_toast(&format!(
                        "当前已是远端原始分辨率 {}×{}", *ctx.stream_w, *ctx.stream_h
                    ));
                } else {
                    request_resolution_ctx(v, ctx, 0, 0, true, "原屏").await;
                }
            }
            HudAction::MatchLocalResolution => {
                let (lw, lh) = v.local_monitor_resolution();
                let lbl = format!("本机 {lw}×{lh}");
                request_resolution_ctx(v, ctx, lw, lh, false, &lbl).await;
            }
            HudAction::SetResolution(tw, th) => {
                let lbl = format!("{tw}×{th}");
                request_resolution_ctx(v, ctx, tw, th, false, &lbl).await;
            }
            HudAction::TogglePassthrough => toggle_passthrough_action(v, ctx, hud_needs_refresh),
            HudAction::ToggleRelativeMouse => toggle_relative_mouse_action(v, ctx, hud_needs_refresh),
            HudAction::ToggleMic => {
                if *ctx.mic_enabled {
                    if let Some(w) = ctx.mic_worker.take() {
                        w.stop_and_join();
                    }
                    *ctx.mic_enabled = false;
                    v.show_hud_toast("🔇 已闭麦（麦克风已释放）");
                } else {
                    let mic_dev_id = resolve_mic_input_device_id(
                        &ctx.args.mic_device,
                        &list_audio_input_devices(),
                    );
                    match ClientMicWorker::start(mic_dev_id, ctx.mic_seq.clone()) {
                        Ok(worker) => {
                            let dev_name = worker.device_name().to_string();
                            *ctx.mic_worker = Some(worker);
                            *ctx.mic_enabled = true;
                            v.show_hud_toast(&format!(
                                "🎙 已开麦：{}（静音自动省流）",
                                dev_name
                            ));
                        }
                        Err(err) => {
                            tracing::warn!(%err, "Failed to open WASAPI microphone for bidirectional voice");
                            *ctx.mic_worker = None;
                            *ctx.mic_enabled = false;
                            v.show_hud_toast("⚠ 未检测到可用麦克风或系统麦克风权限被拒绝");
                        }
                    }
                }
                *hud_needs_refresh = true;
            }
            HudAction::SendClipboard => {
                match ctx.clipboard_sync.capture_current_payload_now() {
                    Some(ClipboardPayload::Text(cp)) => {
                        let mut cp_buf = Vec::with_capacity(cp.text.len() + 12);
                        cp.encode(&mut cp_buf);
                        let _ = ctx.session
                            .send_packet(PacketKind::ClipboardText, 0, &cp_buf)
                            .await;
                        v.show_hud_toast("✓ 已推送剪贴板文字至远程");
                    }
                    Some(ClipboardPayload::Image {
                        image_id,
                        png_bytes,
                        ..
                    }) => {
                        let chunks = ctx.clip_img_tx.enqueue(image_id, &png_bytes);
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
            HudAction::TogglePrivacyCurtain => toggle_privacy_curtain_action(v, ctx).await,
            HudAction::CancelFileTransfer => {
                let mut cancelled = false;
                if let Some(cancel) = ctx.file_sender.cancel_all() {
                    ctx.ft_buf.clear();
                    cancel.encode(ctx.ft_buf);
                    let _ = ctx.session
                        .send_packet(PacketKind::FileTransfer, 0, &*ctx.ft_buf)
                        .await;
                    cancelled = true;
                }
                if let Some(cancel) = ctx.file_receiver.cancel_active() {
                    ctx.ft_buf.clear();
                    cancel.encode(ctx.ft_buf);
                    let _ = ctx.session
                        .send_packet(PacketKind::FileTransfer, 0, &*ctx.ft_buf)
                        .await;
                    cancelled = true;
                }
                if cancelled {
                    v.show_hud_toast("✓ 已取消当前文件传输");
                    *hud_needs_refresh = true;
                }
            }
            HudAction::RemoteAction(act) => {
                let _ = ctx.session
                    .send_packet(PacketKind::SystemAction, 0, &[act as u8])
                    .await;
                v.show_hud_toast(remote_action_toast(act));
            }
                HudAction::Disconnect => {
                    disconnect_and_cleanup_viewer(
                        v,
                        ctx.session,
                        *ctx.relative_mouse_mode,
                        ctx.mic_worker,
                        ctx.file_sender,
                        ctx.file_receiver,
                        ctx.ft_buf,
                    )
                    .await;
                    return ViewerControlFlow::ExitOk;
                }
            HudAction::Expand | HudAction::Collapse | HudAction::ToggleShortcuts => {}
        }
    }

    ViewerControlFlow::Continue
}

/// Drains Win32 viewer events with MouseMoveAbs coalescing, MouseMoveRel accumulation,
/// live hotkey file hot-reload, and periodic window title / HUD telemetry sync.
pub(crate) async fn poll_win32_events_and_hotkeys(
    v: &mut NativeViewerWindow,
    ctx: &mut ViewerEventCtx<'_>,
    hud_needs_refresh: &mut bool,
) -> ViewerControlFlow {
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
                if ctx.reconnect_rx.is_none() {
                    // Flush latest cursor position / accumulated relative delta right before any click/wheel/key!
                    if let Some(mv) = latest_mouse_move.take() {
                        ctx.input_buf.clear();
                        mv.encode(ctx.input_buf);
                        let _ = ctx.session.send_packet(PacketKind::InputEvent, 0, &*ctx.input_buf).await;
                    }
                    if let Some((rx, ry)) = pending_rel_move.take() {
                        ctx.input_buf.clear();
                        InputEvent::MouseMoveRel { dx: rx, dy: ry }.encode(ctx.input_buf);
                        let _ = ctx.session.send_packet(PacketKind::InputEvent, 0, &*ctx.input_buf).await;
                    }
                    ctx.input_buf.clear();
                    inp.encode(ctx.input_buf);
                    let _ = ctx.session.send_packet(PacketKind::InputEvent, 0, &*ctx.input_buf).await;
                } else {
                    latest_mouse_move = None;
                    pending_rel_move = None;
                }
            }
            ViewerEvent::LiveBitrateKbps(kbps) => {
                *ctx.active_bitrate_kbps = kbps;
                send_control_reconfig(ctx.session, ControlReconfig {
                    target_bitrate_kbps: kbps,
                    ..ControlReconfig::default()
                }).await;
                *hud_needs_refresh = true;
            }
            ViewerEvent::ToggleHostMute => {
                *ctx.host_muted = !*ctx.host_muted;
                let _ = ctx.session.send_packet(PacketKind::SystemAction, 0, &[RemoteSystemAction::ToggleHostMute as u8]).await;
                *hud_needs_refresh = true;
            }
            ViewerEvent::SwitchNextMonitor => {
                *ctx.remote_res_modified = false;
                *ctx.pending_res = None;
                let _ = ctx.session.send_packet(PacketKind::SystemAction, 0, &[RemoteSystemAction::SwitchNextMonitor as u8]).await;
                *hud_needs_refresh = true;
            }
            ViewerEvent::SelectMonitor(idx) => {
                if idx != *ctx.active_display_index {
                    *ctx.remote_res_modified = false;
                    *ctx.pending_res = None;
                    *hud_needs_refresh = true;
                }
                handle_select_monitor(&*ctx.session, v, &*ctx.display_list, *ctx.active_display_index, idx)
                    .await;
            }
            ViewerEvent::CycleResolutionPreset => {
                let (lw, lh) = v.local_monitor_resolution();
                match next_resolution_preset(
                    ctx.resolution_cycle_idx,
                    lw,
                    lh,
                    *ctx.stream_w,
                    *ctx.stream_h,
                    *ctx.remote_res_modified,
                ) {
                    Some(ResolutionPreset::RestoreOriginal) => {
                        request_resolution_ctx(v, ctx, 0, 0, true, "原屏").await;
                    }
                    Some(ResolutionPreset::MatchLocal(tw, th)) => {
                        let lbl = format!("本机 {tw}×{th}");
                        request_resolution_ctx(v, ctx, tw, th, false, &lbl).await;
                    }
                    Some(ResolutionPreset::Fixed(tw, th)) => {
                        let lbl = format!("{tw}×{th}");
                        request_resolution_ctx(v, ctx, tw, th, false, &lbl).await;
                    }
                    None => {
                        v.show_hud_toast(&format!(
                            "当前已是远端原始分辨率 {}×{}", *ctx.stream_w, *ctx.stream_h
                        ));
                    }
                }
            }
            ViewerEvent::TogglePassthrough => toggle_passthrough_action(v, ctx, hud_needs_refresh),
            ViewerEvent::ToggleRelativeMouse => toggle_relative_mouse_action(v, ctx, hud_needs_refresh),
            ViewerEvent::RelativeMouseReleasedByOs => {
                if *ctx.relative_mouse_mode {
                    *ctx.relative_mouse_mode = false;
                    v.show_hud_toast("✓ 窗口失焦，已自动退出相对鼠标模式");
                    *hud_needs_refresh = true;
                }
            }
            ViewerEvent::ToggleFullscreen => toggle_fullscreen_action(v, ctx, hud_needs_refresh),
            ViewerEvent::ToggleHud => {
                v.toggle_hud_expanded();
            }
            ViewerEvent::RemoteAction(RemoteSystemAction::TogglePrivacyCurtain) => {
                toggle_privacy_curtain_action(v, ctx).await;
            }
            ViewerEvent::RemoteAction(act) => {
                let _ = ctx
                    .session
                    .send_packet(PacketKind::SystemAction, 0, &[act as u8])
                    .await;
                v.show_hud_toast(remote_action_toast(act));
            }
            ViewerEvent::DropFiles(paths) => {
                ctx.dropped_files_batch.extend(paths);
            }
                ViewerEvent::Closed => {
                    disconnect_and_cleanup_viewer(
                        v,
                        ctx.session,
                        *ctx.relative_mouse_mode,
                        ctx.mic_worker,
                        ctx.file_sender,
                        ctx.file_receiver,
                        ctx.ft_buf,
                    )
                    .await;
                    return ViewerControlFlow::ExitOk;
                }
        }
    }
    if ctx.reconnect_rx.is_none() {
        if let Some(mv) = latest_mouse_move.take() {
            ctx.input_buf.clear();
            mv.encode(ctx.input_buf);
            let _ = ctx.session.send_packet(PacketKind::InputEvent, 0, &*ctx.input_buf).await;
        }
        if let Some((rx, ry)) = pending_rel_move.take() {
            ctx.input_buf.clear();
            InputEvent::MouseMoveRel { dx: rx, dy: ry }.encode(ctx.input_buf);
            let _ = ctx.session.send_packet(PacketKind::InputEvent, 0, &*ctx.input_buf).await;
        }
    }
    // Mid-stream lock-free hot reload of %APPDATA%\SilkWarpV5\hotkeys.json every 1.5s
    if ctx.last_hotkey_watch.elapsed() >= Duration::from_millis(1500) {
        *ctx.last_hotkey_watch = Instant::now();
        if let Some((new_overrides, new_hotkeys)) =
            ctx.hotkey_watcher.poll_if_changed_with_overrides()
        {
            let exited_passthrough =
                *ctx.passthrough_mode && !new_hotkeys.has_passthrough_toggle_binding();
            if exited_passthrough {
                *ctx.passthrough_mode = false;
                v.set_passthrough_mode(false);
            }
            *ctx.resolved_hotkeys = new_hotkeys.clone();
            *ctx.title_hotkey_hint = format_title_hotkey_hint(&*ctx.resolved_hotkeys);
            v.set_hotkeys(new_hotkeys);
            let hk_report = probe_hotkey_conflicts_with_overrides(&new_overrides);
            v.set_hotkey_conflicts(format_conflict_summary(&hk_report, 3));
            let rtt_ms = ctx.telemetry.last_rtt_us as f64 / 1000.0;
            let gdi_disp = is_active_display_gdi(&*ctx.display_list, *ctx.active_display_index);
            let (scale_reason, scale_pct) = if ctx.decoded_frames > 0 {
                classify_stream_scale(
                    ctx.last_frame_flags,
                    *ctx.stream_w,
                    *ctx.native_w,
                    *ctx.remote_res_modified,
                    gdi_disp,
                )
            } else {
                (StreamScaleReason::None, 100)
            };
            let scale_tag = format_title_scale_tag(scale_reason, scale_pct);
            let fps_now = (*ctx.window_frames_in_period as f64)
                / ctx.last_title_update.elapsed().as_secs_f64().max(0.1);
            let rel_prefix = if *ctx.relative_mouse_mode {
                format_relative_mouse_title_prefix(&*ctx.resolved_hotkeys)
            } else {
                String::new()
            };
            v.set_title(&format!(
                "{rel_prefix}SilkWarp v5 | {} {}x{}{} | {:.0} FPS | {:.1} Mbps | RTT {:.0}ms | {}",
                ctx.route_cn,
                *ctx.stream_w,
                *ctx.stream_h,
                scale_tag,
                fps_now.min(144.0),
                ctx.current_rx_kbps as f64 / 1000.0,
                rtt_ms,
                *ctx.title_hotkey_hint
            ));
            v.show_hud_toast(if exited_passthrough {
                "✓ 快捷键已热更新 · 透传热键已禁用，已自动退出全键透传"
            } else {
                "✓ 快捷键配置已热更新"
            });
            *hud_needs_refresh = true;
        }
    }
    let transfer_active_now = ctx.file_sender.is_active_or_queued() || ctx.file_receiver.is_active();
    if transfer_active_now != *ctx.last_transfer_active_hud {
        *ctx.last_transfer_active_hud = transfer_active_now;
        *ctx.last_transfer_hud_refresh = Instant::now();
        *hud_needs_refresh = true;
    } else if transfer_active_now
        && ctx.last_transfer_hud_refresh.elapsed() >= Duration::from_millis(250)
    {
        *ctx.last_transfer_hud_refresh = Instant::now();
        *hud_needs_refresh = true;
    }
    if *hud_needs_refresh {
        let rtt_ms = ctx.telemetry.last_rtt_us as f64 / 1000.0;
        let fps_now = (*ctx.window_frames_in_period as f64)
            / ctx.last_title_update.elapsed().as_secs_f64().max(0.1);
        let gdi_disp = is_active_display_gdi(&*ctx.display_list, *ctx.active_display_index);
        let (scale_reason, scale_pct) = if ctx.decoded_frames > 0 {
            classify_stream_scale(
                ctx.last_frame_flags,
                *ctx.stream_w,
                *ctx.native_w,
                *ctx.remote_res_modified,
                gdi_disp,
            )
        } else {
            (StreamScaleReason::None, 100)
        };
        v.update_hud_telemetry(build_hud_telemetry(
            ctx.route_cn, rtt_ms, fps_now.min(144.0), *ctx.active_bitrate_kbps, v.is_fullscreen(),
            *ctx.host_muted, *ctx.audio_volume, ctx.audio_device_label, *ctx.stream_w, *ctx.stream_h,
            scale_pct, scale_reason, *ctx.passthrough_mode, *ctx.remote_res_modified,
            ctx.last_loss_permille, ctx.assembler, ctx.active_codec_label, ctx.last_frame_flags,
            gdi_disp, ctx.current_rx_kbps, *ctx.privacy_curtain_active, *ctx.relative_mouse_mode,
            *ctx.mic_enabled, ctx.file_sender, ctx.file_receiver,
        ));
    }
    if v.is_closed() {
        if *ctx.relative_mouse_mode {
            let _ = v.set_relative_mouse_mode(false);
        }
        return ViewerControlFlow::BreakLoop;
    }

    ViewerControlFlow::Continue
}

pub(crate) struct ReconnectUpgradeCtx<'a> {
    pub(crate) args: &'a Args,
    pub(crate) codec: VideoCodec,
    pub(crate) direct_addrs: &'a mut Vec<SocketAddr>,
    pub(crate) relay_addrs: &'a [SocketAddr],
    pub(crate) effective_secret: &'a str,
    pub(crate) requested_fps: u16,
    pub(crate) session: &'a mut EncryptedUdpSession,
    pub(crate) active_codec: &'a mut VideoCodec,
    pub(crate) active_yuv444: &'a mut bool,
    pub(crate) active_codec_label: &'a mut String,
    pub(crate) route_cn: &'a mut &'static str,
    pub(crate) viewer: &'a mut Option<NativeViewerWindow>,
    pub(crate) yuv444_fallback_requested: &'a mut bool,
    pub(crate) force_hud_refresh: &'a mut bool,
    pub(crate) decoder: &'a mut MfHardwareDecoder,
    pub(crate) assembler: &'a mut FecFrameAssembler,
    pub(crate) telemetry: &'a mut ReceiverTelemetry,
    pub(crate) session_clarity_lock: bool,
    pub(crate) session_started_at: &'a mut Instant,
    pub(crate) last_pli_sent: &'a mut Option<Instant>,
    pub(crate) last_rx_packet_at: &'a mut Instant,
    pub(crate) last_video_frame_at: &'a mut Instant,
    pub(crate) clip_img_asm: &'a mut ClipboardImageAssembler,
    pub(crate) clip_img_tx: &'a mut ClipboardImageTxQueue,
    pub(crate) privacy_curtain_active: &'a mut bool,
    pub(crate) pending_curtain_enable_at: &'a mut Option<Instant>,
    pub(crate) awaiting_keyframe: &'a mut bool,
    pub(crate) awaiting_keyframe_since: &'a mut Option<Instant>,
    pub(crate) consecutive_decode_errors: &'a mut u32,
    pub(crate) reconnect_rx: &'a mut Option<std::sync::mpsc::Receiver<Result<EncryptedUdpSession>>>,
    pub(crate) last_reconnect_attempt: &'a mut Option<Instant>,
    pub(crate) consecutive_reconnect_attempts: &'a mut u32,
    pub(crate) last_failed_relay: &'a mut Option<SocketAddr>,
    pub(crate) frames_since_reconnect: &'a mut u64,
    pub(crate) active_bitrate_kbps: &'a mut u32,
    pub(crate) stream_w: &'a mut u16,
    pub(crate) stream_h: &'a mut u16,
    pub(crate) upgrade_failures: &'a mut u32,
    pub(crate) last_upgrade_attempt: &'a mut Option<Instant>,
    pub(crate) upgrade_rx: &'a mut Option<std::sync::mpsc::Receiver<Option<DirectUpgradeResult>>>,
    pub(crate) wake_toast_shown: &'a mut bool,
    pub(crate) acked_frame_id: &'a mut u32,
    pub(crate) decoded_frames: u64,
    pub(crate) fb_buf: &'a mut Vec<u8>,
    pub(crate) ft_buf: &'a mut Vec<u8>,
    pub(crate) file_sender: &'a mut file_sender::FileSender,
    pub(crate) file_receiver: &'a mut file_sender::FileReceiver,
}

/// Drives non-blocking background auto-reconnect, first-frame stall wakeup, and `SW5U`
/// background Relay -> Direct seamless upgrade without ever blocking the Win32 message pump.
pub(crate) async fn poll_reconnect_and_direct_upgrade<F>(
    ctx: &mut ReconnectUpgradeCtx<'_>,
    rebuild_decoder: F,
) where
    F: Fn(Option<&NativeViewerWindow>, VideoCodec, u32, u32, bool) -> Result<MfHardwareDecoder>,
{
    if let Some(rx) = ctx.reconnect_rx.as_ref() {
        match rx.try_recv() {
            Ok(Ok(new_sess)) => {
                *ctx.reconnect_rx = None;
                *ctx.session = new_sess;
                *ctx.route_cn = match ctx.session.route_mode() {
                    sw_transport::RouteMode::DirectLan => "局域网直连",
                    sw_transport::RouteMode::PublicP2P => "公网P2P",
                    sw_transport::RouteMode::PublicRelay => "公网中继",
                };
                let new_neg = ctx.session.negotiated.clone();
                let codec_or_chroma_changed = new_neg.preferred_codec != *ctx.active_codec
                    || new_neg.prefer_yuv444 != ctx.decoder.prefer_yuv444();
                *ctx.active_codec = new_neg.preferred_codec;
                *ctx.active_yuv444 = new_neg.prefer_yuv444;
                *ctx.upgrade_rx = None;
                *ctx.upgrade_failures = 0;
                *ctx.last_upgrade_attempt = None;
                let reconnect_yuv444_fallback = rebuild_decoder_on_switch(
                    ctx,
                    &rebuild_decoder,
                    new_neg.max_width,
                    new_neg.max_height,
                    codec_or_chroma_changed,
                    "Reconnect",
                );
                *ctx.active_codec_label = format_codec_badge(*ctx.active_codec, *ctx.active_yuv444);
                *ctx.assembler = FecFrameAssembler::new(32);
                *ctx.telemetry = ReceiverTelemetry::new();
                let clamped_rtt_us = ctx.session.initial_rtt_us().clamp(4_000, 1_500_000);
                ctx.telemetry.seed_rtt_us(clamped_rtt_us);
                ctx.assembler.set_rtt_ms((clamped_rtt_us / 1000).max(4));
                *ctx.awaiting_keyframe = false;
                *ctx.awaiting_keyframe_since = None;
                *ctx.consecutive_decode_errors = 0;
                *ctx.session_started_at = Instant::now();
                *ctx.frames_since_reconnect = 0;
                *ctx.last_rx_packet_at = Instant::now();
                *ctx.last_video_frame_at = Instant::now();
                // Keep `target_bitrate_kbps: 0` so the host's gentle slow-start protects the
                // first IDR after weak-link reconnect (ceiling is already in HandshakeHello).
                *ctx.clip_img_asm = ClipboardImageAssembler::new();
                ctx.clip_img_tx.clear();
                *ctx.privacy_curtain_active = false;
                *ctx.pending_curtain_enable_at = None;
                *ctx.force_hud_refresh = true;
                send_control_reconfig(ctx.session, ControlReconfig {
                    force_keyframe: true,
                    request_cursor_shape: true,
                    ars_mode: if ctx.session_clarity_lock {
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
                }).await;
                let init_fb = ctx.telemetry.build_report(0, false);
                ctx.fb_buf.clear();
                init_fb.encode(ctx.fb_buf);
                let _ = ctx.session
                    .send_packet(PacketKind::FeedbackReport, 0, &*ctx.fb_buf)
                    .await;
                let _ = ctx.session
                    .send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes())
                    .await;
                if let Some(v) = ctx.viewer.as_mut() {
                    v.show_hud_toast(&format!("✓ 已自动恢复重连（{}）", *ctx.route_cn));
                }
                tracing::info!(
                    route = ctx.session.route_mode().label(),
                    rtt_ms = clamped_rtt_us / 1000,
                    "Auto-reconnected SilkWarp v5 session cleanly"
                );
            }
            Ok(Err(err)) => {
                tracing::warn!(%err, "Background auto-reconnect attempt failed; will retry");
                *ctx.reconnect_rx = None;
                *ctx.last_reconnect_attempt = Some(Instant::now());
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                *ctx.reconnect_rx = None;
                *ctx.last_reconnect_attempt = Some(Instant::now());
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    // First-frame wake guard: if connected cleanly yet 0 frames decoded after 1.6s (remote display waking up /
    // UU 超级屏 switching), show reassuring HUD status & re-request IDR every 1s until first frame arrives!
    if ctx.decoded_frames == 0
        && ctx.reconnect_rx.is_none()
        && ctx.session_started_at.elapsed() >= Duration::from_millis(1600)
        && ctx.last_pli_sent.is_none_or(|t| t.elapsed() >= Duration::from_millis(1200))
    {
        *ctx.last_pli_sent = Some(Instant::now());
        if !*ctx.wake_toast_shown {
            *ctx.wake_toast_shown = true;
            if let Some(v) = ctx.viewer.as_mut() {
                v.show_hud_toast("正在唤醒远程屏幕，请稍候...");
            }
        }
        send_control_reconfig(ctx.session, ControlReconfig {
            force_keyframe: true,
            request_cursor_shape: true,
            ..ControlReconfig::default()
        }).await;
    }

    let live_rtt_ms_pre = (ctx.telemetry.last_rtt_us / 1000).max(4);
    let net_stalled =
        ctx.last_rx_packet_at.elapsed() >= rtt_scaled_net_stall_timeout(live_rtt_ms_pre);
    let video_stalled = ctx.decoded_frames > 0
        && ctx.last_video_frame_at.elapsed()
            >= rtt_scaled_video_reconnect_timeout(live_rtt_ms_pre);
    let first_frame_stalled =
        ctx.decoded_frames == 0 && ctx.session_started_at.elapsed() >= Duration::from_millis(8500);
    if (net_stalled || video_stalled || first_frame_stalled)
        && ctx.reconnect_rx.is_none()
        && ctx.last_reconnect_attempt
            .is_none_or(|t| t.elapsed() >= reconnect_retry_cooldown(*ctx.consecutive_reconnect_attempts))
    {
        *ctx.last_reconnect_attempt = Some(Instant::now());
        *ctx.consecutive_reconnect_attempts = ctx.consecutive_reconnect_attempts.saturating_add(1);
        if let Some(bad_relay) = ctx.session.active_relay_addr() {
            *ctx.last_failed_relay = Some(bad_relay);
        }
        if let Some(cancel) = ctx.file_sender.cancel_all() {
            ctx.ft_buf.clear();
            cancel.encode(ctx.ft_buf);
            let _ = ctx.session.send_packet(PacketKind::FileTransfer, 0, &*ctx.ft_buf).await;
        }
        if let Some(cancel) = ctx.file_receiver.cancel_active() {
            ctx.ft_buf.clear();
            cancel.encode(ctx.ft_buf);
            let _ = ctx.session.send_packet(PacketKind::FileTransfer, 0, &*ctx.ft_buf).await;
        }
        // CRITICAL: notify the old host session to tear down immediately so BOTH upgraded
        // hosts (active preemption) and legacy v5 hosts release the old session in 1 RTT
        // instead of remaining deadlocked for 10 seconds!
        let _ = ctx.session.send_packet(PacketKind::Disconnect, 0, &[]).await;
        if let Some(v) = ctx.viewer.as_mut() {
            v.show_hud_toast("网络波动，后台自动重连中...");
            v.set_title("SilkWarp v5 | 网络波动，后台自动重连中...");
        }
        let (rtx, rrx) = std::sync::mpsc::channel();
        let raw_direct: Vec<String> = ctx.args.connect.iter().cloned().collect();
        let raw_relays = ctx.args.relay.clone();
        let d_addrs_fallback = ctx.direct_addrs.clone();
        let r_addrs_fallback = ctx.relay_addrs.to_vec();
        let hid = ctx.args.host_id.trim().to_string();
        let sec = ctx.effective_secret.trim().to_string();
        // If direct/Mesh route stalls repeatedly while relays exist, alternate trying relay
        // on even attempts so a blackholed/high-loss VPN tunnel heals automatically!
        let f_relay = ctx.args.force_relay
            || (!r_addrs_fallback.is_empty()
                && *ctx.consecutive_reconnect_attempts >= 2
                && (*ctx.consecutive_reconnect_attempts & 1) == 0);
        let demoted_relay = *ctx.last_failed_relay;
        let codec_arg = ctx.codec;
        let fps_arg = ctx.requested_fps;
        let br_arg = *ctx.active_bitrate_kbps;
        let want_yuv444 = (ctx.args.yuv444 || *ctx.active_yuv444) && !*ctx.yuv444_fallback_requested;
        *ctx.upgrade_rx = None;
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
                            codec_arg,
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
        *ctx.reconnect_rx = Some(rrx);
    }

    // Mid-session background Relay -> Direct seamless upgrade:
    //   1. Never preempts blindly: Stage 1 sends 29B stateless PSK-HMAC SW5U probes first!
    //   2. Only dials & preempts host when Stage 1 direct RTT clearly beats current relay RTT.
    //   3. Exponential backoff 30s -> 60s -> 120s on probe/connect failure; zero side effect on live relay stream!
    if let Some(urx) = ctx.upgrade_rx.as_ref() {
        match urx.try_recv() {
            Ok(Some(upgraded)) => {
                *ctx.upgrade_rx = None;
                *ctx.upgrade_failures = 0;
                *ctx.last_upgrade_attempt = Some(Instant::now());
                let old_route = *ctx.route_cn;
                *ctx.session = upgraded.session;
                *ctx.route_cn = match ctx.session.route_mode() {
                    RouteMode::DirectLan => "局域网直连",
                    RouteMode::PublicP2P => "公网P2P",
                    RouteMode::PublicRelay => "公网中继",
                };
                let new_neg = ctx.session.negotiated.clone();
                let codec_or_chroma_changed = new_neg.preferred_codec != *ctx.active_codec
                    || new_neg.prefer_yuv444 != ctx.decoder.prefer_yuv444();
                *ctx.active_codec = new_neg.preferred_codec;
                *ctx.active_yuv444 = new_neg.prefer_yuv444;
                let upgrade_yuv444_fallback = rebuild_decoder_on_switch(
                    ctx,
                    &rebuild_decoder,
                    new_neg.max_width,
                    new_neg.max_height,
                    codec_or_chroma_changed,
                    "Direct-upgrade",
                );
                *ctx.active_codec_label = format_codec_badge(*ctx.active_codec, *ctx.active_yuv444);
                *ctx.assembler = FecFrameAssembler::new(32);
                let clamped_rtt_us = ctx.session.initial_rtt_us().clamp(2_000, 1_500_000);
                ctx.telemetry.seed_rtt_us(clamped_rtt_us);
                ctx.assembler.set_rtt_ms((clamped_rtt_us / 1000).max(2));
                *ctx.awaiting_keyframe = false;
                *ctx.awaiting_keyframe_since = None;
                *ctx.consecutive_decode_errors = 0;
                *ctx.last_rx_packet_at = Instant::now();
                *ctx.last_video_frame_at = Instant::now();
                *ctx.force_hud_refresh = true;
                send_control_reconfig(ctx.session, ControlReconfig {
                    force_keyframe: true,
                    request_cursor_shape: true,
                    ars_mode: if ctx.session_clarity_lock {
                        ArsModeRequest::ClarityLockNative as u8
                    } else {
                        ArsModeRequest::Unchanged as u8
                    },
                    chroma_mode: if upgrade_yuv444_fallback {
                        ChromaModeRequest::Yuv420 as u8
                    } else if *ctx.active_yuv444 {
                        ChromaModeRequest::Yuv444 as u8
                    } else {
                        ChromaModeRequest::Unchanged as u8
                    },
                    ..ControlReconfig::default()
                }).await;
                let upg_fb = ctx.telemetry.build_report(*ctx.acked_frame_id, false);
                ctx.fb_buf.clear();
                upg_fb.encode(ctx.fb_buf);
                let _ = ctx.session.send_packet(PacketKind::FeedbackReport, 0, &*ctx.fb_buf).await;
                let _ = ctx.session
                    .send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes())
                    .await;
                let display_rtt_ms = upgraded.direct_rtt_ms.max(1);
                tracing::info!(
                    from = old_route,
                    to = *ctx.route_cn,
                    peer = %ctx.session.peer_addr(),
                    rtt_ms = display_rtt_ms,
                    "Background mid-session Relay -> Direct upgrade committed seamlessly"
                );
                if let Some(v) = ctx.viewer.as_mut() {
                    v.show_hud_toast(&format!(
                        "⚡ 已后台无感升级至直连（RTT {}ms）",
                        display_rtt_ms
                    ));
                }
            }
            Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                *ctx.upgrade_rx = None;
                *ctx.upgrade_failures = ctx.upgrade_failures.saturating_add(1);
                *ctx.last_upgrade_attempt = Some(Instant::now());
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }
    if !ctx.args.force_relay
        && !ctx.args.no_direct_upgrade
        && ctx.session.route_mode() == RouteMode::PublicRelay
        && ctx.reconnect_rx.is_none()
        && ctx.upgrade_rx.is_none()
        && (!ctx.direct_addrs.is_empty()
            || ctx.args.connect.is_some()
            || !ctx.args.host_id.trim().is_empty())
        && ctx.decoded_frames >= 30
        && !ctx.file_sender.is_active_or_queued()
        && !ctx.file_receiver.is_active()
        && ctx.session_started_at.elapsed() >= Duration::from_secs(30)
        && ctx.last_upgrade_attempt
            .is_none_or(|t| t.elapsed() >= direct_upgrade_backoff(*ctx.upgrade_failures))
    {
        *ctx.last_upgrade_attempt = Some(Instant::now());
        let (utx, urx) = std::sync::mpsc::channel();
        let raw_direct: Vec<String> = ctx.args.connect.iter().cloned().collect();
        let d_addrs_fallback = ctx.direct_addrs.clone();
        let hid = ctx.args.host_id.trim().to_string();
        let sec = ctx.effective_secret.trim().to_string();
        let relay_rtt_ms = if ctx.telemetry.last_rtt_us > 0 {
            ctx.telemetry.last_rtt_us / 1000
        } else {
            ctx.session.initial_rtt_us() / 1000
        };
        let codec_arg = ctx.codec;
        let fps_arg = ctx.requested_fps;
        let br_arg = *ctx.active_bitrate_kbps;
        let want_yuv444 = (ctx.args.yuv444 || *ctx.active_yuv444) && !*ctx.yuv444_fallback_requested;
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
                            codec_arg,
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
        *ctx.upgrade_rx = Some(urx);
    }

}

/// Creates and configures the interactive Win32 viewer window when `args.bench_seconds == 0`,
/// running initial hotkey conflict detection and codec/YUV444 fallback startup toasts.
#[allow(clippy::too_many_arguments)]
pub(crate) fn init_viewer_window(
    args: &Args,
    neg: &sw_proto::HandshakePayload,
    route_cn: &str,
    title_hotkey_hint: &str,
    resolved_hotkeys: &ResolvedHotkeys,
    hk_overrides: &HotkeyOverrides,
    audio_volume: u8,
    audio_device_label: &str,
    active_codec_label: &str,
    requested_codec: VideoCodec,
    codec: VideoCodec,
    active_codec: VideoCodec,
    active_yuv444: bool,
) -> Result<(Option<NativeViewerWindow>, bool, bool)> {
    if args.bench_seconds != 0 {
        return Ok((None, false, false));
    }
    let src_w = f64::from(neg.max_width.max(640));
    let src_h = f64::from(neg.max_height.max(400));
    let scale = (1600.0 / src_w).min(900.0 / src_h).min(1.0);
    let init_w = ((src_w * scale).round() as u32).max(640);
    let init_h = ((src_h * scale).round() as u32).max(400);
    let mut win = NativeViewerWindow::new_with_hotkeys(
        &format!(
            "SilkWarp v5 | {} {}x{} {} | {}",
            route_cn, neg.max_width, neg.max_height, neg.preferred_codec.name(), title_hotkey_hint
        ),
        init_w,
        init_h,
        resolved_hotkeys.clone(),
    )?;
    win.update_hud_telemetry(HudTelemetry {
        route_label: route_cn.to_string(), rtt_ms: 0.0, fps: 0.0,
        bitrate_kbps: neg.target_bitrate_kbps, is_fullscreen: false, host_muted: false,
        local_volume_pct: audio_volume, audio_device_label: audio_device_label.to_string(),
        stream_width: neg.max_width, stream_height: neg.max_height, ars_scale_pct: 100,
        scale_reason: StreamScaleReason::None, passthrough_active: false,
        resolution_overridden: false, loss_permille: 0, nack_recovered: 0, fec_recovered: 0,
        codec_name: active_codec_label.to_string(),
        capture_backend_tag: "DXGI零拷贝".to_string(), rx_bitrate_kbps: 0,
        privacy_curtain_active: false, relative_mouse_active: false, mic_active: false,
        file_transfer: None,
    });
    let mut startup_hotkey_conflict = false;
    let hk_report = probe_hotkey_conflicts_with_overrides(hk_overrides);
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
    Ok((Some(win), startup_hotkey_conflict, yuv444_init_toast_shown))
}
