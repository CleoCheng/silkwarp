//! Shared constants, persisted session config, IPC request/response DTOs,
//! endpoint sanitizers, HTTP client builder, and control-plane payload parsers.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::Child;
use std::sync::Mutex;
use url::Url;

pub(crate) const DEFAULT_SW_RELAY_PORT: u16 = 19851;
pub(crate) const DEFAULT_SW_HOST_PORT: u16 = 19850;
pub(crate) const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const GITHUB_RELEASES_API: &str =
    "https://api.github.com/repos/CleoCheng/silkwarp/releases?per_page=10";

pub(crate) const MAX_AUDIO_VOLUME_PERCENT: u8 = 150;
#[cfg(any(windows, test))]
pub(crate) const HOST_SERVICE_NAME: &str = "SilkWarpV5HostSvc";
pub(crate) const VIRTUAL_DISPLAY_GUIDE_URL: &str = "https://github.com/ClassicOldSong/Apollo/releases";
#[cfg(any(windows, test))]
pub(crate) const SERVICE_CONFIG_SCHEMA_VERSION: u32 = 1;
pub(crate) const MIN_HOST_FPS: u16 = 30;
pub(crate) const MAX_HOST_FPS: u16 = 144;
#[cfg(any(windows, test))]
pub(crate) const MIN_HOST_BITRATE_KBPS: u32 = 800;
#[cfg(any(windows, test))]
pub(crate) const MAX_HOST_BITRATE_KBPS: u32 = 80_000;

pub(crate) fn default_true() -> bool {
    true
}

pub(crate) fn default_audio_volume() -> u8 {
    100
}

pub(crate) fn clamp_audio_volume(vol: u8) -> u8 {
    vol.min(MAX_AUDIO_VOLUME_PERCENT)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedSession {
    pub(crate) api_url: String,
    pub(crate) token: String,
    pub(crate) username: String,
    pub(crate) display_name: String,
    pub(crate) role: String,
    pub(crate) device_id: String,
    pub(crate) device_name: String,
    pub(crate) mesh_ip: String,
    pub(crate) relay_endpoints: Vec<String>,
    pub(crate) network_secret: String,
    #[serde(default = "default_true")]
    pub(crate) auto_update: bool,
    #[serde(default)]
    pub(crate) audio_device_id: String,
    #[serde(default = "default_audio_volume")]
    pub(crate) audio_volume: u8,
    #[serde(default = "default_true")]
    pub(crate) ars_enabled: bool,
    #[serde(default)]
    pub(crate) clarity_lock: bool,
    /// Prefer YUV 4:4:4 lossless chroma subsampling (auto-fallback to BT.709 4:2:0 when unsupported)
    #[serde(default)]
    pub(crate) prefer_yuv444: bool,
    /// Preferred viewer streaming refresh rate ceiling in FPS (60 / 120 / 144, default 60)
    #[serde(default = "default_target_fps")]
    pub(crate) target_fps: u16,
}

pub(crate) fn default_target_fps() -> u16 {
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
pub(crate) struct NativeAppState {
    pub(crate) host_child: Mutex<Option<Child>>,
    pub(crate) host_bind: Mutex<String>,
    pub(crate) session: Mutex<PersistedSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NativeRuntimeInfo {
    pub(crate) is_tauri: bool,
    pub(crate) app_version: String,
    pub(crate) os: String,
    pub(crate) arch: String,
    pub(crate) host_running: bool,
    pub(crate) host_elevated: bool,
    pub(crate) host_bind: String,
    pub(crate) native_binaries_ready: bool,
    pub(crate) suggested_api_url: String,
    pub(crate) legacy_apollo_running: bool,
    #[serde(default)]
    pub(crate) host_service_installed: bool,
    #[serde(default)]
    pub(crate) host_service_running: bool,
    #[serde(default)]
    pub(crate) host_service_state: String,
    #[serde(default)]
    pub(crate) virtual_display_driver_installed: bool,
    #[serde(default)]
    pub(crate) virtual_display_driver_version: String,
    #[serde(default)]
    pub(crate) session: PersistedSession,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostServiceStatus {
    #[serde(default)]
    pub(crate) installed: bool,
    #[serde(default)]
    pub(crate) running: bool,
    #[serde(default)]
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) binary_path: String,
    #[serde(default)]
    pub(crate) config_path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VirtualDisplayDriverInfo {
    #[serde(default)]
    pub(crate) installed: bool,
    #[serde(default)]
    pub(crate) version: String,
    #[serde(default)]
    pub(crate) local_package_found: bool,
    #[serde(default)]
    pub(crate) local_package_path: String,
    #[serde(default)]
    pub(crate) guide_url: String,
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
pub(crate) fn default_service_schema_version() -> u32 {
    SERVICE_CONFIG_SCHEMA_VERSION
}

#[cfg(any(windows, test))]
pub(crate) fn default_host_bind() -> String {
    format!("0.0.0.0:{DEFAULT_SW_HOST_PORT}")
}

#[cfg(any(windows, test))]
pub(crate) fn default_host_codec() -> String {
    "hevc".to_string()
}

#[cfg(any(windows, test))]
pub(crate) fn default_host_fps() -> u16 {
    60
}

#[cfg(any(windows, test))]
pub(crate) fn default_host_bitrate_kbps() -> u32 {
    20_000
}

/// Shared JSON contract (`%ProgramData%\SilkWarpV5\service-config.json`) between
/// `desktop-tauri` and `sw-host --install-service --import-config`.
#[cfg(any(windows, test))]
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServiceHostConfig {
    #[serde(default = "default_service_schema_version")]
    pub(crate) schema_version: u32,
    #[serde(default = "default_host_bind")]
    pub(crate) bind: String,
    #[serde(default = "default_host_codec")]
    pub(crate) codec: String,
    #[serde(default = "default_host_fps")]
    pub(crate) fps: u16,
    #[serde(default = "default_host_bitrate_kbps")]
    pub(crate) bitrate_kbps: u32,
    #[serde(default)]
    pub(crate) monitor: usize,
    #[serde(default = "default_true")]
    pub(crate) audio_enabled: bool,
    #[serde(default)]
    pub(crate) mute_host_on_connect: bool,
    #[serde(default = "default_true")]
    pub(crate) ars_enabled: bool,
    #[serde(default)]
    pub(crate) relay_endpoints: Vec<String>,
    #[serde(default)]
    pub(crate) host_id: String,
    #[serde(default)]
    pub(crate) network_secret: String,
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
pub(crate) struct ControlPlaneDevice {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) os: String,
    pub(crate) mesh_ip: String,
    pub(crate) owner_username: String,
    pub(crate) gpu: String,
    pub(crate) cpu: String,
    pub(crate) route_type: String,
    pub(crate) latency_ms: Option<f64>,
    pub(crate) is_host: bool,
    pub(crate) apollo_ready: bool,
    pub(crate) online: bool,
    pub(crate) last_seen: String,
    pub(crate) visibility: String,
    pub(crate) mac_address: String,
    pub(crate) broadcast_ip: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateDeviceParams {
    pub(crate) device_id: String,
    pub(crate) name: String,
    pub(crate) visibility: Option<String>,
    pub(crate) mac_address: Option<String>,
    pub(crate) broadcast_ip: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateCheckResult {
    pub(crate) current_version: String,
    pub(crate) latest_version: String,
    pub(crate) has_update: bool,
    pub(crate) source: String,
    pub(crate) notes: String,
    pub(crate) file_name: String,
    pub(crate) size: u64,
    pub(crate) sha256: String,
    pub(crate) download_urls: Vec<String>,
    pub(crate) release_page_url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoginParams {
    pub(crate) api_url: String,
    pub(crate) username: String,
    pub(crate) password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AudioOutputDeviceInfo {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) is_default: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AudioPrefsParams {
    #[serde(default)]
    pub(crate) audio_device_id: Option<String>,
    #[serde(default)]
    pub(crate) audio_volume: Option<u8>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LaunchClientParams {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) host_id: Option<String>,
    pub(crate) relay_csv: Option<String>,
    pub(crate) secret: Option<String>,
    pub(crate) force_relay: Option<bool>,
    pub(crate) codec: String,
    pub(crate) fps: u16,
    pub(crate) bitrate_kbps: u32,
    #[serde(default)]
    pub(crate) audio_device_id: Option<String>,
    #[serde(default)]
    pub(crate) audio_volume: Option<u8>,
    #[serde(default)]
    pub(crate) clarity_lock: Option<bool>,
    #[serde(default)]
    pub(crate) prefer_yuv444: Option<bool>,
    #[serde(default)]
    pub(crate) target_fps: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StartHostParams {
    pub(crate) bind: String,
    pub(crate) codec: String,
    pub(crate) fps: u16,
    pub(crate) bitrate_kbps: u32,
    pub(crate) audio_enabled: bool,
    pub(crate) mute_host_on_connect: bool,
    #[serde(default = "default_true")]
    pub(crate) ars_enabled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstallUpdateParams {
    pub(crate) file_name: String,
    pub(crate) sha256: String,
    pub(crate) download_urls: Vec<String>,
    #[serde(default = "default_true")]
    pub(crate) silent: bool,
}


pub(crate) fn session_file_path() -> PathBuf {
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

pub(crate) fn is_valid_sw_relay_host(host: &str) -> bool {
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

pub(crate) fn sanitize_relay_endpoints(raw_list: &[String]) -> Vec<String> {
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

pub(crate) fn load_persisted_session() -> PersistedSession {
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

pub(crate) fn save_persisted_session(sess: &PersistedSession) {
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
pub(crate) fn discover_external_api_url() -> String {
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


pub(crate) fn logs_dir_path() -> PathBuf {
    let dir = session_file_path()
        .parent()
        .map(|p| p.join("logs"))
        .unwrap_or_else(|| PathBuf::from("logs"));
    let _ = fs::create_dir_all(&dir);
    dir
}

pub(crate) fn normalize_video_codec(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "av1" => "av1",
        "h264" | "avc" => "h264",
        _ => "hevc",
    }
}

/// Formats IPv4, bare IPv6, bracketed `[IPv6]`, existing `host:port` / `[ipv6]:port`, or DNS
/// hostname with a UDP port into valid `host:port` / `[ipv6]:port` notation without double-bracketing
/// (100% isomorphic with `sw_transport::format_host_port` and `bridge.ts::formatHostPort`).
pub(crate) fn format_host_port(host: &str, port: u16) -> String {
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


pub(crate) fn extract_sw_relay_endpoints(bootstrap: &serde_json::Value, api_url: &str) -> Vec<String> {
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


pub(crate) fn http_client(timeout_secs: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .user_agent(format!("SilkWarp-v5/{APP_VERSION}"))
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))
}

pub(crate) fn parse_control_plane_device(item: &serde_json::Value) -> ControlPlaneDevice {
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

