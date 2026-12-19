//! Native `sw-host` / `sw-client` process spawning, graceful Win32 named-event shutdown,
//! Windows LocalSystem service installation/uninstallation, and legacy Apollo cleanup commands.

use crate::models::{
    clamp_audio_volume, format_host_port, logs_dir_path, normalize_video_codec,
    sanitize_relay_endpoints, save_persisted_session, HostServiceStatus, LaunchClientParams,
    NativeAppState, PersistedSession, StartHostParams, DEFAULT_SW_HOST_PORT, MAX_HOST_FPS,
    MIN_HOST_FPS,
};
#[cfg(any(windows, test))]
use crate::models::{
    session_file_path, ServiceHostConfig, MAX_HOST_BITRATE_KBPS, MIN_HOST_BITRATE_KBPS,
    SERVICE_CONFIG_SCHEMA_VERSION,
};
use crate::win_native::{self, configure_hidden_cmd};
#[cfg(windows)]
use crate::win_native::{is_legacy_apollo_running, strip_win_verbatim_prefix};
#[cfg(any(windows, test))]
use std::fs;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use tauri::State;

pub(crate) fn build_host_args(params: &StartHostParams, sess: &PersistedSession) -> Vec<String> {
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

pub(crate) fn resolve_viewer_audio_args(params: &LaunchClientParams, sess: &PersistedSession) -> Vec<String> {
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

pub(crate) fn effective_clarity_lock(params: &LaunchClientParams, sess: &PersistedSession) -> bool {
    params.clarity_lock.unwrap_or(sess.clarity_lock)
}

pub(crate) fn resolve_viewer_clarity_args(params: &LaunchClientParams, sess: &PersistedSession) -> Vec<String> {
    if effective_clarity_lock(params, sess) {
        vec!["--no-ars".to_string()]
    } else {
        Vec::new()
    }
}

pub(crate) fn effective_prefer_yuv444(params: &LaunchClientParams, sess: &PersistedSession) -> bool {
    params.prefer_yuv444.unwrap_or(sess.prefer_yuv444)
}

pub(crate) fn resolve_viewer_yuv444_args(params: &LaunchClientParams, sess: &PersistedSession) -> Vec<String> {
    if effective_prefer_yuv444(params, sess) {
        vec!["--yuv444".to_string()]
    } else {
        Vec::new()
    }
}

pub(crate) fn effective_viewer_fps(params: &LaunchClientParams, sess: &PersistedSession) -> u16 {
    let raw = params
        .target_fps
        .or_else(|| (params.fps > 0).then_some(params.fps))
        .unwrap_or(sess.target_fps);
    raw.clamp(MIN_HOST_FPS, MAX_HOST_FPS)
}

pub(crate) fn resolve_viewer_secret<'a>(params: &'a LaunchClientParams, sess: &'a PersistedSession) -> &'a str {
    params
        .secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| sess.network_secret.trim())
}

pub(crate) fn spawn_host_internal(state: &NativeAppState, params: &StartHostParams) -> Result<String, String> {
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

pub(crate) fn ensure_user_host_running_default(state: &NativeAppState) {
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

pub(crate) fn ensure_host_running_default(state: &NativeAppState) {
    if win_native::query_host_service_status_sync().running {
        return;
    }
    ensure_user_host_running_default(state);
}

#[cfg(any(windows, test))]
pub(crate) const USER_HOST_STOP_GRACE_MS: u64 = 1_500;

/// Constructs the per-PID same-session Win32 named stop event watched by user-mode `sw-host.exe`.
#[cfg(any(windows, test))]
pub(crate) fn user_host_stop_event_name(pid: u32) -> String {
    format!("Local\\SilkWarpV5UserHostStop_{pid}")
}

/// Requests graceful shutdown of a managed user-mode `sw-host.exe` child via its per-PID named
/// Win32 stop event (`Local\SilkWarpV5UserHostStop_<pid>`), giving it up to 1500ms to restore
/// display resolution, host mute, and SudoVDA virtual display cleanly before falling back to `kill()`.
pub(crate) fn stop_host_child_gracefully(child: &mut Child) {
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

pub(crate) fn stop_managed_host(state: &NativeAppState) {
    let child = {
        let mut guard = state.host_child.lock().unwrap();
        guard.take()
    };
    if let Some(mut child) = child {
        stop_host_child_gracefully(&mut child);
    }
}


pub(crate) fn resolve_native_bin(name: &str) -> Option<PathBuf> {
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


#[cfg(any(windows, test))]
pub(crate) fn default_service_config_path() -> PathBuf {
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
pub(crate) fn service_staging_config_path() -> PathBuf {
    session_file_path()
        .parent()
        .map(|p| p.join("service-config.staging.json"))
        .unwrap_or_else(|| PathBuf::from("service-config.staging.json"))
}

/// RAII cleanup guard ensuring the transient staging config file (which carries `networkSecret`)
/// is unconditionally removed on drop, even when UAC is cancelled or an error occurs.
#[cfg(any(windows, test))]
pub(crate) struct StagingFileGuard(PathBuf);

#[cfg(any(windows, test))]
impl StagingFileGuard {
    pub(crate) fn write_json(path: PathBuf, cfg: &ServiceHostConfig) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建暂存配置目录失败: {e}"))?;
        }
        let json = serde_json::to_string_pretty(cfg)
            .map_err(|e| format!("序列化系统服务配置失败: {e}"))?;
        fs::write(&path, json).map_err(|e| format!("写入系统服务暂存配置失败: {e}"))?;
        Ok(Self(path))
    }

    #[cfg(windows)]
    pub(crate) fn path(&self) -> &Path {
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
pub(crate) fn build_service_host_config(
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
pub(crate) fn build_host_service_install_args(staging_path: &str) -> Vec<String> {
    vec![
        "--install-service".to_string(),
        "--import-config".to_string(),
        staging_path.to_string(),
    ]
}

#[cfg(any(windows, test))]
pub(crate) fn service_state_name(dw_state: u32) -> &'static str {
    match dw_state {
        1 => "stopped",       // SERVICE_STOPPED
        2 => "start_pending", // SERVICE_START_PENDING
        3 => "stop_pending",  // SERVICE_STOP_PENDING
        4 => "running",       // SERVICE_RUNNING
        _ => "unknown",
    }
}

#[cfg(any(windows, test))]
pub(crate) fn extract_service_config_from_bin_path(bin_path: &str) -> Option<String> {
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


#[tauri::command]
pub(crate) async fn v5_get_host_service_status() -> HostServiceStatus {
    tauri::async_runtime::spawn_blocking(win_native::query_host_service_status_sync)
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
pub(crate) async fn v5_install_host_service(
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
            let status = win_native::query_host_service_status_sync();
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
                tauri::async_runtime::spawn_blocking(|| win_native::query_host_service_status_sync().running)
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
pub(crate) async fn v5_uninstall_host_service(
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
            let status = win_native::query_host_service_status_sync();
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
pub(crate) fn v5_restart_elevated(app: tauri::AppHandle, state: State<'_, NativeAppState>) -> Result<String, String> {
    if win_native::is_process_elevated() {
        return Ok("当前已处于管理员权限受控模式，可直接操作管理员窗口与任务管理器".to_string());
    }
    stop_managed_host(&state);
    win_native::relaunch_self_elevated()?;
    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        handle.exit(0);
    });
    Ok("正在以管理员权限重启 SilkWarp v5 受控内核...".to_string())
}


#[tauri::command]
pub(crate) async fn v5_stop_legacy_apollo() -> Result<String, String> {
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
pub(crate) async fn v5_start_host(
    params: StartHostParams,
    state: State<'_, NativeAppState>,
) -> Result<String, String> {
    let svc_running = tauri::async_runtime::spawn_blocking(|| win_native::query_host_service_status_sync().running)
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
pub(crate) async fn v5_stop_host(state: State<'_, NativeAppState>) -> Result<String, String> {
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
    let svc_running = tauri::async_runtime::spawn_blocking(|| win_native::query_host_service_status_sync().running)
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

#[tauri::command]
pub(crate) async fn v5_launch_viewer(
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

