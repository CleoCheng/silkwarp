use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Mutex;
use tauri::State;
use url::Url;

const DEFAULT_SW_RELAY_PORT: u16 = 19851;
const DEFAULT_SW_HOST_PORT: u16 = 19850;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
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
    os: String,
    arch: String,
    host_running: bool,
    host_bind: String,
    native_binaries_ready: bool,
    suggested_api_url: String,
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
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginParams {
    api_url: String,
    username: String,
    password: String,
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

/// Optional discovery of apiUrl from local external `silkwarp.config.json` (never bundled in repo).
fn discover_external_api_url() -> String {
    let mut candidates: Vec<PathBuf> = Vec::new();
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

    // Derive public sw-relay UDP :19851 nodes automatically from Control Plane easytier peers!
    if let Some(peers) = bootstrap
        .pointer("/easytier/peers")
        .and_then(|v| v.as_array())
    {
        for peer in peers {
            if let Some(raw) = peer.as_str() {
                if let Ok(u) = Url::parse(raw) {
                    if let Some(host) = u.host_str() {
                        let ep = format!("{host}:{DEFAULT_SW_RELAY_PORT}");
                        if seen.insert(ep.clone()) {
                            out.push(ep);
                        }
                    }
                }
            }
        }
    }

    if let Ok(u) = Url::parse(api_url) {
        if let Some(host) = u.host_str() {
            let ep = format!("{host}:{DEFAULT_SW_RELAY_PORT}");
            if seen.insert(ep.clone()) {
                out.push(ep);
            }
        }
    }
    out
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

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))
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
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        host_running: running,
        host_bind: if bind.is_empty() {
            format!("0.0.0.0:{DEFAULT_SW_HOST_PORT}")
        } else {
            bind
        },
        native_binaries_ready: resolve_native_bin("sw-host").is_some()
            && resolve_native_bin("sw-client").is_some(),
        suggested_api_url: suggested,
        session: sess,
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

    let (device_id, device_name) = {
        let s = state.session.lock().unwrap();
        (s.device_id.clone(), s.device_name.clone())
    };

    let client = http_client()?;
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

    // Fetch bootstrap config (mesh_ip + public sw-relay endpoints + shared network secret)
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
        device_name,
        mesh_ip,
        relay_endpoints,
        network_secret,
    };

    {
        let mut s = state.session.lock().unwrap();
        *s = updated.clone();
        save_persisted_session(&s);
    }

    Ok(updated)
}

#[tauri::command]
async fn v5_logout(state: State<'_, NativeAppState>) -> Result<(), String> {
    let (api_url, token) = {
        let s = state.session.lock().unwrap();
        (s.api_url.clone(), s.token.clone())
    };
    if !api_url.is_empty() && !token.is_empty() {
        if let Ok(client) = http_client() {
            let _ = client
                .post(format!("{api_url}/api/auth/logout"))
                .bearer_auth(&token)
                .send()
                .await;
        }
    }
    {
        let mut guard = state.host_child.lock().unwrap();
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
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

#[tauri::command]
async fn v5_fetch_devices(
    state: State<'_, NativeAppState>,
) -> Result<Vec<ControlPlaneDevice>, String> {
    let (api_url, token) = {
        let s = state.session.lock().unwrap();
        (s.api_url.clone(), s.token.clone())
    };
    if api_url.is_empty() || token.is_empty() {
        return Err("未登录控制中心".into());
    }
    let client = http_client()?;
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
    if let Some(arr) = raw.get("devices").and_then(|v| v.as_array()) {
        for item in arr {
            list.push(ControlPlaneDevice {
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
            });
        }
    }
    Ok(list)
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
    let client = http_client()?;
    let _ = client
        .post(format!("{}/api/devices/heartbeat", sess.api_url))
        .bearer_auth(&sess.token)
        .json(&serde_json::json!({
            "device_id": sess.device_id,
            "name": sess.device_name,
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

#[tauri::command]
fn v5_start_host(
    params: StartHostParams,
    state: State<'_, NativeAppState>,
) -> Result<String, String> {
    let bin = resolve_native_bin("sw-host")
        .ok_or_else(|| "未找到 sw-host 原生核心可执行文件，请检查安装包完整性".to_string())?;
    let sess = state.session.lock().unwrap().clone();

    let mut guard = state.host_child.lock().unwrap();
    if let Some(mut old) = guard.take() {
        let _ = old.kill();
        let _ = old.wait();
    }

    let mut cmd = Command::new(&bin);
    cmd.args([
        "--bind",
        &params.bind,
        "--codec",
        &params.codec,
        "--fps",
        &params.fps.to_string(),
        "--bitrate-kbps",
        &params.bitrate_kbps.to_string(),
    ]);
    if !sess.relay_endpoints.is_empty() && !sess.device_id.is_empty() {
        cmd.args(["--relay", &sess.relay_endpoints.join(",")]);
        cmd.args(["--host-id", &sess.device_id]);
        if !sess.network_secret.is_empty() {
            cmd.env("SILKWARP_NETWORK_SECRET", &sess.network_secret);
        }
    }
    if !params.audio_enabled {
        cmd.arg("--no-audio");
    }
    if params.mute_host_on_connect {
        cmd.arg("--mute-host");
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("启动 sw-host 失败: {e}"))?;
    *guard = Some(child);
    *state.host_bind.lock().unwrap() = params.bind.clone();

    if !sess.relay_endpoints.is_empty() {
        Ok(format!(
            "受控内核已启动 ({}) · 已接入 {} 个公网中继节点",
            params.bind,
            sess.relay_endpoints.len()
        ))
    } else {
        Ok(format!("受控内核已启动 ({})", params.bind))
    }
}

#[tauri::command]
fn v5_stop_host(state: State<'_, NativeAppState>) -> Result<String, String> {
    let mut guard = state.host_child.lock().unwrap();
    if let Some(mut child) = guard.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    Ok("受控内核已停止".to_string())
}

#[tauri::command]
fn v5_launch_viewer(
    params: LaunchClientParams,
    state: State<'_, NativeAppState>,
) -> Result<String, String> {
    let bin = resolve_native_bin("sw-client")
        .ok_or_else(|| "未找到 sw-client 原生渲染器可执行文件".to_string())?;
    let sess = state.session.lock().unwrap().clone();

    let mut cmd = Command::new(&bin);
    let direct_clean = params.host.trim();
    if !direct_clean.is_empty() && params.port > 0 {
        cmd.args(["--connect", &format!("{direct_clean}:{}", params.port)]);
    }

    let relay_csv = params
        .relay_csv
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| sess.relay_endpoints.join(","));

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

    cmd.spawn()
        .map_err(|e| format!("拉起 sw-client 失败: {e}"))?;

    if !target_host_id.is_empty() && !relay_csv.is_empty() {
        Ok(format!(
            "已拉起原生 D3D11 远控窗口（直连/P2P打洞/公网高速中继三路竞速）"
        ))
    } else {
        Ok(format!(
            "已拉起原生 D3D11 远控窗口 -> {direct_clean}:{}",
            params.port
        ))
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let persisted = load_persisted_session();
    let app_state = NativeAppState {
        host_child: Mutex::new(None),
        host_bind: Mutex::new(format!("0.0.0.0:{DEFAULT_SW_HOST_PORT}")),
        session: Mutex::new(persisted),
    };

    tauri::Builder::default()
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            v5_get_runtime_info,
            v5_login,
            v5_logout,
            v5_fetch_devices,
            v5_send_heartbeat,
            v5_start_host,
            v5_stop_host,
            v5_launch_viewer
        ])
        .run(tauri::generate_context!())
        .expect("error while running SilkWarp v5 Tauri application");
}
