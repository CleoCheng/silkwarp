mod vda_deploy;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager, State, WindowEvent,
};
use url::Url;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const DEFAULT_SW_RELAY_PORT: u16 = 19851;
const DEFAULT_SW_HOST_PORT: u16 = 19850;
pub(crate) const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const GITHUB_RELEASES_API: &str =
    "https://api.github.com/repos/CleoCheng/silkwarp/releases?per_page=10";

const MAX_AUDIO_VOLUME_PERCENT: u8 = 150;
#[cfg(any(windows, test))]
const HOST_SERVICE_NAME: &str = "SilkWarpV5HostSvc";
pub(crate) const VIRTUAL_DISPLAY_GUIDE_URL: &str = "https://github.com/ClassicOldSong/Apollo/releases";
#[cfg(any(windows, test))]
const SERVICE_CONFIG_SCHEMA_VERSION: u32 = 1;
#[cfg(any(windows, test))]
const MIN_HOST_FPS: u16 = 30;
#[cfg(any(windows, test))]
const MAX_HOST_FPS: u16 = 144;
#[cfg(any(windows, test))]
const MIN_HOST_BITRATE_KBPS: u32 = 800;
#[cfg(any(windows, test))]
const MAX_HOST_BITRATE_KBPS: u32 = 80_000;

fn default_true() -> bool {
    true
}

fn default_audio_volume() -> u8 {
    100
}

fn clamp_audio_volume(vol: u8) -> u8 {
    vol.min(MAX_AUDIO_VOLUME_PERCENT)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedSession {
    api_url: String,
    token: String,
    username: String,
    display_name: String,
    role: String,
    device_id: String,
    device_name: String,
    mesh_ip: String,
    relay_endpoints: Vec<String>,
    network_secret: String,
    #[serde(default = "default_true")]
    auto_update: bool,
    #[serde(default)]
    audio_device_id: String,
    #[serde(default = "default_audio_volume")]
    audio_volume: u8,
    #[serde(default = "default_true")]
    ars_enabled: bool,
    #[serde(default)]
    clarity_lock: bool,
    /// Prefer YUV 4:4:4 lossless chroma subsampling (auto-fallback to BT.709 4:2:0 when unsupported)
    #[serde(default)]
    prefer_yuv444: bool,
    /// Preferred viewer streaming refresh rate ceiling in FPS (60 / 120 / 144, default 60)
    #[serde(default = "default_target_fps")]
    target_fps: u16,
}

fn default_target_fps() -> u16 {
    60
}

impl Default for PersistedSession {
    fn default() -> Self {
        Self {
            api_url: String::new(),
            token: String::new(),
            username: String::new(),
            display_name: String::new(),
            role: String::new(),
            device_id: String::new(),
            device_name: String::new(),
            mesh_ip: String::new(),
            relay_endpoints: Vec::new(),
            network_secret: String::new(),
            auto_update: true,
            audio_device_id: String::new(),
            audio_volume: default_audio_volume(),
            ars_enabled: true,
            clarity_lock: false,
            prefer_yuv444: false,
            target_fps: default_target_fps(),
        }
    }
}

#[derive(Default)]
struct NativeAppState {
    host_child: Mutex<Option<Child>>,
    host_bind: Mutex<String>,
    session: Mutex<PersistedSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativeRuntimeInfo {
    is_tauri: bool,
    app_version: String,
    os: String,
    arch: String,
    host_running: bool,
    host_elevated: bool,
    host_bind: String,
    native_binaries_ready: bool,
    suggested_api_url: String,
    legacy_apollo_running: bool,
    #[serde(default)]
    host_service_installed: bool,
    #[serde(default)]
    host_service_running: bool,
    #[serde(default)]
    host_service_state: String,
    #[serde(default)]
    virtual_display_driver_installed: bool,
    #[serde(default)]
    virtual_display_driver_version: String,
    #[serde(default)]
    session: PersistedSession,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct HostServiceStatus {
    #[serde(default)]
    installed: bool,
    #[serde(default)]
    running: bool,
    #[serde(default)]
    state: String,
    #[serde(default)]
    binary_path: String,
    #[serde(default)]
    config_path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct VirtualDisplayDriverInfo {
    #[serde(default)]
    installed: bool,
    #[serde(default)]
    version: String,
    #[serde(default)]
    local_package_found: bool,
    #[serde(default)]
    local_package_path: String,
    #[serde(default)]
    guide_url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VirtualDisplayActionResult {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub guide_url: String,
}

#[cfg(any(windows, test))]
fn default_service_schema_version() -> u32 {
    SERVICE_CONFIG_SCHEMA_VERSION
}

#[cfg(any(windows, test))]
fn default_host_bind() -> String {
    format!("0.0.0.0:{DEFAULT_SW_HOST_PORT}")
}

#[cfg(any(windows, test))]
fn default_host_codec() -> String {
    "hevc".to_string()
}

#[cfg(any(windows, test))]
fn default_host_fps() -> u16 {
    60
}

#[cfg(any(windows, test))]
fn default_host_bitrate_kbps() -> u32 {
    20_000
}

/// Shared JSON contract (`%ProgramData%\SilkWarpV5\service-config.json`) between
/// `desktop-tauri` and `sw-host --install-service --import-config`.
#[cfg(any(windows, test))]
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServiceHostConfig {
    #[serde(default = "default_service_schema_version")]
    schema_version: u32,
    #[serde(default = "default_host_bind")]
    bind: String,
    #[serde(default = "default_host_codec")]
    codec: String,
    #[serde(default = "default_host_fps")]
    fps: u16,
    #[serde(default = "default_host_bitrate_kbps")]
    bitrate_kbps: u32,
    #[serde(default)]
    monitor: usize,
    #[serde(default = "default_true")]
    audio_enabled: bool,
    #[serde(default)]
    mute_host_on_connect: bool,
    #[serde(default = "default_true")]
    ars_enabled: bool,
    #[serde(default)]
    relay_endpoints: Vec<String>,
    #[serde(default)]
    host_id: String,
    #[serde(default)]
    network_secret: String,
}

#[cfg(any(windows, test))]
impl std::fmt::Debug for ServiceHostConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceHostConfig")
            .field("schema_version", &self.schema_version)
            .field("bind", &self.bind)
            .field("codec", &self.codec)
            .field("fps", &self.fps)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("monitor", &self.monitor)
            .field("audio_enabled", &self.audio_enabled)
            .field("mute_host_on_connect", &self.mute_host_on_connect)
            .field("ars_enabled", &self.ars_enabled)
            .field("relay_endpoints", &self.relay_endpoints)
            .field("host_id", &self.host_id)
            .field(
                "network_secret",
                &if self.network_secret.is_empty() {
                    ""
                } else {
                    "[REDACTED]"
                },
            )
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ControlPlaneDevice {
    id: String,
    name: String,
    os: String,
    mesh_ip: String,
    owner_username: String,
    gpu: String,
    cpu: String,
    route_type: String,
    latency_ms: Option<f64>,
    is_host: bool,
    apollo_ready: bool,
    online: bool,
    last_seen: String,
    visibility: String,
    mac_address: String,
    broadcast_ip: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateDeviceParams {
    device_id: String,
    name: String,
    visibility: Option<String>,
    mac_address: Option<String>,
    broadcast_ip: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateCheckResult {
    current_version: String,
    latest_version: String,
    has_update: bool,
    source: String,
    notes: String,
    file_name: String,
    size: u64,
    sha256: String,
    download_urls: Vec<String>,
    release_page_url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginParams {
    api_url: String,
    username: String,
    password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AudioOutputDeviceInfo {
    id: String,
    name: String,
    is_default: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AudioPrefsParams {
    #[serde(default)]
    audio_device_id: Option<String>,
    #[serde(default)]
    audio_volume: Option<u8>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LaunchClientParams {
    host: String,
    port: u16,
    host_id: Option<String>,
    relay_csv: Option<String>,
    secret: Option<String>,
    force_relay: Option<bool>,
    codec: String,
    fps: u16,
    bitrate_kbps: u32,
    #[serde(default)]
    audio_device_id: Option<String>,
    #[serde(default)]
    audio_volume: Option<u8>,
    #[serde(default)]
    clarity_lock: Option<bool>,
    #[serde(default)]
    prefer_yuv444: Option<bool>,
    #[serde(default)]
    target_fps: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartHostParams {
    bind: String,
    codec: String,
    fps: u16,
    bitrate_kbps: u32,
    audio_enabled: bool,
    mute_host_on_connect: bool,
    #[serde(default = "default_true")]
    ars_enabled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallUpdateParams {
    file_name: String,
    sha256: String,
    download_urls: Vec<String>,
    #[serde(default = "default_true")]
    silent: bool,
}

fn configure_hidden_cmd(cmd: &mut Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn session_file_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata).join("SilkWarpV5").join("session.json");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join("silkwarp-v5")
            .join("session.json");
    }
    PathBuf::from("silkwarp-v5-session.json")
}

fn is_valid_sw_relay_host(host: &str) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "localhost" || lower == "127.0.0.1" || lower == "0.0.0.0" {
        return false;
    }
    // Exclude third-party public EasyTier relays that do not run sw-relay UDP :19851
    if lower.ends_with(".easytier.top")
        || lower.ends_with(".easytier.cn")
        || lower.ends_with(".easytier.org")
        || lower.ends_with(".easytier.net")
        || lower.ends_with(".easytier.rs")
        || lower == "easytier.top"
        || lower == "easytier.cn"
    {
        return false;
    }
    true
}

fn sanitize_relay_endpoints(raw_list: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in raw_list {
        let trimmed = item.trim();
        let host = trimmed.split(':').next().unwrap_or("");
        if !trimmed.is_empty() && is_valid_sw_relay_host(host) && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn load_persisted_session() -> PersistedSession {
    let path = session_file_path();
    let mut sess: PersistedSession = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if sess.device_id.trim().is_empty() {
        sess.device_id = format!("sw5-{}", uuid::Uuid::new_v4());
    }
    if sess.device_name.trim().is_empty() {
        sess.device_name = hostname::get()
            .ok()
            .and_then(|h| h.into_string().ok())
            .unwrap_or_else(|| "SilkWarp-v5-Node".to_string());
    }
    let cleaned = sanitize_relay_endpoints(&sess.relay_endpoints);
    let mut needs_save = false;
    if cleaned != sess.relay_endpoints {
        sess.relay_endpoints = cleaned;
        needs_save = true;
    }
    let clamped_vol = clamp_audio_volume(sess.audio_volume);
    if clamped_vol != sess.audio_volume {
        sess.audio_volume = clamped_vol;
        needs_save = true;
    }
    let clamped_fps = sess.target_fps.clamp(MIN_HOST_FPS, MAX_HOST_FPS);
    if clamped_fps != sess.target_fps {
        sess.target_fps = clamped_fps;
        needs_save = true;
    }
    if needs_save {
        save_persisted_session(&sess);
    }
    sess
}

fn save_persisted_session(sess: &PersistedSession) {
    let path = session_file_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(sess) {
        let _ = fs::write(path, json);
    }
}

/// Discovers apiUrl automatically from local external `silkwarp.config.json`
/// OR an already-installed SilkWarp v4 client (`%APPDATA%\silkwarp-desktop\silkwarp-state.json`)
/// without ever hardcoding any private domain into the public repository/installer.
fn discover_external_api_url() -> String {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        candidates.push(
            PathBuf::from(&appdata)
                .join("silkwarp-desktop")
                .join("silkwarp-state.json"),
        );
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("silkwarp.config.json"));
            if let Some(p1) = dir.parent() {
                candidates.push(p1.join("silkwarp.config.json"));
            }
        }
    }
    candidates.push(PathBuf::from("silkwarp.config.json"));
    candidates.push(PathBuf::from("../../../silkwarp.config.json"));

    for p in candidates {
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(url) = val.get("apiUrl").and_then(|v| v.as_str()) {
                    let clean = url.trim().trim_end_matches('/').to_string();
                    if clean.starts_with("http://") || clean.starts_with("https://") {
                        return clean;
                    }
                }
            }
        }
    }
    String::new()
}

fn is_legacy_apollo_running() -> bool {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("tasklist");
        configure_hidden_cmd(&mut cmd);
        if let Ok(out) = cmd.args(["/NH"]).output() {
            let txt = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
            return txt.contains("apollo.exe") || txt.contains("sunshine.exe");
        }
        false
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn logs_dir_path() -> PathBuf {
    let dir = session_file_path()
        .parent()
        .map(|p| p.join("logs"))
        .unwrap_or_else(|| PathBuf::from("logs"));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn normalize_video_codec(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "av1" => "av1",
        "h264" | "avc" => "h264",
        _ => "hevc",
    }
}

/// Formats IPv4, bare IPv6, bracketed `[IPv6]`, existing `host:port` / `[ipv6]:port`, or DNS
/// hostname with a UDP port into valid `host:port` / `[ipv6]:port` notation without double-bracketing
/// (100% isomorphic with `sw_transport::format_host_port` and `bridge.ts::formatHostPort`).
fn format_host_port(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('[') {
        if trimmed.contains("]:") {
            return trimmed.to_string();
        }
        return format!("{trimmed}:{port}");
    }
    if trimmed.matches(':').count() >= 2 {
        return format!("[{trimmed}]:{port}");
    }
    if trimmed.contains(':') {
        return trimmed.to_string();
    }
    format!("{trimmed}:{port}")
}

fn build_host_args(params: &StartHostParams, sess: &PersistedSession) -> Vec<String> {
    let mut args = vec![
        "--bind".to_string(),
        params.bind.clone(),
        "--codec".to_string(),
        normalize_video_codec(&params.codec).to_string(),
        "--fps".to_string(),
        params.fps.to_string(),
        "--bitrate-kbps".to_string(),
        params.bitrate_kbps.to_string(),
    ];
    if !sess.relay_endpoints.is_empty() && !sess.device_id.is_empty() {
        args.push("--relay".to_string());
        args.push(sess.relay_endpoints.join(","));
        args.push("--host-id".to_string());
        args.push(sess.device_id.clone());
    }
    if !params.audio_enabled {
        args.push("--no-audio".to_string());
    }
    if params.mute_host_on_connect {
        args.push("--mute-host".to_string());
    }
    if !params.ars_enabled {
        args.push("--no-ars".to_string());
    }
    args
}

fn resolve_viewer_audio_args(params: &LaunchClientParams, sess: &PersistedSession) -> Vec<String> {
    let mut args = Vec::new();
    let effective_device_id = params
        .audio_device_id
        .as_deref()
        .map(str::trim)
        .unwrap_or_else(|| sess.audio_device_id.trim());
    let effective_volume = clamp_audio_volume(params.audio_volume.unwrap_or(sess.audio_volume));
    if !effective_device_id.is_empty() {
        args.push("--audio-device".to_string());
        args.push(effective_device_id.to_string());
    }
    args.push("--audio-volume".to_string());
    args.push(effective_volume.to_string());
    args
}

fn effective_clarity_lock(params: &LaunchClientParams, sess: &PersistedSession) -> bool {
    params.clarity_lock.unwrap_or(sess.clarity_lock)
}

fn resolve_viewer_clarity_args(params: &LaunchClientParams, sess: &PersistedSession) -> Vec<String> {
    if effective_clarity_lock(params, sess) {
        vec!["--no-ars".to_string()]
    } else {
        Vec::new()
    }
}

fn effective_prefer_yuv444(params: &LaunchClientParams, sess: &PersistedSession) -> bool {
    params.prefer_yuv444.unwrap_or(sess.prefer_yuv444)
}

fn resolve_viewer_yuv444_args(params: &LaunchClientParams, sess: &PersistedSession) -> Vec<String> {
    if effective_prefer_yuv444(params, sess) {
        vec!["--yuv444".to_string()]
    } else {
        Vec::new()
    }
}

fn effective_viewer_fps(params: &LaunchClientParams, sess: &PersistedSession) -> u16 {
    let raw = params
        .target_fps
        .or_else(|| (params.fps > 0).then_some(params.fps))
        .unwrap_or(sess.target_fps);
    raw.clamp(MIN_HOST_FPS, MAX_HOST_FPS)
}

fn resolve_viewer_secret<'a>(params: &'a LaunchClientParams, sess: &'a PersistedSession) -> &'a str {
    params
        .secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| sess.network_secret.trim())
}

fn spawn_host_internal(state: &NativeAppState, params: &StartHostParams) -> Result<String, String> {
    let bin = resolve_native_bin("sw-host")
        .ok_or_else(|| "未找到 sw-host 原生核心可执行文件，请检查安装包完整性".to_string())?;
    let sess = state.session.lock().unwrap().clone();

    stop_managed_host(state);

    let log_path = logs_dir_path().join("sw-host.log");
    let mut cmd = Command::new(&bin);
    configure_hidden_cmd(&mut cmd);
    if let Ok(log_file) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
    {
        if let Ok(err_file) = log_file.try_clone() {
            cmd.stdout(Stdio::from(log_file));
            cmd.stderr(Stdio::from(err_file));
        }
    }
    cmd.args(build_host_args(params, &sess));
    // Pass shared secret ONLY via environment variable (never CLI args, never logs) for BOTH
    // direct LAN PSK mutual authentication and public relay authentication.
    let secret = sess.network_secret.trim();
    if !secret.is_empty() {
        cmd.env("SILKWARP_V5_SECRET", secret);
        cmd.env("SILKWARP_NETWORK_SECRET", secret);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("启动 sw-host 失败: {e}"))?;
    *state.host_child.lock().unwrap() = Some(child);
    *state.host_bind.lock().unwrap() = params.bind.clone();

    if !sess.relay_endpoints.is_empty() {
        Ok(format!(
            "受控内核已静默后台运行 ({}) · 已接入 {} 个公网中继节点",
            params.bind,
            sess.relay_endpoints.len()
        ))
    } else {
        Ok(format!("受控内核已静默后台运行 ({})", params.bind))
    }
}

fn ensure_user_host_running_default(state: &NativeAppState) {
    let already_running = {
        let mut guard = state.host_child.lock().unwrap();
        match guard.as_mut() {
            Some(child) => child.try_wait().ok().flatten().is_none(),
            None => false,
        }
    };
    if already_running {
        return;
    }
    let ars_enabled = state.session.lock().unwrap().ars_enabled;
    let default_params = StartHostParams {
        bind: format!("0.0.0.0:{DEFAULT_SW_HOST_PORT}"),
        codec: "hevc".to_string(),
        fps: MAX_HOST_FPS,
        bitrate_kbps: 20_000,
        audio_enabled: true,
        mute_host_on_connect: false,
        ars_enabled,
    };
    let _ = spawn_host_internal(state, &default_params);
}

fn ensure_host_running_default(state: &NativeAppState) {
    if query_host_service_status_sync().running {
        return;
    }
    ensure_user_host_running_default(state);
}

const USER_HOST_STOP_GRACE_MS: u64 = 1_500;

/// Constructs the per-PID same-session Win32 named stop event watched by user-mode `sw-host.exe`.
fn user_host_stop_event_name(pid: u32) -> String {
    format!("Local\\SilkWarpV5UserHostStop_{pid}")
}

/// Requests graceful shutdown of a managed user-mode `sw-host.exe` child via its per-PID named
/// Win32 stop event (`Local\SilkWarpV5UserHostStop_<pid>`), giving it up to 1500ms to restore
/// display resolution, host mute, and SudoVDA virtual display cleanly before falling back to `kill()`.
fn stop_host_child_gracefully(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    #[cfg(windows)]
    {
        let pid = child.id();
        if win_native::signal_user_host_stop_event(pid) {
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_millis(USER_HOST_STOP_GRACE_MS);
            while std::time::Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
                    Err(_) => break,
                }
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn stop_managed_host(state: &NativeAppState) {
    let child = {
        let mut guard = state.host_child.lock().unwrap();
        guard.take()
    };
    if let Some(mut child) = child {
        stop_host_child_gracefully(&mut child);
    }
}

fn extract_sw_relay_endpoints(bootstrap: &serde_json::Value, api_url: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    if let Some(explicit) = bootstrap.get("sw_relays").and_then(|v| v.as_array()) {
        for item in explicit {
            if let Some(ep) = item.as_str() {
                let clean = ep.trim().to_string();
                if !clean.is_empty() && seen.insert(clean.clone()) {
                    out.push(clean);
                }
            }
        }
    }

    if let Some(peers) = bootstrap
        .pointer("/easytier/peers")
        .and_then(|v| v.as_array())
    {
        for peer in peers {
            if let Some(raw) = peer.as_str() {
                if let Ok(u) = Url::parse(raw) {
                    if let Some(host) = u.host_str() {
                        if is_valid_sw_relay_host(host) {
                            let ep = format!("{host}:{DEFAULT_SW_RELAY_PORT}");
                            if seen.insert(ep.clone()) {
                                out.push(ep);
                            }
                        }
                    }
                }
            }
        }
    }

    if let Ok(u) = Url::parse(api_url) {
        if let Some(host) = u.host_str() {
            if is_valid_sw_relay_host(host) {
                let ep = format!("{host}:{DEFAULT_SW_RELAY_PORT}");
                if seen.insert(ep.clone()) {
                    out.push(ep);
                }
            }
        }
    }
    sanitize_relay_endpoints(&out)
}

fn resolve_native_bin(name: &str) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let sibling = dir.join(&exe_name);
            if sibling.exists() {
                return Some(sibling);
            }
            let bin_sub = dir.join("bin").join(&exe_name);
            if bin_sub.exists() {
                return Some(bin_sub);
            }
        }
    }
    let dev_release = PathBuf::from("../../target/release").join(&exe_name);
    if dev_release.exists() {
        return Some(dev_release);
    }
    None
}

fn http_client(timeout_secs: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .user_agent(format!("SilkWarp-v5/{APP_VERSION}"))
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))
}

/// Parses `5.0.0-beta.2` into sortable `(major, minor, patch, is_stable, pre_num)` so
/// `5.0.0-beta.1 < 5.0.0-beta.2 < 5.0.0`.
fn parse_version_tuple(raw: &str) -> (u32, u32, u32, u8, u32) {
    let clean = raw.trim().trim_start_matches('v');
    let (core, pre) = match clean.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (clean, None),
    };
    let mut parts = core.split('.');
    let maj = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let min = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let pat = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    match pre {
        None => (maj, min, pat, 2, 0),
        Some(p) => {
            let rank = if p.starts_with("rc") { 1 } else { 0 };
            let num = p
                .split('.')
                .next_back()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            (maj, min, pat, rank, num)
        }
    }
}

fn is_newer_version(candidate: &str, current: &str) -> bool {
    parse_version_tuple(candidate) > parse_version_tuple(current)
}

#[cfg(any(windows, test))]
fn default_service_config_path() -> PathBuf {
    let program_data = std::env::var("ProgramData")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| r"C:\ProgramData".to_string());
    PathBuf::from(program_data)
        .join("SilkWarpV5")
        .join("service-config.json")
}

#[cfg(any(windows, test))]
fn service_staging_config_path() -> PathBuf {
    session_file_path()
        .parent()
        .map(|p| p.join("service-config.staging.json"))
        .unwrap_or_else(|| PathBuf::from("service-config.staging.json"))
}

/// RAII cleanup guard ensuring the transient staging config file (which carries `networkSecret`)
/// is unconditionally removed on drop, even when UAC is cancelled or an error occurs.
#[cfg(any(windows, test))]
struct StagingFileGuard(PathBuf);

#[cfg(any(windows, test))]
impl StagingFileGuard {
    fn write_json(path: PathBuf, cfg: &ServiceHostConfig) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建暂存配置目录失败: {e}"))?;
        }
        let json = serde_json::to_string_pretty(cfg)
            .map_err(|e| format!("序列化系统服务配置失败: {e}"))?;
        fs::write(&path, json).map_err(|e| format!("写入系统服务暂存配置失败: {e}"))?;
        Ok(Self(path))
    }

    #[cfg(windows)]
    fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(any(windows, test))]
impl Drop for StagingFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(any(windows, test))]
fn build_service_host_config(
    params: &StartHostParams,
    sess: &PersistedSession,
) -> Result<ServiceHostConfig, String> {
    let bind_trimmed = params.bind.trim();
    let parsed_addr: std::net::SocketAddr = bind_trimmed
        .parse()
        .map_err(|_| format!("监听地址格式无效（应为 IP:端口，例如 0.0.0.0:19850）：{bind_trimmed}"))?;
    let codec_norm = match params.codec.trim().to_ascii_lowercase().as_str() {
        "av1" => "av1".to_string(),
        "h264" | "avc" => "h264".to_string(),
        "hevc" | "h265" | "" => "hevc".to_string(),
        other => return Err(format!("不支持的视频编码器：{other}")),
    };
    let relays = sanitize_relay_endpoints(&sess.relay_endpoints);
    Ok(ServiceHostConfig {
        schema_version: SERVICE_CONFIG_SCHEMA_VERSION,
        bind: parsed_addr.to_string(),
        codec: codec_norm,
        fps: params.fps.clamp(MIN_HOST_FPS, MAX_HOST_FPS),
        bitrate_kbps: params
            .bitrate_kbps
            .clamp(MIN_HOST_BITRATE_KBPS, MAX_HOST_BITRATE_KBPS),
        monitor: 0,
        audio_enabled: params.audio_enabled,
        mute_host_on_connect: params.mute_host_on_connect,
        ars_enabled: params.ars_enabled,
        relay_endpoints: relays,
        host_id: sess.device_id.trim().to_string(),
        network_secret: sess.network_secret.clone(),
    })
}

#[cfg(any(windows, test))]
fn build_host_service_install_args(staging_path: &str) -> Vec<String> {
    vec![
        "--install-service".to_string(),
        "--import-config".to_string(),
        staging_path.to_string(),
    ]
}

#[cfg(any(windows, test))]
fn service_state_name(dw_state: u32) -> &'static str {
    match dw_state {
        1 => "stopped",       // SERVICE_STOPPED
        2 => "start_pending", // SERVICE_START_PENDING
        3 => "stop_pending",  // SERVICE_STOP_PENDING
        4 => "running",       // SERVICE_RUNNING
        _ => "unknown",
    }
}

#[cfg(any(windows, test))]
fn extract_service_config_from_bin_path(bin_path: &str) -> Option<String> {
    let idx = bin_path.find("--service-config")?;
    let rest = bin_path[idx + "--service-config".len()..].trim_start();
    if rest.is_empty() {
        return None;
    }
    if let Some(after_quote) = rest.strip_prefix('"') {
        let end = after_quote.find('"')?;
        let val = after_quote[..end].trim();
        if val.is_empty() {
            None
        } else {
            Some(val.to_string())
        }
    } else {
        let token = rest.split_whitespace().next()?.trim();
        if token.is_empty() {
            None
        } else {
            Some(token.to_string())
        }
    }
}

#[cfg(any(windows, test))]
fn quote_win_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    let needs_quotes = arg
        .chars()
        .any(|c| c == ' ' || c == '\t' || c == '"' || c == '\n' || c == '\r');
    if !needs_quotes {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(any(windows, test))]
fn join_win_args(args: &[String]) -> String {
    args.iter()
        .map(|a| quote_win_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(any(windows, test))]
pub(crate) fn strip_win_verbatim_prefix(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.to_string()
    } else {
        raw.into_owned()
    }
}

#[cfg(windows)]
pub(crate) mod win_native {
    use super::*;
    use std::os::windows::ffi::OsStrExt;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ELEVATION_CLASS: u32 = 20;
    const SC_MANAGER_CONNECT: u32 = 0x0001;
    const SERVICE_QUERY_CONFIG: u32 = 0x0001;
    const SERVICE_QUERY_STATUS: u32 = 0x0004;
    const SERVICE_RUNNING: u32 = 4;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_SERVICE_DOES_NOT_EXIST: u32 = 1060;
    const ERROR_CANCELLED: u32 = 1223;
    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
    const SEE_MASK_NOASYNC: u32 = 0x0000_0100;
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const SW_HIDE: i32 = 0;
    const SW_SHOWNORMAL: i32 = 1;
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    const EVENT_MODIFY_STATE: u32 = 0x0002;

    #[repr(C)]
    struct TokenElevation {
        token_is_elevated: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ServiceStatus {
        dw_service_type: u32,
        dw_current_state: u32,
        dw_controls_accepted: u32,
        dw_win32_exit_code: u32,
        dw_service_specific_exit_code: u32,
        dw_check_point: u32,
        dw_wait_hint: u32,
    }

    #[repr(C)]
    struct QueryServiceConfigW {
        dw_service_type: u32,
        dw_start_type: u32,
        dw_error_control: u32,
        lp_binary_path_name: *const u16,
        lp_load_order_group: *const u16,
        dw_tag_id: u32,
        lp_dependencies: *const u16,
        lp_service_start_name: *const u16,
        lp_display_name: *const u16,
    }

    #[repr(C)]
    pub(super) struct ShellExecuteInfoW {
        cb_size: u32,
        f_mask: u32,
        hwnd: isize,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: isize,
        lp_id_list: *mut core::ffi::c_void,
        lp_class: *const u16,
        hkey_class: isize,
        dw_hot_key: u32,
        h_icon_or_monitor: isize,
        h_process: isize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn CloseHandle(h: isize) -> i32;
        fn GetLastError() -> u32;
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        fn GetExitCodeProcess(h_process: isize, lp_exit_code: *mut u32) -> i32;
        fn OpenEventW(dw_desired_access: u32, b_inherit_handle: i32, lp_name: *const u16) -> isize;
        fn SetEvent(h_event: isize) -> i32;
        #[cfg(test)]
        fn CreateEventW(
            lp_event_attributes: *const core::ffi::c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> isize;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(proc_h: isize, access: u32, token: *mut isize) -> i32;
        fn GetTokenInformation(
            token: isize,
            class: u32,
            info: *mut core::ffi::c_void,
            len: u32,
            ret_len: *mut u32,
        ) -> i32;
        fn OpenSCManagerW(
            lp_machine_name: *const u16,
            lp_database_name: *const u16,
            dw_desired_access: u32,
        ) -> isize;
        fn OpenServiceW(
            h_sc_manager: isize,
            lp_service_name: *const u16,
            dw_desired_access: u32,
        ) -> isize;
        fn QueryServiceStatus(h_service: isize, lp_service_status: *mut ServiceStatus) -> i32;
        fn QueryServiceConfigW(
            h_service: isize,
            lp_service_config: *mut u8,
            cb_buf_size: u32,
            pcb_bytes_needed: *mut u32,
        ) -> i32;
        fn CloseServiceHandle(h_sc_object: isize) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: isize,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
        fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> i32;
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut core::ffi::c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
    }

    /// RAII STA COM guard required by Microsoft docs when invoking `ShellExecute(Ex)W`
    /// from background (`spawn_blocking`) worker threads.
    struct ComStaGuard {
        should_uninit: bool,
    }

    impl ComStaGuard {
        fn enter() -> Self {
            let hr = unsafe {
                CoInitializeEx(
                    std::ptr::null_mut(),
                    COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
                )
            };
            // S_OK (0) or S_FALSE (1) require balanced CoUninitialize; RPC_E_CHANGED_MODE does not.
            Self {
                should_uninit: hr == 0 || hr == 1,
            }
        }
    }

    impl Drop for ComStaGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    struct WinHandleGuard(isize);

    impl WinHandleGuard {
        fn new(h: isize) -> Option<Self> {
            if h == 0 || h == -1 {
                None
            } else {
                Some(Self(h))
            }
        }

        fn raw(&self) -> isize {
            self.0
        }
    }

    impl Drop for WinHandleGuard {
        fn drop(&mut self) {
            if self.0 != 0 && self.0 != -1 {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct ScHandleGuard(isize);

    impl ScHandleGuard {
        fn new(h: isize) -> Option<Self> {
            if h == 0 {
                None
            } else {
                Some(Self(h))
            }
        }

        fn raw(&self) -> isize {
            self.0
        }
    }

    impl Drop for ScHandleGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    let _ = CloseServiceHandle(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn path_to_wide_null(p: &Path) -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while len < 32_768 && *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }

    pub(super) fn is_process_elevated() -> bool {
        unsafe {
            let mut raw_token: isize = 0;
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) == 0 {
                return false;
            }
            let Some(token) = WinHandleGuard::new(raw_token) else {
                return false;
            };
            let mut elev = TokenElevation {
                token_is_elevated: 0,
            };
            let mut ret_len: u32 = 0;
            let ok = GetTokenInformation(
                token.raw(),
                TOKEN_ELEVATION_CLASS,
                (&mut elev as *mut TokenElevation).cast(),
                std::mem::size_of::<TokenElevation>() as u32,
                &mut ret_len,
            );
            ok != 0 && elev.token_is_elevated != 0
        }
    }

    pub(super) fn relaunch_self_elevated() -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径: {e}"))?;
        let verb = to_wide_null("runas");
        let file = path_to_wide_null(&exe);
        let res = unsafe {
            ShellExecuteW(
                0,
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if res > 32 {
            Ok(())
        } else {
            Err("管理员权限授权已取消或失败，请点击 Windows UAC 弹窗中的「是」".to_string())
        }
    }

    pub(crate) fn open_url_in_browser(url: &str) -> Result<(), String> {
        if !url.starts_with("https://") {
            return Err("仅允许打开受信任的 HTTPS 官方引导页面".to_string());
        }
        let _com = ComStaGuard::enter();
        let verb = to_wide_null("open");
        let target = to_wide_null(url);
        let res = unsafe {
            ShellExecuteW(
                0,
                verb.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if res > 32 {
            Ok(())
        } else {
            Err("无法自动拉起系统默认浏览器，请手动访问官方发布页".to_string())
        }
    }

    pub(super) fn query_host_service_status() -> HostServiceStatus {
        let default_cfg = default_service_config_path()
            .to_string_lossy()
            .to_string();
        unsafe {
            let Some(scm) = ScHandleGuard::new(OpenSCManagerW(
                std::ptr::null(),
                std::ptr::null(),
                SC_MANAGER_CONNECT,
            )) else {
                return HostServiceStatus {
                    installed: false,
                    running: false,
                    state: "unknown".to_string(),
                    binary_path: String::new(),
                    config_path: default_cfg,
                };
            };

            let svc_name = to_wide_null(HOST_SERVICE_NAME);
            let mut has_config_access = true;
            let mut svc_opt = ScHandleGuard::new(OpenServiceW(
                scm.raw(),
                svc_name.as_ptr(),
                SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
            ));
            if svc_opt.is_none() {
                let err = GetLastError();
                if err == ERROR_SERVICE_DOES_NOT_EXIST {
                    return HostServiceStatus {
                        installed: false,
                        running: false,
                        state: "not_installed".to_string(),
                        binary_path: String::new(),
                        config_path: default_cfg,
                    };
                }
                if err == ERROR_ACCESS_DENIED {
                    has_config_access = false;
                    svc_opt = ScHandleGuard::new(OpenServiceW(
                        scm.raw(),
                        svc_name.as_ptr(),
                        SERVICE_QUERY_STATUS,
                    ));
                }
            }

            let Some(svc) = svc_opt else {
                return HostServiceStatus {
                    installed: false,
                    running: false,
                    state: "unknown".to_string(),
                    binary_path: String::new(),
                    config_path: default_cfg,
                };
            };

            let mut status = ServiceStatus::default();
            let state = if QueryServiceStatus(svc.raw(), &mut status) != 0 {
                service_state_name(status.dw_current_state).to_string()
            } else {
                "unknown".to_string()
            };
            let running = status.dw_current_state == SERVICE_RUNNING;

            let mut binary_path = String::new();
            if has_config_access {
                let mut needed: u32 = 0;
                let _ = QueryServiceConfigW(svc.raw(), std::ptr::null_mut(), 0, &mut needed);
                if needed > 0 && needed <= 65_536 {
                    let words = (needed as usize).div_ceil(std::mem::size_of::<u64>()).max(16);
                    let mut aligned_buf = vec![0u64; words];
                    let buf_bytes = (aligned_buf.len() * std::mem::size_of::<u64>()) as u32;
                    let mut needed2: u32 = 0;
                    if QueryServiceConfigW(
                        svc.raw(),
                        aligned_buf.as_mut_ptr().cast::<u8>(),
                        buf_bytes,
                        &mut needed2,
                    ) != 0
                    {
                        let cfg_ptr = aligned_buf.as_ptr().cast::<QueryServiceConfigW>();
                        binary_path = wide_ptr_to_string((*cfg_ptr).lp_binary_path_name);
                    }
                }
            }

            let config_path = extract_service_config_from_bin_path(&binary_path)
                .unwrap_or(default_cfg);

            HostServiceStatus {
                installed: true,
                running,
                state,
                binary_path,
                config_path,
            }
        }
    }

    pub(crate) fn run_elevated_and_wait(
        exe: &Path,
        args: &[String],
        timeout_ms: u32,
    ) -> Result<u32, String> {
        let canonical = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
        let clean_exe = strip_win_verbatim_prefix(&canonical);

        if is_process_elevated() {
            let mut cmd = Command::new(&clean_exe);
            configure_hidden_cmd(&mut cmd);
            cmd.args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut child = cmd.spawn().map_err(|e| format!("执行提权命令失败: {e}"))?;
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_millis(u64::from(timeout_ms));
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        return Ok(status.code().unwrap_or(1) as u32);
                    }
                    Ok(None) => {
                        if std::time::Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err("等待管理员操作完成超时，请稍后刷新状态核查结果".to_string());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    Err(e) => return Err(format!("等待子进程状态失败: {e}")),
                }
            }
        }

        let _com = ComStaGuard::enter();
        let verb = to_wide_null("runas");
        let file = to_wide_null(&clean_exe);
        let params_str = join_win_args(args);
        let params_wide = to_wide_null(&params_str);
        let mut sei = ShellExecuteInfoW {
            cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
            f_mask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            hwnd: 0,
            lp_verb: verb.as_ptr(),
            lp_file: file.as_ptr(),
            lp_parameters: if args.is_empty() {
                std::ptr::null()
            } else {
                params_wide.as_ptr()
            },
            lp_directory: std::ptr::null(),
            n_show: SW_HIDE,
            h_inst_app: 0,
            lp_id_list: std::ptr::null_mut(),
            lp_class: std::ptr::null(),
            hkey_class: 0,
            dw_hot_key: 0,
            h_icon_or_monitor: 0,
            h_process: 0,
        };

        let ok = unsafe { ShellExecuteExW(&mut sei) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_CANCELLED {
                return Err(
                    "管理员权限授权已取消，请点击 Windows UAC 弹窗中的「是」以完成操作"
                        .to_string(),
                );
            }
            return Err(format!("拉起管理员权限执行失败（Windows 错误码 {err}）"));
        }

        let Some(proc_guard) = WinHandleGuard::new(sei.h_process) else {
            return Err("提权进程句柄无效，无法确认执行结果".to_string());
        };

        let wait_res = unsafe { WaitForSingleObject(proc_guard.raw(), timeout_ms) };
        if wait_res == WAIT_TIMEOUT {
            return Err("等待管理员操作完成超时，请稍后点击刷新核查状态".to_string());
        }
        if wait_res != WAIT_OBJECT_0 {
            return Err("等待管理员进程退出时发生异常".to_string());
        }

        let mut exit_code: u32 = 1;
        let got_code = unsafe { GetExitCodeProcess(proc_guard.raw(), &mut exit_code) };
        if got_code == 0 {
            return Err("无法读取管理员操作退出码".to_string());
        }
        Ok(exit_code)
    }

    /// Signals a running user-mode `sw-host.exe` to perform graceful shutdown via its
    /// same-session Win32 named event `Local\SilkWarpV5UserHostStop_<pid>`.
    pub(super) fn signal_user_host_stop_event(pid: u32) -> bool {
        let name = user_host_stop_event_name(pid);
        let wide = to_wide_null(&name);
        let raw = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide.as_ptr()) };
        let Some(guard) = WinHandleGuard::new(raw) else {
            return false;
        };
        unsafe { SetEvent(guard.raw()) != 0 }
    }

    #[cfg(test)]
    pub(super) fn test_signal_wakes_created_event(pid: u32) -> bool {
        let name = user_host_stop_event_name(pid);
        let wide = to_wide_null(&name);
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, wide.as_ptr()) };
        let Some(guard) = WinHandleGuard::new(raw) else {
            return false;
        };
        // Initially unsignaled
        if unsafe { WaitForSingleObject(guard.raw(), 0) } != WAIT_TIMEOUT {
            return false;
        }
        if !signal_user_host_stop_event(pid) {
            return false;
        }
        unsafe { WaitForSingleObject(guard.raw(), 500) == WAIT_OBJECT_0 }
    }

    pub(super) fn find_local_sudovda_inf() -> Option<String> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(cur) = std::env::current_exe() {
            if let Some(dir) = cur.parent() {
                candidates.push(dir.join("drivers").join("sudovda").join("SudoVDA.inf"));
                candidates.push(
                    dir.join("bin")
                        .join("drivers")
                        .join("sudovda")
                        .join("SudoVDA.inf"),
                );
            }
        }
        let program_data = std::env::var("ProgramData")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| r"C:\ProgramData".to_string());
        candidates.push(
            PathBuf::from(program_data)
                .join("SilkWarpV5")
                .join("drivers")
                .join("sudovda")
                .join("SudoVDA.inf"),
        );
        candidates.push(PathBuf::from(
            r"C:\Program Files\Apollo\tools\sudovda\SudoVDA.inf",
        ));

        for cand in candidates {
            let Ok(meta) = fs::symlink_metadata(&cand) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let Ok(canonical) = fs::canonicalize(&cand) else {
                continue;
            };
            let is_expected_inf = canonical
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case("SudoVDA.inf"))
                .unwrap_or(false);
            if is_expected_inf {
                return Some(strip_win_verbatim_prefix(&canonical));
            }
        }
        None
    }

    pub(crate) fn pnputil_exe_path() -> PathBuf {
        let sys_root = std::env::var("SystemRoot")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| r"C:\Windows".to_string());
        PathBuf::from(sys_root).join("System32").join("pnputil.exe")
    }
}

fn is_process_elevated() -> bool {
    #[cfg(windows)]
    {
        win_native::is_process_elevated()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn relaunch_self_elevated() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_native::relaunch_self_elevated()
    }
    #[cfg(not(windows))]
    {
        Err("当前平台无需 Windows 管理员提权".to_string())
    }
}

fn query_host_service_status_sync() -> HostServiceStatus {
    #[cfg(windows)]
    {
        win_native::query_host_service_status()
    }
    #[cfg(not(windows))]
    {
        HostServiceStatus {
            installed: false,
            running: false,
            state: "unsupported".to_string(),
            binary_path: String::new(),
            config_path: String::new(),
        }
    }
}

pub(crate) fn probe_virtual_display_driver_sync() -> VirtualDisplayDriverInfo {
    #[cfg(windows)]
    {
        let probe = sw_capture_win::virtual_display::probe_sudovda();
        let (installed, version) = match probe {
            Some(info) => (
                true,
                format!(
                    "{}.{}.{}",
                    info.version.major, info.version.minor, info.version.incremental
                ),
            ),
            None => (false, String::new()),
        };
        let local_inf = win_native::find_local_sudovda_inf();
        VirtualDisplayDriverInfo {
            installed,
            version,
            local_package_found: local_inf.is_some(),
            local_package_path: local_inf.unwrap_or_default(),
            guide_url: VIRTUAL_DISPLAY_GUIDE_URL.to_string(),
        }
    }
    #[cfg(not(windows))]
    {
        VirtualDisplayDriverInfo {
            installed: false,
            version: String::new(),
            local_package_found: false,
            local_package_path: String::new(),
            guide_url: VIRTUAL_DISPLAY_GUIDE_URL.to_string(),
        }
    }
}

#[tauri::command]
async fn v5_get_runtime_info(state: State<'_, NativeAppState>) -> Result<NativeRuntimeInfo, String> {
    let user_running = {
        let mut guard = state.host_child.lock().unwrap();
        match guard.as_mut() {
            Some(child) => child.try_wait().ok().flatten().is_none(),
            None => false,
        }
    };
    let bind = state.host_bind.lock().unwrap().clone();
    let sess = state.session.lock().unwrap().clone();
    let sess_api_url = sess.api_url.clone();

    let (elevated, binaries_ready, suggested, legacy_apollo, svc_status, vda_info) =
        tauri::async_runtime::spawn_blocking(move || {
            let suggested = if !sess_api_url.is_empty() {
                sess_api_url
            } else {
                discover_external_api_url()
            };
            let elevated = is_process_elevated();
            let binaries_ready =
                resolve_native_bin("sw-host").is_some() && resolve_native_bin("sw-client").is_some();
            let legacy_apollo = is_legacy_apollo_running();
            let svc_status = query_host_service_status_sync();
            let vda_info = probe_virtual_display_driver_sync();
            (
                elevated,
                binaries_ready,
                suggested,
                legacy_apollo,
                svc_status,
                vda_info,
            )
        })
        .await
        .map_err(|e| format!("异步探测运行时环境失败: {e}"))?;

    Ok(NativeRuntimeInfo {
        is_tauri: true,
        app_version: APP_VERSION.to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        host_running: user_running || svc_status.running,
        host_elevated: elevated,
        host_bind: if bind.is_empty() {
            format!("0.0.0.0:{DEFAULT_SW_HOST_PORT}")
        } else {
            bind
        },
        native_binaries_ready: binaries_ready,
        suggested_api_url: suggested,
        legacy_apollo_running: legacy_apollo,
        host_service_installed: svc_status.installed,
        host_service_running: svc_status.running,
        host_service_state: svc_status.state,
        virtual_display_driver_installed: vda_info.installed,
        virtual_display_driver_version: vda_info.version,
        session: sess,
    })
}

#[tauri::command]
async fn v5_get_host_service_status() -> HostServiceStatus {
    tauri::async_runtime::spawn_blocking(query_host_service_status_sync)
        .await
        .unwrap_or_else(|_| HostServiceStatus {
            installed: false,
            running: false,
            state: "unknown".to_string(),
            binary_path: String::new(),
            config_path: String::new(),
        })
}

#[tauri::command]
async fn v5_install_host_service(
    params: StartHostParams,
    state: State<'_, NativeAppState>,
) -> Result<HostServiceStatus, String> {
    #[cfg(not(windows))]
    {
        let _ = (params, state);
        Err("Windows 系统服务模式仅支持在 Windows 平台使用".to_string())
    }
    #[cfg(windows)]
    {
        let sess_snapshot = {
            let mut s = state.session.lock().unwrap();
            if s.ars_enabled != params.ars_enabled {
                s.ars_enabled = params.ars_enabled;
                save_persisted_session(&s);
            }
            s.clone()
        };

        let svc_cfg = build_service_host_config(&params, &sess_snapshot)?;
        let validated_bind = svc_cfg.bind.clone();
        let host_bin = resolve_native_bin("sw-host").ok_or_else(|| {
            "未找到 sw-host 原生核心可执行文件，请检查安装包完整性".to_string()
        })?;

        let was_user_host_running = {
            let mut guard = state.host_child.lock().unwrap();
            match guard.as_mut() {
                Some(child) => child.try_wait().ok().flatten().is_none(),
                None => false,
            }
        };

        // Write secret-bearing service config only to private staging file (NEVER CLI args)
        let staging_guard = StagingFileGuard::write_json(service_staging_config_path(), &svc_cfg)?;
        let staging_clean = strip_win_verbatim_prefix(
            &fs::canonicalize(staging_guard.path())
                .unwrap_or_else(|_| staging_guard.path().to_path_buf()),
        );
        let cli_args = build_host_service_install_args(&staging_clean);

        // Stop conflicting user-mode sw-host before enabling the Windows service
        stop_managed_host(&state);

        let exec_res = tauri::async_runtime::spawn_blocking(move || {
            let code = win_native::run_elevated_and_wait(&host_bin, &cli_args, 30_000)?;
            let status = query_host_service_status_sync();
            Ok::<(u32, HostServiceStatus), String>((code, status))
        })
        .await
        .map_err(|e| format!("系统服务安装工作线程异常: {e}"));

        // Unconditionally drop staging guard immediately after elevated command finishes
        drop(staging_guard);

        let result: Result<HostServiceStatus, String> = match exec_res {
            Ok(Ok((0, status))) => {
                if status.installed {
                    *state.host_bind.lock().unwrap() = validated_bind;
                    Ok(status)
                } else {
                    Err("系统服务安装命令返回成功，但未在 SCM 中检测到 SilkWarpV5HostSvc，请检查 %ProgramData%\\SilkWarpV5\\logs\\service-ctl.log".to_string())
                }
            }
            Ok(Ok((code, _))) => Err(format!(
                "安装或启用系统服务失败（退出码 {code}），请查看 %ProgramData%\\SilkWarpV5\\logs\\service-ctl.log"
            )),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(e),
        };

        if result.is_err() && was_user_host_running {
            let svc_now_running =
                tauri::async_runtime::spawn_blocking(|| query_host_service_status_sync().running)
                    .await
                    .unwrap_or(false);
            if !svc_now_running {
                let _ = spawn_host_internal(&state, &params);
            }
        }

        result
    }
}

#[tauri::command]
async fn v5_uninstall_host_service(
    state: State<'_, NativeAppState>,
) -> Result<HostServiceStatus, String> {
    #[cfg(not(windows))]
    {
        let _ = state;
        Err("Windows 系统服务模式仅支持在 Windows 平台使用".to_string())
    }
    #[cfg(windows)]
    {
        let host_bin = resolve_native_bin("sw-host").ok_or_else(|| {
            "未找到 sw-host 原生核心可执行文件，请检查安装包完整性".to_string()
        })?;
        let cli_args = vec!["--uninstall-service".to_string()];

        let (code, status) = tauri::async_runtime::spawn_blocking(move || {
            let code = win_native::run_elevated_and_wait(&host_bin, &cli_args, 30_000)?;
            let status = query_host_service_status_sync();
            Ok::<(u32, HostServiceStatus), String>((code, status))
        })
        .await
        .map_err(|e| format!("卸载系统服务工作线程异常: {e}"))??;

        if code != 0 {
            return Err(format!(
                "卸载系统服务失败（退出码 {code}），请查看 %ProgramData%\\SilkWarpV5\\logs\\service-ctl.log"
            ));
        }

        // If logged in and service is no longer running, smoothly restore user-mode sw-host
        let logged_in = !state.session.lock().unwrap().token.is_empty();
        if !status.running && logged_in {
            ensure_user_host_running_default(&state);
        }

        Ok(status)
    }
}

#[tauri::command]
async fn v5_check_virtual_display_driver() -> VirtualDisplayDriverInfo {
    tauri::async_runtime::spawn_blocking(probe_virtual_display_driver_sync)
        .await
        .unwrap_or_else(|_| VirtualDisplayDriverInfo {
            installed: false,
            version: String::new(),
            local_package_found: false,
            local_package_path: String::new(),
            guide_url: VIRTUAL_DISPLAY_GUIDE_URL.to_string(),
        })
}

#[cfg(any(windows, test))]
const PNPUTIL_EXIT_OK: u32 = 0;
#[cfg(any(windows, test))]
const PNPUTIL_EXIT_NO_MORE_ITEMS: u32 = 259;
#[cfg(any(windows, test))]
const PNPUTIL_EXIT_REBOOT_REQUIRED: u32 = 3010;

#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PnpUtilOutcome {
    /// Exit code 0 (`ERROR_SUCCESS`): driver package added/installed.
    Success,
    /// Exit code 3010 (`ERROR_SUCCESS_REBOOT_REQUIRED`): registered, reboot needed to activate.
    RebootRequired,
    /// Exit code 259 (`ERROR_NO_MORE_ITEMS`): driver package already exists / no update needed.
    NoUpdateNeeded,
    /// Any other non-zero exit code: installation failed.
    Failed(u32),
}

#[cfg(any(windows, test))]
pub(crate) fn classify_pnputil_exit_code(code: u32) -> PnpUtilOutcome {
    match code {
        PNPUTIL_EXIT_OK => PnpUtilOutcome::Success,
        PNPUTIL_EXIT_REBOOT_REQUIRED => PnpUtilOutcome::RebootRequired,
        PNPUTIL_EXIT_NO_MORE_ITEMS => PnpUtilOutcome::NoUpdateNeeded,
        other => PnpUtilOutcome::Failed(other),
    }
}

#[cfg(any(windows, test))]
fn build_pnputil_action_result(
    outcome: PnpUtilOutcome,
    recheck_installed: bool,
    recheck_version: &str,
    browser_opened: bool,
) -> Result<VirtualDisplayActionResult, String> {
    let guide_url = VIRTUAL_DISPLAY_GUIDE_URL.to_string();
    match outcome {
        PnpUtilOutcome::Success => {
            if recheck_installed {
                Ok(VirtualDisplayActionResult {
                    action: "installed_local".to_string(),
                    installed: true,
                    version: recheck_version.to_string(),
                    message: format!(
                        "已通过本机驱动包完成 SudoVDA 虚拟屏驱动部署（v{}），无头受控已就绪。",
                        recheck_version
                    ),
                    guide_url,
                })
            } else {
                let guide_hint = if browser_opened {
                    "已为您打开官方发布页，安装完整签名驱动包后点击「复检状态」即可生效。"
                } else {
                    "请访问官方发布页下载安装完整签名驱动包后点击「复检状态」。"
                };
                Ok(VirtualDisplayActionResult {
                    action: "opened_guide".to_string(),
                    installed: false,
                    version: String::new(),
                    message: format!(
                        "本机驱动 INF 已成功注册（pnputil 退出码 0），但尚未检测到 SudoVDA 虚拟显示设备；{guide_hint}"
                    ),
                    guide_url,
                })
            }
        }
        PnpUtilOutcome::RebootRequired => {
            if recheck_installed {
                Ok(VirtualDisplayActionResult {
                    action: "reboot_required".to_string(),
                    installed: true,
                    version: recheck_version.to_string(),
                    message: format!(
                        "本机 SudoVDA 虚拟屏驱动已注册（v{}，pnputil 退出码 3010），系统提示需重启 Windows 以确保驱动完全生效。",
                        recheck_version
                    ),
                    guide_url,
                })
            } else {
                Ok(VirtualDisplayActionResult {
                    action: "reboot_required".to_string(),
                    installed: false,
                    version: String::new(),
                    message: "本机 SudoVDA 虚拟屏驱动已注册（pnputil 退出码 3010），需重启 Windows 系统后生效；重启后点击「复检状态」即可确认就绪。".to_string(),
                    guide_url,
                })
            }
        }
        PnpUtilOutcome::NoUpdateNeeded => {
            if recheck_installed {
                Ok(VirtualDisplayActionResult {
                    action: "installed_local".to_string(),
                    installed: true,
                    version: recheck_version.to_string(),
                    message: format!(
                        "本机驱动包已存在且无需更新（v{}，pnputil 退出码 259），SudoVDA 虚拟屏已就绪。",
                        recheck_version
                    ),
                    guide_url,
                })
            } else {
                let guide_hint = if browser_opened {
                    "已为您打开官方发布页，安装完整签名驱动包后点击「复检状态」即可生效。"
                } else {
                    "请访问官方发布页下载安装完整签名驱动包后点击「复检状态」。"
                };
                Ok(VirtualDisplayActionResult {
                    action: "opened_guide".to_string(),
                    installed: false,
                    version: String::new(),
                    message: format!(
                        "本机驱动存储中已存在该驱动包且无需更新（pnputil 退出码 259），但尚未检测到 SudoVDA 虚拟显示设备；{guide_hint}"
                    ),
                    guide_url,
                })
            }
        }
        PnpUtilOutcome::Failed(code) => {
            let guide_hint = if browser_opened {
                format!(
                    "已为您打开官方发布页（{VIRTUAL_DISPLAY_GUIDE_URL}），请下载安装官方签名驱动包后点击「复检状态」。"
                )
            } else {
                format!(
                    "请手动访问官方发布页（{VIRTUAL_DISPLAY_GUIDE_URL}）下载安装官方签名驱动包后点击「复检状态」。"
                )
            };
            Err(format!(
                "本机驱动包安装失败（pnputil 退出码 {code} / 0x{code:08X}），未能完成驱动注册；{guide_hint}"
            ))
        }
    }
}

#[tauri::command]
async fn v5_install_or_guide_virtual_display_driver() -> Result<VirtualDisplayActionResult, String> {
    #[cfg(not(windows))]
    {
        Ok(VirtualDisplayActionResult {
            action: "unsupported".to_string(),
            installed: false,
            version: String::new(),
            message: "无头虚拟屏驱动（SudoVDA IddCx）仅适用于 Windows 受控端".to_string(),
            guide_url: VIRTUAL_DISPLAY_GUIDE_URL.to_string(),
        })
    }
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(|| -> Result<VirtualDisplayActionResult, String> {
            let initial = probe_virtual_display_driver_sync();
            if initial.installed {
                return Ok(VirtualDisplayActionResult {
                    action: "already_installed".to_string(),
                    installed: true,
                    version: initial.version.clone(),
                    message: format!(
                        "SudoVDA 无头虚拟屏驱动已就绪（协议 v{}），无显示器或息屏时将按需自动拉起虚拟屏。",
                        initial.version
                    ),
                    guide_url: VIRTUAL_DISPLAY_GUIDE_URL.to_string(),
                });
            }

            if initial.local_package_found && !initial.local_package_path.is_empty() {
                let pnputil = win_native::pnputil_exe_path();
                let args = vec![
                    "/add-driver".to_string(),
                    initial.local_package_path.clone(),
                    "/install".to_string(),
                ];
                let exit_code = win_native::run_elevated_and_wait(&pnputil, &args, 45_000)?;
                let outcome = classify_pnputil_exit_code(exit_code);
                match outcome {
                    PnpUtilOutcome::Success | PnpUtilOutcome::NoUpdateNeeded => {
                        for _ in 0..3 {
                            std::thread::sleep(std::time::Duration::from_millis(400));
                            let recheck = probe_virtual_display_driver_sync();
                            if recheck.installed {
                                return build_pnputil_action_result(
                                    outcome,
                                    true,
                                    &recheck.version,
                                    false,
                                );
                            }
                        }
                        let browser_opened =
                            win_native::open_url_in_browser(VIRTUAL_DISPLAY_GUIDE_URL).is_ok();
                        return build_pnputil_action_result(outcome, false, "", browser_opened);
                    }
                    PnpUtilOutcome::RebootRequired => {
                        let recheck = probe_virtual_display_driver_sync();
                        return build_pnputil_action_result(
                            outcome,
                            recheck.installed,
                            &recheck.version,
                            false,
                        );
                    }
                    PnpUtilOutcome::Failed(_) => {
                        let browser_opened =
                            win_native::open_url_in_browser(VIRTUAL_DISPLAY_GUIDE_URL).is_ok();
                        return build_pnputil_action_result(outcome, false, "", browser_opened);
                    }
                }
            }

            win_native::open_url_in_browser(VIRTUAL_DISPLAY_GUIDE_URL)?;
            Ok(VirtualDisplayActionResult {
                action: "opened_guide".to_string(),
                installed: false,
                version: String::new(),
                message: "已为您打开官方 SudoVDA（Apollo）签名驱动发布页；下载安装驱动后，返回点击「复检状态」即可立即检测就绪。".to_string(),
                guide_url: VIRTUAL_DISPLAY_GUIDE_URL.to_string(),
            })
        })
        .await
        .map_err(|e| format!("虚拟屏驱动部署工作线程异常: {e}"))?
    }
}

#[tauri::command]
async fn v5_auto_deploy_virtual_display_driver(
    app: AppHandle,
) -> Result<VirtualDisplayActionResult, String> {
    vda_deploy::auto_deploy_virtual_display_driver(app).await
}

#[tauri::command]
async fn v5_import_virtual_display_driver_package(
    app: AppHandle,
    package_path: String,
) -> Result<VirtualDisplayActionResult, String> {
    vda_deploy::import_virtual_display_driver_package(app, package_path).await
}

#[tauri::command]
async fn v5_pick_virtual_display_driver_package() -> Result<Option<String>, String> {
    vda_deploy::pick_virtual_display_driver_package().await
}

#[tauri::command]
async fn v5_open_virtual_display_guide() -> Result<VirtualDisplayActionResult, String> {
    vda_deploy::open_virtual_display_guide().await
}

#[tauri::command]
fn v5_restart_elevated(app: tauri::AppHandle, state: State<'_, NativeAppState>) -> Result<String, String> {
    if is_process_elevated() {
        return Ok("当前已处于管理员权限受控模式，可直接操作管理员窗口与任务管理器".to_string());
    }
    stop_managed_host(&state);
    relaunch_self_elevated()?;
    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        handle.exit(0);
    });
    Ok("正在以管理员权限重启 SilkWarp v5 受控内核...".to_string())
}

#[tauri::command]
fn v5_set_auto_update(enabled: bool, state: State<'_, NativeAppState>) -> bool {
    let mut s = state.session.lock().unwrap();
    s.auto_update = enabled;
    save_persisted_session(&s);
    enabled
}

#[tauri::command]
async fn v5_list_audio_devices() -> Vec<AudioOutputDeviceInfo> {
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(|| {
            sw_audio_win::list_audio_output_devices()
                .into_iter()
                .map(|d| AudioOutputDeviceInfo {
                    id: d.id,
                    name: d.name,
                    is_default: d.is_default,
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

#[tauri::command]
fn v5_set_audio_prefs(
    params: AudioPrefsParams,
    state: State<'_, NativeAppState>,
) -> PersistedSession {
    let mut s = state.session.lock().unwrap();
    if let Some(dev_id) = params.audio_device_id {
        s.audio_device_id = dev_id.trim().to_string();
    }
    if let Some(vol) = params.audio_volume {
        s.audio_volume = clamp_audio_volume(vol);
    }
    save_persisted_session(&s);
    s.clone()
}

#[tauri::command]
async fn v5_stop_legacy_apollo() -> Result<String, String> {
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(|| {
            for svc in ["ApolloService", "SunshineService"] {
                let mut sc = Command::new("sc");
                configure_hidden_cmd(&mut sc);
                let _ = sc.args(["stop", svc]).output();
            }
            for proc_name in ["Apollo.exe", "sunshine.exe"] {
                let mut tk = Command::new("taskkill");
                configure_hidden_cmd(&mut tk);
                let _ = tk.args(["/F", "/IM", proc_name]).output();
            }
            if is_legacy_apollo_running() {
                return Err("旧版 Apollo 以管理员服务运行，请在系统「服务」中停止 ApolloService 或右键托盘退出".into());
            }
            Ok("已停止旧版 Apollo 托盘进程，托盘现在仅保留唯一 SilkWarp v5 蓝标".into())
        })
        .await
        .map_err(|e| format!("停止旧版 Apollo 线程异常: {e}"))?
    }
    #[cfg(not(windows))]
    {
        Ok("当前系统无需清理 Apollo".into())
    }
}

#[tauri::command]
async fn v5_login(
    params: LoginParams,
    state: State<'_, NativeAppState>,
) -> Result<PersistedSession, String> {
    let base = params.api_url.trim().trim_end_matches('/').to_string();
    if !base.starts_with("http://") && !base.starts_with("https://") {
        return Err("请输入正确的控制中心地址（以 https:// 或 http:// 开头）".into());
    }

    let (
        device_id,
        device_name,
        prev_auto_update,
        prev_audio_device_id,
        prev_audio_volume,
        prev_ars_enabled,
        prev_clarity_lock,
        prev_prefer_yuv444,
        prev_target_fps,
    ) = {
        let s = state.session.lock().unwrap();
        (
            s.device_id.clone(),
            s.device_name.clone(),
            s.auto_update,
            s.audio_device_id.clone(),
            clamp_audio_volume(s.audio_volume),
            s.ars_enabled,
            s.clarity_lock,
            s.prefer_yuv444,
            s.target_fps.clamp(MIN_HOST_FPS, MAX_HOST_FPS),
        )
    };

    let client = http_client(10)?;
    let login_resp = client
        .post(format!("{base}/api/auth/login"))
        .json(&serde_json::json!({
            "username": params.username.trim(),
            "password": params.password,
            "device_id": device_id,
        }))
        .send()
        .await
        .map_err(|e| format!("无法连接控制中心: {e}"))?;

    if !login_resp.status().is_success() {
        let err_json: serde_json::Value = login_resp.json().await.unwrap_or_default();
        let msg = err_json
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("用户名或密码错误");
        return Err(msg.to_string());
    }

    let login_data: serde_json::Value = login_resp
        .json()
        .await
        .map_err(|e| format!("解析登录响应失败: {e}"))?;
    let token = login_data
        .get("token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "控制中心未返回有效登录令牌".to_string())?
        .to_string();
    let user = login_data.get("user").cloned().unwrap_or_default();

    let bs_url = format!("{base}/api/bootstrap/config");
    let bs_resp = client
        .get(&bs_url)
        .bearer_auth(&token)
        .query(&[
            ("device_id", device_id.as_str()),
            ("name", device_name.as_str()),
            ("os", std::env::consts::OS),
        ])
        .send()
        .await
        .map_err(|e| format!("拉取公网组网与中继配置失败: {e}"))?;

    if !bs_resp.status().is_success() {
        return Err(format!("拉取 bootstrap 配置失败 (HTTP {})", bs_resp.status()));
    }
    let bs: serde_json::Value = bs_resp
        .json()
        .await
        .map_err(|e| format!("解析 bootstrap 配置失败: {e}"))?;

    let relay_endpoints = extract_sw_relay_endpoints(&bs, &base);
    let network_secret = bs
        .pointer("/easytier/network_secret")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mesh_ip = bs
        .get("mesh_ip")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let effective_device_name = bs
        .pointer("/device/name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or(device_name);

    let updated = PersistedSession {
        api_url: base,
        token,
        username: user
            .get("username")
            .and_then(|v| v.as_str())
            .unwrap_or(params.username.trim())
            .to_string(),
        display_name: user
            .get("display_name")
            .and_then(|v| v.as_str())
            .unwrap_or(params.username.trim())
            .to_string(),
        role: user
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("member")
            .to_string(),
        device_id,
        device_name: effective_device_name,
        mesh_ip,
        relay_endpoints,
        network_secret,
        auto_update: prev_auto_update,
        audio_device_id: prev_audio_device_id,
        audio_volume: prev_audio_volume,
        ars_enabled: prev_ars_enabled,
        clarity_lock: prev_clarity_lock,
        prefer_yuv444: prev_prefer_yuv444,
        target_fps: prev_target_fps,
    };

    {
        let mut s = state.session.lock().unwrap();
        *s = updated.clone();
        save_persisted_session(&s);
    }

    // Restart background user-mode sw-host with freshly authenticated relay endpoints & network secret
    // only when Windows system service is NOT already hosting sw-host.
    stop_managed_host(&state);
    let svc_running = tauri::async_runtime::spawn_blocking(|| query_host_service_status_sync().running)
        .await
        .unwrap_or(false);
    if !svc_running {
        ensure_user_host_running_default(&state);
    }

    // Send immediate heartbeat so other devices see this machine as `v5 受控在线` within 1s
    let _ = client
        .post(format!("{}/api/devices/heartbeat", updated.api_url))
        .bearer_auth(&updated.token)
        .json(&serde_json::json!({
            "device_id": updated.device_id,
            "name": updated.device_name,
            "os": std::env::consts::OS,
            "gpu": "SilkWarp v5 Native Hardware Engine",
            "is_host": true,
            "apollo_ready": true,
            "route_type": if updated.relay_endpoints.is_empty() { "direct" } else { "sw5_public" },
        }))
        .send()
        .await;

    Ok(updated)
}

#[tauri::command]
async fn v5_logout(state: State<'_, NativeAppState>) -> Result<(), String> {
    let (api_url, token) = {
        let s = state.session.lock().unwrap();
        (s.api_url.clone(), s.token.clone())
    };
    if !api_url.is_empty() && !token.is_empty() {
        if let Ok(client) = http_client(6) {
            let _ = client
                .post(format!("{api_url}/api/auth/logout"))
                .bearer_auth(&token)
                .send()
                .await;
        }
    }
    stop_managed_host(&state);
    {
        let mut s = state.session.lock().unwrap();
        s.token.clear();
        s.username.clear();
        s.display_name.clear();
        s.network_secret.clear();
        save_persisted_session(&s);
    }
    Ok(())
}

fn parse_control_plane_device(item: &serde_json::Value) -> ControlPlaneDevice {
    ControlPlaneDevice {
        id: item.get("id").and_then(|v| v.as_str()).unwrap_or("").into(),
        name: item.get("name").and_then(|v| v.as_str()).unwrap_or("Node").into(),
        os: item.get("os").and_then(|v| v.as_str()).unwrap_or("windows").into(),
        mesh_ip: item.get("mesh_ip").and_then(|v| v.as_str()).unwrap_or("").into(),
        owner_username: item.get("owner_username").and_then(|v| v.as_str()).unwrap_or("").into(),
        gpu: item.get("gpu").and_then(|v| v.as_str()).unwrap_or("").into(),
        cpu: item.get("cpu").and_then(|v| v.as_str()).unwrap_or("").into(),
        route_type: item.get("route_type").and_then(|v| v.as_str()).unwrap_or("public_relay").into(),
        latency_ms: item.get("latency_ms").and_then(|v| v.as_f64()),
        is_host: item.get("is_host").and_then(|v| v.as_bool()).unwrap_or(false),
        apollo_ready: item.get("apollo_ready").and_then(|v| v.as_bool()).unwrap_or(false),
        online: item.get("online").and_then(|v| v.as_bool()).unwrap_or(false),
        last_seen: item.get("last_seen").and_then(|v| v.as_str()).unwrap_or("").into(),
        visibility: item.get("visibility").and_then(|v| v.as_str()).unwrap_or("team").into(),
        mac_address: item.get("mac_address").and_then(|v| v.as_str()).unwrap_or("").into(),
        broadcast_ip: item
            .get("broadcast_ip")
            .and_then(|v| v.as_str())
            .unwrap_or("255.255.255.255")
            .into(),
    }
}

#[tauri::command]
async fn v5_fetch_devices(
    state: State<'_, NativeAppState>,
) -> Result<Vec<ControlPlaneDevice>, String> {
    let (api_url, token, self_id) = {
        let s = state.session.lock().unwrap();
        (s.api_url.clone(), s.token.clone(), s.device_id.clone())
    };
    if api_url.is_empty() || token.is_empty() {
        return Err("未登录控制中心".into());
    }
    let client = http_client(10)?;
    let resp = client
        .get(format!("{api_url}/api/devices"))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| format!("刷新设备列表失败: {e}"))?;
    if resp.status().as_u16() == 401 {
        return Err("登录会话已过期，请重新登录".into());
    }
    if !resp.status().is_success() {
        return Err(format!("设备列表请求失败 (HTTP {})", resp.status()));
    }
    let raw: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("解析设备列表失败: {e}"))?;
    let mut list = Vec::new();
    let mut synced_self_name: Option<String> = None;
    if let Some(arr) = raw.get("devices").and_then(|v| v.as_array()) {
        for item in arr {
            let dev = parse_control_plane_device(item);
            if dev.id == self_id && !dev.name.trim().is_empty() {
                synced_self_name = Some(dev.name.clone());
            }
            list.push(dev);
        }
    }
    if let Some(new_name) = synced_self_name {
        let mut s = state.session.lock().unwrap();
        if s.device_name != new_name {
            s.device_name = new_name;
            save_persisted_session(&s);
        }
    }
    Ok(list)
}

#[tauri::command]
async fn v5_update_device(
    params: UpdateDeviceParams,
    state: State<'_, NativeAppState>,
) -> Result<ControlPlaneDevice, String> {
    let dev_id = params.device_id.trim();
    let clean_name = params.name.trim();
    if dev_id.is_empty() {
        return Err("缺少目标设备 ID".into());
    }
    if clean_name.is_empty() {
        return Err("设备名称不能为空".into());
    }
    let (api_url, token) = {
        let s = state.session.lock().unwrap();
        (s.api_url.clone(), s.token.clone())
    };
    if api_url.is_empty() || token.is_empty() {
        return Err("请先登录控制中心后再编辑设备".into());
    }
    let mut body = serde_json::Map::new();
    body.insert("name".into(), serde_json::Value::String(clean_name.to_string()));
    if let Some(vis) = params.visibility.as_deref().map(str::trim).filter(|s| *s == "team" || *s == "private") {
        body.insert("visibility".into(), serde_json::Value::String(vis.to_string()));
    }
    if let Some(mac) = params.mac_address.as_deref() {
        body.insert("mac_address".into(), serde_json::Value::String(mac.trim().to_string()));
    }
    if let Some(bcast) = params.broadcast_ip.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        body.insert("broadcast_ip".into(), serde_json::Value::String(bcast.to_string()));
    }

    let client = http_client(10)?;
    let resp = client
        .patch(format!("{api_url}/api/devices/{dev_id}"))
        .bearer_auth(&token)
        .json(&serde_json::Value::Object(body))
        .send()
        .await
        .map_err(|e| format!("保存设备信息失败: {e}"))?;
    let status = resp.status();
    if status.as_u16() == 401 {
        return Err("登录会话已过期，请重新登录".into());
    }
    if status.as_u16() == 403 {
        return Err("无权编辑该设备（仅设备所有者或管理员可修改）".into());
    }
    if status.as_u16() == 404 {
        return Err("设备不存在或已被删除".into());
    }
    if !status.is_success() {
        let err_json: serde_json::Value = resp.json().await.unwrap_or_default();
        let msg = err_json.get("error").and_then(|v| v.as_str()).unwrap_or("保存失败");
        return Err(format!("更新设备失败：{msg}"));
    }
    let raw: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("解析设备更新响应失败: {e}"))?;
    let updated = raw
        .get("device")
        .map(parse_control_plane_device)
        .ok_or_else(|| "控制中心未返回更新后的设备信息".to_string())?;
    {
        let mut s = state.session.lock().unwrap();
        if s.device_id == updated.id && !updated.name.trim().is_empty() {
            s.device_name = updated.name.clone();
            save_persisted_session(&s);
        }
    }
    Ok(updated)
}

#[tauri::command]
async fn v5_delete_device(
    device_id: String,
    state: State<'_, NativeAppState>,
) -> Result<String, String> {
    let dev_id = device_id.trim();
    if dev_id.is_empty() {
        return Err("缺少要删除的设备 ID".into());
    }
    let (api_url, token) = {
        let s = state.session.lock().unwrap();
        (s.api_url.clone(), s.token.clone())
    };
    if api_url.is_empty() || token.is_empty() {
        return Err("请先登录控制中心后再删除设备".into());
    }
    let client = http_client(10)?;
    let resp = client
        .delete(format!("{api_url}/api/devices/{dev_id}"))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| format!("删除设备请求失败: {e}"))?;
    let status = resp.status();
    if status.as_u16() == 401 {
        return Err("登录会话已过期，请重新登录".into());
    }
    if status.as_u16() == 403 {
        return Err("无权删除该设备（仅设备所有者或管理员可删除）".into());
    }
    if status.as_u16() == 404 {
        return Err("该设备已不存在".into());
    }
    if !status.is_success() {
        let err_json: serde_json::Value = resp.json().await.unwrap_or_default();
        let msg = err_json.get("error").and_then(|v| v.as_str()).unwrap_or("删除失败");
        return Err(format!("删除设备失败：{msg}"));
    }
    Ok("已从控制中心移除该设备".into())
}

#[tauri::command]
async fn v5_send_heartbeat(
    host_running: bool,
    state: State<'_, NativeAppState>,
) -> Result<(), String> {
    let sess = state.session.lock().unwrap().clone();
    if sess.api_url.is_empty() || sess.token.is_empty() {
        return Ok(());
    }
    let client = http_client(6)?;
    // Omit `name` in periodic heartbeats so renames applied from any desktop client persist on the server!
    let _ = client
        .post(format!("{}/api/devices/heartbeat", sess.api_url))
        .bearer_auth(&sess.token)
        .json(&serde_json::json!({
            "device_id": sess.device_id,
            "os": std::env::consts::OS,
            "gpu": "SilkWarp v5 Native Hardware Engine",
            "is_host": host_running,
            "apollo_ready": host_running,
            "route_type": if sess.relay_endpoints.is_empty() { "direct" } else { "sw5_public" },
        }))
        .send()
        .await;
    Ok(())
}

/// Checks for SilkWarp v5 updates strictly via the isolated `v5-latest.json` channel
/// on the user's custom Control Plane & High-Bandwidth Mirror first (never colliding with v4),
/// falling back to GitHub Pre-releases API if no custom server URL is configured.
#[tauri::command]
async fn v5_check_update(
    api_url_override: Option<String>,
    state: State<'_, NativeAppState>,
) -> Result<UpdateCheckResult, String> {
    let sess_api = state.session.lock().unwrap().api_url.clone();
    let api_base = api_url_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .or_else(|| {
            if !sess_api.is_empty() {
                Some(sess_api)
            } else {
                let disc = discover_external_api_url();
                if !disc.is_empty() { Some(disc) } else { None }
            }
        });

    let client = http_client(8)?;

    // 1. Custom self-hosted v5 update channel (`<apiUrl>/downloads/v5-latest.json`)
    if let Some(base) = api_base.as_deref() {
        let manifest_url = format!("{base}/downloads/v5-latest.json");
        if let Ok(resp) = client
            .get(&manifest_url)
            .header("Cache-Control", "no-cache")
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(m) = resp.json::<serde_json::Value>().await {
                    let latest = m
                        .get("version")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .trim_start_matches('v')
                        .to_string();
                    let file_name = m
                        .get("file")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !latest.is_empty() && !file_name.is_empty() {
                        let mut urls: Vec<String> = Vec::new();
                        if let Some(mirrors) = m.get("mirrors").and_then(|v| v.as_array()) {
                            for item in mirrors {
                                if let Some(u) = item.as_str() {
                                    let t = u.trim().to_string();
                                    if t.starts_with("https://") && !urls.contains(&t) {
                                        urls.push(t);
                                    }
                                }
                            }
                        }
                        if let Some(dp) = m.get("download_path").and_then(|v| v.as_str()) {
                            let cp_url = format!("{base}/{}", dp.trim_start_matches('/'));
                            if !urls.contains(&cp_url) {
                                urls.push(cp_url);
                            }
                        }
                        if let Some(gh_dl) = m.get("github_download_url").and_then(|v| v.as_str()) {
                            let t = gh_dl.trim().to_string();
                            if t.starts_with("https://") && !urls.contains(&t) {
                                urls.push(t);
                            }
                        }
                        return Ok(UpdateCheckResult {
                            current_version: APP_VERSION.to_string(),
                            has_update: is_newer_version(&latest, APP_VERSION),
                            latest_version: latest,
                            source: "自建高带宽国内镜像".to_string(),
                            notes: m.get("notes").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                            file_name,
                            size: m.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                            sha256: m
                                .get("sha256")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_ascii_uppercase(),
                            download_urls: urls,
                            release_page_url: m
                                .get("github_url")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                        });
                    }
                }
            }
        }
    }

    // 2. Fallback: GitHub Pre-releases API (`v5.*` tags only!)
    let gh_resp = client
        .get(GITHUB_RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("检查更新失败（自定义镜像与 GitHub 均不可达）: {e}"))?;
    let releases: Vec<serde_json::Value> = gh_resp
        .json()
        .await
        .map_err(|e| format!("解析 GitHub 发布列表失败: {e}"))?;

    for rel in releases {
        let tag = rel.get("tag_name").and_then(|v| v.as_str()).unwrap_or("");
        if !tag.starts_with("v5.") {
            continue;
        }
        let ver = tag.trim_start_matches('v').to_string();
        if let Some(assets) = rel.get("assets").and_then(|v| v.as_array()) {
            for asset in assets {
                let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if name.starts_with("SilkWarp-v5-Setup-") && name.ends_with(".exe") {
                    let dl = asset
                        .get("browser_download_url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    return Ok(UpdateCheckResult {
                        current_version: APP_VERSION.to_string(),
                        has_update: is_newer_version(&ver, APP_VERSION),
                        latest_version: ver,
                        source: "GitHub Pre-release".to_string(),
                        notes: rel.get("body").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        file_name: name.to_string(),
                        size: asset.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                        sha256: String::new(),
                        download_urls: if dl.is_empty() { vec![] } else { vec![dl] },
                        release_page_url: rel
                            .get("html_url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
        }
    }

    Ok(UpdateCheckResult {
        current_version: APP_VERSION.to_string(),
        latest_version: APP_VERSION.to_string(),
        has_update: false,
        source: "已是最新".to_string(),
        notes: String::new(),
        file_name: String::new(),
        size: 0,
        sha256: String::new(),
        download_urls: vec![],
        release_page_url: String::new(),
    })
}

/// Downloads installer from the fastest mirror (`high-bandwidth mirror -> control-plane -> GitHub`),
/// enforces SHA-256 verification when provided, launches the NSIS installer, and cleanly exits.
#[cfg(any(windows, test))]
const SILENT_UPDATE_PS_SCRIPT: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
$pidToWait = [int]$env:SW_UPD_PID
$installer = $env:SW_UPD_INSTALLER
$relaunchExe = $env:SW_UPD_EXE
$progData = if ($env:ProgramData) { $env:ProgramData } else { 'C:\ProgramData' }
$svcBinDir = (Join-Path $progData 'SilkWarpV5\bin').TrimEnd('\') + '\'
for ($i = 0; $i -lt 40; $i++) {
  if (-not (Get-Process -Id $pidToWait -ErrorAction SilentlyContinue)) { break }
  Start-Sleep -Milliseconds 200
}
Get-Process -Name 'sw-client' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Get-Process -Name 'sw-host' -ErrorAction SilentlyContinue | Where-Object {
  $p = $_.Path
  -not ($p -and $p.StartsWith($svcBinDir, [System.StringComparison]::OrdinalIgnoreCase))
} | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300
if ($installer -and (Test-Path $installer)) {
  Start-Process -FilePath $installer -ArgumentList '/S' -Wait -WindowStyle Hidden
}
Start-Sleep -Milliseconds 500
$defaultExe = Join-Path $env:LOCALAPPDATA 'SilkWarp v5\silkwarp-v5-tauri.exe'
$target = if ($relaunchExe -and (Test-Path $relaunchExe)) { $relaunchExe } elseif (Test-Path $defaultExe) { $defaultExe } else { '' }
if ($target) {
  Start-Process -FilePath $target
}
"#;

#[tauri::command]
async fn v5_download_and_install_update(
    params: InstallUpdateParams,
    app: AppHandle,
    state: State<'_, NativeAppState>,
) -> Result<String, String> {
    if params.download_urls.is_empty() {
        return Err("更新清单未提供可用下载地址".into());
    }
    let safe_name = PathBuf::from(&params.file_name)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "非法安装包文件名".to_string())?
        .to_string();
    if !safe_name.ends_with(".exe") {
        return Err("仅支持执行已校验的 Windows .exe 安装程序".into());
    }

    let client = http_client(180)?;
    let target_dir = std::env::temp_dir().join("SilkWarpV5Updates");
    fs::create_dir_all(&target_dir).map_err(|e| format!("创建临时更新目录失败: {e}"))?;
    let target_path = target_dir.join(&safe_name);

    let mut downloaded_from = String::new();
    let mut last_err = String::new();

    for url in &params.download_urls {
        match client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) if bytes.len() > 256 * 1024 => {
                    if !params.sha256.trim().is_empty() {
                        let mut hasher = Sha256::new();
                        hasher.update(&bytes);
                        let actual = format!("{:X}", hasher.finalize());
                        if actual != params.sha256.trim().to_ascii_uppercase() {
                            last_err = "SHA-256 校验不匹配（下载源可能异常）".to_string();
                            continue;
                        }
                    }
                    fs::write(&target_path, &bytes)
                        .map_err(|e| format!("写入更新安装包失败: {e}"))?;
                    downloaded_from = url.clone();
                    break;
                }
                Ok(_) => last_err = "下载文件过小，自动切换下一个源".into(),
                Err(e) => last_err = format!("下载流中断: {e}"),
            },
            Ok(resp) => last_err = format!("源返回 HTTP {}", resp.status()),
            Err(e) => last_err = format!("连接源失败: {e}"),
        }
    }

    if downloaded_from.is_empty() {
        return Err(format!("全部更新镜像均下载失败：{last_err}"));
    }

    stop_managed_host(&state);

    #[cfg(windows)]
    {
        if params.silent {
            // Fully silent, zero-CMD, zero-wizard upgrade: wait for current PID exit -> NSIS `/S` -> relaunch app!
            // SilkWarpV5HostSvc runs from isolated `%ProgramData%\SilkWarpV5\bin\sw-host.exe` (never locking
            // `%LOCALAPPDATA%\SilkWarp v5\bin\sw-host.exe`), so NSIS `/S` replaces user-dir binaries cleanly
            // without stopping the SYSTEM service or dropping an active remote session.
            let current_pid = std::process::id().to_string();
            let current_exe = std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let mut helper = Command::new("powershell.exe");
            configure_hidden_cmd(&mut helper);
            helper
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    SILENT_UPDATE_PS_SCRIPT,
                ])
                .env("SW_UPD_PID", current_pid)
                .env("SW_UPD_INSTALLER", target_path.to_string_lossy().to_string())
                .env("SW_UPD_EXE", current_exe)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("拉起后台静默升级进程失败: {e}"))?;
        } else {
            let mut launch = Command::new(&target_path);
            configure_hidden_cmd(&mut launch);
            launch
                .spawn()
                .map_err(|e| format!("拉起新版安装程序失败: {e}"))?;
        }
    }

    #[cfg(not(windows))]
    {
        let mut launch = Command::new(&target_path);
        launch
            .spawn()
            .map_err(|e| format!("拉起新版安装程序失败: {e}"))?;
    }

    // Exit current app shortly after launching silent updater so NSIS replaces binaries cleanly
    let app_handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(350));
        app_handle.exit(0);
    });

    Ok(if params.silent {
        "SHA-256 校验通过，正在后台静默覆盖安装并自动重启...".to_string()
    } else {
        "校验通过，正在启动新版安装程序...".to_string()
    })
}

#[tauri::command]
async fn v5_start_host(
    params: StartHostParams,
    state: State<'_, NativeAppState>,
) -> Result<String, String> {
    let svc_running = tauri::async_runtime::spawn_blocking(|| query_host_service_status_sync().running)
        .await
        .unwrap_or(false);
    if svc_running {
        return Err(
            "Windows 系统服务（SilkWarpV5HostSvc）正在托管受控内核，请点击「同步当前配置到服务」更新配置，或先卸载系统服务再切换用户态"
                .to_string(),
        );
    }
    {
        let mut s = state.session.lock().unwrap();
        if s.ars_enabled != params.ars_enabled {
            s.ars_enabled = params.ars_enabled;
            save_persisted_session(&s);
        }
    }
    spawn_host_internal(&state, &params)
}

#[tauri::command]
async fn v5_stop_host(state: State<'_, NativeAppState>) -> Result<String, String> {
    let user_child = {
        let mut guard = state.host_child.lock().unwrap();
        guard.take()
    };
    let had_user_child = if let Some(mut child) = user_child {
        let _ = tauri::async_runtime::spawn_blocking(move || {
            stop_host_child_gracefully(&mut child);
        })
        .await;
        true
    } else {
        false
    };
    let svc_running = tauri::async_runtime::spawn_blocking(|| query_host_service_status_sync().running)
        .await
        .unwrap_or(false);
    if svc_running && !had_user_child {
        return Err(
            "当前由 Windows 系统服务（SilkWarpV5HostSvc）托管受控内核，请在「系统服务模式」卡片中卸载并切回用户态"
                .to_string(),
        );
    }
    Ok("受控内核已停止".to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyConflictItemDto {
    pub id: String,
    pub combo: String,
    pub default_combo: String,
    pub action: String,
    pub category: String,
    pub conflicted: bool,
    pub customized: bool,
    pub disabled: bool,
    pub suggestion: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyConflictReportDto {
    /// Unix epoch milliseconds (UTC).
    pub checked_at: u64,
    pub total_count: usize,
    pub conflict_count: usize,
    pub customized_count: usize,
    pub items: Vec<HotkeyConflictItemDto>,
}

#[cfg(windows)]
fn hotkey_report_to_dto(
    rep: sw_render_win::hotkeys::HotkeyConflictReport,
) -> HotkeyConflictReportDto {
    HotkeyConflictReportDto {
        checked_at: rep.checked_at,
        total_count: rep.total_count,
        conflict_count: rep.conflict_count,
        customized_count: rep.customized_count,
        items: rep
            .items
            .into_iter()
            .map(|i| HotkeyConflictItemDto {
                id: i.id,
                combo: i.combo,
                default_combo: i.default_combo,
                action: i.action,
                category: i.category,
                conflicted: i.conflicted,
                customized: i.customized,
                disabled: i.disabled,
                suggestion: i.suggestion,
            })
            .collect(),
    }
}

fn hotkeys_file_path() -> PathBuf {
    #[cfg(windows)]
    {
        sw_render_win::hotkeys::default_hotkeys_file_path()
    }
    #[cfg(not(windows))]
    {
        session_file_path()
            .parent()
            .map(|p| p.join("hotkeys.json"))
            .unwrap_or_else(|| PathBuf::from("silkwarp-v5-hotkeys.json"))
    }
}

#[cfg(any(not(windows), test))]
const FALLBACK_HOTKEYS: &[(&str, &str, &str, &str)] = &[
    ("toggle_fullscreen", "Alt+Enter", "切换无边框全屏", "view"),
    ("toggle_hud", "Ctrl+Alt+T", "展开/收起顶部悬浮工具条", "view"),
    ("toggle_passthrough", "Ctrl+Alt+P", "开启/退出全键透传模式", "view"),
    ("toggle_relative_mouse", "Ctrl+Alt+G", "开启/退出相对鼠标模式 (3D/游戏)", "view"),
    ("cycle_resolution", "Ctrl+Alt+R", "切换远程屏幕分辨率", "display"),
    ("switch_next_monitor", "Ctrl+Alt+S", "切换下一块远程显示器", "display"),
    ("select_monitor_1", "Ctrl+Alt+F1", "直切远程显示器 1", "display"),
    ("select_monitor_2", "Ctrl+Alt+F2", "直切远程显示器 2", "display"),
    ("select_monitor_3", "Ctrl+Alt+F3", "直切远程显示器 3", "display"),
    ("select_monitor_4", "Ctrl+Alt+F4", "直切远程显示器 4", "display"),
    ("bitrate_5m", "Ctrl+Alt+1", "画质切至 5M 省流", "quality"),
    ("bitrate_10m", "Ctrl+Alt+2", "画质切至 10M 流畅", "quality"),
    ("bitrate_20m", "Ctrl+Alt+3", "画质切至 20M 高清", "quality"),
    ("bitrate_35m", "Ctrl+Alt+4", "画质切至 35M 超清", "quality"),
    ("toggle_host_mute", "Ctrl+Alt+M", "切换被控端防打扰静音", "audio"),
    ("remote_show_desktop", "Ctrl+Alt+D", "发送远端显示桌面 (Win+D)", "remote"),
    ("remote_lock_screen", "Ctrl+Alt+L", "锁定远程电脑", "remote"),
    ("remote_task_manager", "Ctrl+Alt+End", "打开远端任务管理器", "remote"),
    ("pull_clipboard_files", "Ctrl+Alt+Shift+V", "拉取远端剪贴板文件/文件夹", "remote"),
    ("toggle_privacy_curtain", "Ctrl+Alt+B", "切换远端防窥黑屏", "remote"),
    ("disconnect_session", "Ctrl+Alt+Backspace", "断开当前远控会话", "session"),
];

fn empty_hotkey_conflict_report_dto() -> HotkeyConflictReportDto {
    #[cfg(windows)]
    {
        hotkey_report_to_dto(sw_render_win::hotkeys::empty_hotkey_conflict_report())
    }
    #[cfg(not(windows))]
    {
        let checked_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let items: Vec<HotkeyConflictItemDto> = FALLBACK_HOTKEYS
            .iter()
            .map(|&(id, combo, action, category)| HotkeyConflictItemDto {
                id: id.to_string(),
                combo: combo.to_string(),
                default_combo: combo.to_string(),
                action: action.to_string(),
                category: category.to_string(),
                conflicted: false,
                customized: false,
                disabled: false,
                suggestion: String::new(),
            })
            .collect();
        HotkeyConflictReportDto {
            checked_at,
            total_count: items.len(),
            conflict_count: 0,
            customized_count: 0,
            items,
        }
    }
}

fn probe_hotkey_conflicts_dto_at(path: &Path) -> HotkeyConflictReportDto {
    #[cfg(windows)]
    {
        let overrides = sw_render_win::hotkeys::load_hotkey_overrides_from(path);
        hotkey_report_to_dto(
            sw_render_win::hotkeys::probe_hotkey_conflicts_with_overrides(&overrides),
        )
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        empty_hotkey_conflict_report_dto()
    }
}

fn save_hotkey_override_dto_at(
    path: &Path,
    id: &str,
    combo: &str,
) -> Result<HotkeyConflictReportDto, String> {
    #[cfg(windows)]
    {
        sw_render_win::hotkeys::save_hotkey_override_at(path, id, combo).map(hotkey_report_to_dto)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, id, combo);
        Err("当前平台暂不支持自定义 Windows 查看器热键".to_string())
    }
}

fn reset_hotkey_overrides_dto_at(
    path: &Path,
    id: Option<&str>,
) -> Result<HotkeyConflictReportDto, String> {
    #[cfg(windows)]
    {
        sw_render_win::hotkeys::reset_hotkey_overrides_at(path, id).map(hotkey_report_to_dto)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, id);
        Err("当前平台暂不支持自定义 Windows 查看器热键".to_string())
    }
}

#[tauri::command]
async fn check_hotkey_conflicts() -> HotkeyConflictReportDto {
    tauri::async_runtime::spawn_blocking(|| {
        let path = hotkeys_file_path();
        probe_hotkey_conflicts_dto_at(&path)
    })
    .await
    .unwrap_or_else(|_| empty_hotkey_conflict_report_dto())
}

#[tauri::command]
async fn save_hotkey_override(id: String, combo: String) -> Result<HotkeyConflictReportDto, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = hotkeys_file_path();
        save_hotkey_override_dto_at(&path, &id, &combo)
    })
    .await
    .map_err(|e| format!("保存快捷键配置线程异常：{e}"))?
}

#[tauri::command]
async fn reset_hotkey_overrides(id: Option<String>) -> Result<HotkeyConflictReportDto, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = hotkeys_file_path();
        reset_hotkey_overrides_dto_at(&path, id.as_deref())
    })
    .await
    .map_err(|e| format!("重置快捷键配置线程异常：{e}"))?
}

#[tauri::command]
async fn v5_launch_viewer(
    params: LaunchClientParams,
    state: State<'_, NativeAppState>,
) -> Result<String, String> {
    let bin = resolve_native_bin("sw-client")
        .ok_or_else(|| "未找到 sw-client 原生渲染器可执行文件".to_string())?;
    let sess = {
        let mut s = state.session.lock().unwrap();
        let mut dirty = false;
        let resolved_fps = effective_viewer_fps(&params, &s);
        if s.target_fps != resolved_fps {
            s.target_fps = resolved_fps;
            dirty = true;
        }
        if let Some(lock) = params.clarity_lock {
            if s.clarity_lock != lock {
                s.clarity_lock = lock;
                dirty = true;
            }
        }
        if let Some(yuv444) = params.prefer_yuv444 {
            if s.prefer_yuv444 != yuv444 {
                s.prefer_yuv444 = yuv444;
                dirty = true;
            }
        }
        if dirty {
            save_persisted_session(&s);
        }
        s.clone()
    };
    let effective_fps = effective_viewer_fps(&params, &sess);

    let mut cmd = Command::new(&bin);
    configure_hidden_cmd(&mut cmd);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let direct_clean = params.host.trim();
    if !direct_clean.is_empty() && params.port > 0 {
        cmd.args(["--connect", &format_host_port(direct_clean, params.port)]);
    }

    let raw_relay_csv = params
        .relay_csv
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| sess.relay_endpoints.join(","));
    let clean_relays = sanitize_relay_endpoints(
        &raw_relay_csv
            .split(',')
            .map(|s| s.trim().to_string())
            .collect::<Vec<_>>(),
    );
    let relay_csv = clean_relays.join(",");

    let target_host_id = params
        .host_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");

    let secret = resolve_viewer_secret(&params, &sess);

    if !relay_csv.is_empty() && !target_host_id.is_empty() {
        cmd.args(["--relay", &relay_csv]);
        cmd.args(["--host-id", target_host_id]);
    }
    // Always forward shared secret ONLY via env var (NEVER CLI args, NEVER logs) for BOTH
    // direct LAN PSK mutual authentication and public relay authentication.
    if !secret.is_empty() {
        cmd.env("SILKWARP_V5_SECRET", secret);
        cmd.env("SILKWARP_NETWORK_SECRET", secret);
    }
    if params.force_relay.unwrap_or(false) {
        cmd.arg("--force-relay");
    }

    cmd.args([
        "--codec",
        normalize_video_codec(&params.codec),
        "--fps",
        &effective_fps.to_string(),
        "--bitrate-kbps",
        &params.bitrate_kbps.to_string(),
    ]);
    cmd.args(resolve_viewer_audio_args(&params, &sess));
    cmd.args(resolve_viewer_clarity_args(&params, &sess));
    cmd.args(resolve_viewer_yuv444_args(&params, &sess));

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("拉起 sw-client 失败: {e}"))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let log_path = logs_dir_path().join("sw-client.log");

    // Wait up to 8s in background thread to confirm real connection or surface exact actionable error to UI!
    let outcome = tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
        let (tx, rx) = std::sync::mpsc::channel::<String>();

        let log_writer = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
            .ok()
            .map(Mutex::new);
        let shared_log = std::sync::Arc::new(log_writer);

        if let Some(out) = stdout {
            let tx_out = tx.clone();
            let log_ref = shared_log.clone();
            std::thread::spawn(move || {
                let reader = BufReader::new(out);
                for line in reader.lines().map_while(Result::ok) {
                    if let Some(f_mu) = log_ref.as_ref() {
                        if let Ok(mut f) = f_mu.lock() {
                            let _ = writeln!(f, "{line}");
                        }
                    }
                    let _ = tx_out.send(line);
                }
            });
        }
        if let Some(err) = stderr {
            let tx_err = tx.clone();
            let log_ref = shared_log.clone();
            std::thread::spawn(move || {
                let reader = BufReader::new(err);
                for line in reader.lines().map_while(Result::ok) {
                    if let Some(f_mu) = log_ref.as_ref() {
                        if let Ok(mut f) = f_mu.lock() {
                            let _ = writeln!(f, "{line}");
                        }
                    }
                    let _ = tx_err.send(line);
                }
            });
        }
        drop(tx);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        let mut last_error_line = String::new();

        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(std::time::Duration::from_millis(120)) {
                Ok(line) => {
                    if line.contains("Connected via SilkWarp v5 AEAD UDP") {
                        let route_cn = if line.contains("public_relay") {
                            "公网高速加密中继"
                        } else if line.contains("public_p2p") {
                            "公网 P2P 打洞直连"
                        } else {
                            "局域网 / 虚拟网直连"
                        };
                        return Ok(format!("已连通远控窗口（{route_cn}）"));
                    }
                    if line.contains("Error:") || line.contains("ERROR") || line.contains("offline") {
                        last_error_line = line;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }

            if let Ok(Some(status)) = child.try_wait() {
                if !status.success() {
                    let friendly = if last_error_line.contains("currently offline on public sw-relay") {
                        "连接失败：对方电脑尚未启动 SilkWarp v5 受控内核（请在对方电脑升级至最新 v5 并登录，即可自动静默开启受控）".to_string()
                    } else if last_error_line.contains("network secret mismatch") {
                        "连接失败：公网中继集群密钥不一致，请重新登录控制中心".to_string()
                    } else if last_error_line.contains("timed out") {
                        "连接超时：未能连通对方端口与公网中继，请检查本机防火墙或对方是否在线".to_string()
                    } else if !last_error_line.is_empty() {
                        format!("远控连接失败：{last_error_line}")
                    } else {
                        format!("远控渲染进程提前退出（代码 {status}），详细日志位于 %APPDATA%\\SilkWarpV5\\logs\\sw-client.log")
                    };
                    return Err(friendly);
                }
                return Ok("远控会话已关闭".into());
            }
        }

        if let Ok(Some(status)) = child.try_wait() {
            if !status.success() {
                return Err(if !last_error_line.is_empty() {
                    format!("远控连接失败：{last_error_line}")
                } else {
                    "远控连接失败，请确认对方电脑已运行 SilkWarp v5 受控".into()
                });
            }
        }
        Ok("远控窗口已拉起，正在持续同步画面...".into())
    })
    .await
    .map_err(|e| format!("监控连接线程异常: {e}"))?;

    outcome
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let persisted = load_persisted_session();
    let auto_start_on_boot = !persisted.token.is_empty();
    let app_state = NativeAppState {
        host_child: Mutex::new(None),
        host_bind: Mutex::new(format!("0.0.0.0:{DEFAULT_SW_HOST_PORT}")),
        session: Mutex::new(persisted),
    };

    tauri::Builder::default()
        .manage(app_state)
        .setup(move |app| {
            if auto_start_on_boot {
                let st = app.state::<NativeAppState>();
                ensure_host_running_default(&st);
            }
            let show_item = MenuItem::with_id(app, "show", "打开 SilkWarp v5", true, None::<&str>)?;
            let elevate_label = if is_process_elevated() {
                "✓ 已启用管理员权限受控"
            } else {
                "以管理员权限重启受控（支持操作管理员窗口）"
            };
            let elevate_item = MenuItem::with_id(
                app,
                "elevate",
                elevate_label,
                !is_process_elevated(),
                None::<&str>,
            )?;
            let stop_host_item =
                MenuItem::with_id(app, "stop_host", "停止后台本机受控", true, None::<&str>)?;
            let quit_item =
                MenuItem::with_id(app, "quit", "完全退出 SilkWarp v5", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &elevate_item, &stop_host_item, &quit_item])?;

            let mut tray = TrayIconBuilder::with_id("silkwarp-v5-tray")
                .menu(&menu)
                .tooltip("SilkWarp v5 · 公网原生极速远控")
                .show_menu_on_left_click(false)
                .on_menu_event(|app, ev| match ev.id.as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.unminimize();
                            let _ = w.set_focus();
                        }
                    }
                    "elevate" => {
                        if !is_process_elevated() {
                            let st = app.state::<NativeAppState>();
                            stop_managed_host(&st);
                            if relaunch_self_elevated().is_ok() {
                                app.exit(0);
                            } else {
                                ensure_host_running_default(&st);
                            }
                        }
                    }
                    "stop_host" => {
                        let st = app.state::<NativeAppState>();
                        stop_managed_host(&st);
                    }
                    "quit" => {
                        let st = app.state::<NativeAppState>();
                        stop_managed_host(&st);
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, ev| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = ev
                    {
                        if let Some(w) = tray.app_handle().get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.unminimize();
                            let _ = w.set_focus();
                        }
                    }
                });

            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            let _ = tray.build(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                // Hide cleanly to the single SilkWarp blue tray icon instead of killing background sw-host
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            v5_get_runtime_info,
            v5_get_host_service_status,
            v5_install_host_service,
            v5_uninstall_host_service,
            v5_check_virtual_display_driver,
            v5_install_or_guide_virtual_display_driver,
            v5_auto_deploy_virtual_display_driver,
            v5_import_virtual_display_driver_package,
            v5_pick_virtual_display_driver_package,
            v5_open_virtual_display_guide,
            v5_restart_elevated,
            v5_set_auto_update,
            v5_list_audio_devices,
            v5_set_audio_prefs,
            v5_stop_legacy_apollo,
            v5_login,
            v5_logout,
            v5_fetch_devices,
            v5_update_device,
            v5_delete_device,
            v5_send_heartbeat,
            v5_check_update,
            v5_download_and_install_update,
            v5_start_host,
            v5_stop_host,
            v5_launch_viewer,
            check_hotkey_conflicts,
            save_hotkey_override,
            reset_hotkey_overrides
        ])
        .run(tauri::generate_context!())
        .expect("error while running SilkWarp v5 Tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_session_backwards_compatible_with_legacy_json() {
        let legacy_json = r#"{
            "apiUrl": "https://example.invalid",
            "token": "tok-1",
            "username": "alice",
            "displayName": "Alice",
            "role": "admin",
            "deviceId": "sw5-legacy",
            "deviceName": "Workstation",
            "meshIp": "10.0.0.2",
            "relayEndpoints": ["relay.example.invalid:19851"],
            "networkSecret": "sec"
        }"#;
        let sess: PersistedSession =
            serde_json::from_str(legacy_json).expect("legacy session.json should deserialize");
        assert!(sess.auto_update);
        assert_eq!(sess.audio_device_id, "");
        assert_eq!(sess.audio_volume, 100);
        assert!(sess.ars_enabled);
        assert!(!sess.clarity_lock);
    }

    #[test]
    fn clarity_lock_params_and_session_forward_no_ars_flag_cleanly() {
        let mut sess = PersistedSession::default();
        assert!(!sess.clarity_lock);

        let params_unspecified: LaunchClientParams = serde_json::from_str(
            r#"{
                "host": "127.0.0.1",
                "port": 19850,
                "codec": "hevc",
                "fps": 60,
                "bitrateKbps": 35000
            }"#,
        )
        .expect("LaunchClientParams without clarityLock must deserialize");
        assert_eq!(params_unspecified.clarity_lock, None);
        assert!(resolve_viewer_clarity_args(&params_unspecified, &sess).is_empty());

        // Persisted session clarityLock=true applies when params omits clarityLock
        sess.clarity_lock = true;
        assert_eq!(
            resolve_viewer_clarity_args(&params_unspecified, &sess),
            vec!["--no-ars".to_string()]
        );

        // Explicit params clarityLock=false overrides persisted true
        let params_false: LaunchClientParams = serde_json::from_str(
            r#"{
                "host": "127.0.0.1",
                "port": 19850,
                "codec": "hevc",
                "fps": 60,
                "bitrateKbps": 35000,
                "clarityLock": false
            }"#,
        )
        .expect("LaunchClientParams with clarityLock=false");
        assert!(resolve_viewer_clarity_args(&params_false, &sess).is_empty());

        // Explicit params clarityLock=true overrides persisted false
        sess.clarity_lock = false;
        let params_true: LaunchClientParams = serde_json::from_str(
            r#"{
                "host": "127.0.0.1",
                "port": 19850,
                "codec": "hevc",
                "fps": 60,
                "bitrateKbps": 35000,
                "clarityLock": true
            }"#,
        )
        .expect("LaunchClientParams with clarityLock=true");
        assert_eq!(
            resolve_viewer_clarity_args(&params_true, &sess),
            vec!["--no-ars".to_string()]
        );
    }

    #[test]
    fn start_host_params_default_ars_and_cli_passthrough() {
        let json_default = r#"{
            "bind": "0.0.0.0:19850",
            "codec": "hevc",
            "fps": 60,
            "bitrateKbps": 20000,
            "audioEnabled": true,
            "muteHostOnConnect": false
        }"#;
        let params_on: StartHostParams =
            serde_json::from_str(json_default).expect("StartHostParams default ars");
        assert!(params_on.ars_enabled);

        let sess = PersistedSession::default();
        let args_on = build_host_args(&params_on, &sess);
        assert!(!args_on.iter().any(|a| a == "--no-ars"));

        let params_off = StartHostParams {
            ars_enabled: false,
            ..params_on
        };
        let args_off = build_host_args(&params_off, &sess);
        assert!(args_off.iter().any(|a| a == "--no-ars"));
    }

    #[test]
    fn viewer_audio_args_fallback_override_and_clamping() {
        let sess = PersistedSession {
            audio_device_id: "wasapi-dev-1".to_string(),
            audio_volume: 120,
            ..PersistedSession::default()
        };

        // 1. Omitted params fall back to persisted session preferences
        let params_fallback = LaunchClientParams {
            host: "127.0.0.1".to_string(),
            port: 19850,
            host_id: None,
            relay_csv: None,
            secret: None,
            force_relay: None,
            codec: "hevc".to_string(),
            fps: 60,
            bitrate_kbps: 20_000,
            audio_device_id: None,
            audio_volume: None,
            clarity_lock: None,
            prefer_yuv444: None,
            target_fps: None,
        };
        assert_eq!(
            resolve_viewer_audio_args(&params_fallback, &sess),
            vec!["--audio-device", "wasapi-dev-1", "--audio-volume", "120"]
        );

        // 2. Explicit empty device resets to system default (no --audio-device), volume > 150 clamps to 150
        let params_clamped = LaunchClientParams {
            audio_device_id: Some("   ".to_string()),
            audio_volume: Some(255),
            ..params_fallback
        };
        assert_eq!(
            resolve_viewer_audio_args(&params_clamped, &sess),
            vec!["--audio-volume", "150"]
        );

        // 3. Explicit device and 0% mute
        let params_muted = LaunchClientParams {
            audio_device_id: Some("wasapi-headset".to_string()),
            audio_volume: Some(0),
            ..params_clamped
        };
        assert_eq!(
            resolve_viewer_audio_args(&params_muted, &sess),
            vec!["--audio-device", "wasapi-headset", "--audio-volume", "0"]
        );
    }

    #[test]
    fn list_audio_devices_does_not_panic() {
        let devices = tauri::async_runtime::block_on(v5_list_audio_devices());
        for d in devices {
            assert!(!d.id.is_empty());
        }
    }

    #[test]
    fn audio_ipc_dto_uses_camel_case_and_partial_prefs_clamping() {
        let dto = AudioOutputDeviceInfo {
            id: "dev-1".to_string(),
            name: "Speakers".to_string(),
            is_default: true,
        };
        let val = serde_json::to_value(&dto).expect("serialize AudioOutputDeviceInfo");
        assert_eq!(val["id"], "dev-1");
        assert_eq!(val["name"], "Speakers");
        assert_eq!(val["isDefault"], true);
        assert!(val.get("is_default").is_none());

        let only_vol: AudioPrefsParams =
            serde_json::from_str(r#"{"audioVolume": 200}"#).expect("partial audio prefs");
        assert!(only_vol.audio_device_id.is_none());
        assert_eq!(clamp_audio_volume(only_vol.audio_volume.unwrap()), 150);

        let only_dev: AudioPrefsParams =
            serde_json::from_str(r#"{"audioDeviceId": "  headset-1  "}"#).expect("partial dev");
        assert_eq!(only_dev.audio_device_id.as_deref().map(str::trim), Some("headset-1"));
        assert!(only_dev.audio_volume.is_none());
    }

    #[test]
    fn native_runtime_info_backwards_compatible_with_legacy_json() {
        let legacy_json = r#"{
            "isTauri": true,
            "appVersion": "5.0.0-beta.17",
            "os": "windows",
            "arch": "x86_64",
            "hostRunning": true,
            "hostElevated": false,
            "hostBind": "0.0.0.0:19850",
            "nativeBinariesReady": true,
            "suggestedApiUrl": "https://example.invalid",
            "legacyApolloRunning": false,
            "session": {
                "apiUrl": "https://example.invalid",
                "token": "tok-legacy",
                "username": "alice",
                "displayName": "Alice",
                "role": "admin",
                "deviceId": "sw5-legacy",
                "deviceName": "Workstation",
                "meshIp": "10.0.0.2",
                "relayEndpoints": [],
                "networkSecret": ""
            }
        }"#;
        let info: NativeRuntimeInfo = serde_json::from_str(legacy_json)
            .expect("legacy NativeRuntimeInfo JSON without beta.18 fields should deserialize");
        assert!(!info.host_service_installed);
        assert!(!info.host_service_running);
        assert_eq!(info.host_service_state, "");
        assert!(!info.virtual_display_driver_installed);
        assert_eq!(info.virtual_display_driver_version, "");
        assert!(info.session.ars_enabled);
        assert_eq!(info.session.audio_volume, 100);

        let serialized = serde_json::to_value(&info).expect("serialize NativeRuntimeInfo");
        assert_eq!(serialized["hostServiceInstalled"], false);
        assert_eq!(serialized["hostServiceRunning"], false);
        assert_eq!(serialized["hostServiceState"], "");
        assert_eq!(serialized["virtualDisplayDriverInstalled"], false);
        assert_eq!(serialized["virtualDisplayDriverVersion"], "");
        assert!(serialized.get("host_service_installed").is_none());
    }

    #[test]
    fn host_service_status_and_vda_dtos_camel_case_and_defaults() {
        let svc_empty: HostServiceStatus =
            serde_json::from_str("{}").expect("empty HostServiceStatus should default");
        assert!(!svc_empty.installed);
        assert!(!svc_empty.running);
        assert_eq!(svc_empty.state, "");

        let svc = HostServiceStatus {
            installed: true,
            running: true,
            state: "running".to_string(),
            binary_path: r#""C:\ProgramData\SilkWarpV5\bin\sw-host.exe" --service-run --service-config "C:\ProgramData\SilkWarpV5\service-config.json""#.to_string(),
            config_path: r"C:\ProgramData\SilkWarpV5\service-config.json".to_string(),
        };
        let svc_val = serde_json::to_value(&svc).expect("serialize HostServiceStatus");
        assert_eq!(svc_val["installed"], true);
        assert_eq!(svc_val["running"], true);
        assert_eq!(svc_val["state"], "running");
        assert!(svc_val["binaryPath"].as_str().unwrap().contains("sw-host.exe"));
        assert!(svc_val["configPath"].as_str().unwrap().contains("service-config.json"));
        assert!(svc_val.get("binary_path").is_none());

        let vda_empty: VirtualDisplayDriverInfo =
            serde_json::from_str("{}").expect("empty VirtualDisplayDriverInfo should default");
        assert!(!vda_empty.installed);
        assert!(!vda_empty.local_package_found);

        let vda = VirtualDisplayDriverInfo {
            installed: true,
            version: "0.2.3".to_string(),
            local_package_found: true,
            local_package_path: r"C:\ProgramData\SilkWarpV5\drivers\sudovda\SudoVDA.inf".to_string(),
            guide_url: VIRTUAL_DISPLAY_GUIDE_URL.to_string(),
        };
        let vda_val = serde_json::to_value(&vda).expect("serialize VirtualDisplayDriverInfo");
        assert_eq!(vda_val["installed"], true);
        assert_eq!(vda_val["version"], "0.2.3");
        assert_eq!(vda_val["localPackageFound"], true);
        assert_eq!(vda_val["guideUrl"], VIRTUAL_DISPLAY_GUIDE_URL);
        assert!(vda_val.get("local_package_found").is_none());

        let act: VirtualDisplayActionResult =
            serde_json::from_str(r#"{"action":"opened_guide","guideUrl":"https://example.invalid"}"#)
                .expect("partial VirtualDisplayActionResult should default");
        assert_eq!(act.action, "opened_guide");
        assert!(!act.installed);
        assert_eq!(act.guide_url, "https://example.invalid");
    }

    #[test]
    fn service_host_config_validation_redacted_debug_and_compat() {
        let params = StartHostParams {
            bind: " 0.0.0.0:19850 ".to_string(),
            codec: "HEVC".to_string(),
            fps: 240,
            bitrate_kbps: 200_000,
            audio_enabled: true,
            mute_host_on_connect: true,
            ars_enabled: false,
        };
        let sess = PersistedSession {
            device_id: "sw5-node-001".to_string(),
            relay_endpoints: vec![
                "relay.example.invalid:19851".to_string(),
                "public.easytier.top:19851".to_string(),
            ],
            network_secret: "super-secret-token-xyz".to_string(),
            ..PersistedSession::default()
        };

        let cfg = build_service_host_config(&params, &sess).expect("valid service host config");
        assert_eq!(cfg.schema_version, 1);
        assert_eq!(cfg.bind, "0.0.0.0:19850");
        assert_eq!(cfg.codec, "hevc");
        assert_eq!(cfg.fps, 144);
        assert_eq!(cfg.bitrate_kbps, 80_000);
        assert_eq!(cfg.monitor, 0);
        assert!(cfg.audio_enabled);
        assert!(cfg.mute_host_on_connect);
        assert!(!cfg.ars_enabled);
        assert_eq!(cfg.relay_endpoints, vec!["relay.example.invalid:19851"]);
        assert_eq!(cfg.host_id, "sw5-node-001");
        assert_eq!(cfg.network_secret, "super-secret-token-xyz");

        // Debug MUST redact network_secret
        let dbg_str = format!("{cfg:?}");
        assert!(!dbg_str.contains("super-secret-token-xyz"));
        assert!(dbg_str.contains("[REDACTED]"));

        // JSON schema keys match architect contract
        let val = serde_json::to_value(&cfg).expect("serialize ServiceHostConfig");
        assert_eq!(val["schemaVersion"], 1);
        assert_eq!(val["bitrateKbps"], 80_000);
        assert_eq!(val["audioEnabled"], true);
        assert_eq!(val["muteHostOnConnect"], true);
        assert_eq!(val["arsEnabled"], false);
        assert_eq!(val["hostId"], "sw5-node-001");
        assert_eq!(val["networkSecret"], "super-secret-token-xyz");

        // Partial/legacy JSON deserialization fills safe defaults
        let partial: ServiceHostConfig =
            serde_json::from_str(r#"{"bind":"127.0.0.1:19850"}"#).expect("partial ServiceHostConfig");
        assert_eq!(partial.schema_version, 1);
        assert_eq!(partial.codec, "hevc");
        assert_eq!(partial.fps, 60);
        assert_eq!(partial.bitrate_kbps, 20_000);
        assert!(partial.audio_enabled);
        assert!(partial.ars_enabled);

        // Invalid bind address must be rejected before UAC
        let bad_params = StartHostParams {
            bind: "not-a-socket-addr".to_string(),
            ..params
        };
        assert!(build_service_host_config(&bad_params, &sess).is_err());

        // Install CLI args never carry networkSecret
        let install_args = build_host_service_install_args(r"C:\Users\demo\AppData\Roaming\SilkWarpV5\service-config.staging.json");
        assert_eq!(
            install_args,
            vec![
                "--install-service",
                "--import-config",
                r"C:\Users\demo\AppData\Roaming\SilkWarpV5\service-config.staging.json",
            ]
        );
        assert!(!install_args.iter().any(|a| a.contains("secret") || a.contains("super-secret-token-xyz")));
    }

    #[test]
    fn win_arg_quoting_verbatim_strip_and_bin_path_parsing() {
        assert_eq!(quote_win_arg("--install-service"), "--install-service");
        assert_eq!(
            quote_win_arg(r"C:\Program Files\SilkWarp v5\service-config.json"),
            r#""C:\Program Files\SilkWarp v5\service-config.json""#
        );
        assert_eq!(quote_win_arg(""), "\"\"");
        assert_eq!(quote_win_arg(r#"a "b" c\"#), r#""a \"b\" c\\""#);
        assert_eq!(
            join_win_args(&[
                "--install-service".to_string(),
                "--import-config".to_string(),
                r"C:\Users\Test User\staging.json".to_string(),
            ]),
            r#"--install-service --import-config "C:\Users\Test User\staging.json""#
        );

        assert_eq!(
            strip_win_verbatim_prefix(Path::new(r"\\?\C:\ProgramData\SilkWarpV5\service-config.json")),
            r"C:\ProgramData\SilkWarpV5\service-config.json"
        );
        assert_eq!(
            strip_win_verbatim_prefix(Path::new(r"\\?\UNC\server\share\file.inf")),
            r"\\server\share\file.inf"
        );

        assert_eq!(
            extract_service_config_from_bin_path(
                r#""C:\Program Files\SilkWarp v5\sw-host.exe" --service-run --service-config "C:\ProgramData\SilkWarpV5\service-config.json""#
            ),
            Some(r"C:\ProgramData\SilkWarpV5\service-config.json".to_string())
        );
        assert_eq!(
            extract_service_config_from_bin_path(
                r#"sw-host.exe --service-run --service-config C:\cfg\svc.json"#
            ),
            Some(r"C:\cfg\svc.json".to_string())
        );
        assert_eq!(extract_service_config_from_bin_path("sw-host.exe --service-run"), None);

        assert_eq!(service_state_name(1), "stopped");
        assert_eq!(service_state_name(2), "start_pending");
        assert_eq!(service_state_name(3), "stop_pending");
        assert_eq!(service_state_name(4), "running");
        assert_eq!(service_state_name(99), "unknown");
        assert!(default_service_config_path()
            .to_string_lossy()
            .ends_with("service-config.json"));
        assert!(service_staging_config_path()
            .to_string_lossy()
            .ends_with("service-config.staging.json"));
        assert_eq!(HOST_SERVICE_NAME, "SilkWarpV5HostSvc");
    }

    #[test]
    fn staging_file_guard_writes_and_cleans_up_on_drop() {
        let tmp_path = std::env::temp_dir().join(format!(
            "sw5_test_staging_{}_{}.json",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let cfg = ServiceHostConfig {
            schema_version: 1,
            bind: "0.0.0.0:19850".to_string(),
            codec: "hevc".to_string(),
            fps: 60,
            bitrate_kbps: 20_000,
            monitor: 0,
            audio_enabled: true,
            mute_host_on_connect: false,
            ars_enabled: true,
            relay_endpoints: vec![],
            host_id: "sw5-test".to_string(),
            network_secret: "ephemeral-secret".to_string(),
        };
        {
            let _guard = StagingFileGuard::write_json(tmp_path.clone(), &cfg)
                .expect("write staging file");
            assert!(tmp_path.exists());
            let raw = fs::read_to_string(&tmp_path).expect("read staging file");
            let parsed: ServiceHostConfig =
                serde_json::from_str(&raw).expect("parse staging JSON");
            assert_eq!(parsed.host_id, "sw5-test");
            assert_eq!(parsed.network_secret, "ephemeral-secret");
        }
        assert!(!tmp_path.exists(), "StagingFileGuard must delete staging file on drop");
    }

    #[test]
    fn async_service_and_vda_probes_do_not_panic() {
        let svc = tauri::async_runtime::block_on(v5_get_host_service_status());
        assert!(!svc.state.is_empty());

        let vda = tauri::async_runtime::block_on(v5_check_virtual_display_driver());
        assert_eq!(vda.guide_url, VIRTUAL_DISPLAY_GUIDE_URL);
        if vda.installed {
            assert!(!vda.version.is_empty());
        }
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn win_shellexecuteinfow_abi_size_matches_win64() {
        assert_eq!(std::mem::size_of::<win_native::ShellExecuteInfoW>(), 112);
    }

    #[test]
    fn pnputil_exit_code_classification_and_messages() {
        assert_eq!(classify_pnputil_exit_code(0), PnpUtilOutcome::Success);
        assert_eq!(classify_pnputil_exit_code(3010), PnpUtilOutcome::RebootRequired);
        assert_eq!(classify_pnputil_exit_code(259), PnpUtilOutcome::NoUpdateNeeded);
        assert_eq!(classify_pnputil_exit_code(1), PnpUtilOutcome::Failed(1));
        assert_eq!(classify_pnputil_exit_code(5), PnpUtilOutcome::Failed(5));
        assert_eq!(
            classify_pnputil_exit_code(0xE000_0247),
            PnpUtilOutcome::Failed(0xE000_0247)
        );

        // Exit 0 + device detected -> installed_local
        let ok_ready = build_pnputil_action_result(PnpUtilOutcome::Success, true, "0.2.3", false)
            .expect("exit 0 installed should succeed");
        assert_eq!(ok_ready.action, "installed_local");
        assert!(ok_ready.installed);
        assert_eq!(ok_ready.version, "0.2.3");

        // Exit 0 + device not yet detected -> opened_guide, explicitly mentions exit 0
        let ok_guide = build_pnputil_action_result(PnpUtilOutcome::Success, false, "", true)
            .expect("exit 0 undetected should return guide action");
        assert_eq!(ok_guide.action, "opened_guide");
        assert!(!ok_guide.installed);
        assert!(ok_guide.message.contains("退出码 0"));
        assert!(ok_guide.message.contains("已成功注册"));

        // Exit 3010 -> reboot_required (never misreported as failure)
        let reboot = build_pnputil_action_result(PnpUtilOutcome::RebootRequired, false, "", false)
            .expect("exit 3010 should return reboot_required");
        assert_eq!(reboot.action, "reboot_required");
        assert!(!reboot.installed);
        assert!(reboot.message.contains("3010"));
        assert!(reboot.message.contains("重启"));

        let reboot_detected =
            build_pnputil_action_result(PnpUtilOutcome::RebootRequired, true, "0.2.3", false)
                .expect("exit 3010 with detected device should succeed");
        assert_eq!(reboot_detected.action, "reboot_required");
        assert!(reboot_detected.installed);
        assert_eq!(reboot_detected.version, "0.2.3");

        // Exit 259 -> already exists / no update needed
        let no_upd_ready =
            build_pnputil_action_result(PnpUtilOutcome::NoUpdateNeeded, true, "0.2.3", false)
                .expect("exit 259 installed should succeed");
        assert_eq!(no_upd_ready.action, "installed_local");
        assert!(no_upd_ready.installed);
        assert!(no_upd_ready.message.contains("259"));

        let no_upd_guide =
            build_pnputil_action_result(PnpUtilOutcome::NoUpdateNeeded, false, "", true)
                .expect("exit 259 undetected should guide user");
        assert_eq!(no_upd_guide.action, "opened_guide");
        assert!(!no_upd_guide.installed);
        assert!(no_upd_guide.message.contains("259"));
        assert!(no_upd_guide.message.contains("无需更新"));

        // Non-zero failure code -> Err with exit code + download URL, NEVER misreporting "已注册"
        let err_opened =
            build_pnputil_action_result(PnpUtilOutcome::Failed(5), false, "", true)
                .expect_err("non-zero pnputil failure must return Err");
        assert!(err_opened.contains("退出码 5"));
        assert!(err_opened.contains("0x00000005"));
        assert!(err_opened.contains(VIRTUAL_DISPLAY_GUIDE_URL));
        assert!(!err_opened.contains("已注册"));

        let err_hex =
            build_pnputil_action_result(PnpUtilOutcome::Failed(0xE000_0247), false, "", false)
                .expect_err("unsigned driver error code must return Err");
        assert!(err_hex.contains("0xE0000247"));
        assert!(err_hex.contains(VIRTUAL_DISPLAY_GUIDE_URL));
        assert!(!err_hex.contains("已注册"));
    }

    #[test]
    fn silent_update_script_isolates_programdata_service_binary() {
        assert!(SILENT_UPDATE_PS_SCRIPT.contains(r"SilkWarpV5\bin"));
        assert!(SILENT_UPDATE_PS_SCRIPT.contains("StartsWith($svcBinDir"));
        assert!(SILENT_UPDATE_PS_SCRIPT.contains("Get-Process -Name 'sw-client'"));
        assert!(SILENT_UPDATE_PS_SCRIPT.contains("Get-Process -Name 'sw-host'"));
        assert!(SILENT_UPDATE_PS_SCRIPT.contains("-ArgumentList '/S'"));
        assert!(
            !SILENT_UPDATE_PS_SCRIPT.contains("Stop-Service"),
            "isolated ProgramData service binary must not be stopped by user-mode silent updater"
        );
    }

    #[test]
    fn t_ipc_01_check_hotkey_conflicts_dto_camel_case_and_19_dedup_invariants() {
        use std::collections::HashSet;
        let dir = std::env::temp_dir().join(format!(
            "sw5_tauri_hk_ipc01_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create isolated temp dir");
        let iso_path = dir.join("hotkeys.json");

        let dto = probe_hotkey_conflicts_dto_at(&iso_path);
        assert_eq!(dto.total_count, 21);
        assert_eq!(dto.items.len(), 21);
        let curtain = dto
            .items
            .iter()
            .find(|i| i.id == "toggle_privacy_curtain")
            .expect("toggle_privacy_curtain must be present");
        assert_eq!(curtain.default_combo, "Ctrl+Alt+B");
        assert_eq!(curtain.category, "remote");
        assert_eq!(dto.customized_count, 0);
        let counted_conflicts = dto.items.iter().filter(|x| x.conflicted).count();
        assert_eq!(dto.conflict_count, counted_conflicts);
        let counted_custom = dto.items.iter().filter(|x| x.customized).count();
        assert_eq!(dto.customized_count, counted_custom);
        assert!(dto.checked_at > 0);

        let mut ids = HashSet::new();
        let mut actions = HashSet::new();
        for item in &dto.items {
            assert!(!item.id.is_empty());
            assert_ne!(item.id, "toggle_fullscreen_alt_enter");
            assert!(ids.insert(item.id.clone()), "duplicate id: {}", item.id);
            assert!(!item.action.is_empty());
            assert!(
                actions.insert(item.action.clone()),
                "duplicate action: {}",
                item.action
            );
            assert!(!item.default_combo.is_empty());
            assert_eq!(item.disabled, item.combo.is_empty());
            assert_eq!(item.customized, item.combo != item.default_combo);
            assert!(
                matches!(
                    item.category.as_str(),
                    "view" | "display" | "quality" | "audio" | "remote" | "session"
                ),
                "unexpected hotkey category: {}",
                item.category
            );
            if item.disabled {
                assert!(!item.conflicted);
                assert!(item.customized);
                assert!(item.suggestion.is_empty());
            }
            if item.conflicted {
                assert!(!item.disabled);
                assert!(
                    !item.suggestion.is_empty(),
                    "conflicted item {} must include a non-empty suggestion",
                    item.id
                );
            } else {
                assert!(
                    item.suggestion.is_empty(),
                    "non-conflicted item {} must have empty suggestion",
                    item.id
                );
            }
        }

        let fs = dto
            .items
            .iter()
            .find(|i| i.id == "toggle_fullscreen")
            .expect("toggle_fullscreen present");
        assert_eq!(fs.default_combo, "Alt+Enter");
        assert_eq!(fs.combo, "Alt+Enter");

        // Strict camelCase JSON wire contract check (zero snake_case leakage!)
        let val = serde_json::to_value(&dto).expect("serialize HotkeyConflictReportDto");
        let obj = val.as_object().expect("top-level JSON object");
        assert_eq!(obj.len(), 5);
        for key in [
            "checkedAt",
            "totalCount",
            "conflictCount",
            "customizedCount",
            "items",
        ] {
            assert!(obj.contains_key(key), "missing top-level key: {key}");
        }
        for bad in [
            "checked_at",
            "total_count",
            "conflict_count",
            "customized_count",
        ] {
            assert!(!obj.contains_key(bad), "unexpected snake_case key: {bad}");
        }

        let first = obj["items"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_object())
            .expect("items[0] JSON object");
        assert_eq!(first.len(), 9);
        for key in [
            "id",
            "combo",
            "defaultCombo",
            "action",
            "category",
            "conflicted",
            "customized",
            "disabled",
            "suggestion",
        ] {
            assert!(first.contains_key(key), "missing item key: {key}");
        }
        assert!(
            !first.contains_key("default_combo"),
            "unexpected snake_case item key: default_combo"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn t_ipc_02_hotkey_override_save_disable_reject_and_reset_isolated() {
        let dir = std::env::temp_dir().join(format!(
            "sw5_tauri_hk_ipc02_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create isolated temp dir");
        let iso_path = dir.join("hotkeys.json");

        // 1. Baseline check without creating file
        let base = probe_hotkey_conflicts_dto_at(&iso_path);
        assert_eq!(base.total_count, 21);
        assert_eq!(base.customized_count, 0);
        assert!(!iso_path.exists());

        #[cfg(windows)]
        {
            // 2. Save custom override (case/order normalized)
            let after_custom = save_hotkey_override_dto_at(
                &iso_path,
                "toggle_passthrough",
                "shift+alt+ctrl+p",
            )
            .expect("save custom hotkey must succeed");
            assert_eq!(after_custom.total_count, 21);
            assert_eq!(after_custom.customized_count, 1);
            let pt = after_custom
                .items
                .iter()
                .find(|i| i.id == "toggle_passthrough")
                .unwrap();
            assert_eq!(pt.combo, "Ctrl+Alt+Shift+P");
            assert_eq!(pt.default_combo, "Ctrl+Alt+P");
            assert!(pt.customized);
            assert!(!pt.disabled);
            assert!(iso_path.exists());

            // 3. Disable another hotkey with empty string ""
            let after_disable =
                save_hotkey_override_dto_at(&iso_path, "switch_next_monitor", "")
                    .expect("disable hotkey with empty string must succeed");
            assert_eq!(after_disable.customized_count, 2);
            let sw = after_disable
                .items
                .iter()
                .find(|i| i.id == "switch_next_monitor")
                .unwrap();
            assert_eq!(sw.combo, "");
            assert_eq!(sw.default_combo, "Ctrl+Alt+S");
            assert!(sw.disabled);
            assert!(sw.customized);
            assert!(!sw.conflicted);
            assert!(sw.suggestion.is_empty());

            // 4. Reject invalid combos (bare key, Win, F12, OS reserved, duplicate) WITHOUT touching disk!
            let snapshot_before = std::fs::read_to_string(&iso_path).expect("read snapshot");
            for (id, bad_combo) in [
                ("toggle_hud", "F5"),
                ("toggle_hud", "Win+P"),
                ("toggle_hud", "Ctrl+Alt+F12"),
                ("toggle_hud", "Ctrl+Alt+Delete"),
                ("toggle_hud", "Alt+F4"),
                ("toggle_hud", "Ctrl+Alt+R"), // duplicate with cycle_resolution
                ("toggle_fullscreen_alt_enter", "Ctrl+Alt+F"), // deprecated unknown id
            ] {
                assert!(
                    save_hotkey_override_dto_at(&iso_path, id, bad_combo).is_err(),
                    "save_hotkey_override_dto_at({id}, {bad_combo}) must be rejected"
                );
            }
            let snapshot_after = std::fs::read_to_string(&iso_path).expect("read snapshot after");
            assert_eq!(
                snapshot_before, snapshot_after,
                "rejected saves must NEVER modify hotkeys.json on disk"
            );

            // Re-probing from disk reflects both persisted overrides identically
            let reprobed = probe_hotkey_conflicts_dto_at(&iso_path);
            assert_eq!(reprobed.customized_count, 2);
            assert_eq!(
                reprobed
                    .items
                    .iter()
                    .find(|i| i.id == "toggle_passthrough")
                    .unwrap()
                    .combo,
                "Ctrl+Alt+Shift+P"
            );
            assert!(
                reprobed
                    .items
                    .iter()
                    .find(|i| i.id == "switch_next_monitor")
                    .unwrap()
                    .disabled
            );

            // 5. Single-item reset restores only toggle_passthrough
            let after_single =
                reset_hotkey_overrides_dto_at(&iso_path, Some("toggle_passthrough"))
                    .expect("single reset must succeed");
            assert_eq!(after_single.customized_count, 1);
            let pt_reset = after_single
                .items
                .iter()
                .find(|i| i.id == "toggle_passthrough")
                .unwrap();
            assert_eq!(pt_reset.combo, "Ctrl+Alt+P");
            assert!(!pt_reset.customized);
            assert!(!pt_reset.disabled);
            assert!(
                after_single
                    .items
                    .iter()
                    .find(|i| i.id == "switch_next_monitor")
                    .unwrap()
                    .disabled
            );

            // 6. Full reset restores all 21 items and writes clean `{version:1, overrides:{}}`
            let after_full = reset_hotkey_overrides_dto_at(&iso_path, None)
                .expect("full reset must succeed");
            assert_eq!(after_full.total_count, 21);
            assert_eq!(after_full.customized_count, 0);
            assert!(after_full.items.iter().all(|i| !i.customized && !i.disabled));
            let persisted: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&iso_path).unwrap()).unwrap();
            assert_eq!(persisted["version"], 1);
            assert_eq!(persisted["overrides"], serde_json::json!({}));
        }

        #[cfg(not(windows))]
        {
            assert!(save_hotkey_override_dto_at(&iso_path, "toggle_hud", "Ctrl+Alt+H").is_err());
            assert!(reset_hotkey_overrides_dto_at(&iso_path, None).is_err());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_host_stop_event_name_and_signal_wakes_real_win32_event() {
        assert_eq!(USER_HOST_STOP_GRACE_MS, 1_500);
        assert_eq!(
            user_host_stop_event_name(4242),
            r"Local\SilkWarpV5UserHostStop_4242"
        );
        #[cfg(windows)]
        {
            // Use a synthetic high PID that cannot collide with a real sw-host process
            let synthetic_pid = std::process::id().wrapping_add(0x4000_0000);
            assert!(
                !win_native::signal_user_host_stop_event(synthetic_pid.wrapping_add(1)),
                "signaling a nonexistent stop event must return false cleanly"
            );
            assert!(
                win_native::test_signal_wakes_created_event(synthetic_pid),
                "signal_user_host_stop_event must wake Local\\SilkWarpV5UserHostStop_<pid> via OpenEventW+SetEvent"
            );
        }
    }

    #[test]
    fn t_fps_01_target_fps_persistence_clamping_and_direct_lan_secret_forwarding() {
        // 1. Backward compatibility: legacy beta.23 session JSON without targetFps defaults to 60
        let legacy: PersistedSession = serde_json::from_str(
            r#"{
                "apiUrl": "https://example.invalid",
                "token": "tok",
                "username": "alice",
                "displayName": "Alice",
                "role": "admin",
                "deviceId": "sw5-legacy",
                "deviceName": "Workstation",
                "meshIp": "10.0.0.2",
                "relayEndpoints": [],
                "networkSecret": "lan-psk-42"
            }"#,
        )
        .expect("legacy session JSON must deserialize");
        assert_eq!(legacy.target_fps, 60);

        // 2. targetFps camelCase serialization roundtrip
        let sess_144 = PersistedSession {
            target_fps: 144,
            network_secret: "lan-psk-42".to_string(),
            ..PersistedSession::default()
        };
        let val = serde_json::to_value(&sess_144).expect("serialize PersistedSession");
        assert_eq!(val["targetFps"], 144);

        // 3. LaunchClientParams supports both fps and targetFps (with 30..=144 clamping)
        let p_120: LaunchClientParams = serde_json::from_str(
            r#"{"host":"192.168.1.50","port":19850,"codec":"hevc","fps":60,"targetFps":120,"bitrateKbps":25000}"#,
        )
        .expect("deserialize LaunchClientParams with targetFps");
        assert_eq!(effective_viewer_fps(&p_120, &legacy), 120);

        let p_over: LaunchClientParams = serde_json::from_str(
            r#"{"host":"192.168.1.50","port":19850,"codec":"hevc","fps":60,"targetFps":360,"bitrateKbps":25000}"#,
        )
        .expect("deserialize LaunchClientParams with >144 targetFps");
        assert_eq!(effective_viewer_fps(&p_over, &legacy), 144);

        let p_low: LaunchClientParams = serde_json::from_str(
            r#"{"host":"192.168.1.50","port":19850,"codec":"hevc","fps":10,"bitrateKbps":25000}"#,
        )
        .expect("deserialize LaunchClientParams with <30 fps");
        assert_eq!(effective_viewer_fps(&p_low, &legacy), 30);

        // 4. Direct LAN session (no relay_csv, no host_id) STILL resolves PSK from session
        //    and NEVER puts secret into host CLI arguments!
        assert_eq!(resolve_viewer_secret(&p_120, &legacy), "lan-psk-42");
        let p_override_sec: LaunchClientParams = serde_json::from_str(
            r#"{"host":"192.168.1.50","port":19850,"codec":"hevc","fps":144,"bitrateKbps":25000,"secret":"  explicit-psk  "}"#,
        )
        .unwrap();
        assert_eq!(resolve_viewer_secret(&p_override_sec, &legacy), "explicit-psk");
        let host_args = build_host_args(
            &StartHostParams {
                bind: "0.0.0.0:19850".to_string(),
                codec: "hevc".to_string(),
                fps: 144,
                bitrate_kbps: 20_000,
                audio_enabled: true,
                mute_host_on_connect: false,
                ars_enabled: true,
            },
            &sess_144,
        );
        assert!(
            !host_args.iter().any(|a| a.contains("lan-psk-42")),
            "host CLI args must NEVER contain plaintext secret"
        );
    }

    #[test]
    fn tauri_launch_args_av1_yuv444_ipv6_and_21_fallback_hotkeys() {
        // 1. Dual-stack IPv4 / bare IPv6 / bracketed IPv6 / full SocketAddr / DNS hostname formatting
        //    (100% isomorphic with sw-transport::format_host_port & bridge.ts::formatHostPort)
        assert_eq!(format_host_port("192.168.1.50", 19850), "192.168.1.50:19850");
        assert_eq!(format_host_port("127.0.0.1:19850", 19850), "127.0.0.1:19850");
        assert_eq!(format_host_port("::1", 19850), "[::1]:19850");
        assert_eq!(format_host_port("[::1]:19850", 19850), "[::1]:19850");
        assert_eq!(format_host_port("2001:db8::42", 19850), "[2001:db8::42]:19850");
        assert_eq!(format_host_port("[2001:db8::42]", 19850), "[2001:db8::42]:19850");
        assert_eq!(format_host_port("fe80::1%12", 19850), "[fe80::1%12]:19850");
        assert_eq!(format_host_port("[fe80::1%12]:19999", 19850), "[fe80::1%12]:19999");
        assert_eq!(format_host_port("host.example.com", 19850), "host.example.com:19850");
        assert_eq!(format_host_port("host.example.com:19850", 19850), "host.example.com:19850");
        assert_eq!(format_host_port("localhost:21000", 19850), "localhost:21000");
        assert_eq!(format_host_port("   ", 19850), "");

        // 2. Codec normalization & service config AV1 support
        assert_eq!(normalize_video_codec("AV1"), "av1");
        assert_eq!(normalize_video_codec("hevc"), "hevc");
        assert_eq!(normalize_video_codec("h264"), "h264");
        assert_eq!(normalize_video_codec("unknown"), "hevc");

        let mut sess = PersistedSession::default();
        assert!(!sess.prefer_yuv444);
        let svc_cfg = build_service_host_config(
            &StartHostParams {
                bind: "0.0.0.0:19850".to_string(),
                codec: "av1".to_string(),
                fps: 60,
                bitrate_kbps: 20_000,
                audio_enabled: true,
                mute_host_on_connect: false,
                ars_enabled: true,
            },
            &sess,
        )
        .expect("service config must accept av1");
        assert_eq!(svc_cfg.codec, "av1");

        // 3. preferYuv444 persistence & --yuv444 CLI arg forwarding
        let p_unset: LaunchClientParams = serde_json::from_str(
            r#"{"host":"2001:db8::1","port":19850,"codec":"av1","fps":60,"bitrateKbps":20000}"#,
        )
        .expect("LaunchClientParams without preferYuv444");
        assert_eq!(p_unset.prefer_yuv444, None);
        assert!(resolve_viewer_yuv444_args(&p_unset, &sess).is_empty());

        sess.prefer_yuv444 = true;
        assert_eq!(
            resolve_viewer_yuv444_args(&p_unset, &sess),
            vec!["--yuv444".to_string()]
        );

        let p_explicit_false: LaunchClientParams = serde_json::from_str(
            r#"{"host":"::1","port":19850,"codec":"av1","fps":60,"bitrateKbps":20000,"preferYuv444":false}"#,
        )
        .expect("LaunchClientParams with preferYuv444=false");
        assert!(resolve_viewer_yuv444_args(&p_explicit_false, &sess).is_empty());

        let json_sess = serde_json::to_value(&sess).expect("serialize PersistedSession");
        assert_eq!(json_sess["preferYuv444"], true);

        // 4. FALLBACK_HOTKEYS (21 items) MUST match sw-render-win VIEWER_HOTKEYS item-for-item!
        assert_eq!(FALLBACK_HOTKEYS.len(), 21);
        assert_eq!(
            FALLBACK_HOTKEYS[3],
            (
                "toggle_relative_mouse",
                "Ctrl+Alt+G",
                "开启/退出相对鼠标模式 (3D/游戏)",
                "view"
            )
        );
        #[cfg(windows)]
        {
            assert_eq!(
                FALLBACK_HOTKEYS.len(),
                sw_render_win::hotkeys::VIEWER_HOTKEYS.len()
            );
            for (idx, (fb, spec)) in FALLBACK_HOTKEYS
                .iter()
                .zip(sw_render_win::hotkeys::VIEWER_HOTKEYS.iter())
                .enumerate()
            {
                assert_eq!(
                    (fb.0, fb.1, fb.2, fb.3),
                    (spec.id, spec.combo, spec.action, spec.category),
                    "FALLBACK_HOTKEYS[{idx}] diverged from VIEWER_HOTKEYS"
                );
            }
        }
    }
}
