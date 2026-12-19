//! Windows host input injection (`SendInput`), multi-touch mouse translation, UIPI elevation
//! diagnostics, service-mode input desktop switching, and remote display wake / awake guards.

#[cfg(windows)]
use crate::service;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64};
#[cfg(windows)]
use std::time::{Duration, Instant};
#[cfg(windows)]
use sw_audio_win::set_host_master_mute;
#[cfg(windows)]
use sw_proto::{DisplayInfo, InputEvent, RemoteSystemAction, TouchEvent, TouchPhase};

pub(crate) static SERVICE_WORKER_MODE: AtomicBool = AtomicBool::new(false);

pub(crate) fn host_on_secure_desktop() -> bool {
    #[cfg(windows)]
    {
        sw_capture_win::desktop::current_input_desktop_name()
            .as_deref()
            .is_none_or(sw_capture_win::desktop::is_secure_desktop_name)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
static ACTIVE_MON_LEFT: AtomicI32 = AtomicI32::new(0);
#[cfg(windows)]
static ACTIVE_MON_TOP: AtomicI32 = AtomicI32::new(0);
#[cfg(windows)]
static ACTIVE_MON_W: AtomicU32 = AtomicU32::new(1920);
#[cfg(windows)]
static ACTIVE_MON_H: AtomicU32 = AtomicU32::new(1080);
#[cfg(windows)]
pub(crate) static INPUT_FAIL_COUNT: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
pub(crate) static INPUT_LAST_ERR: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
pub(crate) static INPUT_ACTIVITY_SEQ: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
pub(crate) static HOST_ELEVATED_CACHE: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
pub(crate) fn sync_active_monitor_rect(rect: (i32, i32, u32, u32)) {
    ACTIVE_MON_LEFT.store(rect.0, Ordering::Relaxed);
    ACTIVE_MON_TOP.store(rect.1, Ordering::Relaxed);
    ACTIVE_MON_W.store(rect.2.max(1), Ordering::Relaxed);
    ACTIVE_MON_H.store(rect.3.max(1), Ordering::Relaxed);
}

#[cfg(windows)]
fn query_token_elevated(proc_handle: windows::Win32::Foundation::HANDLE) -> Option<bool> {
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
        System::Threading::OpenProcessToken,
    };
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token).is_err() {
            return None;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elev as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        if ok {
            Some(elev.TokenIsElevated != 0)
        } else {
            None
        }
    }
}

#[cfg(windows)]
pub(crate) fn is_current_process_elevated() -> bool {
    use windows::Win32::System::Threading::GetCurrentProcess;
    unsafe { query_token_elevated(GetCurrentProcess()).unwrap_or(false) }
}

/// Detects whether the current foreground window belongs to a higher-privilege (Administrator / SYSTEM)
/// process, which causes Windows UIPI to silently block non-elevated `SendInput()` calls.
#[cfg(windows)]
fn is_foreground_window_elevated() -> bool {
    use windows::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
    };
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return false;
        }
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(hproc) => {
                let elev = query_token_elevated(hproc).unwrap_or(true);
                let _ = CloseHandle(hproc);
                elev
            }
            // ERROR_ACCESS_DENIED opening a foreground process from medium integrity indicates
            // a higher-privilege / protected / SYSTEM window (e.g. UU 远程, Taskmgr, UAC).
            Err(_) => true,
        }
    }
}

#[cfg(windows)]
pub(crate) fn current_input_status_tag() -> Option<String> {
    if SERVICE_WORKER_MODE.load(Ordering::Relaxed) {
        if sw_capture_win::desktop::current_input_desktop_name()
            .as_deref()
            .is_some_and(sw_capture_win::desktop::is_secure_desktop_name)
        {
            return Some(" [svc-uac]".to_string());
        }
        return Some(" [svc]".to_string());
    }
    let host_elev = HOST_ELEVATED_CACHE.load(Ordering::Relaxed);
    if !host_elev && is_foreground_window_elevated() {
        return Some(" [UIPI]".to_string());
    }
    let fails = INPUT_FAIL_COUNT.load(Ordering::Relaxed);
    if fails > 0 {
        let err = INPUT_LAST_ERR.load(Ordering::Relaxed);
        return Some(format!(" [inE{err}]"));
    }
    if host_elev {
        return Some(" [adm]".to_string());
    }
    None
}

#[cfg(windows)]
pub(crate) fn decorate_displays_with_input_status(displays: &mut [DisplayInfo]) {
    let Some(tag) = current_input_status_tag() else {
        return;
    };
    if let Some(first) = displays.first_mut() {
        if !first.name.contains(tag.trim()) {
            let max_base = 64usize.saturating_sub(tag.len());
            if first.name.len() > max_base {
                let mut cut = max_base;
                while cut > 0 && !first.name.is_char_boundary(cut) {
                    cut -= 1;
                }
                first.name.truncate(cut);
            }
            first.name.push_str(&tag);
        }
    }
}

#[cfg(windows)]
thread_local! {
    static LAST_INPUT_DESKTOP_SYNC: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

#[cfg(windows)]
pub(crate) fn sync_input_desktop_for_service_thread(force: bool) {
    if !SERVICE_WORKER_MODE.load(Ordering::Relaxed) {
        return;
    }
    let now = Instant::now();
    let due = force
        || LAST_INPUT_DESKTOP_SYNC.with(|cell| {
            cell.get()
                .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(100))
        });
    if due {
        LAST_INPUT_DESKTOP_SYNC.with(|cell| cell.set(Some(now)));
        let _ = sw_capture_win::desktop::sync_thread_to_input_desktop();
    }
}

#[cfg(windows)]
pub(crate) fn inject_win_input(ev: InputEvent) {
    use windows::Win32::{
        Foundation::{GetLastError, POINT},
        UI::{
            Input::KeyboardAndMouse::{
                SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
                KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
                MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
                MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
                MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
                MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY,
            },
            WindowsAndMessaging::{
                GetCursorPos, GetSystemMetrics, SetCursorPos, SM_CXVIRTUALSCREEN,
                SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
            },
        },
    };
    sync_input_desktop_for_service_thread(false);
    INPUT_ACTIVITY_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut target_pixel: Option<(i32, i32)> = None;
    let input = match ev {
        InputEvent::MouseMoveAbs { x, y } => {
            // Map normalized (0..=65535) onto the exact captured monitor rectangle, then into
            // Windows Virtual Desktop coordinates so multi-monitor & virtual display clicks hit pixel-exact!
            let mon_l = ACTIVE_MON_LEFT.load(Ordering::Relaxed);
            let mon_t = ACTIVE_MON_TOP.load(Ordering::Relaxed);
            let mon_w = ACTIVE_MON_W.load(Ordering::Relaxed).max(1) as f64;
            let mon_h = ACTIVE_MON_H.load(Ordering::Relaxed).max(1) as f64;
            let px = mon_l + ((f64::from(x) / 65535.0) * (mon_w - 1.0)).round() as i32;
            let py = mon_t + ((f64::from(y) / 65535.0) * (mon_h - 1.0)).round() as i32;
            target_pixel = Some((px, py));

            let (vx, vy, vw, vh) = unsafe {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                )
            };
            let (dx, dy, flags) = if vw > 1 && vh > 1 {
                let norm_x = (((f64::from(px - vx) + 0.5) * 65535.0) / f64::from(vw))
                    .clamp(0.0, 65535.0)
                    .round() as i32;
                let norm_y = (((f64::from(py - vy) + 0.5) * 65535.0) / f64::from(vh))
                    .clamp(0.0, 65535.0)
                    .round() as i32;
                (
                    norm_x,
                    norm_y,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                )
            } else {
                (
                    i32::from(x),
                    i32::from(y),
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                )
            };
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            }
        }
        InputEvent::MouseMoveRel { dx, dy } => INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: i32::from(dx),
                    dy: i32::from(dy),
                    dwFlags: MOUSEEVENTF_MOVE,
                    ..Default::default()
                },
            },
        },
        InputEvent::MouseButton { button, down } => {
            let flags = match (button, down) {
                (0, true) => MOUSEEVENTF_LEFTDOWN,
                (0, false) => MOUSEEVENTF_LEFTUP,
                (1, true) => MOUSEEVENTF_RIGHTDOWN,
                (1, false) => MOUSEEVENTF_RIGHTUP,
                (2, true) => MOUSEEVENTF_MIDDLEDOWN,
                (2, false) => MOUSEEVENTF_MIDDLEUP,
                _ => return,
            };
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            }
        }
        InputEvent::MouseWheel { dx, dy } => {
            let (flags, data) = if dy != 0 {
                (MOUSEEVENTF_WHEEL, dy as i32 as u32)
            } else {
                (MOUSEEVENTF_HWHEEL, dx as i32 as u32)
            };
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        mouseData: data,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            }
        }
        InputEvent::Key {
            scancode,
            extended,
            down,
        } => {
            // Left/Right Windows keys (0x5B / 0x5C) trigger Shell shortcuts (Start / Win+D / Win+E)
            // most reliably across all IMEs & keyboard layouts when injected with explicit VIRTUAL_KEY + EXTENDEDKEY.
            if extended && (scancode == 0x5B || scancode == 0x5C) {
                let mut flags: KEYBD_EVENT_FLAGS = KEYEVENTF_EXTENDEDKEY;
                if !down {
                    flags |= KEYEVENTF_KEYUP;
                }
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(scancode),
                            wScan: scancode,
                            dwFlags: flags,
                            ..Default::default()
                        },
                    },
                }
            } else {
                let mut flags = KEYEVENTF_SCANCODE;
                if !down {
                    flags |= KEYEVENTF_KEYUP;
                }
                if extended {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wScan: scancode,
                            dwFlags: flags,
                            ..Default::default()
                        },
                    },
                }
            }
        }
    };
    unsafe {
        let mut sent = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        if sent == 0 && SERVICE_WORKER_MODE.load(Ordering::Relaxed) {
            // Immediate unthrottled input-desktop re-sync & single retry on UAC/LockScreen switch.
            sync_input_desktop_for_service_thread(true);
            sent = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
        if sent == 0 {
            let err = GetLastError().0;
            INPUT_LAST_ERR.store(err, Ordering::Relaxed);
            INPUT_FAIL_COUNT.fetch_add(1, Ordering::Relaxed);
        } else if let Some((px, py)) = target_pixel {
            // Secondary pixel-exact placement sync for multi-DPI / virtual display coordinate quirks
            // (still strictly subject to Windows UIPI).
            let mut cur = POINT::default();
            if GetCursorPos(&mut cur).is_ok()
                && ((cur.x - px).abs() > 8 || (cur.y - py).abs() > 8)
            {
                let _ = SetCursorPos(px, py);
            }
        }
    }
}

/// Translates Android / HarmonyOS touchscreen events into responsive Windows mouse actions.
#[cfg(windows)]
pub(crate) fn inject_touch_as_mouse(ev: TouchEvent) {
    if ev.pointer_id == 0 {
        inject_win_input(InputEvent::MouseMoveAbs { x: ev.x, y: ev.y });
        match ev.phase {
            TouchPhase::Down => inject_win_input(InputEvent::MouseButton { button: 0, down: true }),
            TouchPhase::Up | TouchPhase::Cancel => {
                inject_win_input(InputEvent::MouseButton { button: 0, down: false })
            }
            TouchPhase::Move => {}
        }
    } else if ev.pointer_id == 1 && ev.phase == TouchPhase::Down {
        // Two-finger tap -> right click
        inject_win_input(InputEvent::MouseButton { button: 1, down: true });
        inject_win_input(InputEvent::MouseButton { button: 1, down: false });
    }
}

#[cfg(windows)]
pub(crate) fn execute_system_action(action: RemoteSystemAction, host_muted: &mut bool) {
    match action {
        RemoteSystemAction::LockScreen => unsafe {
            let _ = windows::Win32::System::Shutdown::LockWorkStation();
        },
        RemoteSystemAction::ShowDesktop => {
            // Win+D
            inject_win_input(InputEvent::Key { scancode: 0x5B, extended: true, down: true });
            inject_win_input(InputEvent::Key { scancode: 0x20, extended: false, down: true });
            inject_win_input(InputEvent::Key { scancode: 0x20, extended: false, down: false });
            inject_win_input(InputEvent::Key { scancode: 0x5B, extended: true, down: false });
        }
        RemoteSystemAction::TaskManager => {
            // Ctrl+Shift+Esc opens Task Manager cleanly even over UAC/modern desktops, fallback taskmgr.exe
            inject_win_input(InputEvent::Key { scancode: 0x1D, extended: false, down: true });
            inject_win_input(InputEvent::Key { scancode: 0x2A, extended: false, down: true });
            inject_win_input(InputEvent::Key { scancode: 0x01, extended: false, down: true });
            inject_win_input(InputEvent::Key { scancode: 0x01, extended: false, down: false });
            inject_win_input(InputEvent::Key { scancode: 0x2A, extended: false, down: false });
            inject_win_input(InputEvent::Key { scancode: 0x1D, extended: false, down: false });
        }
        RemoteSystemAction::AltTab => {
            // Alt+Tab switches active remote app cleanly
            inject_win_input(InputEvent::Key { scancode: 0x38, extended: false, down: true });
            inject_win_input(InputEvent::Key { scancode: 0x0F, extended: false, down: true });
            inject_win_input(InputEvent::Key { scancode: 0x0F, extended: false, down: false });
            inject_win_input(InputEvent::Key { scancode: 0x38, extended: false, down: false });
        }
        RemoteSystemAction::OpenExplorer => {
            // Win+E opens remote File Explorer
            inject_win_input(InputEvent::Key { scancode: 0x5B, extended: true, down: true });
            inject_win_input(InputEvent::Key { scancode: 0x12, extended: false, down: true });
            inject_win_input(InputEvent::Key { scancode: 0x12, extended: false, down: false });
            inject_win_input(InputEvent::Key { scancode: 0x5B, extended: true, down: false });
        }
        RemoteSystemAction::ToggleHostMute => {
            *host_muted = !*host_muted;
            let _ = set_host_master_mute(*host_muted);
        }
        RemoteSystemAction::CtrlAltDel => {
            if SERVICE_WORKER_MODE.load(Ordering::Relaxed) {
                let ok = service::send_sas_as_service();
                tracing::info!(
                    ok,
                    "Dispatched dynamic sas.dll SendSAS(FALSE) for Ctrl+Alt+Del"
                );
            } else {
                tracing::info!(
                    "Ctrl+Alt+Del (SendSAS) requires SilkWarpV5HostSvc Windows service mode; skipping safely in user mode"
                );
            }
        }
        RemoteSystemAction::SwitchNextMonitor
        | RemoteSystemAction::PullClipboardFiles
        | RemoteSystemAction::TogglePrivacyCurtain
        | RemoteSystemAction::EnablePrivacyCurtain
        | RemoteSystemAction::DisablePrivacyCurtain => {}
    }
}

#[cfg(windows)]
pub(crate) fn set_display_awake_guard(active: bool) {
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };
    unsafe {
        if active {
            let _ = SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        } else {
            let _ = SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

/// Gentle desktop repaint nudge (no SC_MONITORPOWER broadcast) so freshly attached virtual displays
/// paint an immediate live desktop frame without triggering DWM power-state ACCESS_LOST transitions.
#[cfg(windows)]
pub(crate) fn nudge_desktop_repaint(allow_input_nudge: bool) {
    use windows::Win32::Graphics::Gdi::InvalidateRect;
    unsafe {
        let _ = InvalidateRect(None, None, false);
    }
    if allow_input_nudge {
        inject_win_input(InputEvent::MouseMoveRel { dx: 1, dy: 0 });
        inject_win_input(InputEvent::MouseMoveRel { dx: -1, dy: 0 });
    }
}

/// Actively wakes sleeping displays, DPMS-off monitors, and virtual display pipelines (e.g. UU 超级屏 /
/// closed-lid laptops) so DWM immediately renders a live desktop instead of a black screen.
#[cfg(windows)]
pub(crate) fn wake_remote_display(allow_input_nudge: bool) {
    use windows::Win32::{
        Foundation::{LPARAM, WPARAM},
        Graphics::Gdi::InvalidateRect,
        System::Power::{SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED},
        UI::WindowsAndMessaging::{
            SendMessageTimeoutW, HWND_BROADCAST, SC_MONITORPOWER, SMTO_ABORTIFHUNG, WM_SYSCOMMAND,
        },
    };
    unsafe {
        let _ = SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        let mut res: usize = 0;
        // SC_MONITORPOWER with lParam = -1 powers ON sleeping displays without stealing focus
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SYSCOMMAND,
            WPARAM(SC_MONITORPOWER as usize),
            LPARAM(-1),
            SMTO_ABORTIFHUNG,
            120,
            Some(&mut res),
        );
        let _ = InvalidateRect(None, None, false);
    }
    if allow_input_nudge {
        // Net-zero 1px/-1px relative mouse wake impulse wakes Modern Standby & screensavers reliably
        inject_win_input(InputEvent::MouseMoveRel { dx: 1, dy: 0 });
        inject_win_input(InputEvent::MouseMoveRel { dx: -1, dy: 0 });
    }
}
