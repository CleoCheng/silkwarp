use crate::cli::*;
use crate::session_ops::*;
use clap::Parser;
use std::time::Duration;
use sw_audio_win::AudioInputDevice;
use sw_proto::{frame_flags, ChromaModeRequest, VideoCodec};
use sw_render_win::{
    hotkeys::{HotkeyOverrides, ResolvedHotkeys},
    StreamScaleReason,
};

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
