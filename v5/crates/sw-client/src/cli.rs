//! CLI argument definitions (`Args` with redacted `Debug`), secret resolution,
//! Windows high-resolution timer guard, and pure scale/volume/audio/codec display helpers.

use clap::Parser;
use sw_audio_win::AudioInputDevice;
use sw_proto::{frame_flags, DisplayInfo, VideoCodec};
use sw_render_win::StreamScaleReason;

#[derive(Parser)]
#[command(name = "sw-client", about = "SilkWarp v5 Native Single-Process Remote Viewer")]
pub(crate) struct Args {
    /// Optional direct Host UDP address (e.g. 127.0.0.1:19850 or 10.144.0.11:19850)
    #[arg(long)]
    pub(crate) connect: Option<String>,
    /// Public sw-relay endpoint(s) (e.g. relay.example.com:19851), repeatable or comma-separated
    #[arg(long)]
    pub(crate) relay: Vec<String>,
    /// Target host_id registered on public sw-relay
    #[arg(long, default_value = "")]
    pub(crate) host_id: String,
    /// Shared network secret for public sw-relay authentication (or set SILKWARP_NETWORK_SECRET)
    #[arg(long, default_value = "")]
    pub(crate) secret: String,
    /// Force encrypted relay path (skip direct/P2P hole-punch; useful for relay validation)
    #[arg(long, default_value_t = false)]
    pub(crate) force_relay: bool,
    /// Preferred video codec: av1, hevc (default), or h264
    #[arg(long, default_value = "hevc")]
    pub(crate) codec: String,
    /// Prefer YUV 4:4:4 lossless chroma subsampling when supported by both endpoints (auto-fallback to 4:2:0)
    #[arg(long, default_value_t = false)]
    pub(crate) yuv444: bool,
    /// Target FPS
    #[arg(long, default_value_t = 60)]
    pub(crate) fps: u16,
    /// Initial target bitrate in kbps
    #[arg(long, default_value_t = 20_000)]
    pub(crate) bitrate_kbps: u32,
    /// Disable local audio playback
    #[arg(long, default_value_t = false)]
    pub(crate) no_audio: bool,
    /// Preferred Windows WASAPI audio output device ID (empty = system default)
    #[arg(long, default_value = "")]
    pub(crate) audio_device: String,
    /// Preferred Windows WASAPI microphone input device ID or name substring for bidirectional voice (default muted)
    #[arg(long, default_value = "")]
    pub(crate) mic_device: String,
    /// Initial local audio playback volume in percent (0..=150, default 100)
    #[arg(long, default_value_t = 100)]
    pub(crate) audio_volume: u8,
    /// Clarity-first native resolution lock (disables remote host automatic ARS downscaling)
    #[arg(long, default_value_t = false)]
    pub(crate) no_ars: bool,
    /// Disable mid-session background Relay -> Direct automatic upgrade probing
    #[arg(long, default_value_t = false)]
    pub(crate) no_direct_upgrade: bool,
    /// Headless real-hardware end-to-end benchmark duration in seconds (0 = open GUI viewer)
    #[arg(long, default_value_t = 0)]
    pub(crate) bench_seconds: u64,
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
pub(crate) fn derive_ars_scale_pct(stream_w: u16, native_w: u16) -> u8 {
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
pub(crate) fn classify_stream_scale(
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

pub(crate) fn is_active_display_gdi(displays: &[DisplayInfo], active_index: u8) -> bool {
    displays
        .iter()
        .find(|d| d.index == active_index)
        .or_else(|| displays.first())
        .is_some_and(|d| d.name.contains("[gdi"))
}

pub(crate) fn format_title_scale_tag(reason: StreamScaleReason, pct: u8) -> String {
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

pub(crate) fn step_local_volume(current: u8, delta: i8) -> u8 {
    (i16::from(current) + i16::from(delta)).clamp(0, 150) as u8
}

pub(crate) fn resolve_client_secret(cli_secret: &str) -> String {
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

pub(crate) fn capture_backend_label_from_flags(flags: u16, display_is_gdi: bool) -> String {
    if (flags & frame_flags::CAPTURE_GDI_FALLBACK) != 0 || display_is_gdi {
        "GDI兼容".to_string()
    } else if (flags & frame_flags::CAPTURE_WGC_GPU) != 0 {
        "WGC零拷贝".to_string()
    } else {
        "DXGI零拷贝".to_string()
    }
}


/// Formats the active video codec + chroma subsampling badge for HUD and window title display.
pub(crate) fn format_codec_badge(c: VideoCodec, yuv444: bool) -> String {
    format!(
        "{} {}",
        c.name().to_ascii_uppercase(),
        if yuv444 { "4:4:4" } else { "4:2:0" }
    )
}

/// Resolves `--mic-device` selector (exact endpoint ID or case-insensitive friendly-name substring)
/// against active WASAPI capture endpoints (`None` = system default microphone).
pub(crate) fn resolve_mic_input_device_id(selector: &str, devices: &[AudioInputDevice]) -> Option<String> {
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
pub(crate) struct HighResTimerGuard;

#[cfg(windows)]
impl HighResTimerGuard {
    pub(crate) fn acquire() -> Self {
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

/// Resolves the CLI `--codec` flag against locally available Media Foundation hardware decoders
/// (`AV1 -> HEVC -> H.264` auto-fallback chain).
pub(crate) fn select_supported_codec(codec_arg: &str) -> (VideoCodec, VideoCodec) {
    let requested_codec = match codec_arg.to_ascii_lowercase().as_str() {
        "av1" => VideoCodec::Av1,
        "h264" | "avc" => VideoCodec::H264,
        _ => VideoCodec::Hevc,
    };
    let codec = match requested_codec {
        VideoCodec::Av1 => {
            if sw_codec_win::MfHardwareDecoder::is_codec_supported(VideoCodec::Av1) {
                VideoCodec::Av1
            } else if sw_codec_win::MfHardwareDecoder::is_codec_supported(VideoCodec::Hevc) {
                tracing::warn!(
                    "Local Windows AV1 hardware decoder unavailable; negotiating HEVC automatically"
                );
                VideoCodec::Hevc
            } else {
                tracing::warn!(
                    "Local Windows AV1 & HEVC decoders unavailable; negotiating H.264 automatically"
                );
                VideoCodec::H264
            }
        }
        VideoCodec::Hevc => {
            if sw_codec_win::MfHardwareDecoder::is_codec_supported(VideoCodec::Hevc) {
                VideoCodec::Hevc
            } else {
                tracing::warn!(
                    "Local Windows HEVC Media Foundation decoder unavailable; negotiating H.264 automatically"
                );
                VideoCodec::H264
            }
        }
        VideoCodec::H264 => VideoCodec::H264,
    };
    (requested_codec, codec)
}
