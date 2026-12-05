use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Mutex;
use tauri::State;

#[derive(Default)]
struct NativeProcessState {
    host_child: Mutex<Option<Child>>,
    host_bind: Mutex<String>,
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
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LaunchClientParams {
    host: String,
    port: u16,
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
        }
    }
    let dev_release = PathBuf::from("../../target/release").join(&exe_name);
    if dev_release.exists() {
        return Some(dev_release);
    }
    None
}

#[tauri::command]
fn v5_get_runtime_info(state: State<'_, NativeProcessState>) -> NativeRuntimeInfo {
    let mut guard = state.host_child.lock().unwrap();
    let running = match guard.as_mut() {
        Some(child) => child.try_wait().ok().flatten().is_none(),
        None => false,
    };
    let bind = state.host_bind.lock().unwrap().clone();
    NativeRuntimeInfo {
        is_tauri: true,
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        host_running: running,
        host_bind: if bind.is_empty() {
            "0.0.0.0:19850".to_string()
        } else {
            bind
        },
        native_binaries_ready: resolve_native_bin("sw-host").is_some()
            && resolve_native_bin("sw-client").is_some(),
    }
}

#[tauri::command]
fn v5_start_host(
    params: StartHostParams,
    state: State<'_, NativeProcessState>,
) -> Result<String, String> {
    let bin = resolve_native_bin("sw-host")
        .ok_or_else(|| "未找到 sw-host 原生核心可执行文件，请先编译 v5/target/release".to_string())?;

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
    Ok(format!("受控内核已启动 ({})", params.bind))
}

#[tauri::command]
fn v5_stop_host(state: State<'_, NativeProcessState>) -> Result<String, String> {
    let mut guard = state.host_child.lock().unwrap();
    if let Some(mut child) = guard.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    Ok("受控内核已停止".to_string())
}

#[tauri::command]
fn v5_launch_viewer(params: LaunchClientParams) -> Result<String, String> {
    let bin = resolve_native_bin("sw-client")
        .ok_or_else(|| "未找到 sw-client 原生渲染器可执行文件".to_string())?;
    let endpoint = format!("{}:{}", params.host, params.port);
    Command::new(&bin)
        .args([
            "--connect",
            &endpoint,
            "--codec",
            &params.codec,
            "--fps",
            &params.fps.to_string(),
            "--bitrate-kbps",
            &params.bitrate_kbps.to_string(),
        ])
        .spawn()
        .map_err(|e| format!("拉起 sw-client 失败: {e}"))?;
    Ok(format!("已拉起原生 D3D11 远控窗口 -> {endpoint}"))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(NativeProcessState::default())
        .invoke_handler(tauri::generate_handler![
            v5_get_runtime_info,
            v5_start_host,
            v5_stop_host,
            v5_launch_viewer
        ])
        .run(tauri::generate_context!())
        .expect("error while running SilkWarp v5 Tauri application");
}
