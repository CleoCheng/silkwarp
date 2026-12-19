//! Host CLI arguments (`Args` with redacted `Debug`), secret resolution, tracing/service
//! configuration wiring, Windows high-resolution timer guard, and named user-mode stop event.

use crate::service;
use anyhow::Result;
use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::Arc;
use sw_audio_win::AudioOutputDevice;

#[derive(Parser)]
#[command(name = "sw-host", about = "SilkWarp v5 Native Hardware Streaming Host")]
pub(crate) struct Args {
    /// UDP bind address (default 0.0.0.0:19850)
    #[arg(long, default_value = "0.0.0.0:19850")]
    pub(crate) bind: SocketAddr,
    /// Video codec: av1, hevc (default), or h264
    #[arg(long, default_value = "hevc")]
    pub(crate) codec: String,
    /// Target frame rate
    #[arg(long, default_value_t = 60)]
    pub(crate) fps: u16,
    /// Initial target bitrate in kbps
    #[arg(long, default_value_t = 20_000)]
    pub(crate) bitrate_kbps: u32,
    /// Monitor output index
    #[arg(long, default_value_t = 0)]
    pub(crate) monitor: u32,
    /// Disable OS input injection (safe for localhost loopback benchmarks!)
    #[arg(long, default_value_t = false)]
    pub(crate) no_input_inject: bool,
    /// Disable WASAPI audio streaming
    #[arg(long, default_value_t = false)]
    pub(crate) no_audio: bool,
    /// Optional WASAPI render device ID or name substring (e.g. "CABLE Input") for incoming client mic voice playback
    #[arg(long, default_value = "")]
    pub(crate) mic_device: String,
    /// Mute host speakers while client is connected (auto-restored on disconnect)
    #[arg(long, default_value_t = false)]
    pub(crate) mute_host: bool,
    /// Disable Adaptive Resolution Scaling (ARS) on extreme weak links (ARS is enabled by default)
    #[arg(long, default_value_t = false)]
    pub(crate) no_ars: bool,
    /// Public sw-relay endpoint(s) (e.g. relay.example.com:19851), repeatable for multi-relay redundancy
    #[arg(long)]
    pub(crate) relay: Vec<String>,
    /// Stable device/host ID used to register on public sw-relay (matches Control Plane device_id)
    #[arg(long, default_value = "")]
    pub(crate) host_id: String,
    /// Shared network secret for authenticating with public sw-relay (or set SILKWARP_NETWORK_SECRET)
    #[arg(long, default_value = "")]
    pub(crate) secret: String,
    /// Exit after serving one client session
    #[arg(long, default_value_t = false)]
    pub(crate) oneshot: bool,
    /// Run as Windows SCM Session 0 supervisor (invoked only by Windows SCM)
    #[arg(long, default_value_t = false)]
    pub(crate) service_run: bool,
    /// Run as active-console-session SYSTEM worker (spawned by the Session 0 supervisor)
    #[arg(long, default_value_t = false)]
    pub(crate) service_worker: bool,
    /// Path to ACL-protected service-config.json (default %ProgramData%\SilkWarpV5\service-config.json)
    #[arg(long)]
    pub(crate) service_config: Option<PathBuf>,
    /// User-private staging config path to import & delete during --install-service
    #[arg(long)]
    pub(crate) import_config: Option<PathBuf>,
    /// Install or update SilkWarpV5HostSvc Windows service (Administrator required)
    #[arg(long, default_value_t = false)]
    pub(crate) install_service: bool,
    /// Stop and uninstall SilkWarpV5HostSvc Windows service (Administrator required)
    #[arg(long, default_value_t = false)]
    pub(crate) uninstall_service: bool,
    /// Query SilkWarpV5HostSvc status as single-line JSON (unprivileged read-only, always exits 0)
    #[arg(long, default_value_t = false)]
    pub(crate) service_status: bool,
}

impl std::fmt::Debug for Args {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Args")
            .field("bind", &self.bind)
            .field("codec", &self.codec)
            .field("fps", &self.fps)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("monitor", &self.monitor)
            .field("no_input_inject", &self.no_input_inject)
            .field("no_audio", &self.no_audio)
            .field("mic_device", &self.mic_device)
            .field("mute_host", &self.mute_host)
            .field("no_ars", &self.no_ars)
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
            .field("oneshot", &self.oneshot)
            .field("service_run", &self.service_run)
            .field("service_worker", &self.service_worker)
            .finish()
    }
}

pub(crate) fn resolve_host_secret(cli_secret: &str) -> String {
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

/// Constructs the per-PID same-session Win32 named stop event used by `desktop-tauri` to request
/// graceful shutdown of user-mode `sw-host.exe` (restoring display resolution/mute/virtual display).
pub(crate) fn user_host_stop_event_name(pid: u32) -> String {
    format!("Local\\SilkWarpV5UserHostStop_{pid}")
}

#[cfg(windows)]
pub(crate) struct OwnedWinHandle(pub(crate) windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for OwnedWinHandle {}

#[cfg(windows)]
impl Drop for OwnedWinHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

/// Creates a same-session Win32 named event (`CreateEventW`) synchronously before spawning a
/// lightweight waiter thread so there is zero race window for callers signaling `OpenEventW` + `SetEvent`.
#[cfg(windows)]
pub(crate) fn spawn_user_host_stop_listener_for_name(
    event_name: &str,
    stop_flag: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};

    let wide: Vec<u16> = event_name.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = match unsafe { CreateEventW(None, true, false, PCWSTR(wide.as_ptr())) } {
        Ok(h) if !h.is_invalid() => OwnedWinHandle(h),
        Ok(_) => return None,
        Err(err) => {
            tracing::warn!(%err, event = event_name, "Failed to create user-mode sw-host stop event");
            return None;
        }
    };
    let name_owned = event_name.to_string();
    std::thread::Builder::new()
        .name("sw-user-stop-watch".to_string())
        .spawn(move || {
            let guard = handle;
            unsafe {
                let _ = WaitForSingleObject(guard.0, INFINITE);
            }
            tracing::info!(
                event = %name_owned,
                "User-mode stop event signaled; initiating graceful sw-host shutdown"
            );
            stop_flag.store(true, Ordering::SeqCst);
        })
        .ok()
}

#[cfg(windows)]
pub(crate) fn spawn_user_host_stop_listener(stop_flag: Arc<AtomicBool>) {
    let ev_name = user_host_stop_event_name(std::process::id());
    let _ = spawn_user_host_stop_listener_for_name(&ev_name, stop_flag);
}

/// Resolves `--mic-device` selector (exact endpoint ID or case-insensitive friendly-name substring,
/// e.g. `"CABLE Input"`) against active WASAPI render endpoints (`None` = system default output).
pub(crate) fn resolve_mic_output_device_id(selector: &str, devices: &[AudioOutputDevice]) -> Option<String> {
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

pub(crate) fn init_tracing(service_worker: bool) {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    if service_worker {
        let log_path = service::default_service_logs_dir().join("sw-host-service.log");
        if let Ok(file) = service::open_protected_log_file_truncate(&log_path) {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file))
                .try_init();
            return;
        }
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();
}

pub(crate) fn build_fallback_service_config(args: &Args) -> service::ServiceHostConfig {
    let secret = resolve_host_secret(&args.secret);
    service::ServiceHostConfig {
        schema_version: 1,
        bind: args.bind.to_string(),
        codec: args.codec.clone(),
        fps: sw_proto::clamp_target_fps(args.fps),
        bitrate_kbps: args.bitrate_kbps,
        monitor: args.monitor,
        audio_enabled: !args.no_audio,
        mute_host_on_connect: args.mute_host,
        ars_enabled: !args.no_ars,
        relay_endpoints: args.relay.clone(),
        host_id: args.host_id.clone(),
        network_secret: secret,
        mic_device: args.mic_device.clone(),
    }
}

pub(crate) fn apply_service_config_to_args(args: &mut Args, cfg: &service::ServiceHostConfig) -> Result<()> {
    args.bind = cfg.bind.parse()?;
    args.codec = cfg.codec.clone();
    args.fps = sw_proto::clamp_target_fps(cfg.fps);
    args.bitrate_kbps = cfg.bitrate_kbps;
    args.monitor = cfg.monitor;
    args.no_audio = !cfg.audio_enabled;
    args.mute_host = cfg.mute_host_on_connect;
    args.no_ars = !cfg.ars_enabled;
    args.relay = cfg.relay_endpoints.clone();
    args.host_id = cfg.host_id.clone();
    args.secret = cfg.network_secret.clone();
    args.mic_device = cfg.mic_device.clone();
    Ok(())
}
