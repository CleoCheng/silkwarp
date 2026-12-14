//! Single-source-of-truth local viewer hotkey registry and zero-residue Win32 global hotkey
//! conflict prober shared between `sw-client` (native HUD) and `desktop-tauri` (console IPC).

use std::time::{SystemTime, UNIX_EPOCH};

pub const HK_MOD_ALT: u32 = 0x0001;
pub const HK_MOD_CONTROL: u32 = 0x0002;
pub const HK_MOD_SHIFT: u32 = 0x0004;

/// Static descriptor for one local viewer shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeySpec {
    pub id: &'static str,
    pub combo: &'static str,
    pub mods: u32,
    pub vk: u32,
    pub action: &'static str,
    pub category: &'static str,
    pub conflict_suggestion: &'static str,
}

/// Runtime conflict check result for a single viewer shortcut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyConflictItem {
    pub id: String,
    pub combo: String,
    pub action: String,
    pub category: String,
    pub conflicted: bool,
    pub suggestion: String,
}

/// Complete hotkey conflict probe report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyConflictReport {
    /// Unix epoch milliseconds (UTC).
    pub checked_at: u64,
    pub total_count: usize,
    pub conflict_count: usize,
    pub items: Vec<HotkeyConflictItem>,
}

/// Complete 20-entry local viewer hotkey registry.
///
/// Explicitly EXCLUDES:
/// - Bare `F5`..`F9` (passed straight through to the remote host so browsers/IDEs/games work naturally)
/// - OS-reserved combinations (`Ctrl+Alt+Del`, `Win+L`, `F12`) to prevent false-positive conflict alerts.
pub const VIEWER_HOTKEYS: &[HotkeySpec] = &[
    HotkeySpec {
        id: "toggle_fullscreen_alt_enter",
        combo: "Alt+Enter",
        mods: HK_MOD_ALT,
        vk: 0x0D,
        action: "切换无边框全屏",
        category: "view",
        conflict_suggestion: "已被本机其他软件全局占用，建议改用 Ctrl+Alt+F 或点击悬浮工具条「全屏显示」",
    },
    HotkeySpec {
        id: "toggle_fullscreen",
        combo: "Ctrl+Alt+F",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x46,
        action: "切换无边框全屏",
        category: "view",
        conflict_suggestion: "已被本机其他软件全局占用，建议改用 Alt+Enter 或点击悬浮工具条「全屏显示」",
    },
    HotkeySpec {
        id: "toggle_hud",
        combo: "Ctrl+Alt+T",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x54,
        action: "展开/收起顶部悬浮工具条",
        category: "view",
        conflict_suggestion: "已被本机其他软件全局占用，建议直接点击屏幕顶部 SilkWarp 胶囊条展开",
    },
    HotkeySpec {
        id: "toggle_passthrough",
        combo: "Ctrl+Alt+P",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x50,
        action: "开启/退出全键透传模式",
        category: "view",
        conflict_suggestion: "已被本机其他软件全局占用，建议在悬浮工具条抽屉内点击「全键透传」按钮切换",
    },
    HotkeySpec {
        id: "cycle_resolution",
        combo: "Ctrl+Alt+R",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x52,
        action: "切换远程屏幕分辨率",
        category: "display",
        conflict_suggestion: "已被本机其他软件（如显卡驱动/录屏工具）全局占用，建议在悬浮工具条抽屉内选择分辨率预设",
    },
    HotkeySpec {
        id: "switch_next_monitor",
        combo: "Ctrl+Alt+S",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x53,
        action: "切换下一块远程显示器",
        category: "display",
        conflict_suggestion: "已被本机其他软件（如微信/QQ/截图/输入法）全局占用，建议改用悬浮工具条「切屏」或 Ctrl+Alt+F1~F4",
    },
    HotkeySpec {
        id: "select_monitor_1",
        combo: "Ctrl+Alt+F1",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x70,
        action: "直切远程显示器 1",
        category: "display",
        conflict_suggestion: "已被本机其他软件全局占用，建议在悬浮工具条抽屉内点击「屏1」",
    },
    HotkeySpec {
        id: "select_monitor_2",
        combo: "Ctrl+Alt+F2",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x71,
        action: "直切远程显示器 2",
        category: "display",
        conflict_suggestion: "已被本机其他软件全局占用，建议在悬浮工具条抽屉内点击「屏2」",
    },
    HotkeySpec {
        id: "select_monitor_3",
        combo: "Ctrl+Alt+F3",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x72,
        action: "直切远程显示器 3",
        category: "display",
        conflict_suggestion: "已被本机其他软件全局占用，建议在悬浮工具条抽屉内点击「屏3」",
    },
    HotkeySpec {
        id: "select_monitor_4",
        combo: "Ctrl+Alt+F4",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x73,
        action: "直切远程显示器 4",
        category: "display",
        conflict_suggestion: "已被本机其他软件全局占用，建议在悬浮工具条抽屉内点击「屏4」",
    },
    HotkeySpec {
        id: "bitrate_5m",
        combo: "Ctrl+Alt+1",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x31,
        action: "画质切至 5M 省流",
        category: "quality",
        conflict_suggestion: "已被本机其他软件全局占用，建议点击悬浮工具条「画质」按钮切换",
    },
    HotkeySpec {
        id: "bitrate_10m",
        combo: "Ctrl+Alt+2",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x32,
        action: "画质切至 10M 流畅",
        category: "quality",
        conflict_suggestion: "已被本机其他软件全局占用，建议点击悬浮工具条「画质」按钮切换",
    },
    HotkeySpec {
        id: "bitrate_20m",
        combo: "Ctrl+Alt+3",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x33,
        action: "画质切至 20M 高清",
        category: "quality",
        conflict_suggestion: "已被本机其他软件全局占用，建议点击悬浮工具条「画质」按钮切换",
    },
    HotkeySpec {
        id: "bitrate_35m",
        combo: "Ctrl+Alt+4",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x34,
        action: "画质切至 35M 超清",
        category: "quality",
        conflict_suggestion: "已被本机其他软件全局占用，建议点击悬浮工具条「画质」按钮切换",
    },
    HotkeySpec {
        id: "toggle_host_mute",
        combo: "Ctrl+Alt+M",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x4D,
        action: "切换被控端防打扰静音",
        category: "audio",
        conflict_suggestion: "已被本机其他软件全局占用，建议点击悬浮工具条「静音」按钮切换",
    },
    HotkeySpec {
        id: "remote_show_desktop",
        combo: "Ctrl+Alt+D",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x44,
        action: "发送远端显示桌面 (Win+D)",
        category: "remote",
        conflict_suggestion: "已被本机其他软件全局占用，建议在悬浮工具条抽屉内点击「显示桌面」",
    },
    HotkeySpec {
        id: "remote_lock_screen",
        combo: "Ctrl+Alt+L",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x4C,
        action: "锁定远程电脑",
        category: "remote",
        conflict_suggestion: "已被本机其他软件全局占用，建议在悬浮工具条抽屉内点击「锁定远程」",
    },
    HotkeySpec {
        id: "remote_task_manager",
        combo: "Ctrl+Alt+End",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x23,
        action: "打开远端任务管理器",
        category: "remote",
        conflict_suggestion: "已被本机其他软件全局占用，建议在悬浮工具条抽屉内点击「任务管理器」",
    },
    HotkeySpec {
        id: "pull_clipboard_files",
        combo: "Ctrl+Alt+Shift+V",
        mods: HK_MOD_CONTROL | HK_MOD_ALT | HK_MOD_SHIFT,
        vk: 0x56,
        action: "拉取远端剪贴板文件/文件夹",
        category: "remote",
        conflict_suggestion: "已被本机其他软件全局占用，建议在悬浮工具条抽屉内点击「⬇ 拉取文件」",
    },
    HotkeySpec {
        id: "disconnect_session",
        combo: "Ctrl+Alt+Backspace",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x08,
        action: "断开当前远控会话",
        category: "session",
        conflict_suggestion: "已被本机其他软件全局占用，建议点击悬浮工具条「断开 ×」或关闭窗口",
    },
];

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Formats a compact conflict summary listing up to `max_listed` combo names
/// (e.g. `"Ctrl+Alt+S、Ctrl+Alt+R"` or `"A、B、C 等 5 项"`). Returns `None` when conflict-free.
pub fn format_conflict_summary(report: &HotkeyConflictReport, max_listed: usize) -> Option<String> {
    let conflicted: Vec<&str> = report
        .items
        .iter()
        .filter(|i| i.conflicted)
        .map(|i| i.combo.as_str())
        .collect();
    if conflicted.is_empty() {
        return None;
    }
    let limit = max_listed.max(1);
    let shown = conflicted
        .iter()
        .take(limit)
        .copied()
        .collect::<Vec<_>>()
        .join("、");
    if conflicted.len() > limit {
        Some(format!("{} 等 {} 项", shown, conflicted.len()))
    } else {
        Some(shown)
    }
}

/// Builds a conflict-free fallback report containing all 20 registered viewer hotkeys.
pub fn empty_hotkey_conflict_report() -> HotkeyConflictReport {
    let items: Vec<HotkeyConflictItem> = VIEWER_HOTKEYS
        .iter()
        .map(|spec| HotkeyConflictItem {
            id: spec.id.to_string(),
            combo: spec.combo.to_string(),
            action: spec.action.to_string(),
            category: spec.category.to_string(),
            conflicted: false,
            suggestion: String::new(),
        })
        .collect();
    HotkeyConflictReport {
        checked_at: now_epoch_ms(),
        total_count: items.len(),
        conflict_count: 0,
        items,
    }
}

#[cfg(windows)]
mod win_probe {
    use super::*;
    use std::sync::Mutex;
    use windows::Win32::{
        Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, HWND, WIN32_ERROR},
        UI::Input::KeyboardAndMouse::{
            RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
        },
    };

    static PROBE_MUTEX: Mutex<()> = Mutex::new(());
    const PROBE_ID_BASE: i32 = 0x5700;

    /// RAII zero-residue guard: guarantees `UnregisterHotKey` runs even across unwinding panics.
    struct ProbeHotKeyGuard {
        id: i32,
    }

    impl Drop for ProbeHotKeyGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = UnregisterHotKey(HWND::default(), self.id);
            }
        }
    }

    pub(super) fn probe_windows() -> HotkeyConflictReport {
        let _lock = PROBE_MUTEX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut items = Vec::with_capacity(VIEWER_HOTKEYS.len());
        let mut conflict_count = 0usize;

        for (idx, spec) in VIEWER_HOTKEYS.iter().enumerate() {
            let probe_id = PROBE_ID_BASE + idx as i32;
            let fs_modifiers = HOT_KEY_MODIFIERS(spec.mods | MOD_NOREPEAT.0);
            let conflicted = unsafe {
                match RegisterHotKey(HWND::default(), probe_id, fs_modifiers, spec.vk) {
                    Ok(()) => {
                        // Registered cleanly => free; immediately unregister via RAII guard (zero residue).
                        let guard = ProbeHotKeyGuard { id: probe_id };
                        drop(guard);
                        false
                    }
                    Err(err) => {
                        if WIN32_ERROR::from_error(&err) == Some(ERROR_HOTKEY_ALREADY_REGISTERED) {
                            true
                        } else {
                            tracing::debug!(
                                id = spec.id,
                                combo = spec.combo,
                                %err,
                                "RegisterHotKey returned non-1409 error; treating as non-conflicted"
                            );
                            false
                        }
                    }
                }
            };
            if conflicted {
                conflict_count += 1;
            }
            items.push(HotkeyConflictItem {
                id: spec.id.to_string(),
                combo: spec.combo.to_string(),
                action: spec.action.to_string(),
                category: spec.category.to_string(),
                conflicted,
                suggestion: if conflicted {
                    spec.conflict_suggestion.to_string()
                } else {
                    String::new()
                },
            });
        }

        HotkeyConflictReport {
            checked_at: now_epoch_ms(),
            total_count: items.len(),
            conflict_count,
            items,
        }
    }
}

/// Probes all 20 viewer hotkeys against Windows global hotkey registrations with zero residue.
/// On non-Windows platforms returns all 20 items marked non-conflicted.
pub fn probe_hotkey_conflicts() -> HotkeyConflictReport {
    #[cfg(windows)]
    {
        win_probe::probe_windows()
    }
    #[cfg(not(windows))]
    {
        empty_hotkey_conflict_report()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn hotkey_registry_has_20_unique_specs_and_excludes_bare_f5_to_f9_and_sas() {
        assert_eq!(VIEWER_HOTKEYS.len(), 20);
        let mut ids = HashSet::new();
        let mut combos = HashSet::new();
        let mut mod_vks = HashSet::new();
        let valid_cats: HashSet<&str> =
            ["view", "display", "quality", "audio", "remote", "session"]
                .into_iter()
                .collect();

        for spec in VIEWER_HOTKEYS {
            assert!(ids.insert(spec.id), "duplicate hotkey id: {}", spec.id);
            assert!(
                combos.insert(spec.combo),
                "duplicate hotkey combo: {}",
                spec.combo
            );
            assert!(
                mod_vks.insert((spec.mods, spec.vk)),
                "duplicate (mods, vk) for {}",
                spec.combo
            );
            assert!(
                valid_cats.contains(spec.category),
                "unexpected category: {}",
                spec.category
            );
            assert!(!spec.action.is_empty());
            assert!(!spec.conflict_suggestion.is_empty());

            // Must NEVER contain bare F5..F9 (0x74..=0x78 with mods == 0)
            if spec.mods == 0 {
                assert!(
                    !(0x74..=0x78).contains(&spec.vk),
                    "bare F5..F9 must not be registered: {}",
                    spec.combo
                );
            }
            // Must NEVER contain OS-reserved Ctrl+Alt+Del (0x2E), Win+L (0x08 mod), or bare F12 (0x7B)
            assert_ne!(spec.combo, "Ctrl+Alt+Del");
            assert_ne!(spec.combo, "Win+L");
            assert_ne!(spec.combo, "F12");
            assert!(
                !(spec.mods == (HK_MOD_CONTROL | HK_MOD_ALT) && spec.vk == 0x2E),
                "Ctrl+Alt+Del must never be probed"
            );
            assert_eq!(spec.mods & 0x0008, 0, "MOD_WIN shortcuts must never be probed");
        }
    }

    #[cfg(windows)]
    #[test]
    fn live_win32_hotkey_probe_detects_occupied_hotkey_and_leaves_zero_residue() {
        use std::sync::mpsc;
        use windows::Win32::{
            Foundation::HWND,
            UI::Input::KeyboardAndMouse::{
                RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
            },
        };

        // 1. Baseline scan: dynamically pick the first currently-free shortcut so local apps
        //    (e.g. WeChat/QQ occupying Ctrl+Alt+S) never cause false flakiness.
        let baseline = probe_hotkey_conflicts();
        assert_eq!(baseline.total_count, 20);
        assert_eq!(
            baseline.conflict_count,
            baseline.items.iter().filter(|i| i.conflicted).count()
        );
        let free_item = baseline
            .items
            .iter()
            .find(|i| !i.conflicted)
            .expect("at least one viewer hotkey must be free on the test machine");
        let target_spec = VIEWER_HOTKEYS
            .iter()
            .find(|s| s.id == free_item.id)
            .expect("spec must exist");

        // 2. Spawn a helper OS thread simulating a foreign application holding this global hotkey.
        let (ready_tx, ready_rx) = mpsc::channel::<bool>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let mods = target_spec.mods;
        let vk = target_spec.vk;
        let holder = std::thread::spawn(move || {
            let holder_id = 0x7F00;
            let registered = unsafe {
                RegisterHotKey(
                    HWND::default(),
                    holder_id,
                    HOT_KEY_MODIFIERS(mods | MOD_NOREPEAT.0),
                    vk,
                )
                .is_ok()
            };
            let _ = ready_tx.send(registered);
            if registered {
                let _ = release_rx.recv();
                unsafe {
                    let _ = UnregisterHotKey(HWND::default(), holder_id);
                }
            }
        });

        assert!(
            ready_rx.recv().expect("helper thread must respond"),
            "helper thread must successfully occupy {}",
            target_spec.combo
        );

        // 3. Probe while occupied -> MUST detect conflict 100% with non-empty suggestion.
        let during = probe_hotkey_conflicts();
        assert_eq!(during.total_count, 20);
        assert!(during.conflict_count >= 1);
        let item_during = during
            .items
            .iter()
            .find(|i| i.id == target_spec.id)
            .expect("target item present");
        assert!(
            item_during.conflicted,
            "probe must detect occupied hotkey {}",
            target_spec.combo
        );
        assert!(!item_during.suggestion.is_empty());

        // 4. Release the simulated foreign hotkey and join helper thread.
        let _ = release_tx.send(());
        holder.join().expect("helper thread must exit cleanly");

        // 5. Re-probe after release -> MUST clear conflict cleanly.
        let after = probe_hotkey_conflicts();
        let item_after = after
            .items
            .iter()
            .find(|i| i.id == target_spec.id)
            .expect("target item present");
        assert!(
            !item_after.conflicted,
            "hotkey {} must return to non-conflicted after release",
            target_spec.combo
        );
        assert!(item_after.suggestion.is_empty());

        // 6. Prove ZERO RESIDUE: a third-party RegisterHotKey + UnregisterHotKey must succeed immediately!
        unsafe {
            RegisterHotKey(
                HWND::default(),
                0x7F01,
                HOT_KEY_MODIFIERS(mods | MOD_NOREPEAT.0),
                vk,
            )
            .expect("probe must leave zero hotkey registration residue");
            UnregisterHotKey(HWND::default(), 0x7F01)
                .expect("post-check cleanup unregister must succeed");
        }
    }
}
