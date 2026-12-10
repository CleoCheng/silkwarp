use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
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
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const GITHUB_RELEASES_API: &str =
    "https://api.github.com/repos/CleoCheng/silkwarp/releases?per_page=10";

const MAX_AUDIO_VOLUME_PERCENT: u8 = 150;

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
        }
    }
}

#[derive(Default)]
struct NativeAppState {
    host_child: Mutex<Option<Child>>,
    host_bind: Mutex<String>,
    session: Mutex<PersistedSession>,
}

#[derive(Serialize)]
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
    session: PersistedSession,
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

fn build_host_args(params: &StartHostParams, sess: &PersistedSession) -> Vec<String> {
    let mut args = vec![
        "--bind".to_string(),
        params.bind.clone(),
        "--codec".to_string(),
        params.codec.clone(),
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

fn spawn_host_internal(state: &NativeAppState, params: &StartHostParams) -> Result<String, String> {
    let bin = resolve_native_bin("sw-host")
        .ok_or_else(|| "未找到 sw-host 原生核心可执行文件，请检查安装包完整性".to_string())?;
    let sess = state.session.lock().unwrap().clone();

    stop_managed_host(state);

    let log_path = logs_dir_path().join("sw-host.log");
    let mut cmd = Command::new(&bin);
    configure_hidden_cmd(&mut cmd);
    if let Ok(log_file) = OpenOptions::new().create(true).write(true).truncate(true).open(&log_path) {
        if let Ok(err_file) = log_file.try_clone() {
            cmd.stdout(Stdio::from(log_file));
            cmd.stderr(Stdio::from(err_file));
        }
    }
    cmd.args(build_host_args(params, &sess));
    if !sess.relay_endpoints.is_empty() && !sess.device_id.is_empty() && !sess.network_secret.is_empty() {
        cmd.env("SILKWARP_NETWORK_SECRET", &sess.network_secret);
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

fn ensure_host_running_default(state: &NativeAppState) {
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
        fps: 60,
        bitrate_kbps: 20_000,
        audio_enabled: true,
        mute_host_on_connect: false,
        ars_enabled,
    };
    let _ = spawn_host_internal(state, &default_params);
}

fn stop_managed_host(state: &NativeAppState) {
    let mut guard = state.host_child.lock().unwrap();
    if let Some(mut child) = guard.take() {
        let _ = child.kill();
        let _ = child.wait();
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

#[cfg(windows)]
fn is_process_elevated() -> bool {
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ELEVATION_CLASS: u32 = 20;
    #[repr(C)]
    struct TokenElevation {
        token_is_elevated: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn CloseHandle(h: isize) -> i32;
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
    }
    unsafe {
        let mut token: isize = 0;
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 || token == 0 {
            return false;
        }
        let mut elev = TokenElevation { token_is_elevated: 0 };
        let mut ret_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TOKEN_ELEVATION_CLASS,
            (&mut elev as *mut TokenElevation).cast(),
            std::mem::size_of::<TokenElevation>() as u32,
            &mut ret_len,
        );
        let _ = CloseHandle(token);
        ok != 0 && elev.token_is_elevated != 0
    }
}

#[cfg(not(windows))]
fn is_process_elevated() -> bool {
    false
}

#[cfg(windows)]
fn relaunch_self_elevated() -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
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
    }
    let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径: {e}"))?;
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = exe.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let res = unsafe {
        ShellExecuteW(
            0,
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        )
    };
    if res > 32 {
        Ok(())
    } else {
        Err("管理员权限授权已取消或失败，请点击 Windows UAC 弹窗中的「是」".to_string())
    }
}

#[cfg(not(windows))]
fn relaunch_self_elevated() -> Result<(), String> {
    Err("当前平台无需 Windows 管理员提权".to_string())
}

#[tauri::command]
fn v5_get_runtime_info(state: State<'_, NativeAppState>) -> NativeRuntimeInfo {
    let mut guard = state.host_child.lock().unwrap();
    let running = match guard.as_mut() {
        Some(child) => child.try_wait().ok().flatten().is_none(),
        None => false,
    };
    let bind = state.host_bind.lock().unwrap().clone();
    let sess = state.session.lock().unwrap().clone();
    let suggested = if !sess.api_url.is_empty() {
        sess.api_url.clone()
    } else {
        discover_external_api_url()
    };
    NativeRuntimeInfo {
        is_tauri: true,
        app_version: APP_VERSION.to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        host_running: running,
        host_elevated: is_process_elevated(),
        host_bind: if bind.is_empty() {
            format!("0.0.0.0:{DEFAULT_SW_HOST_PORT}")
        } else {
            bind
        },
        native_binaries_ready: resolve_native_bin("sw-host").is_some()
            && resolve_native_bin("sw-client").is_some(),
        suggested_api_url: suggested,
        legacy_apollo_running: is_legacy_apollo_running(),
        session: sess,
    }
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
fn v5_stop_legacy_apollo() -> Result<String, String> {
    #[cfg(windows)]
    {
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
    ) = {
        let s = state.session.lock().unwrap();
        (
            s.device_id.clone(),
            s.device_name.clone(),
            s.auto_update,
            s.audio_device_id.clone(),
            clamp_audio_volume(s.audio_volume),
            s.ars_enabled,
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
    };

    {
        let mut s = state.session.lock().unwrap();
        *s = updated.clone();
        save_persisted_session(&s);
    }

    // Always restart background sw-host with the freshly authenticated relay endpoints & network secret!
    stop_managed_host(&state);
    ensure_host_running_default(&state);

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
            let current_pid = std::process::id().to_string();
            let current_exe = std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let ps_script = r#"
$ErrorActionPreference = 'SilentlyContinue'
$pidToWait = [int]$env:SW_UPD_PID
$installer = $env:SW_UPD_INSTALLER
$relaunchExe = $env:SW_UPD_EXE
for ($i = 0; $i -lt 40; $i++) {
  if (-not (Get-Process -Id $pidToWait -ErrorAction SilentlyContinue)) { break }
  Start-Sleep -Milliseconds 200
}
Get-Process -Name 'sw-host','sw-client' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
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
                    ps_script,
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
fn v5_start_host(
    params: StartHostParams,
    state: State<'_, NativeAppState>,
) -> Result<String, String> {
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
fn v5_stop_host(state: State<'_, NativeAppState>) -> Result<String, String> {
    stop_managed_host(&state);
    Ok("受控内核已停止".to_string())
}

#[tauri::command]
async fn v5_launch_viewer(
    params: LaunchClientParams,
    state: State<'_, NativeAppState>,
) -> Result<String, String> {
    let bin = resolve_native_bin("sw-client")
        .ok_or_else(|| "未找到 sw-client 原生渲染器可执行文件".to_string())?;
    let sess = state.session.lock().unwrap().clone();

    let mut cmd = Command::new(&bin);
    configure_hidden_cmd(&mut cmd);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let direct_clean = params.host.trim();
    if !direct_clean.is_empty() && params.port > 0 {
        cmd.args(["--connect", &format!("{direct_clean}:{}", params.port)]);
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

    let secret = params
        .secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(sess.network_secret.as_str());

    if !relay_csv.is_empty() && !target_host_id.is_empty() {
        cmd.args(["--relay", &relay_csv]);
        cmd.args(["--host-id", target_host_id]);
        if !secret.is_empty() {
            cmd.env("SILKWARP_NETWORK_SECRET", secret);
        }
    }
    if params.force_relay.unwrap_or(false) {
        cmd.arg("--force-relay");
    }

    cmd.args([
        "--codec",
        &params.codec,
        "--fps",
        &params.fps.to_string(),
        "--bitrate-kbps",
        &params.bitrate_kbps.to_string(),
    ]);
    cmd.args(resolve_viewer_audio_args(&params, &sess));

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
            v5_launch_viewer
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
}
