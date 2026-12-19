//! SudoVDA virtual display probing & deployment command facade, WASAPI audio device enumeration
//! & preferences, and 21-item global hotkey conflict detection / override management.

use crate::models::{
    clamp_audio_volume, save_persisted_session, AudioOutputDeviceInfo, AudioPrefsParams,
    HotkeyConflictItemDto, HotkeyConflictReportDto, NativeAppState, PersistedSession,
    VirtualDisplayActionResult, VirtualDisplayDriverInfo, VIRTUAL_DISPLAY_GUIDE_URL,
};
#[cfg(not(windows))]
use crate::models::session_file_path;
use crate::vda_deploy;
#[cfg(windows)]
use crate::win_native;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, State};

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
pub(crate) async fn v5_check_virtual_display_driver() -> VirtualDisplayDriverInfo {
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
pub(crate) const PNPUTIL_EXIT_OK: u32 = 0;
#[cfg(any(windows, test))]
pub(crate) const PNPUTIL_EXIT_NO_MORE_ITEMS: u32 = 259;
#[cfg(any(windows, test))]
pub(crate) const PNPUTIL_EXIT_REBOOT_REQUIRED: u32 = 3010;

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
pub(crate) fn build_pnputil_action_result(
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
pub(crate) async fn v5_install_or_guide_virtual_display_driver() -> Result<VirtualDisplayActionResult, String> {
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
pub(crate) async fn v5_auto_deploy_virtual_display_driver(
    app: AppHandle,
) -> Result<VirtualDisplayActionResult, String> {
    vda_deploy::auto_deploy_virtual_display_driver(app).await
}

#[tauri::command]
pub(crate) async fn v5_import_virtual_display_driver_package(
    app: AppHandle,
    package_path: String,
) -> Result<VirtualDisplayActionResult, String> {
    vda_deploy::import_virtual_display_driver_package(app, package_path).await
}

#[tauri::command]
pub(crate) async fn v5_pick_virtual_display_driver_package() -> Result<Option<String>, String> {
    vda_deploy::pick_virtual_display_driver_package().await
}

#[tauri::command]
pub(crate) async fn v5_open_virtual_display_guide() -> Result<VirtualDisplayActionResult, String> {
    vda_deploy::open_virtual_display_guide().await
}


#[tauri::command]
pub(crate) async fn v5_list_audio_devices() -> Vec<AudioOutputDeviceInfo> {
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
pub(crate) fn v5_set_audio_prefs(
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


#[cfg(windows)]
pub(crate) fn hotkey_report_to_dto(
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

pub(crate) fn hotkeys_file_path() -> PathBuf {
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
pub(crate) const FALLBACK_HOTKEYS: &[(&str, &str, &str, &str)] = &[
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

pub(crate) fn empty_hotkey_conflict_report_dto() -> HotkeyConflictReportDto {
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

pub(crate) fn probe_hotkey_conflicts_dto_at(path: &Path) -> HotkeyConflictReportDto {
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

pub(crate) fn save_hotkey_override_dto_at(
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

pub(crate) fn reset_hotkey_overrides_dto_at(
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
pub(crate) async fn check_hotkey_conflicts() -> HotkeyConflictReportDto {
    tauri::async_runtime::spawn_blocking(|| {
        let path = hotkeys_file_path();
        probe_hotkey_conflicts_dto_at(&path)
    })
    .await
    .unwrap_or_else(|_| empty_hotkey_conflict_report_dto())
}

#[tauri::command]
pub(crate) async fn save_hotkey_override(id: String, combo: String) -> Result<HotkeyConflictReportDto, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = hotkeys_file_path();
        save_hotkey_override_dto_at(&path, &id, &combo)
    })
    .await
    .map_err(|e| format!("保存快捷键配置线程异常：{e}"))?
}

#[tauri::command]
pub(crate) async fn reset_hotkey_overrides(id: Option<String>) -> Result<HotkeyConflictReportDto, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = hotkeys_file_path();
        reset_hotkey_overrides_dto_at(&path, id.as_deref())
    })
    .await
    .map_err(|e| format!("重置快捷键配置线程异常：{e}"))?
}

