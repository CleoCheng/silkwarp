//! SilkWarp v5 Native Desktop Shell (`desktop-tauri`): Tauri v2 backend facade,
//! tray lifecycle, control-plane commands, and modular native runtime/process/system/updater engines.

mod models;
mod process;
mod system;
#[cfg(test)]
mod tests;
mod updater;
mod vda_deploy;
pub(crate) mod win_native;

pub use models::{HotkeyConflictItemDto, HotkeyConflictReportDto};
pub(crate) use models::{APP_VERSION, VIRTUAL_DISPLAY_GUIDE_URL, VirtualDisplayActionResult};
#[cfg(any(windows, test))]
pub(crate) use system::{classify_pnputil_exit_code, PnpUtilOutcome};
#[cfg(windows)]
pub(crate) use system::probe_virtual_display_driver_sync;
#[cfg(windows)]
pub(crate) use win_native::strip_win_verbatim_prefix;

use crate::models::{
    clamp_audio_volume, discover_external_api_url, extract_sw_relay_endpoints, http_client,
    load_persisted_session, parse_control_plane_device, save_persisted_session,
    ControlPlaneDevice, LoginParams, NativeAppState, NativeRuntimeInfo, PersistedSession,
    UpdateDeviceParams, DEFAULT_SW_HOST_PORT, MAX_HOST_FPS, MIN_HOST_FPS,
};
use crate::process::{
    ensure_host_running_default, ensure_user_host_running_default, resolve_native_bin,
    stop_managed_host,
};
use crate::win_native::{
    is_legacy_apollo_running, is_process_elevated, query_host_service_status_sync,
    relaunch_self_elevated,
};
use std::sync::Mutex;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager, State, WindowEvent,
};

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
            process::v5_get_host_service_status,
            process::v5_install_host_service,
            process::v5_uninstall_host_service,
            system::v5_check_virtual_display_driver,
            system::v5_install_or_guide_virtual_display_driver,
            system::v5_auto_deploy_virtual_display_driver,
            system::v5_import_virtual_display_driver_package,
            system::v5_pick_virtual_display_driver_package,
            system::v5_open_virtual_display_guide,
            process::v5_restart_elevated,
            updater::v5_set_auto_update,
            system::v5_list_audio_devices,
            system::v5_set_audio_prefs,
            process::v5_stop_legacy_apollo,
            v5_login,
            v5_logout,
            v5_fetch_devices,
            v5_update_device,
            v5_delete_device,
            v5_send_heartbeat,
            updater::v5_check_update,
            updater::v5_download_and_install_update,
            process::v5_start_host,
            process::v5_stop_host,
            process::v5_launch_viewer,
            system::check_hotkey_conflicts,
            system::save_hotkey_override,
            system::reset_hotkey_overrides
        ])
        .run(tauri::generate_context!())
        .expect("error while running SilkWarp v5 Tauri application");
}
