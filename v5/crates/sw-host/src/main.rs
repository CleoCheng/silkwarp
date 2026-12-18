//! SilkWarp v5 Native Host Daemon (`sw-host`).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![allow(unknown_lints, clippy::manual_is_multiple_of)]
//!
//! Full end-to-end native streaming host:
//!   - Video: DXGI Desktop Duplication (cursor excluded!) -> GPU BGRA->NV12 -> Media Foundation HW HEVC/H.264 (live ICodecAPI ABR) -> Striped FEC + AEAD UDP
//!   - Audio: WASAPI 48kHz stereo loopback -> 10ms IMA-ADPCM (~390 kbps) -> AEAD UDP + automatic host mute guard
//!   - Cursor: Independent cursor shape bitmap (RLE + 64-bit hash dedup) & state channel
//!   - Multi-Platform Control: Multi-monitor live switch, Android/HarmonyOS multi-touch translation, bidirectional clipboard, remote system actions

mod file_receiver;
mod privacy_curtain;
mod service;

use anyhow::Result;
use clap::Parser;
use file_receiver::HostFileTransferCmd;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_audio_win::{
    get_host_master_mute, list_audio_output_devices, set_host_master_mute, AudioOutputDevice,
    WasapiAudioPlayer, WasapiLoopbackCapture,
};
use sw_capture_win::{DxgiCapture, ResolutionSwitchOutcome};
use sw_codec_win::{is_hardware_encoder_available, MfHardwareEncoder};
use sw_proto::{
    abr::{AbrConfig, AbrController, CongestionState, ResolutionScale},
    audio::AudioFramePacket,
    clipboard_image::{ClipboardImageAssembler, ClipboardImageChunk},
    cursor::CursorShapeCache,
    file_transfer::FileTransferPacket,
    frame_flags,
    relay::{hash_auth_secret, hash_host_id, RelayMessage},
    ArsModeRequest, ChromaModeRequest, ClipboardTextPacket, ControlReconfig, DisplayInfo,
    DisplayListPacket, FeedbackReport, InputEvent, NackPacket, PacketKind, RemoteSystemAction,
    ResolutionRequest, TouchEvent, TouchPhase, VideoCodec,
};
use sw_transport::{
    accept_client_dual_stack, bind_udp_socket, bind_udp_socket_v6_only,
    clipboard::{ClipboardImageTxQueue, ClipboardPayload, ClipboardSync},
    complete_pending_host_handshake_with_capabilities, now_us, resolve_ipv4_endpoints,
    EncryptedUdpSession, HostCapabilities, HostRecvEvent, HostRelayConfig, PendingHostHandshake,
};
use tokio::sync::{mpsc, Semaphore};

/// Asymmetric ARS switching cooldowns: resist rapid downscale churn (8s) while restoring crisp
/// native resolution 2x faster (3s) once network bandwidth recovers.
const ARS_DOWNSCALE_COOLDOWN: Duration = Duration::from_secs(8);
const ARS_UPSCALE_COOLDOWN: Duration = Duration::from_secs(3);
const MAX_CONCURRENT_NACK_TASKS: usize = 2;
const HOST_RX_IDLE_TIMEOUT: Duration = Duration::from_secs(12);
const HOST_ACTIVE_RELAY_KEEPALIVE: Duration = Duration::from_secs(8);

/// Spawns selective NACK shard retransmission onto a detached Tokio task bounded by `Semaphore(2)`
/// using non-blocking `try_acquire_owned()`, guaranteeing `rx_task` NEVER suffers head-of-line
/// blocking on `Ping`/`Pong`, `InputEvent`, `ControlReconfig`, or `NewHandshake`!
fn spawn_nack_retransmit(
    session: Arc<EncryptedUdpSession>,
    sem: &Arc<Semaphore>,
    nack: NackPacket,
) -> bool {
    let Ok(permit) = sem.clone().try_acquire_owned() else {
        tracing::debug!(
            frame_id = nack.frame_id,
            missing = nack.missing_shards.len(),
            "NACK retransmit concurrency cap (2) reached; shedding excess NACK"
        );
        return false;
    };
    tokio::spawn(async move {
        let _permit = permit;
        let _ = session.retransmit_nack(&nack).await;
    });
    true
}

#[derive(Parser)]
#[command(name = "sw-host", about = "SilkWarp v5 Native Hardware Streaming Host")]
struct Args {
    /// UDP bind address (default 0.0.0.0:19850)
    #[arg(long, default_value = "0.0.0.0:19850")]
    bind: SocketAddr,
    /// Video codec: av1, hevc (default), or h264
    #[arg(long, default_value = "hevc")]
    codec: String,
    /// Target frame rate
    #[arg(long, default_value_t = 60)]
    fps: u16,
    /// Initial target bitrate in kbps
    #[arg(long, default_value_t = 20_000)]
    bitrate_kbps: u32,
    /// Monitor output index
    #[arg(long, default_value_t = 0)]
    monitor: u32,
    /// Disable OS input injection (safe for localhost loopback benchmarks!)
    #[arg(long, default_value_t = false)]
    no_input_inject: bool,
    /// Disable WASAPI audio streaming
    #[arg(long, default_value_t = false)]
    no_audio: bool,
    /// Optional WASAPI render device ID or name substring (e.g. "CABLE Input") for incoming client mic voice playback
    #[arg(long, default_value = "")]
    mic_device: String,
    /// Mute host speakers while client is connected (auto-restored on disconnect)
    #[arg(long, default_value_t = false)]
    mute_host: bool,
    /// Disable Adaptive Resolution Scaling (ARS) on extreme weak links (ARS is enabled by default)
    #[arg(long, default_value_t = false)]
    no_ars: bool,
    /// Public sw-relay endpoint(s) (e.g. relay.example.com:19851), repeatable for multi-relay redundancy
    #[arg(long)]
    relay: Vec<String>,
    /// Stable device/host ID used to register on public sw-relay (matches Control Plane device_id)
    #[arg(long, default_value = "")]
    host_id: String,
    /// Shared network secret for authenticating with public sw-relay (or set SILKWARP_NETWORK_SECRET)
    #[arg(long, default_value = "")]
    secret: String,
    /// Exit after serving one client session
    #[arg(long, default_value_t = false)]
    oneshot: bool,
    /// Run as Windows SCM Session 0 supervisor (invoked only by Windows SCM)
    #[arg(long, default_value_t = false)]
    service_run: bool,
    /// Run as active-console-session SYSTEM worker (spawned by the Session 0 supervisor)
    #[arg(long, default_value_t = false)]
    service_worker: bool,
    /// Path to ACL-protected service-config.json (default %ProgramData%\SilkWarpV5\service-config.json)
    #[arg(long)]
    service_config: Option<PathBuf>,
    /// User-private staging config path to import & delete during --install-service
    #[arg(long)]
    import_config: Option<PathBuf>,
    /// Install or update SilkWarpV5HostSvc Windows service (Administrator required)
    #[arg(long, default_value_t = false)]
    install_service: bool,
    /// Stop and uninstall SilkWarpV5HostSvc Windows service (Administrator required)
    #[arg(long, default_value_t = false)]
    uninstall_service: bool,
    /// Query SilkWarpV5HostSvc status as single-line JSON (unprivileged read-only, always exits 0)
    #[arg(long, default_value_t = false)]
    service_status: bool,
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

static SERVICE_WORKER_MODE: AtomicBool = AtomicBool::new(false);

enum HostControlMsg {
    Feedback(FeedbackReport),
    Reconfig(ControlReconfig),
    Clipboard(ClipboardTextPacket),
    ClipboardImage(ClipboardImageChunk),
    SystemAction(RemoteSystemAction),
    Preempted(PendingHostHandshake),
    Disconnected,
}

fn host_on_secure_desktop() -> bool {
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

fn resolve_host_secret(cli_secret: &str) -> String {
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
static ACTIVE_MON_LEFT: AtomicI32 = AtomicI32::new(0);
#[cfg(windows)]
static ACTIVE_MON_TOP: AtomicI32 = AtomicI32::new(0);
#[cfg(windows)]
static ACTIVE_MON_W: AtomicU32 = AtomicU32::new(1920);
#[cfg(windows)]
static ACTIVE_MON_H: AtomicU32 = AtomicU32::new(1080);
#[cfg(windows)]
static INPUT_FAIL_COUNT: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
static INPUT_LAST_ERR: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
static INPUT_ACTIVITY_SEQ: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static HOST_ELEVATED_CACHE: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
fn sync_active_monitor_rect(rect: (i32, i32, u32, u32)) {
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
fn is_current_process_elevated() -> bool {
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
fn current_input_status_tag() -> Option<String> {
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
fn decorate_displays_with_input_status(displays: &mut [DisplayInfo]) {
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
fn sync_input_desktop_for_service_thread(force: bool) {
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
fn inject_win_input(ev: InputEvent) {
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
fn inject_touch_as_mouse(ev: TouchEvent) {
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
fn execute_system_action(action: RemoteSystemAction, host_muted: &mut bool) {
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
fn set_display_awake_guard(active: bool) {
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
fn nudge_desktop_repaint(allow_input_nudge: bool) {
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
fn wake_remote_display(allow_input_nudge: bool) {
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

#[cfg(windows)]
struct HighResTimerGuard;

#[cfg(windows)]
impl HighResTimerGuard {
    fn acquire() -> Self {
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

async fn send_display_list(
    session: &EncryptedUdpSession,
    active_index: u8,
    displays: &[DisplayInfo],
) {
    let pkt = DisplayListPacket {
        active_index,
        displays: displays.to_vec(),
    };
    let mut dl_buf = Vec::new();
    pkt.encode(&mut dl_buf);
    let _ = session.send_packet(PacketKind::DisplayList, 0, &dl_buf).await;
}

fn elapsed_since_or_ready(last: Option<Instant>) -> Duration {
    last.map(|t| t.elapsed()).unwrap_or(Duration::MAX)
}

fn needs_topology_encoder_rebuild(
    width: u32,
    height: u32,
    encoder_dev_gen: u64,
    live_w: u32,
    live_h: u32,
    live_gen: u64,
) -> bool {
    live_w != width || live_h != height || live_gen != encoder_dev_gen
}

/// Synchronizes encoder topology tracking after creating an encoder directly on the live capture
/// device (e.g. GPU-scale fallback after an unsupported OS resolution switch), preventing the next
/// loop iteration's topology guard from immediately wiping out `manual_gpu_scale_override`.
fn sync_encoder_topology_tracking(
    encoder_dev_gen: &mut u64,
    last_backend_name: &mut &'static str,
    live_gen: u64,
    live_backend: &'static str,
) {
    *encoder_dev_gen = live_gen;
    *last_backend_name = live_backend;
}

/// Resolves the target encode dimensions when rebuilding the hardware encoder after consecutive
/// encode errors, preferring an active manual GPU-scale override over ABR/ARS scaling.
fn resolve_recovery_encode_dims(
    manual_gpu_scale_override: Option<(u32, u32)>,
    active_ars_scale: ResolutionScale,
    width: u32,
    height: u32,
) -> (u32, u32) {
    manual_gpu_scale_override
        .unwrap_or_else(|| active_ars_scale.scale_dimensions(width, height))
}

/// Constructs the per-PID same-session Win32 named stop event used by `desktop-tauri` to request
/// graceful shutdown of user-mode `sw-host.exe` (restoring display resolution/mute/virtual display).
fn user_host_stop_event_name(pid: u32) -> String {
    format!("Local\\SilkWarpV5UserHostStop_{pid}")
}

#[cfg(windows)]
struct OwnedWinHandle(windows::Win32::Foundation::HANDLE);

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
fn spawn_user_host_stop_listener_for_name(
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
fn spawn_user_host_stop_listener(stop_flag: Arc<AtomicBool>) {
    let ev_name = user_host_stop_event_name(std::process::id());
    let _ = spawn_user_host_stop_listener_for_name(&ev_name, stop_flag);
}

/// Resolves `--mic-device` selector (exact endpoint ID or case-insensitive friendly-name substring,
/// e.g. `"CABLE Input"`) against active WASAPI render endpoints (`None` = system default output).
fn resolve_mic_output_device_id(selector: &str, devices: &[AudioOutputDevice]) -> Option<String> {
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

#[allow(clippy::too_many_arguments)]
async fn rebuild_encoder_native_and_sync_displays(
    capture: &DxgiCapture,
    session: &EncryptedUdpSession,
    codec: VideoCodec,
    target_fps: u16,
    active_monitor_idx: u8,
    prefer_yuv444: bool,
    abr: &mut AbrController,
    encoder: &mut MfHardwareEncoder,
    width: &mut u32,
    height: &mut u32,
    active_ars_scale: &mut ResolutionScale,
    last_ars_switch_at: &mut Option<Instant>,
    encoder_dev_gen: &mut u64,
    last_backend_name: &mut &'static str,
    consecutive_encode_errors: &mut u32,
    next_force_idr: &mut bool,
    last_idr_at: &mut Option<Instant>,
    displays: &mut Vec<DisplayInfo>,
    reason: &'static str,
) -> bool {
    abr.reset_resolution_scale();
    let (live_w, live_h) = capture.dimensions();
    let live_gen = capture.device_generation();
    match MfHardwareEncoder::new_scaled_with_chroma(
        capture.device().clone(),
        capture.context().clone(),
        codec,
        live_w,
        live_h,
        live_w,
        live_h,
        u32::from(target_fps.max(1)),
        abr.current_bitrate_kbps().max(800),
        prefer_yuv444,
    ) {
        Ok(rebuilt) => {
            *encoder = rebuilt;
            *width = live_w;
            *height = live_h;
            *active_ars_scale = ResolutionScale::Full;
            *last_ars_switch_at = Some(Instant::now());
            #[cfg(windows)]
            sync_active_monitor_rect(capture.active_monitor_rect());
            *encoder_dev_gen = live_gen;
            *last_backend_name = capture.backend_name;
            *consecutive_encode_errors = 0;
            *next_force_idr = true;
            *last_idr_at = None;
            *displays = capture.list_displays();
            #[cfg(windows)]
            decorate_displays_with_input_status(displays);
            send_display_list(session, active_monitor_idx, displays).await;
            true
        }
        Err(err) => {
            tracing::warn!(
                %err,
                live_w,
                live_h,
                reason,
                "Failed to rebuild native encoder; topology guard will retry"
            );
            false
        }
    }
}

fn should_trigger_ars_switch(
    ars_enabled: bool,
    active: ResolutionScale,
    recommended: ResolutionScale,
    elapsed_since_last: Duration,
) -> Option<ResolutionScale> {
    let desired = if ars_enabled {
        recommended
    } else {
        ResolutionScale::Full
    };
    if desired == active {
        return None;
    }
    let required_cooldown = if desired > active {
        ARS_UPSCALE_COOLDOWN
    } else {
        ARS_DOWNSCALE_COOLDOWN
    };
    if elapsed_since_last >= required_cooldown {
        Some(desired)
    } else {
        None
    }
}

/// Computes route-aware periodic IDR interval in frames:
/// - Ultra-low-latency direct LAN (`< 35ms` RTT): refresh clean IDR every `4s` to clear drift cleanly;
/// - WAN / Public P2P / Public Relay / High-RTT Mesh (`>= 35ms`): keep `10s` interval to avoid bursts.
fn periodic_idr_interval_frames(target_fps: u16, is_fast_lan: bool) -> u32 {
    let fps = u32::from(target_fps.max(1));
    let secs = if is_fast_lan { 4 } else { 10 };
    fps.saturating_mul(secs)
}

/// Applies a client-requested `ArsModeRequest` to the current session's ARS flag while
/// respecting the host's `--no-ars` policy ceiling.
fn apply_ars_mode_request(host_no_ars: bool, current_enabled: bool, req: ArsModeRequest) -> bool {
    match req {
        ArsModeRequest::Unchanged => current_enabled,
        ArsModeRequest::ClarityLockNative => false,
        ArsModeRequest::AutoArs => !host_no_ars,
    }
}

fn init_tracing(service_worker: bool) {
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

fn build_fallback_service_config(args: &Args) -> service::ServiceHostConfig {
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

fn apply_service_config_to_args(args: &mut Args, cfg: &service::ServiceHostConfig) -> Result<()> {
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

fn main() -> Result<()> {
    // Panic guard: guarantee any active privacy curtain HWND is destroyed immediately even on panic.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        privacy_curtain::PrivacyCurtain::emergency_destroy_global();
        prev_hook(info);
    }));

    let mut args = Args::parse();
    args.fps = sw_proto::clamp_target_fps(args.fps);
    let svc_cfg_path = args
        .service_config
        .clone()
        .unwrap_or_else(service::default_service_config_path);

    if args.service_status {
        let report = service::query_service_status(&svc_cfg_path);
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    if args.install_service {
        let fallback_cfg = build_fallback_service_config(&args);
        return service::install_or_update_service(
            &svc_cfg_path,
            args.import_config.as_deref(),
            &fallback_cfg,
        );
    }
    if args.uninstall_service {
        return service::uninstall_service(&svc_cfg_path);
    }
    if args.service_run {
        return service::run_service_dispatcher(svc_cfg_path);
    }

    #[cfg(windows)]
    let _timer_guard = {
        HOST_ELEVATED_CACHE.store(is_current_process_elevated(), Ordering::Relaxed);
        HighResTimerGuard::acquire()
    };

    init_tracing(args.service_worker);

    let worker_stop = Arc::new(AtomicBool::new(false));
    let _svc_mutex_guard: Option<service::ServiceMutexGuard> = if args.service_worker {
        SERVICE_WORKER_MODE.store(true, Ordering::Relaxed);
        let cfg = service::load_service_config(&svc_cfg_path)?;
        tracing::info!(config = ?cfg, path = %svc_cfg_path.display(), "Loaded ACL-protected Windows service host config");
        apply_service_config_to_args(&mut args, &cfg)?;
        let guard = service::acquire_service_worker_mutex()?;
        service::spawn_worker_stop_listener(worker_stop.clone());
        Some(guard)
    } else {
        if !args.oneshot && service::is_service_worker_mutex_active() {
            tracing::info!(
                "SilkWarpV5HostSvc system service worker is already active; exiting user-mode sw-host cleanly to avoid conflict"
            );
            return Ok(());
        }
        #[cfg(windows)]
        spawn_user_host_stop_listener(worker_stop.clone());
        None
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_host_runtime(args, worker_stop))
}

async fn run_host_runtime(args: Args, worker_stop: Arc<AtomicBool>) -> Result<()> {
    if !args.service_worker {
        let stop_sig = worker_stop.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                tracing::info!("Ctrl+C received; stopping sw-host cleanly and restoring display/audio state");
                stop_sig.store(true, Ordering::Relaxed);
            }
        });
    }

    let requested_codec = match args.codec.to_ascii_lowercase().as_str() {
        "av1" => VideoCodec::Av1,
        "h264" | "avc" => VideoCodec::H264,
        _ => VideoCodec::Hevc,
    };

    let mut capture = DxgiCapture::new(args.monitor)?;
    let (mut width, mut height) = capture.dimensions();

    // Probe hardware encoder capabilities once at startup (AV1 strictly hardware-only, HEVC, YUV 4:4:4)
    // with automatic seamless downward fallback: AV1 -> HEVC -> H.264.
    let probe_hw_enc = |target: VideoCodec| -> bool {
        if target == VideoCodec::Av1 && !is_hardware_encoder_available(VideoCodec::Av1) {
            return false;
        }
        MfHardwareEncoder::new(
            capture.device().clone(),
            capture.context().clone(),
            target,
            width,
            height,
            u32::from(args.fps.max(1)),
            args.bitrate_kbps.max(800),
        )
        .is_ok()
    };
    let supports_av1 = probe_hw_enc(VideoCodec::Av1);
    let supports_hevc = probe_hw_enc(VideoCodec::Hevc);
    let codec = match requested_codec {
        VideoCodec::Av1 => {
            if supports_av1 {
                VideoCodec::Av1
            } else if supports_hevc {
                tracing::warn!("AV1 hardware encoder unavailable on this GPU; automatically falling back to HEVC");
                VideoCodec::Hevc
            } else {
                tracing::warn!("AV1/HEVC hardware encoders unavailable on this GPU; falling back to H.264");
                VideoCodec::H264
            }
        }
        VideoCodec::Hevc => {
            if supports_hevc {
                VideoCodec::Hevc
            } else {
                tracing::warn!("HEVC hardware encoder unavailable on this GPU; falling back to H.264");
                VideoCodec::H264
            }
        }
        VideoCodec::H264 => VideoCodec::H264,
    };
    let supports_yuv444 =
        MfHardwareEncoder::is_yuv444_encoder_supported(capture.device(), capture.context(), codec);
    let host_caps = HostCapabilities {
        default_codec: codec,
        supports_av1,
        supports_hevc,
        supports_yuv444,
    };

    // In `--service-worker` mode, retry preferred UDP port up to 5 x 300ms in case user-mode sw-host is exiting.
    let bind_attempts = if args.service_worker { 5 } else { 1 };
    let mut socket_opt = None;
    let mut last_bind_err = None;
    for attempt in 0..bind_attempts {
        match bind_udp_socket(args.bind).await {
            Ok(s) => {
                socket_opt = Some(s);
                break;
            }
            Err(err) => {
                last_bind_err = Some(err);
                if attempt + 1 < bind_attempts {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        }
    }
    let socket = match socket_opt {
        Some(s) => s,
        None if !args.relay.is_empty() => {
            let err = last_bind_err.unwrap();
            tracing::warn!(bind = %args.bind, %err, "Preferred UDP bind port busy; falling back to ephemeral port for public sw-relay");
            bind_udp_socket("0.0.0.0:0".parse()?).await?
        }
        None => return Err(last_bind_err.unwrap()),
    };
    // Best-effort companion IPv6-only (`IPV6_V6ONLY`) listener on `[::]:<port>` when primary socket
    // is IPv4 `0.0.0.0:<port>`, enabling zero-collision dual-stack IPv6 + IPv4 direct connections!
    let companion_v6_sock = match socket.local_addr() {
        Ok(SocketAddr::V4(v4)) if v4.ip().is_unspecified() && v4.port() > 0 => {
            let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), v4.port());
            match bind_udp_socket_v6_only(v6_addr).await {
                Ok(s) => {
                    tracing::info!(ipv6_bind = %v6_addr, "Companion IPv6-only UDP listener active");
                    Some(s)
                }
                Err(err) => {
                    tracing::debug!(%err, ipv6_bind = %v6_addr, "Companion IPv6 UDP listener unavailable; continuing IPv4-only");
                    None
                }
            }
        }
        _ => None,
    };
    let mut resolved_relays: Vec<SocketAddr> = Vec::new();
    for attempt in 0..5 {
        if worker_stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        resolved_relays = resolve_ipv4_endpoints(&args.relay).await;
        if !resolved_relays.is_empty() || args.relay.is_empty() {
            break;
        }
        tracing::warn!(attempt = attempt + 1, "Waiting for DNS resolution of public sw-relay endpoint...");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let effective_secret = resolve_host_secret(&args.secret);
    let relay_cfg = if (!resolved_relays.is_empty() || !args.relay.is_empty())
        && !args.host_id.trim().is_empty()
    {
        Some(HostRelayConfig {
            relay_addrs: resolved_relays.clone(),
            relay_hostnames: args.relay.clone(),
            host_id: args.host_id.trim().to_string(),
            secret: effective_secret.clone(),
        })
    } else {
        None
    };

    tracing::info!(
        bind = %socket.local_addr()?,
        ipv6_dual_stack = companion_v6_sock.is_some(),
        width,
        height,
        codec = codec.name(),
        supports_av1,
        supports_hevc,
        supports_yuv444,
        fps = args.fps,
        bitrate_kbps = args.bitrate_kbps,
        audio = !args.no_audio,
        ars = !args.no_ars,
        psk_auth = !effective_secret.is_empty(),
        public_relays = resolved_relays.len(),
        host_id = %args.host_id,
        "SilkWarp v5 native host ready; waiting for client handshake"
    );

    let mut pending_handshake: Option<PendingHostHandshake> = None;
    // Hoisted across seamless background Relay->Direct upgrade & reconnect preemptions so we
    // preserve host mute state, active privacy curtain (zero flicker!), active monitor index,
    // display resolution, and SudoVDA virtual display across preemption, while ALWAYS destroying
    // privacy curtain & releasing every resource on any non-resuming exit / failure / panic!
    let mut session_resources_active = false;
    let mut saved_orig_host_muted: Option<bool> = None;
    let mut cur_host_muted = false;
    let mut privacy_curtain = privacy_curtain::PrivacyCurtain::new();
    let mut active_monitor_idx: u8 = args.monitor as u8;
    let cleanup_session_resources =
        |capture: &mut DxgiCapture,
         curtain: &mut privacy_curtain::PrivacyCurtain,
         resources_active: &mut bool,
         orig_muted: &mut Option<bool>,
         cur_muted: &mut bool| {
            // Unconditionally guarantee any active physical-screen privacy curtain is destroyed first!
            curtain.disable();
            privacy_curtain::PrivacyCurtain::emergency_destroy_global();
            // Mandatory display resolution restore BEFORE unplugging virtual display or early return!
            if capture.has_modified_resolution() {
                capture.restore_display_resolution(false);
            }
            if !*resources_active {
                return;
            }
            if let Some(orig) = orig_muted.take() {
                if *cur_muted != orig {
                    let _ = set_host_master_mute(orig);
                }
            }
            *cur_muted = false;
            #[cfg(windows)]
            set_display_awake_guard(false);
            capture.release_virtual_display();
            *resources_active = false;
        };
    let shared_relay_cfg: Arc<std::sync::RwLock<Option<Arc<HostRelayConfig>>>> =
        Arc::new(std::sync::RwLock::new(relay_cfg.clone().map(Arc::new)));

    let mut idle_restore_retries: u32 = 0;
    loop {
        if worker_stop.load(Ordering::Relaxed) {
            cleanup_session_resources(
                &mut capture,
                &mut privacy_curtain,
                &mut session_resources_active,
                &mut saved_orig_host_muted,
                &mut cur_host_muted,
            );
            tracing::info!("Stop requested while idle; exiting host cleanly");
            break;
        }
        // Auto-retry any deferred display resolution restore once back on the Default desktop
        // (e.g. previous client disconnected while host was locked or on UAC Secure Desktop).
        if !session_resources_active && capture.has_modified_resolution() {
            if capture.restore_display_resolution(false) {
                idle_restore_retries = 0;
                tracing::info!("Automatically restored deferred host display resolution while idle");
            } else {
                idle_restore_retries = idle_restore_retries.saturating_add(1);
            }
        } else {
            idle_restore_retries = 0;
        }
        // Refresh capture dimensions while idle if display topology / UU 超级屏 changed before client dial
        // (skip during seamless preemption so active monitor / resolution stays untouched!)
        if !session_resources_active {
            capture.refresh_for_new_session(args.monitor);
        }
        let (cur_w, cur_h) = capture.dimensions();
        width = cur_w;
        height = cur_h;

        let session = if let Some(pending) = pending_handshake.take() {
            match complete_pending_host_handshake_with_capabilities(
                socket.clone(),
                pending,
                &effective_secret,
                host_caps,
                width as u16,
                height as u16,
                sw_proto::clamp_target_fps(args.fps),
                args.bitrate_kbps,
            )
            .await
            {
                Ok(s) => Arc::new(s),
                Err(err) => {
                    tracing::warn!(%err, "Failed to complete preempted reconnect handshake; releasing session resources and returning to accept loop");
                    cleanup_session_resources(
                        &mut capture,
                        &mut privacy_curtain,
                        &mut session_resources_active,
                        &mut saved_orig_host_muted,
                        &mut cur_host_muted,
                    );
                    continue;
                }
            }
        } else {
            let accept_fut = accept_client_dual_stack(
                socket.clone(),
                companion_v6_sock.clone(),
                relay_cfg.as_ref(),
                &effective_secret,
                host_caps,
                width as u16,
                height as u16,
                sw_proto::clamp_target_fps(args.fps),
                args.bitrate_kbps,
            );
            let stop_watch = async {
                loop {
                    if worker_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            };
            let pending_idle_restore =
                !session_resources_active && capture.has_modified_resolution();
            let idle_restore_delay = if idle_restore_retries <= 1 {
                Duration::from_secs(1)
            } else {
                Duration::from_secs(4)
            };
            let idle_restore_watch = async move {
                if !pending_idle_restore {
                    std::future::pending::<()>().await;
                }
                loop {
                    tokio::time::sleep(idle_restore_delay).await;
                    let on_default = sw_capture_win::desktop::current_input_desktop_name()
                        .as_deref()
                        .is_some_and(|name| !sw_capture_win::desktop::is_secure_desktop_name(name));
                    if on_default {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = stop_watch => {
                    tracing::info!("Stop requested during accept wait; exiting host cleanly");
                    break;
                }
                _ = idle_restore_watch => {
                    continue;
                }
                res = accept_fut => match res {
                    Ok(s) => Arc::new(s),
                    Err(err) => {
                        tracing::warn!(%err, "Transient accept error; retrying accept loop");
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        continue;
                    }
                }
            }
        };

        let neg = session.negotiated.clone();
        // Capture pre-session mute state & monitor index ONCE when transitioning idle -> active
        // (never overwrite across instant reconnect / direct-upgrade preemptions so privacy curtain,
        // host mute, active monitor, and virtual display stay 100% intact with zero flicker!).
        let is_fresh_session = !session_resources_active;
        if is_fresh_session {
            if capture.has_modified_resolution() {
                let _ = capture.restore_display_resolution(false);
            }
            saved_orig_host_muted = get_host_master_mute().ok();
            cur_host_muted = saved_orig_host_muted.unwrap_or(false);
            active_monitor_idx = args.monitor as u8;
            session_resources_active = true;
        }
        // Wake sleeping display / recover headless 0-monitor host (e.g. closed lid or UU 超级屏 detached)
        // immediately upon client connection, plugging in a session-scoped SudoVDA virtual display if needed!
        #[cfg(windows)]
        {
            set_display_awake_guard(true);
            // CRITICAL: NEVER broadcast SC_MONITORPOWER when SudoVDA is already active across a
            // preempted reconnect (causes DWM DXGI_ERROR_ACCESS_LOST!).
            if !capture.virtual_display_active() {
                wake_remote_display(!args.no_input_inject);
            }
        }
        capture.ensure_live_display_for_session(
            u32::from(active_monitor_idx),
            width,
            height,
            neg.target_fps,
        );
        #[cfg(windows)]
        if capture.virtual_display_active() {
            // Never broadcast SC_MONITORPOWER after attaching SudoVDA (causes DWM DXGI_ERROR_ACCESS_LOST!);
            // only nudge DWM repaint cleanly.
            nudge_desktop_repaint(!args.no_input_inject);
        }
        let (nw, nh) = capture.dimensions();
        width = nw;
        height = nh;
        #[cfg(windows)]
        {
            capture.reset_cursor_for_new_session();
            sync_active_monitor_rect(capture.active_monitor_rect());
            INPUT_FAIL_COUNT.store(0, Ordering::Relaxed);
            INPUT_LAST_ERR.store(0, Ordering::Relaxed);
        }
        let mut encoder_dev_gen = capture.device_generation();
        let mut last_backend_name = capture.backend_name;

        tracing::info!(
            peer = %session.peer_addr(),
            route = session.route_mode().label(),
            codec = neg.preferred_codec.name(),
            prefer_yuv444 = neg.prefer_yuv444,
            width,
            height,
            backend = capture.backend_name,
            virtual_display = capture.virtual_display_active(),
            fps = neg.target_fps,
            bitrate_kbps = neg.target_bitrate_kbps,
            cursor_channel = neg.supports_independent_cursor,
            "Client connected via 1-RTT X25519 AEAD handshake"
        );

        // Only apply `--mute-host` on a fresh idle -> active session; never re-mute across
        // mid-session reconnect / Relay -> Direct preemptions if the user manually unmuted!
        if should_apply_initial_host_mute(is_fresh_session, args.mute_host, cur_host_muted)
            && set_host_master_mute(true).is_ok()
        {
            cur_host_muted = true;
        }

        // Send initial host display list for multi-monitor switcher on Win/macOS/Android/HarmonyOS
        let mut displays = capture.list_displays();
        #[cfg(windows)]
        decorate_displays_with_input_status(&mut displays);
        #[cfg(windows)]
        let mut last_input_status_tag = current_input_status_tag();
        #[cfg(windows)]
        let mut last_input_status_check = Instant::now();
        {
            let pkt = DisplayListPacket {
                active_index: active_monitor_idx,
                displays: displays.clone(),
            };
            let mut dl_buf = Vec::new();
            pkt.encode(&mut dl_buf);
            let _ = session.send_packet(PacketKind::DisplayList, 0, &dl_buf).await;
        }

        // Spawn low-latency 48kHz WASAPI loopback audio streaming worker
        let audio_stop = Arc::new(AtomicBool::new(false));
        let audio_task = if !args.no_audio {
            let stop_flag = audio_stop.clone();
            let audio_session = session.clone();
            let rt_handle = tokio::runtime::Handle::current();
            Some(std::thread::spawn(move || {
                let Ok(mut cap) = WasapiLoopbackCapture::new() else {
                    tracing::warn!("WASAPI loopback audio unavailable; continuing video-only");
                    return;
                };
                tracing::info!("WASAPI 48kHz stereo IMA-ADPCM loopback streaming active");
                let mut pkt_buf = Vec::with_capacity(600);
                while !stop_flag.load(Ordering::Relaxed) {
                    if let Ok(pkts) = cap.poll_packets() {
                        for pkt in pkts {
                            pkt_buf.clear();
                            pkt.encode(&mut pkt_buf);
                            let _ = rt_handle.block_on(
                                audio_session.send_packet(PacketKind::AudioFrame, 0, &pkt_buf),
                            );
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }))
        } else {
            None
        };

        // Strictly respect the negotiated bitrate ceiling, while allowing ABR to dip down to 800 kbps
        // during severe Wi-Fi/ISP fluctuations so video stays smooth instead of saturating queues & freezing!
        let ceiling_kbps = if session.route_mode() == sw_transport::RouteMode::PublicRelay {
            neg.target_bitrate_kbps.clamp(1_500, 25_000)
        } else {
            neg.target_bitrate_kbps.clamp(1_500, 45_000)
        };
        // Gentle slow-start initial bitrate prevents frame #1 from instantly saturating a weak WAN/VPN
        // tunnel with a giant 20-45 Mbps IDR burst; ABR ramps smoothly up to `ceiling_kbps` in ~1.5-2.5s!
        let initial_bitrate_kbps = match session.route_mode() {
            sw_transport::RouteMode::PublicRelay => ceiling_kbps.min(6_000),
            sw_transport::RouteMode::PublicP2P => ceiling_kbps.min(10_000),
            sw_transport::RouteMode::DirectLan => ceiling_kbps.min(14_000),
        };

        let mut session_prefer_yuv444 = neg.prefer_yuv444;
        let init_codec_candidates: &[VideoCodec] = match neg.preferred_codec {
            VideoCodec::Av1 => &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
            VideoCodec::Hevc => &[VideoCodec::Hevc, VideoCodec::H264],
            VideoCodec::H264 => &[VideoCodec::H264],
        };
        let mut enc_init_res: Option<MfHardwareEncoder> = None;
        let mut last_enc_err: Option<anyhow::Error> = None;
        for &cand in init_codec_candidates {
            match MfHardwareEncoder::new_scaled_with_chroma(
                capture.device().clone(),
                capture.context().clone(),
                cand,
                width,
                height,
                width,
                height,
                u32::from(neg.target_fps.max(1)),
                initial_bitrate_kbps.max(800),
                session_prefer_yuv444,
            ) {
                Ok(enc) => {
                    if cand != neg.preferred_codec {
                        tracing::warn!(
                            requested = neg.preferred_codec.name(),
                            fallback = cand.name(),
                            "Session encoder seamlessly downgraded to fallback hardware codec"
                        );
                    }
                    enc_init_res = Some(enc);
                    break;
                }
                Err(err) => {
                    last_enc_err = Some(err);
                }
            }
        }
        let mut encoder = match enc_init_res {
            Some(enc) => enc,
            None => {
                let err = last_enc_err
                    .unwrap_or_else(|| anyhow::anyhow!("hardware encoder init failed"));
                tracing::error!(%err, "Failed to initialize encoder for session; returning to accept loop");
                audio_stop.store(true, Ordering::Relaxed);
                if let Some(t) = audio_task {
                    let _ = t.join();
                }
                cleanup_session_resources(
                    &mut capture,
                    &mut privacy_curtain,
                    &mut session_resources_active,
                    &mut saved_orig_host_muted,
                    &mut cur_host_muted,
                );
                if args.oneshot {
                    return Err(err);
                }
                continue;
            }
        };
        let session_codec = encoder.codec;
        session_prefer_yuv444 = encoder.is_yuv444();

        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: ceiling_kbps,
            initial_bitrate_kbps,
            ..Default::default()
        });
        if session.route_mode() == sw_transport::RouteMode::PublicRelay {
            // Keep >=14% striped XOR FEC floor on public relay so single/double packet jitter recovers in 0ms!
            abr.set_baseline_fec_permille(140);
        }

        let mut session_ars_enabled = !args.no_ars;
        let mut active_ars_scale = ResolutionScale::Full;
        let mut last_ars_switch_at: Option<Instant> = None;
        let mut manual_gpu_scale_override: Option<(u32, u32)> = None;

        let shared_rtt_ms = Arc::new(AtomicU32::new(20));
        let shared_video_congested = Arc::new(AtomicBool::new(false));
        let (ft_tx, ft_rx) = mpsc::channel::<HostFileTransferCmd>(256);
        let ft_task = tokio::spawn(file_receiver::run_host_file_transfer_task(
            ft_rx,
            session.clone(),
            args.service_worker,
            shared_rtt_ms.clone(),
            shared_video_congested.clone(),
        ));

        // Bidirectional voice playback worker: strictly isolated from rx_task via bounded
        // sync_channel(16) + non-blocking try_send so voice traffic NEVER stalls input or video!
        // Lazily opens WASAPI output device only when the client actually unmutes & sends audio,
        // and 100% releases the device when `mic_tx` drops on session end.
        let (mic_tx, mic_rx) = std::sync::mpsc::sync_channel::<AudioFramePacket>(16);
        let mic_device_sel = args.mic_device.clone();
        let mic_player_task = std::thread::spawn(move || {
            let mut player: Option<WasapiAudioPlayer> = None;
            let mut last_init_fail: Option<Instant> = None;
            while let Ok(apkt) = mic_rx.recv() {
                if player.is_none()
                    && last_init_fail.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
                {
                    let dev_id =
                        resolve_mic_output_device_id(&mic_device_sel, &list_audio_output_devices());
                    match WasapiAudioPlayer::new_for_device(dev_id.as_deref(), 100) {
                        Ok(p) => {
                            tracing::info!(
                                device = p.device_name(),
                                "Bidirectional client voice playback initialized on host"
                            );
                            player = Some(p);
                            last_init_fail = None;
                        }
                        Err(err) => {
                            tracing::debug!(
                                %err,
                                selector = %mic_device_sel,
                                "Host WASAPI render device unavailable for incoming client voice; retrying in 5s"
                            );
                            last_init_fail = Some(Instant::now());
                        }
                    }
                }
                if let Some(p) = player.as_mut() {
                    if let Err(err) = p.play_packet(&apkt) {
                        tracing::debug!(%err, "Host voice playback error; resetting WASAPI player");
                        player = None;
                        last_init_fail = Some(Instant::now());
                    }
                }
            }
            drop(player);
        });

        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<HostControlMsg>(512);
        let rx_session = session.clone();
        let rx_relay_cfg = shared_relay_cfg.clone();
        let rx_companion_sock = if session.peer_addr().is_ipv6() {
            Some(socket.clone())
        } else {
            companion_v6_sock.clone()
        };
        let rx_no_input_inject = args.no_input_inject;
        let rx_ft_tx = ft_tx.clone();
        let rx_mic_tx = mic_tx.clone();
        let nack_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_NACK_TASKS));
        let rx_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                let relay_snap = rx_relay_cfg.read().ok().and_then(|g| g.clone());
                match tokio::time::timeout(
                    HOST_RX_IDLE_TIMEOUT,
                    rx_session.recv_packet_host_dual_stack(
                        &mut buf,
                        relay_snap.as_deref(),
                        rx_companion_sock.as_ref(),
                    ),
                )
                .await
                {
                    Ok(Ok(HostRecvEvent::NewHandshake(pending))) => {
                        let _ = ctrl_tx.send(HostControlMsg::Preempted(pending)).await;
                        break;
                    }
                    Ok(Ok(HostRecvEvent::Packet(hdr, body))) => match hdr.kind {
                        PacketKind::Nack => {
                            // Non-blocking Semaphore(2) async NACK dispatch so paced shard retransmits
                            // NEVER stall Ping/Pong or <0.1ms mouse/keyboard InputEvent injection!
                            if let Ok(nack) = NackPacket::decode(&body) {
                                let _ = spawn_nack_retransmit(rx_session.clone(), &nack_sem, nack);
                            }
                        }
                        PacketKind::MicAudioFrame => {
                            // Strictly non-blocking try_send into bounded queue (16): drops excess voice
                            // packets instead of ever blocking input injection, NACKs, or video!
                            if let Ok(apkt) = AudioFramePacket::decode(&body) {
                                let _ = rx_mic_tx.try_send(apkt);
                            }
                        }
                        PacketKind::FeedbackReport => {
                            if let Ok(fb) = FeedbackReport::decode(&body) {
                                let _ = ctrl_tx.try_send(HostControlMsg::Feedback(fb));
                            }
                        }
                        PacketKind::ControlReconfig => {
                            if let Ok(rc) = ControlReconfig::decode(&body) {
                                let _ = ctrl_tx.try_send(HostControlMsg::Reconfig(rc));
                            }
                        }
                        PacketKind::InputEvent => {
                            // Inject mouse & keyboard IMMEDIATELY on rx_task (<0.1ms!) so video capture/encode/pacing
                            // can NEVER delay, queue-drop, or stall right-clicks or pointer movement!
                            if !rx_no_input_inject {
                                if let Ok(ev) = InputEvent::decode(&body) {
                                    #[cfg(windows)]
                                    inject_win_input(ev);
                                }
                            }
                        }
                        PacketKind::TouchEvent => {
                            if !rx_no_input_inject {
                                if let Ok(te) = TouchEvent::decode(&body) {
                                    #[cfg(windows)]
                                    inject_touch_as_mouse(te);
                                }
                            }
                        }
                        PacketKind::ClipboardText => {
                            if let Ok(cp) = ClipboardTextPacket::decode(&body) {
                                let _ = ctrl_tx.try_send(HostControlMsg::Clipboard(cp));
                            }
                        }
                        PacketKind::ClipboardImage => {
                            if let Ok(chunk) = ClipboardImageChunk::decode(&body) {
                                let _ = ctrl_tx.try_send(HostControlMsg::ClipboardImage(chunk));
                            }
                        }
                        PacketKind::SystemAction => {
                            if let Some(&code) = body.first() {
                                if let Ok(act) = RemoteSystemAction::from_u8(code) {
                                    let _ = ctrl_tx.try_send(HostControlMsg::SystemAction(act));
                                }
                            }
                        }
                        PacketKind::FileTransfer => {
                            // Non-blocking try_send isolates disk I/O completely from the <0.1ms input/NACK hot path!
                            if let Ok(fp) = FileTransferPacket::decode(&body) {
                                let _ = rx_ft_tx.try_send(HostFileTransferCmd::IncomingPacket(fp));
                            }
                        }
                        PacketKind::Ping => {
                            let _ = rx_session.send_packet(PacketKind::Pong, 0, &body).await;
                        }
                        PacketKind::Disconnect => {
                            let _ = ctrl_tx.send(HostControlMsg::Disconnected).await;
                            break;
                        }
                        _ => {}
                    },
                    Ok(Err(_)) | Err(_) => {
                        let _ = ctrl_tx.send(HostControlMsg::Disconnected).await;
                        break;
                    }
                }
            }
        });

        let mut cursor_cache = CursorShapeCache::new(64);
        let mut last_cursor_shape_payload: Option<Vec<u8>> = None;
        let mut clipboard_sync = ClipboardSync::new();
        let mut clip_img_asm = ClipboardImageAssembler::new();
        let mut clip_img_tx = ClipboardImageTxQueue::new();
        let mut clip_img_buf = Vec::with_capacity(1100);
        let mut last_clipboard_poll = Instant::now();
        let mut active_target_fps: u16 = sw_proto::clamp_target_fps(neg.target_fps);
        let mut frame_interval = Duration::from_micros(1_000_000 / u64::from(active_target_fps));
        let mut frame_id: u32 = 1;
        let mut next_force_idr = true;
        let mut last_idr_at: Option<Instant> = None;
        let mut disconnect = false;
        let mut last_encode_at = Instant::now();
        let mut last_relay_keepalive = Instant::now();
        let mut last_relay_dns_refresh = Instant::now();
        let mut active_relay_addrs: Vec<SocketAddr> = relay_cfg
            .as_ref()
            .map(|c| c.relay_addrs.clone())
            .unwrap_or_default();
        let mut reg_buf = Vec::with_capacity(32);
        let mut cursor_state_buf = Vec::with_capacity(16);
        let mut last_display_keepawake = Instant::now();
        let mut last_black_wake: Option<Instant> = None;
        let mut consecutive_encode_errors: u32 = 0;
        let local_port = socket.local_addr().map(|a| a.port()).unwrap_or(19850);

        while !disconnect {
            if worker_stop.load(Ordering::Relaxed) {
                break;
            }
            #[cfg(windows)]
            if last_display_keepawake.elapsed() >= Duration::from_secs(20) {
                last_display_keepawake = Instant::now();
                set_display_awake_guard(true);
            }
            #[cfg(windows)]
            if last_input_status_check.elapsed() >= Duration::from_millis(500) {
                last_input_status_check = Instant::now();
                let cur_tag = current_input_status_tag();
                if cur_tag != last_input_status_tag {
                    last_input_status_tag = cur_tag;
                    displays = capture.list_displays();
                    decorate_displays_with_input_status(&mut displays);
                    let pkt = DisplayListPacket {
                        active_index: active_monitor_idx,
                        displays: displays.clone(),
                    };
                    let mut dl_buf = Vec::new();
                    pkt.encode(&mut dl_buf);
                    let _ = session.send_packet(PacketKind::DisplayList, 0, &dl_buf).await;
                }
            }
            if last_clipboard_poll.elapsed() >= Duration::from_millis(450) {
                last_clipboard_poll = Instant::now();
                clip_img_asm.gc_expired(Instant::now());
                if let Some(payload) = clipboard_sync.poll_local_payload() {
                    match payload {
                        ClipboardPayload::Text(cp) => {
                            let mut cp_buf = Vec::with_capacity(cp.text.len() + 12);
                            cp.encode(&mut cp_buf);
                            let _ = session
                                .send_packet(PacketKind::ClipboardText, 0, &cp_buf)
                                .await;
                        }
                        ClipboardPayload::Image {
                            image_id,
                            png_bytes,
                            ..
                        } => {
                            let chunks = clip_img_tx.enqueue(image_id, &png_bytes);
                            tracing::info!(
                                image_id,
                                bytes = png_bytes.len(),
                                chunks,
                                "Queued local host clipboard PNG image for paced sync"
                            );
                        }
                    }
                }
            }
            // Non-blocking route- & congestion-aware paced outbound clipboard image chunks (never stalls video/input!)
            if !clip_img_tx.is_empty() {
                let video_congested = shared_video_congested.load(Ordering::Relaxed);
                for chunk in clip_img_tx.drain_paced_for_route(
                    Instant::now(),
                    session.route_mode(),
                    video_congested,
                ) {
                    clip_img_buf.clear();
                    chunk.encode(&mut clip_img_buf);
                    let _ = session
                        .send_packet(PacketKind::ClipboardImage, 0, &clip_img_buf)
                        .await;
                }
            }
            if let Some(cfg) = relay_cfg.as_ref() {
                if !cfg.relay_hostnames.is_empty()
                    && last_relay_dns_refresh.elapsed() >= Duration::from_secs(60)
                {
                    last_relay_dns_refresh = Instant::now();
                    let fresh = resolve_ipv4_endpoints(&cfg.relay_hostnames).await;
                    if !fresh.is_empty() {
                        active_relay_addrs = fresh.clone();
                        if let Ok(mut guard) = shared_relay_cfg.write() {
                            *guard = Some(Arc::new(HostRelayConfig {
                                relay_addrs: fresh,
                                relay_hostnames: cfg.relay_hostnames.clone(),
                                host_id: cfg.host_id.clone(),
                                secret: cfg.secret.clone(),
                            }));
                        }
                    }
                }
                if !active_relay_addrs.is_empty()
                    && last_relay_keepalive.elapsed() >= HOST_ACTIVE_RELAY_KEEPALIVE
                {
                    last_relay_keepalive = Instant::now();
                    reg_buf.clear();
                    RelayMessage::HostRegister {
                        host_id_hash: hash_host_id(&cfg.host_id),
                        auth_hash: hash_auth_secret(&cfg.secret),
                        local_port,
                    }
                    .encode(&mut reg_buf);
                    for &r_addr in &active_relay_addrs {
                        let _ = socket.send_to(&reg_buf, r_addr).await;
                    }
                }
            }
            while let Ok(msg) = ctrl_rx.try_recv() {
                match msg {
                    HostControlMsg::Feedback(fb) => {
                        let rtt_ms = (fb.rtt_us / 1000).max(4);
                        // High-RTT Mesh/VPN or WAN links need stronger baseline FEC so 2-4 shard burst
                        // drops heal in 0ms via XOR parity instead of waiting a full 200-300ms NACK RTT!
                        let baseline_fec = if rtt_ms >= 150 {
                            160
                        } else if rtt_ms >= 60
                            || session.route_mode() == sw_transport::RouteMode::PublicRelay
                        {
                            140
                        } else {
                            80
                        };
                        abr.set_baseline_fec_permille(baseline_fec);
                        let decision = abr.on_feedback(&fb);
                        shared_rtt_ms.store(rtt_ms, Ordering::Relaxed);
                        session.set_estimated_rtt_ms(rtt_ms);
                        shared_video_congested.store(
                            decision.state == CongestionState::Overusing
                                || (fb.rx_bitrate_kbps > 0 && fb.rx_bitrate_kbps < 2_500),
                            Ordering::Relaxed,
                        );
                        let mut rebuilt_for_ars = false;
                        if manual_gpu_scale_override.is_none() {
                            if let Some(desired_scale) = should_trigger_ars_switch(
                                session_ars_enabled,
                                active_ars_scale,
                                decision.recommended_scale,
                                elapsed_since_or_ready(last_ars_switch_at),
                            ) {
                                let (enc_w, enc_h) = desired_scale.scale_dimensions(width, height);
                                if (enc_w, enc_h) == encoder.encoded_dimensions() {
                                    active_ars_scale = desired_scale;
                                    last_ars_switch_at = Some(Instant::now());
                                } else {
                                    // CRITICAL: keep `width`/`height` as capture source size and NEVER
                                    // touch `ACTIVE_MON_*` physical rect so mouse clicks stay pixel-exact!
                                    match MfHardwareEncoder::new_scaled_with_chroma(
                                        capture.device().clone(),
                                        capture.context().clone(),
                                        session_codec,
                                        width,
                                        height,
                                        enc_w,
                                        enc_h,
                                        u32::from(active_target_fps),
                                        decision.target_bitrate_kbps.max(800),
                                        session_prefer_yuv444,
                                    ) {
                                        Ok(rebuilt) => {
                                            tracing::info!(
                                                src_w = width,
                                                src_h = height,
                                                enc_w,
                                                enc_h,
                                                old_scale = active_ars_scale.percent(),
                                                new_scale = desired_scale.percent(),
                                                bitrate_kbps = decision.target_bitrate_kbps,
                                                "ARS dynamic resolution switch applied (zero-copy GPU scale)"
                                            );
                                            encoder = rebuilt;
                                            active_ars_scale = desired_scale;
                                            last_ars_switch_at = Some(Instant::now());
                                            consecutive_encode_errors = 0;
                                            next_force_idr = true;
                                            last_idr_at = None;
                                            rebuilt_for_ars = true;
                                        }
                                        Err(err) => {
                                            tracing::warn!(
                                                %err,
                                                enc_w,
                                                enc_h,
                                                "ARS encoder rebuild failed; keeping current scale"
                                            );
                                            last_ars_switch_at = Some(Instant::now());
                                        }
                                    }
                                }
                            }
                        }
                        if !rebuilt_for_ars && decision.should_reconfigure_encoder {
                            let ok = encoder.set_bitrate_kbps(decision.target_bitrate_kbps);
                            tracing::info!(
                                bitrate_kbps = decision.target_bitrate_kbps,
                                fec_permille = decision.fec_ratio_permille,
                                state = ?decision.state,
                                scale_pct = active_ars_scale.percent(),
                                applied_live = ok,
                                "GCC-ABR live bitrate adjustment (zero restart)"
                            );
                        }
                        if decision.force_keyframe {
                            next_force_idr = true;
                        }
                    }
                    HostControlMsg::Reconfig(rc) => {
                        if rc.target_fps > 0 {
                            let req_fps = sw_proto::clamp_target_fps(rc.target_fps)
                                .min(sw_proto::clamp_target_fps(args.fps));
                            if req_fps != active_target_fps {
                                let (enc_w, enc_h) = resolve_recovery_encode_dims(
                                    manual_gpu_scale_override,
                                    active_ars_scale,
                                    width,
                                    height,
                                );
                                match MfHardwareEncoder::new_scaled_with_chroma(
                                    capture.device().clone(),
                                    capture.context().clone(),
                                    session_codec,
                                    width,
                                    height,
                                    enc_w,
                                    enc_h,
                                    u32::from(req_fps),
                                    abr.current_bitrate_kbps().max(800),
                                    session_prefer_yuv444,
                                ) {
                                    Ok(rebuilt) => {
                                        encoder = rebuilt;
                                        active_target_fps = req_fps;
                                        frame_interval = Duration::from_micros(
                                            1_000_000 / u64::from(active_target_fps),
                                        );
                                        consecutive_encode_errors = 0;
                                        next_force_idr = true;
                                        last_idr_at = None;
                                        tracing::info!(
                                            target_fps = active_target_fps,
                                            enc_w,
                                            enc_h,
                                            "Client requested live target_fps reconfigure; rebuilt hardware encoder"
                                        );
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            %err,
                                            req_fps,
                                            "Failed to rebuild encoder for live target_fps change; keeping current fps"
                                        );
                                    }
                                }
                            }
                        }
                        if rc.target_bitrate_kbps > 0 {
                            let d = abr.set_user_target_bitrate(rc.target_bitrate_kbps);
                            // When user explicitly raises bitrate >= 3500 kbps, bypass 6s cooldown and snap back to Full!
                            if manual_gpu_scale_override.is_none()
                                && d.recommended_scale == ResolutionScale::Full
                                && active_ars_scale != ResolutionScale::Full
                            {
                                match MfHardwareEncoder::new_scaled_with_chroma(
                                    capture.device().clone(),
                                    capture.context().clone(),
                                    session_codec,
                                    width,
                                    height,
                                    width,
                                    height,
                                    u32::from(active_target_fps),
                                    d.target_bitrate_kbps.max(800),
                                    session_prefer_yuv444,
                                ) {
                                    Ok(rebuilt) => {
                                        encoder = rebuilt;
                                        active_ars_scale = ResolutionScale::Full;
                                        last_ars_switch_at = Some(Instant::now());
                                        consecutive_encode_errors = 0;
                                        next_force_idr = true;
                                        last_idr_at = None;
                                        tracing::info!(
                                            target_bitrate_kbps = d.target_bitrate_kbps,
                                            width,
                                            height,
                                            "Client raised bitrate; restored native resolution immediately"
                                        );
                                    }
                                    Err(err) => {
                                        tracing::warn!(%err, "Failed to restore native resolution on user bitrate increase");
                                        let _ = encoder.set_bitrate_kbps(d.target_bitrate_kbps);
                                    }
                                }
                            } else {
                                let ok = encoder.set_bitrate_kbps(d.target_bitrate_kbps);
                                tracing::info!(
                                    target_bitrate_kbps = d.target_bitrate_kbps,
                                    applied_live = ok,
                                    "Client requested live bitrate reconfigure (zero restart)"
                                );
                            }
                        }
                        if rc.host_mute_mode == 1 {
                            cur_host_muted = false;
                            let _ = set_host_master_mute(false);
                        } else if rc.host_mute_mode == 2 {
                            cur_host_muted = true;
                            let _ = set_host_master_mute(true);
                        }
                        if rc.monitor_index != 0xFF
                            && rc.monitor_index != active_monitor_idx
                            && capture.switch_monitor(u32::from(rc.monitor_index)).unwrap_or(false)
                        {
                            manual_gpu_scale_override = None;
                            active_monitor_idx = rc.monitor_index;
                            let rebuilt_ok = rebuild_encoder_native_and_sync_displays(
                                &capture,
                                &session,
                                session_codec,
                                active_target_fps,
                                active_monitor_idx,
                                session_prefer_yuv444,
                                &mut abr,
                                &mut encoder,
                                &mut width,
                                &mut height,
                                &mut active_ars_scale,
                                &mut last_ars_switch_at,
                                &mut encoder_dev_gen,
                                &mut last_backend_name,
                                &mut consecutive_encode_errors,
                                &mut next_force_idr,
                                &mut last_idr_at,
                                &mut displays,
                                "monitor_select",
                            )
                            .await;
                            privacy_curtain.refresh_geometry();
                            tracing::info!(
                                monitor = active_monitor_idx,
                                rebuilt_ok,
                                "Switched active host monitor live"
                            );
                        }
                        let res_req = rc.resolution_request();
                        match res_req {
                            ResolutionRequest::Unchanged => {}
                            ResolutionRequest::RestoreOriginal => {
                                manual_gpu_scale_override = None;
                                let restored_os = capture.restore_display_resolution(true);
                                if restored_os
                                    || encoder.encoded_dimensions() != capture.dimensions()
                                    || capture.device_generation() != encoder_dev_gen
                                {
                                    let rebuilt_ok = rebuild_encoder_native_and_sync_displays(
                                        &capture,
                                        &session,
                                        session_codec,
                                        active_target_fps,
                                        active_monitor_idx,
                                        session_prefer_yuv444,
                                        &mut abr,
                                        &mut encoder,
                                        &mut width,
                                        &mut height,
                                        &mut active_ars_scale,
                                        &mut last_ars_switch_at,
                                        &mut encoder_dev_gen,
                                        &mut last_backend_name,
                                        &mut consecutive_encode_errors,
                                        &mut next_force_idr,
                                        &mut last_idr_at,
                                        &mut displays,
                                        "resolution_restore",
                                    )
                                    .await;
                                    privacy_curtain.refresh_geometry();
                                    tracing::info!(
                                        restored_os,
                                        width,
                                        height,
                                        rebuilt_ok,
                                        "Restored original host display resolution"
                                    );
                                } else {
                                    displays = capture.list_displays();
                                    #[cfg(windows)]
                                    decorate_displays_with_input_status(&mut displays);
                                    send_display_list(&session, active_monitor_idx, &displays)
                                        .await;
                                    next_force_idr = true;
                                }
                            }
                            ResolutionRequest::Set {
                                width: tw,
                                height: th,
                            } => {
                                manual_gpu_scale_override = None;
                                let req_w = u32::from(tw);
                                let req_h = u32::from(th);
                                match capture.set_display_resolution(req_w, req_h) {
                                    ResolutionSwitchOutcome::AppliedOsMode {
                                        width: mw,
                                        height: mh,
                                        refresh_hz,
                                        tier,
                                    } => {
                                        let rebuilt_ok = rebuild_encoder_native_and_sync_displays(
                                            &capture,
                                            &session,
                                            session_codec,
                                            active_target_fps,
                                            active_monitor_idx,
                                            session_prefer_yuv444,
                                            &mut abr,
                                            &mut encoder,
                                            &mut width,
                                            &mut height,
                                            &mut active_ars_scale,
                                            &mut last_ars_switch_at,
                                            &mut encoder_dev_gen,
                                            &mut last_backend_name,
                                            &mut consecutive_encode_errors,
                                            &mut next_force_idr,
                                            &mut last_idr_at,
                                            &mut displays,
                                            "resolution_switch",
                                        )
                                        .await;
                                        if !rebuilt_ok {
                                            tracing::warn!(
                                                req_w,
                                                req_h,
                                                applied_w = mw,
                                                applied_h = mh,
                                                "Hardware encoder rebuild failed after OS resolution switch; rolling back to original display resolution immediately"
                                            );
                                            let _ = capture.restore_display_resolution(true);
                                            let rollback_ok =
                                                rebuild_encoder_native_and_sync_displays(
                                                    &capture,
                                                    &session,
                                                    session_codec,
                                                    active_target_fps,
                                                    active_monitor_idx,
                                                    session_prefer_yuv444,
                                                    &mut abr,
                                                    &mut encoder,
                                                    &mut width,
                                                    &mut height,
                                                    &mut active_ars_scale,
                                                    &mut last_ars_switch_at,
                                                    &mut encoder_dev_gen,
                                                    &mut last_backend_name,
                                                    &mut consecutive_encode_errors,
                                                    &mut next_force_idr,
                                                    &mut last_idr_at,
                                                    &mut displays,
                                                    "resolution_switch_rollback",
                                                )
                                                .await;
                                            privacy_curtain.refresh_geometry();
                                            tracing::warn!(
                                                rollback_ok,
                                                width,
                                                height,
                                                "Rolled back host display resolution after encoder rebuild failure"
                                            );
                                        } else {
                                            privacy_curtain.refresh_geometry();
                                            tracing::info!(
                                                req_w,
                                                req_h,
                                                applied_w = mw,
                                                applied_h = mh,
                                                refresh_hz,
                                                ?tier,
                                                rebuilt_ok,
                                                "Switched remote display resolution live (session temporary)"
                                            );
                                        }
                                    }
                                    ResolutionSwitchOutcome::AlreadyAtTarget { .. } => {
                                        if active_ars_scale != ResolutionScale::Full
                                            || encoder.encoded_dimensions() != capture.dimensions()
                                        {
                                            let _ = rebuild_encoder_native_and_sync_displays(
                                                &capture,
                                                &session,
                                                session_codec,
                                                active_target_fps,
                                                active_monitor_idx,
                                                session_prefer_yuv444,
                                                &mut abr,
                                                &mut encoder,
                                                &mut width,
                                                &mut height,
                                                &mut active_ars_scale,
                                                &mut last_ars_switch_at,
                                                &mut encoder_dev_gen,
                                                &mut last_backend_name,
                                                &mut consecutive_encode_errors,
                                                &mut next_force_idr,
                                                &mut last_idr_at,
                                                &mut displays,
                                                "resolution_already_at_target",
                                            )
                                            .await;
                                        } else {
                                            displays = capture.list_displays();
                                            #[cfg(windows)]
                                            decorate_displays_with_input_status(&mut displays);
                                            send_display_list(
                                                &session,
                                                active_monitor_idx,
                                                &displays,
                                            )
                                            .await;
                                            next_force_idr = true;
                                        }
                                    }
                                    outcome @ (ResolutionSwitchOutcome::RejectedSecureDesktop
                                    | ResolutionSwitchOutcome::UnsupportedOrFailed { .. }) => {
                                        let (live_w, live_h) = capture.dimensions();
                                        if req_w <= live_w
                                            && req_h <= live_h
                                            && (req_w, req_h) != (live_w, live_h)
                                        {
                                            let sw = (req_w & !1).clamp(640.min(live_w), live_w);
                                            let sh = (req_h & !1).clamp(480.min(live_h), live_h);
                                            match MfHardwareEncoder::new_scaled_with_chroma(
                                                capture.device().clone(),
                                                capture.context().clone(),
                                                session_codec,
                                                live_w,
                                                live_h,
                                                sw,
                                                sh,
                                                u32::from(active_target_fps),
                                                abr.current_bitrate_kbps().max(800),
                                                session_prefer_yuv444,
                                            ) {
                                                Ok(rebuilt) => {
                                                    tracing::info!(
                                                        ?outcome,
                                                        src_w = live_w,
                                                        src_h = live_h,
                                                        enc_w = sw,
                                                        enc_h = sh,
                                                        "OS resolution switch unavailable; degraded safely to zero-copy GPU scale"
                                                    );
                                                    encoder = rebuilt;
                                                    width = live_w;
                                                    height = live_h;
                                                    #[cfg(windows)]
                                                    sync_active_monitor_rect(
                                                        capture.active_monitor_rect(),
                                                    );
                                                    sync_encoder_topology_tracking(
                                                        &mut encoder_dev_gen,
                                                        &mut last_backend_name,
                                                        capture.device_generation(),
                                                        capture.backend_name,
                                                    );
                                                    manual_gpu_scale_override = Some((sw, sh));
                                                    active_ars_scale = ResolutionScale::Full;
                                                    last_ars_switch_at = Some(Instant::now());
                                                    consecutive_encode_errors = 0;
                                                    next_force_idr = true;
                                                    last_idr_at = None;
                                                }
                                                Err(err) => {
                                                    tracing::warn!(
                                                        %err,
                                                        ?outcome,
                                                        req_w,
                                                        req_h,
                                                        "GPU scale fallback after unsupported OS mode also failed; keeping current resolution"
                                                    );
                                                }
                                            }
                                        } else {
                                            tracing::warn!(
                                                ?outcome,
                                                req_w,
                                                req_h,
                                                width = live_w,
                                                height = live_h,
                                                "Requested resolution unsupported by active display; keeping current resolution"
                                            );
                                        }
                                        displays = capture.list_displays();
                                        #[cfg(windows)]
                                        decorate_displays_with_input_status(&mut displays);
                                        send_display_list(&session, active_monitor_idx, &displays)
                                            .await;
                                    }
                                }
                            }
                        }
                        let ars_req = rc.ars_mode_request();
                        session_ars_enabled =
                            apply_ars_mode_request(args.no_ars, session_ars_enabled, ars_req);
                        if ars_req == ArsModeRequest::ClarityLockNative {
                            abr.reset_resolution_scale();
                            if active_ars_scale != ResolutionScale::Full
                                && manual_gpu_scale_override.is_none()
                            {
                                match MfHardwareEncoder::new_scaled_with_chroma(
                                    capture.device().clone(),
                                    capture.context().clone(),
                                    session_codec,
                                    width,
                                    height,
                                    width,
                                    height,
                                    u32::from(active_target_fps),
                                    abr.current_bitrate_kbps().max(800),
                                    session_prefer_yuv444,
                                ) {
                                    Ok(rebuilt) => {
                                        encoder = rebuilt;
                                        active_ars_scale = ResolutionScale::Full;
                                        last_ars_switch_at = Some(Instant::now());
                                        consecutive_encode_errors = 0;
                                        next_force_idr = true;
                                        last_idr_at = None;
                                        tracing::info!(
                                            width,
                                            height,
                                            "Client locked native clarity (ars_mode=2); restored native 100% resolution immediately"
                                        );
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            %err,
                                            "Failed to rebuild native encoder on clarity-lock request"
                                        );
                                    }
                                }
                            }
                        }
                        let chroma_req = rc.chroma_mode_request();
                        let desired_444 = match chroma_req {
                            ChromaModeRequest::Unchanged => None,
                            ChromaModeRequest::Yuv420 => Some(false),
                            ChromaModeRequest::Yuv444 => Some(true),
                        };
                        if let Some(want_444) = desired_444 {
                            let target_444 = want_444 && host_caps.supports_yuv444;
                            if target_444 != session_prefer_yuv444 || target_444 != encoder.is_yuv444()
                            {
                                session_prefer_yuv444 = target_444;
                                let (enc_w, enc_h) = resolve_recovery_encode_dims(
                                    manual_gpu_scale_override,
                                    active_ars_scale,
                                    width,
                                    height,
                                );
                                match MfHardwareEncoder::new_scaled_with_chroma(
                                    capture.device().clone(),
                                    capture.context().clone(),
                                    session_codec,
                                    width,
                                    height,
                                    enc_w,
                                    enc_h,
                                    u32::from(active_target_fps),
                                    abr.current_bitrate_kbps().max(800),
                                    session_prefer_yuv444,
                                ) {
                                    Ok(rebuilt) => {
                                        let actual_444 = rebuilt.is_yuv444();
                                        encoder = rebuilt;
                                        session_prefer_yuv444 = actual_444;
                                        consecutive_encode_errors = 0;
                                        next_force_idr = true;
                                        last_idr_at = None;
                                        tracing::info!(
                                            requested_444 = want_444,
                                            actual_444,
                                            "Applied live chroma subsampling reconfigure"
                                        );
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            %err,
                                            requested_444 = want_444,
                                            "Failed to rebuild encoder on chroma reconfigure; keeping current stream"
                                        );
                                    }
                                }
                            }
                        }
                        if rc.force_keyframe {
                            next_force_idr = true;
                            // When a PLI arrives mid-stream (not initial startup) without an explicit user bitrate/monitor/resolution/ARS change,
                            // gently pre-trim bitrate & raise FEC so the recovery IDR stays compact and arrives cleanly!
                            if rc.target_bitrate_kbps == 0
                                && !rc.request_cursor_shape
                                && rc.monitor_index == 0xFF
                                && res_req == ResolutionRequest::Unchanged
                                && ars_req == ArsModeRequest::Unchanged
                                && frame_id > 15
                                && (abr.state() == CongestionState::Overusing
                                    || last_idr_at
                                        .is_some_and(|t| t.elapsed() < Duration::from_secs(4)))
                            {
                                let d = abr.on_pli_loss_hint();
                                if d.should_reconfigure_encoder {
                                    let _ = encoder.set_bitrate_kbps(d.target_bitrate_kbps);
                                }
                            }
                        }
                        if rc.request_cursor_shape {
                            if last_cursor_shape_payload.is_none() {
                                if let Some(shape) = capture.extract_current_cursor() {
                                    cursor_cache.insert(shape.clone());
                                    let mut buf = Vec::new();
                                    shape.encode(&mut buf);
                                    last_cursor_shape_payload = Some(buf);
                                }
                            }
                            if let Some(payload) = &last_cursor_shape_payload {
                                let _ = session.send_packet(PacketKind::CursorShape, 0, payload).await;
                            }
                        }
                    }
                    HostControlMsg::Clipboard(cp) => {
                        let applied = clipboard_sync.apply_remote(&cp.text);
                        tracing::info!(
                            seq = cp.seq,
                            bytes = cp.text.len(),
                            applied,
                            "Synced incoming remote clipboard text to host"
                        );
                    }
                    HostControlMsg::ClipboardImage(chunk) => {
                        match clip_img_asm.push_chunk(&chunk) {
                            Ok(Some(img)) => {
                                let applied = clipboard_sync.apply_remote_image(&img.png_bytes);
                                tracing::info!(
                                    image_id = img.image_id,
                                    bytes = img.png_bytes.len(),
                                    applied,
                                    "Synced incoming remote clipboard PNG image to host"
                                );
                            }
                            Ok(None) => {}
                            Err(err) => {
                                tracing::debug!(%err, "Dropped malformed clipboard image chunk");
                            }
                        }
                    }
                    HostControlMsg::SystemAction(act) => {
                        if act == RemoteSystemAction::PullClipboardFiles {
                            let _ = ft_tx.try_send(HostFileTransferCmd::PullClipboardFiles);
                        } else if matches!(
                            act,
                            RemoteSystemAction::TogglePrivacyCurtain
                                | RemoteSystemAction::EnablePrivacyCurtain
                                | RemoteSystemAction::DisablePrivacyCurtain
                        ) {
                            let sec_desktop = host_on_secure_desktop();
                            let res = match act {
                                RemoteSystemAction::TogglePrivacyCurtain => {
                                    privacy_curtain.toggle(capture.backend_name, sec_desktop)
                                }
                                RemoteSystemAction::EnablePrivacyCurtain => privacy_curtain
                                    .enable(capture.backend_name, sec_desktop)
                                    .map(|()| true),
                                RemoteSystemAction::DisablePrivacyCurtain => {
                                    privacy_curtain.disable();
                                    Ok(false)
                                }
                                _ => unreachable!(),
                            };
                            match res {
                                Ok(active) => {
                                    tracing::info!(
                                        active,
                                        backend = capture.backend_name,
                                        "Handled remote privacy curtain action"
                                    );
                                }
                                Err(reason) => {
                                    tracing::warn!(
                                        %reason,
                                        backend = capture.backend_name,
                                        sec_desktop,
                                        "Rejected privacy curtain activation safely"
                                    );
                                }
                            }
                            // Force an immediate frame so the client HUD receives updated PRIVACY_CURTAIN_ACTIVE flag.
                            next_force_idr = true;
                        } else if !args.no_input_inject {
                            if matches!(
                                act,
                                RemoteSystemAction::CtrlAltDel | RemoteSystemAction::LockScreen
                            ) {
                                // Safety invariant: ALWAYS destroy physical-screen curtain BEFORE entering SAS/Lock/Secure Desktop!
                                privacy_curtain.disable();
                            }
                            if act == RemoteSystemAction::SwitchNextMonitor {
                                displays = capture.list_displays();
                                if displays.len() > 1 {
                                    let next_mon = (active_monitor_idx + 1) % (displays.len() as u8);
                                    if capture.switch_monitor(u32::from(next_mon)).unwrap_or(false) {
                                        manual_gpu_scale_override = None;
                                        active_monitor_idx = next_mon;
                                        let rebuilt_ok = rebuild_encoder_native_and_sync_displays(
                                            &capture,
                                            &session,
                                            session_codec,
                                            active_target_fps,
                                            active_monitor_idx,
                                            session_prefer_yuv444,
                                            &mut abr,
                                            &mut encoder,
                                            &mut width,
                                            &mut height,
                                            &mut active_ars_scale,
                                            &mut last_ars_switch_at,
                                            &mut encoder_dev_gen,
                                            &mut last_backend_name,
                                            &mut consecutive_encode_errors,
                                            &mut next_force_idr,
                                            &mut last_idr_at,
                                            &mut displays,
                                            "switch_next_monitor",
                                        )
                                        .await;
                                        privacy_curtain.refresh_geometry();
                                        tracing::info!(
                                            monitor = active_monitor_idx,
                                            rebuilt_ok,
                                            "Switched to next host monitor live"
                                        );
                                    }
                                }
                            } else {
                                #[cfg(windows)]
                                execute_system_action(act, &mut cur_host_muted);
                            }
                        }
                    }
                    HostControlMsg::Preempted(pending) => {
                        tracing::info!(
                            route = pending.route_mode().label(),
                            "Client reconnect handshake arrived during active session; preempting immediately"
                        );
                        pending_handshake = Some(pending);
                        disconnect = true;
                        break;
                    }
                    HostControlMsg::Disconnected => {
                        disconnect = true;
                        break;
                    }
                }
            }
            if disconnect {
                break;
            }

            let effective_frame_interval =
                frame_interval.saturating_mul(abr.recommended_fps_divisor().clamp(1, 2));
            let timeout_ms = effective_frame_interval
                .saturating_sub(last_encode_at.elapsed())
                .as_millis()
                .clamp(1, 33) as u32;

            #[cfg(windows)]
            capture.observe_input_seq(INPUT_ACTIVITY_SEQ.load(Ordering::Relaxed));

            let mut capture_errored = false;
            let mut captured = match capture.capture_next(timeout_ms) {
                Ok(c) => c,
                Err(err) => {
                    capture_errored = true;
                    tracing::warn!(%err, "Transient capture error; guarded capture self-heal");
                    capture.handle_dxgi_failure(u32::from(active_monitor_idx), 0x8000_4005);
                    None
                }
            };

            // Privacy curtain continuous safety circuit breaker:
            // Auto-destroys the curtain if capture degrades to Tier-3 GDI, switches to Secure Desktop,
            // or suffers 3 consecutive capture errors / likely-black frames.
            if privacy_curtain.is_active() {
                let sec_desktop = host_on_secure_desktop();
                #[cfg(windows)]
                let black_detected = capture.is_likely_black_screen();
                #[cfg(not(windows))]
                let black_detected = false;
                let frame_healthy = !capture_errored && !black_detected;
                if privacy_curtain.record_capture_health(
                    capture.backend_name,
                    sec_desktop,
                    frame_healthy,
                ) {
                    next_force_idr = true;
                }
            }

            // Live hot-plug resilience: whenever UU 超级屏 attaches/detaches, monitor resolution changes,
            // or DXGI <-> GDI switches adapters, immediately rebuild the hardware encoder on the new device & size!
            let (live_w, live_h) = capture.dimensions();
            let live_gen = capture.device_generation();
            if needs_topology_encoder_rebuild(
                width,
                height,
                encoder_dev_gen,
                live_w,
                live_h,
                live_gen,
            ) {
                tracing::info!(
                    old_w = width,
                    old_h = height,
                    live_w,
                    live_h,
                    old_gen = encoder_dev_gen,
                    live_gen,
                    backend = capture.backend_name,
                    "Display topology / resolution changed live; rebuilding hardware encoder seamlessly"
                );
                // Discard any frame captured before the device/topology transition so an old
                // ID3D11Device texture can never be passed into the newly rebuilt encoder.
                captured = None;
                manual_gpu_scale_override = None;
                let _ = rebuild_encoder_native_and_sync_displays(
                    &capture,
                    &session,
                    session_codec,
                    active_target_fps,
                    active_monitor_idx,
                    session_prefer_yuv444,
                    &mut abr,
                    &mut encoder,
                    &mut width,
                    &mut height,
                    &mut active_ars_scale,
                    &mut last_ars_switch_at,
                    &mut encoder_dev_gen,
                    &mut last_backend_name,
                    &mut consecutive_encode_errors,
                    &mut next_force_idr,
                    &mut last_idr_at,
                    &mut displays,
                    "topology_change",
                )
                .await;
                privacy_curtain.refresh_geometry();
            } else if capture.backend_name != last_backend_name {
                last_backend_name = capture.backend_name;
                displays = capture.list_displays();
                #[cfg(windows)]
                decorate_displays_with_input_status(&mut displays);
                send_display_list(&session, active_monitor_idx, &displays).await;
            }

            // If capture detects a sustained solid-black / sleeping output (e.g. closed lid or sleeping virtual screen),
            // fire a gentle display-wake impulse every 3 seconds and probe alternate attached displays if present!
            #[cfg(windows)]
            if capture.is_likely_black_screen()
                && last_black_wake.is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
            {
                last_black_wake = Some(Instant::now());
                tracing::warn!(
                    backend = capture.backend_name,
                    attached = capture.has_attached_dxgi_output(),
                    virtual_display = capture.virtual_display_active(),
                    "Sustained black/empty capture detected; recovering remote display"
                );
                if !capture.has_attached_dxgi_output() {
                    capture.ensure_live_display_for_session(
                        u32::from(active_monitor_idx),
                        width,
                        height,
                        active_target_fps,
                    );
                }
                if capture.virtual_display_active() {
                    nudge_desktop_repaint(!args.no_input_inject);
                } else {
                    wake_remote_display(!args.no_input_inject);
                }
                displays = capture.list_displays();
                if displays.len() > 1 {
                    let alt = (active_monitor_idx + 1) % (displays.len() as u8);
                    if capture.switch_monitor(u32::from(alt)).unwrap_or(false) {
                        manual_gpu_scale_override = None;
                        active_monitor_idx = alt;
                        // Discard stale frame captured on the previous device before rebuilding encoder.
                        captured = None;
                        let rebuilt_ok = rebuild_encoder_native_and_sync_displays(
                            &capture,
                            &session,
                            session_codec,
                            active_target_fps,
                            active_monitor_idx,
                            session_prefer_yuv444,
                            &mut abr,
                            &mut encoder,
                            &mut width,
                            &mut height,
                            &mut active_ars_scale,
                            &mut last_ars_switch_at,
                            &mut encoder_dev_gen,
                            &mut last_backend_name,
                            &mut consecutive_encode_errors,
                            &mut next_force_idr,
                            &mut last_idr_at,
                            &mut displays,
                            "black_screen_auto_switch",
                        )
                        .await;
                        tracing::info!(
                            monitor = alt,
                            rebuilt_ok,
                            "Auto-switched away from black/inactive output to alternate display"
                        );
                    }
                }
            }
            let mut tex_to_encode = None;

            if let Some(frame) = captured {
                if let Some(shape) = frame.cursor_shape {
                    let is_new = cursor_cache.insert(shape.clone());
                    let mut buf = Vec::new();
                    shape.encode(&mut buf);
                    last_cursor_shape_payload = Some(buf.clone());
                    if is_new {
                        let _ = session.send_packet(PacketKind::CursorShape, 0, &buf).await;
                    }
                }
                if let Some(state) = frame.cursor_state {
                    cursor_state_buf.clear();
                    state.encode(&mut cursor_state_buf);
                    let _ = session
                        .send_packet(PacketKind::CursorState, 0, &cursor_state_buf)
                        .await;
                }
                tex_to_encode = frame.texture;
            }

            if tex_to_encode.is_none()
                && (next_force_idr || last_encode_at.elapsed() >= effective_frame_interval)
            {
                tex_to_encode = capture.last_texture();
            } else if !next_force_idr
                && abr.recommended_fps_divisor() > 1
                && last_encode_at.elapsed() < effective_frame_interval
            {
                // Under sustained severe congestion (30fps divisor), hold non-IDR encode cadence
                // cleanly to cut router PPS pressure in half while still passing cursor updates!
                tex_to_encode = None;
            }

            if let Some(tex) = tex_to_encode {
                let capture_ts = now_us();
                // Route-aware periodic IDR: refresh every 4s on <35ms direct LAN to clear drift cleanly;
                // keep 10s interval on WAN/P2P/Relay/high-RTT Mesh to preserve zero-stutter pacing!
                let is_fast_lan = session.route_mode() == sw_transport::RouteMode::DirectLan
                    && shared_rtt_ms.load(Ordering::Relaxed) < 35;
                let idr_interval = periodic_idr_interval_frames(active_target_fps, is_fast_lan);
                let periodic_idr = frame_id == 1 || frame_id % idr_interval == 0;
                let idr_cooldown_ms =
                    u64::from(shared_rtt_ms.load(Ordering::Relaxed)).clamp(160, 450);
                let force_idr = periodic_idr
                    || (next_force_idr
                        && last_idr_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_millis(idr_cooldown_ms)));
                if force_idr {
                    next_force_idr = false;
                    last_idr_at = Some(Instant::now());
                }
                let packets = match encoder.encode_bgra(&tex, force_idr) {
                    Ok(pkts) => {
                        consecutive_encode_errors = 0;
                        pkts
                    }
                    Err(err) => {
                        consecutive_encode_errors = consecutive_encode_errors.saturating_add(1);
                        tracing::warn!(%err, consecutive_encode_errors, "Transient encode error; forcing next IDR");
                        next_force_idr = true;
                        if consecutive_encode_errors >= 3 {
                            tracing::warn!("Recreating MF hardware encoder cleanly after consecutive encode errors");
                            let (enc_w, enc_h) = resolve_recovery_encode_dims(
                                manual_gpu_scale_override,
                                active_ars_scale,
                                width,
                                height,
                            );
                            if let Ok(rebuilt) = MfHardwareEncoder::new_scaled_with_chroma(
                                capture.device().clone(),
                                capture.context().clone(),
                                session_codec,
                                width,
                                height,
                                enc_w,
                                enc_h,
                                u32::from(active_target_fps),
                                abr.current_bitrate_kbps().max(800),
                                session_prefer_yuv444,
                            ) {
                                encoder = rebuilt;
                                consecutive_encode_errors = 0;
                            }
                        }
                        Vec::new()
                    }
                };
                last_encode_at = Instant::now();
                let (enc_w, enc_h) = encoder.encoded_dimensions();
                for pkt in packets {
                    if pkt.bytes.is_empty() {
                        continue;
                    }
                    let mut flags = frame_flags::CURSOR_SEPARATED;
                    if encoder.is_yuv444() {
                        flags |= frame_flags::YUV444;
                    }
                    if active_ars_scale != ResolutionScale::Full
                        && manual_gpu_scale_override.is_none()
                    {
                        flags |= frame_flags::ARS_SCALED;
                    }
                    if capture.backend_name == "gdi_gpu_fallback" {
                        flags |= frame_flags::CAPTURE_GDI_FALLBACK;
                    } else if capture.backend_name == "wgc_gpu_capture" {
                        flags |= frame_flags::CAPTURE_WGC_GPU;
                    }
                    if manual_gpu_scale_override.is_some() {
                        flags |= frame_flags::MANUAL_GPU_SCALED;
                    }
                    if privacy_curtain.is_active() {
                        flags |= frame_flags::PRIVACY_CURTAIN_ACTIVE;
                    }
                    let mut frame_fec = abr.fec_ratio_permille();
                    if pkt.is_keyframe {
                        flags |= frame_flags::KEYFRAME;
                        // Strong IDR protection (20–35% FEC) + ABR-paced transmission keeps recovery keyframes unbroken!
                        let idr_floor = if abr.state() == CongestionState::Overusing
                            || session.route_mode() == sw_transport::RouteMode::PublicRelay
                        {
                            240
                        } else {
                            180
                        };
                        frame_fec = frame_fec.max(idr_floor).min(350);
                    }
                    let _ = session
                        .send_video_frame_paced(
                            frame_id,
                            encoder.codec,
                            flags,
                            enc_w as u16,
                            enc_h as u16,
                            capture_ts,
                            &pkt.bytes,
                            frame_fec,
                            abr.current_bitrate_kbps(),
                        )
                        .await;
                    frame_id = frame_id.wrapping_add(1);
                }
            }
        }

        audio_stop.store(true, Ordering::Relaxed);
        if let Some(t) = audio_task {
            let _ = t.join();
        }
        rx_task.abort();
        let _ = rx_task.await;
        // Drop mic_tx AFTER rx_task exits so mic_player_task exits immediately and 100% releases WASAPI!
        drop(mic_tx);
        let _ = mic_player_task.join();
        // Drop our `ft_tx` handle AFTER `rx_task` exits so `ft_task`'s channel closes immediately
        // and RAII deletes any incomplete `.swpart` / `.swzip.tmp` without waiting for timeout!
        drop(ft_tx);
        let _ = tokio::time::timeout(Duration::from_millis(500), ft_task).await;
        let will_resume_preempted =
            pending_handshake.is_some() && !args.oneshot && !worker_stop.load(Ordering::Relaxed);
        // CRITICAL safety invariant: preserve hoisted privacy_curtain / host mute / active monitor
        // ONLY across a seamless reconnect / Relay->Direct upgrade preemption; on EVERY genuine
        // disconnect, oneshot exit, or worker stop, unconditionally destroy privacy curtain & release all resources!
        if !will_resume_preempted {
            cleanup_session_resources(
                &mut capture,
                &mut privacy_curtain,
                &mut session_resources_active,
                &mut saved_orig_host_muted,
                &mut cur_host_muted,
            );
        }
        tracing::info!(
            frames_sent = frame_id.saturating_sub(1),
            preempted = will_resume_preempted,
            "Client session ended"
        );
        if args.oneshot || worker_stop.load(Ordering::Relaxed) {
            break;
        }
    }

    cleanup_session_resources(
        &mut capture,
        &mut privacy_curtain,
        &mut session_resources_active,
        &mut saved_orig_host_muted,
        &mut cur_host_muted,
    );
    Ok(())
}

/// Determines whether `--mute-host` should be applied on session accept.
/// Only applies on a fresh idle -> active transition so mid-session reconnect / Relay -> Direct
/// preemptions never overwrite a user's manual unmute!
fn should_apply_initial_host_mute(
    is_fresh_session: bool,
    mute_host_flag: bool,
    cur_host_muted: bool,
) -> bool {
    is_fresh_session && mute_host_flag && !cur_host_muted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ars_switch_gating_respects_cooldown_and_no_ars_flag() {
        // Downscale requires >= 8s cooldown
        assert_eq!(
            should_trigger_ars_switch(
                true,
                ResolutionScale::Full,
                ResolutionScale::Medium,
                Duration::from_secs(7)
            ),
            None
        );
        assert_eq!(
            should_trigger_ars_switch(
                true,
                ResolutionScale::Full,
                ResolutionScale::Medium,
                Duration::from_secs(8)
            ),
            Some(ResolutionScale::Medium)
        );
        // Upscale recovery only requires >= 3s cooldown (2x faster crisp restoration!)
        assert_eq!(
            should_trigger_ars_switch(
                true,
                ResolutionScale::Medium,
                ResolutionScale::Full,
                Duration::from_secs(2)
            ),
            None
        );
        assert_eq!(
            should_trigger_ars_switch(
                true,
                ResolutionScale::Medium,
                ResolutionScale::Full,
                Duration::from_secs(3)
            ),
            Some(ResolutionScale::Full)
        );
        // Same scale -> no rebuild
        assert_eq!(
            should_trigger_ars_switch(
                true,
                ResolutionScale::Medium,
                ResolutionScale::Medium,
                Duration::from_secs(30)
            ),
            None
        );
        // --no-ars forces Full (never downscales)
        assert_eq!(
            should_trigger_ars_switch(
                false,
                ResolutionScale::Full,
                ResolutionScale::Low,
                Duration::from_secs(30)
            ),
            None
        );
        // If somehow downscaled while disabled, snaps back to Full once 3s upscale cooldown allows
        assert_eq!(
            should_trigger_ars_switch(
                false,
                ResolutionScale::Medium,
                ResolutionScale::Low,
                Duration::from_secs(3)
            ),
            Some(ResolutionScale::Full)
        );
    }

    #[test]
    fn route_aware_periodic_idr_and_ars_mode_override_behave_as_specified() {
        // Fast LAN (<35ms direct) -> 4s periodic IDR; WAN/Relay/High-RTT -> 10s periodic IDR
        assert_eq!(periodic_idr_interval_frames(60, true), 240);
        assert_eq!(periodic_idr_interval_frames(60, false), 600);
        assert_eq!(periodic_idr_interval_frames(120, true), 480);
        assert_eq!(periodic_idr_interval_frames(120, false), 1200);
        assert_eq!(periodic_idr_interval_frames(0, true), 4);

        // Client ars_mode=2 (ClarityLockNative) disables ARS immediately;
        // ars_mode=1 (AutoArs) re-enables only when host was not launched with --no-ars.
        assert!(!apply_ars_mode_request(
            false,
            true,
            ArsModeRequest::ClarityLockNative
        ));
        assert!(apply_ars_mode_request(false, false, ArsModeRequest::AutoArs));
        assert!(!apply_ars_mode_request(true, false, ArsModeRequest::AutoArs));
        assert!(apply_ars_mode_request(
            false,
            true,
            ArsModeRequest::Unchanged
        ));
        assert!(!apply_ars_mode_request(
            false,
            false,
            ArsModeRequest::Unchanged
        ));
    }

    #[test]
    fn host_cli_parses_no_ars_default_false_and_explicit_true() {
        let def = Args::try_parse_from(["sw-host"]).expect("default args");
        assert!(!def.no_ars);
        assert!(!def.service_run);
        assert!(!def.service_worker);
        assert!(!def.install_service);
        assert!(!def.uninstall_service);
        assert!(!def.service_status);
        let disabled = Args::try_parse_from(["sw-host", "--no-ars"]).expect("--no-ars flag");
        assert!(disabled.no_ars);
    }

    #[test]
    fn host_cli_parses_all_service_mode_flags_cleanly() {
        let status = Args::try_parse_from(["sw-host", "--service-status"]).expect("--service-status");
        assert!(status.service_status);

        let install = Args::try_parse_from([
            "sw-host",
            "--install-service",
            "--import-config",
            r"C:\Users\demo\AppData\Roaming\SilkWarpV5\service-config.staging.json",
            "--service-config",
            r"C:\ProgramData\SilkWarpV5\service-config.json",
        ])
        .expect("--install-service args");
        assert!(install.install_service);
        assert!(install.import_config.is_some());
        assert!(install.service_config.is_some());

        let uninstall =
            Args::try_parse_from(["sw-host", "--uninstall-service"]).expect("--uninstall-service");
        assert!(uninstall.uninstall_service);

        let run = Args::try_parse_from([
            "sw-host",
            "--service-run",
            "--service-config",
            r"C:\ProgramData\SilkWarpV5\service-config.json",
        ])
        .expect("--service-run");
        assert!(run.service_run);

        let worker = Args::try_parse_from([
            "sw-host",
            "--service-worker",
            "--service-config",
            r"C:\ProgramData\SilkWarpV5\service-config.json",
        ])
        .expect("--service-worker");
        assert!(worker.service_worker);
    }

    #[test]
    fn cold_start_elapsed_or_ready_triggers_without_instant_underflow() {
        assert!(elapsed_since_or_ready(None) >= ARS_DOWNSCALE_COOLDOWN);
        assert!(elapsed_since_or_ready(None) >= ARS_UPSCALE_COOLDOWN);
        assert_eq!(
            should_trigger_ars_switch(
                true,
                ResolutionScale::Full,
                ResolutionScale::Medium,
                elapsed_since_or_ready(None)
            ),
            Some(ResolutionScale::Medium)
        );
        assert!(elapsed_since_or_ready(Some(Instant::now())) < ARS_UPSCALE_COOLDOWN);
    }

    #[test]
    fn topology_rebuild_predicate_prevents_double_rebuild_when_gen_is_synced() {
        // After monitor switch rebuilds native encoder and syncs encoder_dev_gen = live_gen:
        assert!(!needs_topology_encoder_rebuild(1920, 1080, 2, 1920, 1080, 2));
        // If monitor switch rebuild failed and left encoder_dev_gen stale -> topology guard retries:
        assert!(needs_topology_encoder_rebuild(1920, 1080, 1, 1920, 1080, 2));
        // Dimension change always triggers rebuild:
        assert!(needs_topology_encoder_rebuild(1920, 1080, 2, 2560, 1440, 2));
    }

    #[tokio::test]
    async fn nack_retransmit_async_cap_2_and_zero_blocking_on_ping() {
        assert_eq!(HOST_RX_IDLE_TIMEOUT, Duration::from_secs(12));
        assert_eq!(HOST_ACTIVE_RELAY_KEEPALIVE, Duration::from_secs(8));
        assert_eq!(MAX_CONCURRENT_NACK_TASKS, 2);

        let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let host_addr = host_sock.local_addr().unwrap();

        let host_accept = tokio::spawn(async move {
            sw_transport::accept_client(host_sock, VideoCodec::Hevc, 1920, 1080, 60, 20_000)
                .await
                .unwrap()
        });
        let client_sess = sw_transport::connect_client(
            host_addr,
            VideoCodec::Hevc,
            1920,
            1080,
            60,
            20_000,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let host_sess = Arc::new(host_accept.await.unwrap());

        // Seed a 35 KiB video frame (>30 shards) into the host's shard ring cache and set high RTT
        // so `retransmit_nack` paces every 3 shards with 1ms sleeps (would block rx_task >=10ms if awaited inline!).
        host_sess.set_estimated_rtt_ms(60);
        let big_frame = vec![0xA5u8; 36 * 1024];
        let shard_count = host_sess
            .send_video_frame(
                1,
                VideoCodec::Hevc,
                frame_flags::KEYFRAME,
                1920,
                1080,
                now_us(),
                &big_frame,
                0,
            )
            .await
            .unwrap();
        assert!(shard_count >= 30);

        // Drain initial shards on client so receive buffer is clean
        let mut drain_buf = vec![0u8; 4096];
        for _ in 0..(shard_count + 5) {
            if tokio::time::timeout(
                Duration::from_millis(5),
                client_sess.recv_packet(&mut drain_buf),
            )
            .await
            .is_err()
            {
                break;
            }
        }

        // 1. Verify hard Semaphore(2) cap: holding 2 permits causes the 3rd NACK to be shed immediately.
        let cap_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_NACK_TASKS));
        let p1 = cap_sem.clone().try_acquire_owned().unwrap();
        let p2 = cap_sem.clone().try_acquire_owned().unwrap();
        let shed_nack = NackPacket {
            frame_id: 1,
            missing_shards: vec![0, 1, 2],
        };
        assert!(
            !spawn_nack_retransmit(host_sess.clone(), &cap_sem, shed_nack.clone()),
            "3rd concurrent NACK must be shed immediately without blocking"
        );
        drop(p1);
        drop(p2);
        assert!(spawn_nack_retransmit(host_sess.clone(), &cap_sem, shed_nack));

        // 2. Verify zero head-of-line blocking: spawn rx_task-equivalent loop, send 30-shard NACK
        //    immediately followed by Ping, and assert Pong arrives in <5ms!
        let rx_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_NACK_TASKS));
        let rx_sess = host_sess.clone();
        let rx_loop = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok(HostRecvEvent::Packet(hdr, body)) =
                rx_sess.recv_packet_host(&mut buf, None).await
            {
                match hdr.kind {
                    PacketKind::Nack => {
                        if let Ok(nack) = NackPacket::decode(&body) {
                            let _ = spawn_nack_retransmit(rx_sess.clone(), &rx_sem, nack);
                        }
                    }
                    PacketKind::Ping => {
                        let _ = rx_sess.send_packet(PacketKind::Pong, 0, &body).await;
                    }
                    PacketKind::Disconnect => break,
                    _ => {}
                }
            }
        });

        // Warm up scheduler with one Ping/Pong before timed measurement
        client_sess
            .send_packet(PacketKind::Ping, 0, b"warmup")
            .await
            .unwrap();
        let mut rx_buf = vec![0u8; 4096];
        loop {
            let (hdr, body) = tokio::time::timeout(
                Duration::from_millis(200),
                client_sess.recv_packet(&mut rx_buf),
            )
            .await
            .unwrap()
            .unwrap();
            if hdr.kind == PacketKind::Pong && body == b"warmup" {
                break;
            }
        }

        // Fire 30-shard NACK immediately followed by Ping
        let nack_30 = NackPacket {
            frame_id: 1,
            missing_shards: (0u16..30).collect(),
        };
        let mut nbuf = Vec::new();
        nack_30.encode(&mut nbuf);
        client_sess
            .send_packet(PacketKind::Nack, 0, &nbuf)
            .await
            .unwrap();
        let ping_sent = Instant::now();
        client_sess
            .send_packet(PacketKind::Ping, 0, b"probe-after-nack")
            .await
            .unwrap();

        let pong_elapsed = loop {
            let (hdr, body) = tokio::time::timeout(
                Duration::from_millis(200),
                client_sess.recv_packet(&mut rx_buf),
            )
            .await
            .unwrap()
            .unwrap();
            if hdr.kind == PacketKind::Pong && body == b"probe-after-nack" {
                break ping_sent.elapsed();
            }
        };
        assert!(
            pong_elapsed < Duration::from_millis(5),
            "Pong after 30-shard NACK must arrive in <5ms with zero HOL blocking (got {:?})",
            pong_elapsed
        );

        let _ = client_sess.send_packet(PacketKind::Disconnect, 0, &[]).await;
        let _ = rx_loop.await;
    }

    #[test]
    fn gpu_scale_fallback_syncs_encoder_dev_gen_and_recovery_preserves_manual_override() {
        // Simulate set_display_resolution failing after dropping & reinitializing DXGI duplication,
        // which increments live_gen (1 -> 2) and may switch backend name.
        let mut encoder_dev_gen = 1u64;
        let mut last_backend_name = "dxgi_duplication";
        let live_w = 2560u32;
        let live_h = 1440u32;
        let live_gen = 2u64;
        let live_backend = "dxgi_duplication";

        // Before syncing, topology guard would falsely trigger and wipe manual_gpu_scale_override!
        assert!(needs_topology_encoder_rebuild(
            live_w,
            live_h,
            encoder_dev_gen,
            live_w,
            live_h,
            live_gen
        ));

        // After GPU-scale encoder rebuild syncs encoder_dev_gen & last_backend_name,
        // topology guard stays false so manual_gpu_scale_override is preserved on subsequent frames.
        sync_encoder_topology_tracking(
            &mut encoder_dev_gen,
            &mut last_backend_name,
            live_gen,
            live_backend,
        );
        assert_eq!(encoder_dev_gen, 2);
        assert_eq!(last_backend_name, "dxgi_duplication");
        assert!(!needs_topology_encoder_rebuild(
            live_w,
            live_h,
            encoder_dev_gen,
            live_w,
            live_h,
            live_gen
        ));

        // P2-4: consecutive encode-error recovery must prefer manual_gpu_scale_override over ARS scale
        assert_eq!(
            resolve_recovery_encode_dims(Some((1920, 1080)), ResolutionScale::Full, 2560, 1440),
            (1920, 1080)
        );
        assert_eq!(
            resolve_recovery_encode_dims(Some((1600, 900)), ResolutionScale::Low, 2560, 1440),
            (1600, 900)
        );
        assert_eq!(
            resolve_recovery_encode_dims(None, ResolutionScale::Full, 2560, 1440),
            (2560, 1440)
        );
        assert_eq!(
            resolve_recovery_encode_dims(None, ResolutionScale::Medium, 2560, 1440),
            ResolutionScale::Medium.scale_dimensions(2560, 1440)
        );
    }

    #[test]
    fn user_host_stop_event_name_and_live_win32_signal_sets_worker_stop() {
        assert_eq!(
            user_host_stop_event_name(9876),
            r"Local\SilkWarpV5UserHostStop_9876"
        );

        #[cfg(windows)]
        {
            use windows::core::PCWSTR;
            use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};

            let synthetic_pid = std::process::id().wrapping_add(0x3000_0000);
            let ev_name = user_host_stop_event_name(synthetic_pid);
            let stop_flag = Arc::new(AtomicBool::new(false));
            let handle = spawn_user_host_stop_listener_for_name(&ev_name, stop_flag.clone())
                .expect("user stop listener must create event and spawn thread");
            assert!(!stop_flag.load(Ordering::SeqCst));

            let wide: Vec<u16> = ev_name.encode_utf16().chain(std::iter::once(0)).collect();
            let ev = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide.as_ptr())) }
                .expect("OpenEventW must find Local\\SilkWarpV5UserHostStop_<pid>");
            let ev_guard = OwnedWinHandle(ev);
            let t0 = Instant::now();
            unsafe {
                SetEvent(ev_guard.0).expect("SetEvent must succeed");
            }

            let deadline = Instant::now() + Duration::from_millis(500);
            while !stop_flag.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                stop_flag.load(Ordering::SeqCst),
                "signaling user stop event must set worker_stop within 500ms (elapsed {:?})",
                t0.elapsed()
            );
            let _ = handle.join();
        }
    }

    #[test]
    fn mic_device_selector_resolution_and_service_config_av1_roundtrip() {
        let devices = vec![
            AudioOutputDevice {
                id: "{0.0.0.00000000}.{11111111-1111-1111-1111-111111111111}".to_string(),
                name: "Speakers (Realtek High Definition Audio)".to_string(),
                is_default: true,
            },
            AudioOutputDevice {
                id: "{0.0.0.00000000}.{22222222-2222-2222-2222-222222222222}".to_string(),
                name: "CABLE Input (VB-Audio Virtual Cable)".to_string(),
                is_default: false,
            },
        ];

        assert_eq!(resolve_mic_output_device_id("", &devices), None);
        assert_eq!(resolve_mic_output_device_id("   ", &devices), None);
        assert_eq!(
            resolve_mic_output_device_id("cable input", &devices),
            Some("{0.0.0.00000000}.{22222222-2222-2222-2222-222222222222}".to_string())
        );
        assert_eq!(
            resolve_mic_output_device_id(
                "{0.0.0.00000000}.{11111111-1111-1111-1111-111111111111}",
                &devices
            ),
            Some("{0.0.0.00000000}.{11111111-1111-1111-1111-111111111111}".to_string())
        );
        assert_eq!(resolve_mic_output_device_id("NonExistentDevice", &devices), None);

        // Verify ServiceHostConfig normalizes "av1" and preserves mic_device
        let mut cfg = service::ServiceHostConfig {
            codec: "AV1".to_string(),
            mic_device: "  CABLE Input  ".to_string(),
            ..service::ServiceHostConfig::default()
        };
        cfg.validate_and_normalize().expect("valid service config");
        assert_eq!(cfg.codec, "av1");
        assert_eq!(cfg.mic_device, "CABLE Input");

        // Fresh idle -> active session applies --mute-host when currently unmuted,
        // whereas mid-session preempted reconnect / Relay->Direct upgrade MUST preserve manual unmute!
        assert!(should_apply_initial_host_mute(true, true, false));
        assert!(!should_apply_initial_host_mute(true, true, true));
        assert!(!should_apply_initial_host_mute(true, false, false));
        assert!(!should_apply_initial_host_mute(false, true, false));
        assert!(!should_apply_initial_host_mute(false, true, true));
    }
}
