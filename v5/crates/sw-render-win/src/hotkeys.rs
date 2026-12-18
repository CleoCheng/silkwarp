//! Single-source-of-truth local viewer hotkey registry, customizable hotkey parser/validator,
//! atomic `%APPDATA%\SilkWarpV5\hotkeys.json` persistence, runtime `ResolvedHotkeys` lookup table,
//! and zero-residue Win32 global hotkey conflict prober shared between `sw-client` and `desktop-tauri`.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const HK_MOD_ALT: u32 = 0x0001;
pub const HK_MOD_CONTROL: u32 = 0x0002;
pub const HK_MOD_SHIFT: u32 = 0x0004;

const HK_MOD_ALLOWED_MASK: u32 = HK_MOD_ALT | HK_MOD_CONTROL | HK_MOD_SHIFT;
const HOTKEY_SCHEMA_VERSION: u32 = 1;

static HOTKEY_STORE_MUTEX: Mutex<()> = Mutex::new(());
static HOTKEY_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Exhaustive local viewer action enum mapped 1:1 from `VIEWER_HOTKEYS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    ToggleFullscreen,
    ToggleHud,
    TogglePassthrough,
    ToggleRelativeMouse,
    CycleResolutionPreset,
    SwitchNextMonitor,
    /// `0..=3`
    SelectMonitor(u8),
    /// `5_000 | 10_000 | 20_000 | 35_000`
    LiveBitrateKbps(u32),
    ToggleHostMute,
    RemoteShowDesktop,
    RemoteLockScreen,
    RemoteTaskManager,
    PullClipboardFiles,
    TogglePrivacyCurtain,
    DisconnectSession,
}

/// Static descriptor for one local viewer shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeySpec {
    pub id: &'static str,
    pub combo: &'static str,
    pub mods: u32,
    pub vk: u32,
    pub action: &'static str,
    pub category: &'static str,
    pub hotkey_action: HotkeyAction,
    pub conflict_suggestion: &'static str,
}

/// Validated & canonicalized hotkey combination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHotkey {
    pub mods: u32,
    pub vk: u32,
    /// Strictly canonicalized string in fixed order `Ctrl+Alt+Shift+<Key>`.
    pub canonical: String,
}

/// Sparse persisted user hotkey overrides (`id -> combo`, where `""` means disabled).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HotkeyOverrides {
    /// Only contains entries differing from `VIEWER_HOTKEYS` defaults; `""` disables the shortcut.
    pub overrides: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct HotkeyOverridesFile {
    version: u32,
    overrides: BTreeMap<String, String>,
}

/// Runtime conflict check result for a single viewer shortcut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyConflictItem {
    pub id: String,
    /// Effective combination (`""` when disabled).
    pub combo: String,
    /// Registry default combination (never empty).
    pub default_combo: String,
    pub action: String,
    pub category: String,
    /// Always `false` when `disabled == true`.
    pub conflicted: bool,
    /// `true` whenever `combo != default_combo` (both custom binding and disabled).
    pub customized: bool,
    /// `true` iff `combo.is_empty()`.
    pub disabled: bool,
    /// Non-empty iff `conflicted == true`.
    pub suggestion: String,
}

/// Complete hotkey conflict probe report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyConflictReport {
    /// Unix epoch milliseconds (UTC).
    pub checked_at: u64,
    /// Always 21.
    pub total_count: usize,
    /// Count of `conflicted == true`.
    pub conflict_count: usize,
    /// Count of `customized == true`.
    pub customized_count: usize,
    pub items: Vec<HotkeyConflictItem>,
}

/// Runtime allocation-free lookup table for `sw-render-win` local hotkey matching and UI hints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedHotkeys {
    combos: Vec<(&'static str, Option<String>)>,
    active_lookup: Vec<(u32, u32, HotkeyAction)>,
    passthrough_key: Option<(u32, u32)>,
    relative_mouse_key: Option<(u32, u32)>,
}

/// Complete 21-entry deduplicated local viewer hotkey registry (1 action = 1 row).
///
/// Explicitly EXCLUDES:
/// - Bare `F5`..`F9` (passed straight through to the remote host so browsers/IDEs/games work naturally)
/// - OS-reserved combinations (`Ctrl+Alt+Del`, `Alt+Tab`, `Alt+F4`, `Win`/`Meta`, `F12`).
pub const VIEWER_HOTKEYS: &[HotkeySpec] = &[
    HotkeySpec {
        id: "toggle_fullscreen",
        combo: "Alt+Enter",
        mods: HK_MOD_ALT,
        vk: 0x0D,
        action: "切换无边框全屏",
        category: "view",
        hotkey_action: HotkeyAction::ToggleFullscreen,
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键（如 Ctrl+Alt+F）、「禁用」透传，或点击悬浮工具条「全屏显示」",
    },
    HotkeySpec {
        id: "toggle_hud",
        combo: "Ctrl+Alt+T",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x54,
        action: "展开/收起顶部悬浮工具条",
        category: "view",
        hotkey_action: HotkeyAction::ToggleHud,
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键、「禁用」透传，或直接点击屏幕顶部 SilkWarp 胶囊条展开",
    },
    HotkeySpec {
        id: "toggle_passthrough",
        combo: "Ctrl+Alt+P",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x50,
        action: "开启/退出全键透传模式",
        category: "view",
        hotkey_action: HotkeyAction::TogglePassthrough,
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键（如 Ctrl+Alt+Shift+P）、「禁用」透传，或在悬浮工具条抽屉内点击「全键透传」",
    },
    HotkeySpec {
        id: "toggle_relative_mouse",
        combo: "Ctrl+Alt+G",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x47,
        action: "开启/退出相对鼠标模式 (3D/游戏)",
        category: "view",
        hotkey_action: HotkeyAction::ToggleRelativeMouse,
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键（如 Ctrl+Alt+Shift+G），或通过 Alt+Tab / 悬浮工具条「相对鼠标」随时释放光标",
    },
    HotkeySpec {
        id: "cycle_resolution",
        combo: "Ctrl+Alt+R",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x52,
        action: "切换远程屏幕分辨率",
        category: "display",
        hotkey_action: HotkeyAction::CycleResolutionPreset,
        conflict_suggestion: "已被本机其他软件（如显卡驱动/录屏工具）全局占用，可点击「修改」换键，或在悬浮工具条抽屉内选择分辨率预设",
    },
    HotkeySpec {
        id: "switch_next_monitor",
        combo: "Ctrl+Alt+S",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x53,
        action: "切换下一块远程显示器",
        category: "display",
        hotkey_action: HotkeyAction::SwitchNextMonitor,
        conflict_suggestion: "已被本机其他软件（如微信/QQ/截图/输入法）全局占用，可点击「修改」换键，或使用悬浮工具条「切屏」/ Ctrl+Alt+F1~F4",
    },
    HotkeySpec {
        id: "select_monitor_1",
        combo: "Ctrl+Alt+F1",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x70,
        action: "直切远程显示器 1",
        category: "display",
        hotkey_action: HotkeyAction::SelectMonitor(0),
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或在悬浮工具条抽屉内点击「屏1」",
    },
    HotkeySpec {
        id: "select_monitor_2",
        combo: "Ctrl+Alt+F2",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x71,
        action: "直切远程显示器 2",
        category: "display",
        hotkey_action: HotkeyAction::SelectMonitor(1),
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或在悬浮工具条抽屉内点击「屏2」",
    },
    HotkeySpec {
        id: "select_monitor_3",
        combo: "Ctrl+Alt+F3",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x72,
        action: "直切远程显示器 3",
        category: "display",
        hotkey_action: HotkeyAction::SelectMonitor(2),
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或在悬浮工具条抽屉内点击「屏3」",
    },
    HotkeySpec {
        id: "select_monitor_4",
        combo: "Ctrl+Alt+F4",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x73,
        action: "直切远程显示器 4",
        category: "display",
        hotkey_action: HotkeyAction::SelectMonitor(3),
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或在悬浮工具条抽屉内点击「屏4」",
    },
    HotkeySpec {
        id: "bitrate_5m",
        combo: "Ctrl+Alt+1",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x31,
        action: "画质切至 5M 省流",
        category: "quality",
        hotkey_action: HotkeyAction::LiveBitrateKbps(5_000),
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或点击悬浮工具条「画质」按钮切换",
    },
    HotkeySpec {
        id: "bitrate_10m",
        combo: "Ctrl+Alt+2",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x32,
        action: "画质切至 10M 流畅",
        category: "quality",
        hotkey_action: HotkeyAction::LiveBitrateKbps(10_000),
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或点击悬浮工具条「画质」按钮切换",
    },
    HotkeySpec {
        id: "bitrate_20m",
        combo: "Ctrl+Alt+3",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x33,
        action: "画质切至 20M 高清",
        category: "quality",
        hotkey_action: HotkeyAction::LiveBitrateKbps(20_000),
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或点击悬浮工具条「画质」按钮切换",
    },
    HotkeySpec {
        id: "bitrate_35m",
        combo: "Ctrl+Alt+4",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x34,
        action: "画质切至 35M 超清",
        category: "quality",
        hotkey_action: HotkeyAction::LiveBitrateKbps(35_000),
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或点击悬浮工具条「画质」按钮切换",
    },
    HotkeySpec {
        id: "toggle_host_mute",
        combo: "Ctrl+Alt+M",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x4D,
        action: "切换被控端防打扰静音",
        category: "audio",
        hotkey_action: HotkeyAction::ToggleHostMute,
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或点击悬浮工具条「静音」按钮切换",
    },
    HotkeySpec {
        id: "remote_show_desktop",
        combo: "Ctrl+Alt+D",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x44,
        action: "发送远端显示桌面 (Win+D)",
        category: "remote",
        hotkey_action: HotkeyAction::RemoteShowDesktop,
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或在悬浮工具条抽屉内点击「显示桌面」",
    },
    HotkeySpec {
        id: "remote_lock_screen",
        combo: "Ctrl+Alt+L",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x4C,
        action: "锁定远程电脑",
        category: "remote",
        hotkey_action: HotkeyAction::RemoteLockScreen,
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或在悬浮工具条抽屉内点击「锁定远程」",
    },
    HotkeySpec {
        id: "remote_task_manager",
        combo: "Ctrl+Alt+End",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x23,
        action: "打开远端任务管理器",
        category: "remote",
        hotkey_action: HotkeyAction::RemoteTaskManager,
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或在悬浮工具条抽屉内点击「任务管理器」",
    },
    HotkeySpec {
        id: "pull_clipboard_files",
        combo: "Ctrl+Alt+Shift+V",
        mods: HK_MOD_CONTROL | HK_MOD_ALT | HK_MOD_SHIFT,
        vk: 0x56,
        action: "拉取远端剪贴板文件/文件夹",
        category: "remote",
        hotkey_action: HotkeyAction::PullClipboardFiles,
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或在悬浮工具条抽屉内点击「⬇ 拉取文件」",
    },
    HotkeySpec {
        id: "toggle_privacy_curtain",
        combo: "Ctrl+Alt+B",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x42,
        action: "切换远端防窥黑屏",
        category: "remote",
        hotkey_action: HotkeyAction::TogglePrivacyCurtain,
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或在悬浮工具条抽屉内点击「防窥黑屏」",
    },
    HotkeySpec {
        id: "disconnect_session",
        combo: "Ctrl+Alt+Backspace",
        mods: HK_MOD_CONTROL | HK_MOD_ALT,
        vk: 0x08,
        action: "断开当前远控会话",
        category: "session",
        hotkey_action: HotkeyAction::DisconnectSession,
        conflict_suggestion: "已被本机其他软件全局占用，可点击「修改」换键，或点击悬浮工具条「断开 ×」/ 关闭窗口",
    },
];

/// Looks up a static hotkey spec by its canonical ID.
pub fn find_hotkey_spec(id: &str) -> Option<&'static HotkeySpec> {
    VIEWER_HOTKEYS.iter().find(|s| s.id == id)
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn parse_main_key(lower: &str) -> Option<(u32, &'static str)> {
    const LETTERS: [&str; 26] = [
        "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R",
        "S", "T", "U", "V", "W", "X", "Y", "Z",
    ];
    const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];

    let bytes = lower.as_bytes();
    if bytes.len() == 1 {
        let b = bytes[0];
        if b.is_ascii_lowercase() {
            let idx = (b - b'a') as usize;
            return Some((0x41 + idx as u32, LETTERS[idx]));
        }
        if b.is_ascii_digit() {
            let idx = (b - b'0') as usize;
            return Some((0x30 + idx as u32, DIGITS[idx]));
        }
    }

    match lower {
        "f1" => Some((0x70, "F1")),
        "f2" => Some((0x71, "F2")),
        "f3" => Some((0x72, "F3")),
        "f4" => Some((0x73, "F4")),
        "f5" => Some((0x74, "F5")),
        "f6" => Some((0x75, "F6")),
        "f7" => Some((0x76, "F7")),
        "f8" => Some((0x77, "F8")),
        "f9" => Some((0x78, "F9")),
        "f10" => Some((0x79, "F10")),
        "f11" => Some((0x7A, "F11")),
        "enter" | "return" => Some((0x0D, "Enter")),
        "backspace" | "back" => Some((0x08, "Backspace")),
        "tab" => Some((0x09, "Tab")),
        "space" | "spacebar" => Some((0x20, "Space")),
        "insert" | "ins" => Some((0x2D, "Insert")),
        "delete" | "del" => Some((0x2E, "Delete")),
        "home" => Some((0x24, "Home")),
        "end" => Some((0x23, "End")),
        "pageup" | "pgup" => Some((0x21, "PageUp")),
        "pagedown" | "pgdn" | "pgdown" => Some((0x22, "PageDown")),
        "up" | "arrowup" => Some((0x26, "Up")),
        "down" | "arrowdown" => Some((0x28, "Down")),
        "left" | "arrowleft" => Some((0x25, "Left")),
        "right" | "arrowright" => Some((0x27, "Right")),
        "[" | "bracketleft" | "lbracket" => Some((0xDB, "[")),
        "]" | "bracketright" | "rbracket" => Some((0xDD, "]")),
        "-" | "minus" => Some((0xBD, "-")),
        "=" | "equal" | "equals" => Some((0xBB, "=")),
        ";" | "semicolon" => Some((0xBA, ";")),
        "'" | "quote" => Some((0xDE, "'")),
        "," | "comma" => Some((0xBC, ",")),
        "." | "period" => Some((0xBE, ".")),
        "/" | "slash" => Some((0xBF, "/")),
        "\\" | "backslash" => Some((0xDC, "\\")),
        "`" | "backquote" | "grave" => Some((0xC0, "`")),
        _ => None,
    }
}

fn format_main_key(vk: u32) -> Option<&'static str> {
    const LETTERS: [&str; 26] = [
        "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R",
        "S", "T", "U", "V", "W", "X", "Y", "Z",
    ];
    const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];

    if (0x41..=0x5A).contains(&vk) {
        return Some(LETTERS[(vk - 0x41) as usize]);
    }
    if (0x30..=0x39).contains(&vk) {
        return Some(DIGITS[(vk - 0x30) as usize]);
    }
    match vk {
        0x70 => Some("F1"),
        0x71 => Some("F2"),
        0x72 => Some("F3"),
        0x73 => Some("F4"),
        0x74 => Some("F5"),
        0x75 => Some("F6"),
        0x76 => Some("F7"),
        0x77 => Some("F8"),
        0x78 => Some("F9"),
        0x79 => Some("F10"),
        0x7A => Some("F11"),
        0x0D => Some("Enter"),
        0x08 => Some("Backspace"),
        0x09 => Some("Tab"),
        0x20 => Some("Space"),
        0x2D => Some("Insert"),
        0x2E => Some("Delete"),
        0x24 => Some("Home"),
        0x23 => Some("End"),
        0x21 => Some("PageUp"),
        0x22 => Some("PageDown"),
        0x26 => Some("Up"),
        0x28 => Some("Down"),
        0x25 => Some("Left"),
        0x27 => Some("Right"),
        0xDB => Some("["),
        0xDD => Some("]"),
        0xBD => Some("-"),
        0xBB => Some("="),
        0xBA => Some(";"),
        0xDE => Some("'"),
        0xBC => Some(","),
        0xBE => Some("."),
        0xBF => Some("/"),
        0xDC => Some("\\"),
        0xC0 => Some("`"),
        _ => None,
    }
}

/// Formats `(mods, vk)` into canonical `Ctrl+Alt+Shift+<Key>` order.
/// Returns `None` if neither `Ctrl` nor `Alt` is set, unsupported modifier bits exist,
/// or `vk` is not in the supported main key table.
pub fn format_hotkey_combo(mods: u32, vk: u32) -> Option<String> {
    if (mods & (HK_MOD_CONTROL | HK_MOD_ALT)) == 0 || (mods & !HK_MOD_ALLOWED_MASK) != 0 {
        return None;
    }
    let key = format_main_key(vk)?;
    let mut parts: Vec<&'static str> = Vec::with_capacity(4);
    if (mods & HK_MOD_CONTROL) != 0 {
        parts.push("Ctrl");
    }
    if (mods & HK_MOD_ALT) != 0 {
        parts.push("Alt");
    }
    if (mods & HK_MOD_SHIFT) != 0 {
        parts.push("Shift");
    }
    parts.push(key);
    Some(parts.join("+"))
}

/// Parses and validates a non-empty hotkey combination string into `(mods, vk, canonical)`.
///
/// Enforces:
/// - Must include `Ctrl` or `Alt` (rejects bare single keys and `Shift`-only combos)
/// - Rejects `Win`/`Meta`, `F12`, `Ctrl+Alt+Delete`, `Alt+Tab`/`Alt+Shift+Tab`, `Alt+F4`
/// - Rejects duplicate modifiers, empty segments, missing/multiple main keys, and unsupported keys
pub fn parse_hotkey_combo(raw: &str) -> Result<ParsedHotkey, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("快捷键组合不能为空".to_string());
    }

    let mut mods = 0u32;
    let mut main_keys: Vec<(&str, String)> = Vec::new();

    for part in trimmed.split('+') {
        let token = part.trim();
        if token.is_empty() {
            return Err("快捷键格式无效，请重新录制组合键".to_string());
        }
        let lower = token.to_ascii_lowercase();
        match lower.as_str() {
            "ctrl" | "control" => {
                if (mods & HK_MOD_CONTROL) != 0 {
                    return Err("快捷键包含重复的修饰键，请重新录制".to_string());
                }
                mods |= HK_MOD_CONTROL;
            }
            "alt" | "menu" => {
                if (mods & HK_MOD_ALT) != 0 {
                    return Err("快捷键包含重复的修饰键，请重新录制".to_string());
                }
                mods |= HK_MOD_ALT;
            }
            "shift" => {
                if (mods & HK_MOD_SHIFT) != 0 {
                    return Err("快捷键包含重复的修饰键，请重新录制".to_string());
                }
                mods |= HK_MOD_SHIFT;
            }
            "win" | "meta" | "super" | "cmd" | "command" | "lwin" | "rwin" => {
                return Err("不支持使用 Win / Meta 系统键作为远控快捷键".to_string());
            }
            _ => {
                main_keys.push((token, lower));
            }
        }
    }

    if main_keys.is_empty() {
        return Err("缺少主键，请按下 Ctrl 或 Alt 搭配一个主键（如 Ctrl+Alt+P）".to_string());
    }
    if main_keys.len() > 1 {
        return Err("组合键只能包含一个主键".to_string());
    }

    let (orig_token, lower_key) = &main_keys[0];
    if lower_key == "f12" {
        return Err("F12 为 Windows 系统调试保留键，不支持绑定".to_string());
    }

    let (vk, _) = parse_main_key(lower_key).ok_or_else(|| {
        format!(
            "不支持的主键「{orig_token}」，请使用主键盘字母/数字、F1–F11、方向/编辑键或常用符号键"
        )
    })?;

    if (mods & (HK_MOD_CONTROL | HK_MOD_ALT)) == 0 {
        return Err(
            "快捷键必须包含 Ctrl 或 Alt 修饰键，禁止裸单键或仅 Shift 组合以防误拦截远端输入"
                .to_string(),
        );
    }

    if mods == (HK_MOD_CONTROL | HK_MOD_ALT) && vk == 0x2E {
        return Err("Ctrl+Alt+Delete 为 Windows 系统安全保留键，不支持绑定".to_string());
    }
    if (mods == HK_MOD_ALT || mods == (HK_MOD_ALT | HK_MOD_SHIFT)) && vk == 0x09 {
        return Err("Alt+Tab 为系统窗口切换保留键，不支持绑定".to_string());
    }
    if mods == HK_MOD_ALT && vk == 0x73 {
        return Err("Alt+F4 为系统关闭窗口保留键，不支持绑定".to_string());
    }

    let canonical = format_hotkey_combo(mods, vk)
        .ok_or_else(|| "快捷键格式无效，请重新录制组合键".to_string())?;
    Ok(ParsedHotkey {
        mods,
        vk,
        canonical,
    })
}

/// Returns the canonical persistence path (`%APPDATA%\SilkWarpV5\hotkeys.json` on Windows,
/// `~/.config/silkwarp-v5/hotkeys.json` on Unix, or `silkwarp-v5-hotkeys.json` fallback).
pub fn default_hotkeys_file_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        let trimmed = appdata.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join("SilkWarpV5")
                .join("hotkeys.json");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join(".config")
                .join("silkwarp-v5")
                .join("hotkeys.json");
        }
    }
    PathBuf::from("silkwarp-v5-hotkeys.json")
}

fn effective_binding_raw(spec: &HotkeySpec, overrides: &BTreeMap<String, String>) -> Option<(u32, u32, String)> {
    match overrides.get(spec.id) {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if let Ok(parsed) = parse_hotkey_combo(trimmed) {
                Some((parsed.mods, parsed.vk, parsed.canonical))
            } else {
                Some((spec.mods, spec.vk, spec.combo.to_string()))
            }
        }
        None => Some((spec.mods, spec.vk, spec.combo.to_string())),
    }
}

/// Sanitizes an arbitrary `HotkeyOverrides` map into canonical sparse, conflict-free form:
/// - Drops unknown IDs (including removed `toggle_fullscreen_alt_enter`)
/// - Normalizes valid combos and drops entries equal to default (sparse invariant)
/// - Preserves valid swaps (e.g. A <-> B)
/// - Resolves manual-edit duplicate `(mods, vk)` by keeping non-overridden defaults first,
///   then earlier `VIEWER_HOTKEYS` entries, reverting colliding overrides back to defaults.
fn sanitize_overrides(input: &HotkeyOverrides) -> HotkeyOverrides {
    for k in input.overrides.keys() {
        if find_hotkey_spec(k).is_none() {
            tracing::warn!(id = %k, "Ignoring unknown hotkey override id");
        }
    }

    let mut clean: BTreeMap<String, String> = BTreeMap::new();
    for spec in VIEWER_HOTKEYS {
        let Some(raw) = input.overrides.get(spec.id) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            clean.insert(spec.id.to_string(), String::new());
            continue;
        }
        match parse_hotkey_combo(trimmed) {
            Ok(parsed) => {
                if parsed.canonical != spec.combo {
                    clean.insert(spec.id.to_string(), parsed.canonical);
                }
            }
            Err(reason) => {
                tracing::warn!(
                    id = spec.id,
                    raw = %raw,
                    %reason,
                    "Ignoring invalid hotkey override entry"
                );
            }
        }
    }

    // Resolve any duplicate effective `(mods, vk)` bindings (e.g. from hand-edited JSON).
    for _ in 0..=VIEWER_HOTKEYS.len() {
        let mut by_key: HashMap<(u32, u32), Vec<usize>> = HashMap::new();
        for (idx, spec) in VIEWER_HOTKEYS.iter().enumerate() {
            if let Some((mods, vk, _)) = effective_binding_raw(spec, &clean) {
                by_key.entry((mods, vk)).or_default().push(idx);
            }
        }

        // Find the earliest collision in deterministic `VIEWER_HOTKEYS` order.
        let mut collided_group: Option<Vec<usize>> = None;
        for (idx, spec) in VIEWER_HOTKEYS.iter().enumerate() {
            if let Some((mods, vk, _)) = effective_binding_raw(spec, &clean) {
                if let Some(group) = by_key.get(&(mods, vk)) {
                    if group.len() > 1 && group[0] == idx {
                        collided_group = Some(group.clone());
                        break;
                    }
                }
            }
        }

        let Some(group) = collided_group else {
            break;
        };

        let has_default_holder = group
            .iter()
            .any(|&idx| !clean.contains_key(VIEWER_HOTKEYS[idx].id));
        let mut removed_any = false;
        if has_default_holder {
            for &idx in &group {
                let id = VIEWER_HOTKEYS[idx].id;
                if let Some(dropped) = clean.remove(id) {
                    tracing::warn!(
                        id,
                        combo = %dropped,
                        "Dropped colliding manual hotkey override in favor of default binding"
                    );
                    removed_any = true;
                }
            }
        } else {
            for &idx in group.iter().skip(1) {
                let id = VIEWER_HOTKEYS[idx].id;
                if let Some(dropped) = clean.remove(id) {
                    tracing::warn!(
                        id,
                        combo = %dropped,
                        keeper = VIEWER_HOTKEYS[group[0]].id,
                        "Dropped colliding manual hotkey override in favor of earlier registry entry"
                    );
                    removed_any = true;
                }
            }
        }

        if !removed_any {
            tracing::warn!("Hotkey override conflict resolution fallback: resetting overrides");
            clean.clear();
            break;
        }
    }

    HotkeyOverrides { overrides: clean }
}

/// Loads and sanitizes hotkey overrides from `path`.
/// Missing files silently yield defaults; corrupted/unreadable files log a warning and fall back cleanly.
pub fn load_hotkey_overrides_from(path: &Path) -> HotkeyOverrides {
    let raw_text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return HotkeyOverrides::default();
        }
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                %err,
                "Failed to read hotkey overrides file; falling back to defaults"
            );
            return HotkeyOverrides::default();
        }
    };

    let root: serde_json::Value = match serde_json::from_str(&raw_text) {
        Ok(v) => v,
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                %err,
                "Corrupted hotkeys.json; falling back to defaults"
            );
            return HotkeyOverrides::default();
        }
    };

    let Some(root_obj) = root.as_object() else {
        tracing::warn!(
            path = %path.display(),
            "hotkeys.json root is not a JSON object; falling back to defaults"
        );
        return HotkeyOverrides::default();
    };

    let raw_map: &serde_json::Map<String, serde_json::Value> =
        if let Some(ov_val) = root_obj.get("overrides") {
            match ov_val.as_object() {
                Some(map) => map,
                None => {
                    tracing::warn!(
                        path = %path.display(),
                        "hotkeys.json 'overrides' field is not an object; falling back to defaults"
                    );
                    return HotkeyOverrides::default();
                }
            }
        } else if !root_obj.contains_key("version") {
            // Flat map fallback tolerance: `{ "toggle_passthrough": "Ctrl+Alt+Shift+P" }`.
            root_obj
        } else {
            return HotkeyOverrides::default();
        };

    let mut collected = BTreeMap::new();
    for (k, v) in raw_map {
        if let Some(s) = v.as_str() {
            collected.insert(k.clone(), s.to_string());
        } else {
            tracing::warn!(
                id = %k,
                "Ignoring non-string value in hotkeys.json overrides"
            );
        }
    }

    sanitize_overrides(&HotkeyOverrides {
        overrides: collected,
    })
}

/// Loads hotkey overrides from the default `%APPDATA%\SilkWarpV5\hotkeys.json` path.
pub fn load_hotkey_overrides() -> HotkeyOverrides {
    load_hotkey_overrides_from(&default_hotkeys_file_path())
}

/// Atomically persists hotkey overrides to `path` using temp-file + `sync_all()` + rename
/// (with brief sharing-violation retries on Windows NTFS).
pub fn save_hotkey_overrides_to(path: &Path, overrides: &HotkeyOverrides) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建快捷键配置目录失败：{e}"))?;
        }
    }

    let clean = sanitize_overrides(overrides);
    let payload = HotkeyOverridesFile {
        version: HOTKEY_SCHEMA_VERSION,
        overrides: clean.overrides,
    };
    let json = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("序列化快捷键配置失败：{e}"))?;

    let seq = HOTKEY_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("hotkeys.json");
    let tmp_name = format!("{base_name}.{}.{}.tmp", std::process::id(), seq);
    let tmp_path = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };

    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp_path)?;
        f.write_all(json.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("写入快捷键临时配置文件失败：{err}"));
    }

    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..3 {
        match fs::rename(&tmp_path, path) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(err) => {
                last_err = Some(err);
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
        }
    }
    if let Some(err) = last_err {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("原子替换快捷键配置文件失败：{err}"));
    }

    Ok(())
}

/// Validates a candidate override `raw_combo` for `id` against current `overrides`:
/// - `""` / whitespace returns `Ok(None)` (disable shortcut -> pass straight through to remote)
/// - Rejects unknown `id`, malformed/bare/Win/OS-reserved combos, and collisions with any other active item
/// - Saving the item's own current effective combo is idempotent and succeeds.
pub fn validate_hotkey_override(
    overrides: &HotkeyOverrides,
    id: &str,
    raw_combo: &str,
) -> Result<Option<ParsedHotkey>, String> {
    if find_hotkey_spec(id).is_none() {
        return Err(format!("未知的快捷键功能 ID：{id}"));
    }

    let trimmed = raw_combo.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let parsed = parse_hotkey_combo(trimmed)?;
    let clean = sanitize_overrides(overrides);

    for other in VIEWER_HOTKEYS {
        if other.id == id {
            continue;
        }
        if let Some((other_mods, other_vk, _)) = effective_binding_raw(other, &clean.overrides) {
            if other_mods == parsed.mods && other_vk == parsed.vk {
                return Err(format!(
                    "快捷键 {} 已被「{}」占用，请先修改或禁用该功能，或换用其他组合键",
                    parsed.canonical, other.action
                ));
            }
        }
    }

    Ok(Some(parsed))
}

/// Serialized read -> validate -> sparse update -> atomic write -> immediate conflict re-probe.
pub fn save_hotkey_override_at(
    path: &Path,
    id: &str,
    raw_combo: &str,
) -> Result<HotkeyConflictReport, String> {
    let overrides = {
        let _lock = HOTKEY_STORE_MUTEX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let spec = find_hotkey_spec(id)
            .ok_or_else(|| format!("未知的快捷键功能 ID：{id}"))?;
        let mut current = load_hotkey_overrides_from(path);
        match validate_hotkey_override(&current, id, raw_combo)? {
            None => {
                current.overrides.insert(id.to_string(), String::new());
            }
            Some(parsed) => {
                if parsed.canonical == spec.combo {
                    current.overrides.remove(id);
                } else {
                    current.overrides.insert(id.to_string(), parsed.canonical);
                }
            }
        }
        save_hotkey_overrides_to(path, &current)?;
        current
    };
    Ok(probe_hotkey_conflicts_with_overrides(&overrides))
}

/// Serialized reset of one item (`Some(id)`) or all items (`None` / `Some("")`), atomic write,
/// and immediate conflict re-probe. Single-item reset refuses if its default key is occupied by
/// another customized entry so internal uniqueness is never violated.
pub fn reset_hotkey_overrides_at(
    path: &Path,
    id: Option<&str>,
) -> Result<HotkeyConflictReport, String> {
    let overrides = {
        let _lock = HOTKEY_STORE_MUTEX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let target = id.map(str::trim).filter(|s| !s.is_empty());
        let updated = match target {
            None => HotkeyOverrides::default(),
            Some(target_id) => {
                let spec = find_hotkey_spec(target_id)
                    .ok_or_else(|| format!("未知的快捷键功能 ID：{target_id}"))?;
                let mut current = load_hotkey_overrides_from(path);
                for other in VIEWER_HOTKEYS {
                    if other.id == target_id {
                        continue;
                    }
                    if let Some((other_mods, other_vk, _)) =
                        effective_binding_raw(other, &current.overrides)
                    {
                        if other_mods == spec.mods && other_vk == spec.vk {
                            return Err(format!(
                                "无法恢复默认快捷键 {}，当前已被「{}」占用，请先修改该功能或点击「恢复全部默认」",
                                spec.combo, other.action
                            ));
                        }
                    }
                }
                current.overrides.remove(target_id);
                current
            }
        };
        save_hotkey_overrides_to(path, &updated)?;
        updated
    };
    Ok(probe_hotkey_conflicts_with_overrides(&overrides))
}

impl ResolvedHotkeys {
    /// Builds the runtime lookup table from persisted or in-memory overrides.
    pub fn from_overrides(overrides: &HotkeyOverrides) -> Self {
        let clean = sanitize_overrides(overrides);
        let mut combos = Vec::with_capacity(VIEWER_HOTKEYS.len());
        let mut active_lookup = Vec::with_capacity(VIEWER_HOTKEYS.len());
        let mut passthrough_key = None;
        let mut relative_mouse_key = None;

        for spec in VIEWER_HOTKEYS {
            match effective_binding_raw(spec, &clean.overrides) {
                Some((mods, vk, canonical)) => {
                    if spec.hotkey_action == HotkeyAction::TogglePassthrough {
                        passthrough_key = Some((mods, vk));
                    }
                    if spec.hotkey_action == HotkeyAction::ToggleRelativeMouse {
                        relative_mouse_key = Some((mods, vk));
                    }
                    active_lookup.push((mods, vk, spec.hotkey_action));
                    combos.push((spec.id, Some(canonical)));
                }
                None => {
                    combos.push((spec.id, None));
                }
            }
        }

        Self {
            combos,
            active_lookup,
            passthrough_key,
            relative_mouse_key,
        }
    }

    /// Builds the runtime lookup table with default bindings.
    pub fn defaults() -> Self {
        Self::from_overrides(&HotkeyOverrides::default())
    }

    /// Allocation-free hot-path key matcher (`O(N)`, `N <= 21`):
    /// 1. If `passthrough_key == Some((mods, vk))`, returns `Some(TogglePassthrough)` in BOTH normal and passthrough modes.
    /// 2. If `passthrough_mode == true`, every other key returns `None` (passed straight through to remote).
    /// 3. Otherwise scans active bindings and returns the matched `HotkeyAction`.
    pub fn lookup(&self, mods: u32, vk: u16, passthrough_mode: bool) -> Option<HotkeyAction> {
        self.lookup_with_modes(mods, u32::from(vk), passthrough_mode, false)
    }

    /// Mode-aware hot-path key matcher that guarantees `toggle_relative_mouse` ALWAYS escapes
    /// even when `passthrough_mode == true` AND `relative_mouse_mode == true` (zero cursor lockout).
    pub fn lookup_with_modes(
        &self,
        mods: u32,
        vk: u32,
        passthrough_mode: bool,
        relative_mouse_mode: bool,
    ) -> Option<HotkeyAction> {
        if self.passthrough_key == Some((mods, vk)) {
            return Some(HotkeyAction::TogglePassthrough);
        }
        if relative_mouse_mode && self.relative_mouse_key == Some((mods, vk)) {
            return Some(HotkeyAction::ToggleRelativeMouse);
        }
        if passthrough_mode {
            return None;
        }
        self.active_lookup
            .iter()
            .find(|&&(m, k, _)| m == mods && k == vk)
            .map(|&(_, _, action)| action)
    }

    /// Returns `true` if `toggle_passthrough` currently has an active key binding.
    /// When `false`, callers MUST automatically exit passthrough mode to avoid trapping the user.
    pub fn has_passthrough_toggle_binding(&self) -> bool {
        self.passthrough_key.is_some()
    }

    /// Returns the effective canonical combo for `id`, or `None` if disabled or unknown.
    pub fn combo_for(&self, id: &str) -> Option<&str> {
        self.combos
            .iter()
            .find(|(spec_id, _)| *spec_id == id)
            .and_then(|(_, combo)| combo.as_deref())
    }

    /// Returns a UI-friendly combo string (`"已禁用"` when disabled or unknown).
    pub fn display_combo_for(&self, id: &str) -> &str {
        self.combo_for(id).unwrap_or("已禁用")
    }
}

/// Lock-free, lightweight `(mtime, len)` file watcher for mid-stream hot-reloading of
/// `%APPDATA%\SilkWarpV5\hotkeys.json` (zero file open / zero JSON parse when unchanged).
#[derive(Debug, Clone)]
pub struct HotkeyFileWatcher {
    path: PathBuf,
    last_stamp: Option<(SystemTime, u64)>,
    last_resolved: ResolvedHotkeys,
}

impl HotkeyFileWatcher {
    /// Creates a watcher targeting `default_hotkeys_file_path()` seeded with the initial bindings.
    pub fn new(initial: ResolvedHotkeys) -> Self {
        Self::from_path(default_hotkeys_file_path(), initial)
    }

    /// Creates a watcher targeting an arbitrary `hotkeys.json` path (used in unit tests).
    pub fn from_path(path: PathBuf, initial: ResolvedHotkeys) -> Self {
        let last_stamp = Self::stat_stamp(&path);
        Self {
            path,
            last_stamp,
            last_resolved: initial,
        }
    }

    fn stat_stamp(path: &Path) -> Option<(SystemTime, u64)> {
        let meta = fs::metadata(path).ok()?;
        let modified = meta.modified().ok()?;
        Some((modified, meta.len()))
    }

    /// Polls file metadata (`mtime`, `len`) without locking or blocking.
    ///
    /// Returns `Some((overrides, resolved))` ONLY when the effective bindings genuinely changed
    /// (handles edits, resets, deletions, and safely falls back to defaults on corrupted JSON).
    pub fn poll_if_changed_with_overrides(&mut self) -> Option<(HotkeyOverrides, ResolvedHotkeys)> {
        let stamp = Self::stat_stamp(&self.path);
        if stamp == self.last_stamp {
            return None;
        }
        self.last_stamp = stamp;
        let overrides = load_hotkey_overrides_from(&self.path);
        let resolved = ResolvedHotkeys::from_overrides(&overrides);
        if resolved == self.last_resolved {
            return None;
        }
        self.last_resolved = resolved.clone();
        Some((overrides, resolved))
    }

    /// Convenience wrapper returning only the newly resolved bindings when changed.
    pub fn poll_if_changed(&mut self) -> Option<ResolvedHotkeys> {
        self.poll_if_changed_with_overrides().map(|(_, r)| r)
    }
}

/// Formats a compact conflict summary listing up to `max_listed` combo names
/// (e.g. `"Ctrl+Alt+S、Ctrl+Alt+R"` or `"A、B、C 等 5 项"`). Returns `None` when conflict-free.
pub fn format_conflict_summary(report: &HotkeyConflictReport, max_listed: usize) -> Option<String> {
    let conflicted: Vec<&str> = report
        .items
        .iter()
        .filter(|i| i.conflicted && !i.combo.is_empty())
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

/// Builds a conflict-free fallback report containing all 19 viewer hotkeys merged with `overrides`.
pub fn empty_hotkey_conflict_report_with_overrides(
    overrides: &HotkeyOverrides,
) -> HotkeyConflictReport {
    let clean = sanitize_overrides(overrides);
    let mut customized_count = 0usize;
    let items: Vec<HotkeyConflictItem> = VIEWER_HOTKEYS
        .iter()
        .map(|spec| match effective_binding_raw(spec, &clean.overrides) {
            Some((_, _, combo)) => {
                let customized = combo != spec.combo;
                if customized {
                    customized_count += 1;
                }
                HotkeyConflictItem {
                    id: spec.id.to_string(),
                    combo,
                    default_combo: spec.combo.to_string(),
                    action: spec.action.to_string(),
                    category: spec.category.to_string(),
                    conflicted: false,
                    customized,
                    disabled: false,
                    suggestion: String::new(),
                }
            }
            None => {
                customized_count += 1;
                HotkeyConflictItem {
                    id: spec.id.to_string(),
                    combo: String::new(),
                    default_combo: spec.combo.to_string(),
                    action: spec.action.to_string(),
                    category: spec.category.to_string(),
                    conflicted: false,
                    customized: true,
                    disabled: true,
                    suggestion: String::new(),
                }
            }
        })
        .collect();
    HotkeyConflictReport {
        checked_at: now_epoch_ms(),
        total_count: items.len(),
        conflict_count: 0,
        customized_count,
        items,
    }
}

/// Builds a conflict-free fallback report containing all 19 default viewer hotkeys.
pub fn empty_hotkey_conflict_report() -> HotkeyConflictReport {
    empty_hotkey_conflict_report_with_overrides(&HotkeyOverrides::default())
}

#[cfg(windows)]
mod win_probe {
    use super::*;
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

    pub(super) fn probe_windows_with_overrides(
        overrides: &HotkeyOverrides,
    ) -> HotkeyConflictReport {
        let clean = sanitize_overrides(overrides);
        let _lock = PROBE_MUTEX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut items = Vec::with_capacity(VIEWER_HOTKEYS.len());
        let mut conflict_count = 0usize;
        let mut customized_count = 0usize;

        for (idx, spec) in VIEWER_HOTKEYS.iter().enumerate() {
            match effective_binding_raw(spec, &clean.overrides) {
                None => {
                    // Disabled shortcut: NEVER call RegisterHotKey; pass straight through to remote.
                    customized_count += 1;
                    items.push(HotkeyConflictItem {
                        id: spec.id.to_string(),
                        combo: String::new(),
                        default_combo: spec.combo.to_string(),
                        action: spec.action.to_string(),
                        category: spec.category.to_string(),
                        conflicted: false,
                        customized: true,
                        disabled: true,
                        suggestion: String::new(),
                    });
                }
                Some((mods, vk, combo)) => {
                    let probe_id = PROBE_ID_BASE + idx as i32;
                    let fs_modifiers = HOT_KEY_MODIFIERS(mods | MOD_NOREPEAT.0);
                    let conflicted = unsafe {
                        match RegisterHotKey(HWND::default(), probe_id, fs_modifiers, vk) {
                            Ok(()) => {
                                // Registered cleanly => free; immediately unregister via RAII guard (zero residue).
                                let guard = ProbeHotKeyGuard { id: probe_id };
                                drop(guard);
                                false
                            }
                            Err(err) => {
                                if WIN32_ERROR::from_error(&err)
                                    == Some(ERROR_HOTKEY_ALREADY_REGISTERED)
                                {
                                    true
                                } else {
                                    tracing::debug!(
                                        id = spec.id,
                                        combo = %combo,
                                        %err,
                                        "RegisterHotKey returned non-1409 error; treating as non-conflicted"
                                    );
                                    false
                                }
                            }
                        }
                    };
                    let customized = combo != spec.combo;
                    if conflicted {
                        conflict_count += 1;
                    }
                    if customized {
                        customized_count += 1;
                    }
                    items.push(HotkeyConflictItem {
                        id: spec.id.to_string(),
                        combo,
                        default_combo: spec.combo.to_string(),
                        action: spec.action.to_string(),
                        category: spec.category.to_string(),
                        conflicted,
                        customized,
                        disabled: false,
                        suggestion: if conflicted {
                            spec.conflict_suggestion.to_string()
                        } else {
                            String::new()
                        },
                    });
                }
            }
        }

        HotkeyConflictReport {
            checked_at: now_epoch_ms(),
            total_count: items.len(),
            conflict_count,
            customized_count,
            items,
        }
    }
}

/// Probes all 19 viewer hotkeys (using effective overrides; disabled items skipped) against
/// Windows global hotkey registrations with zero residue.
pub fn probe_hotkey_conflicts_with_overrides(overrides: &HotkeyOverrides) -> HotkeyConflictReport {
    #[cfg(windows)]
    {
        win_probe::probe_windows_with_overrides(overrides)
    }
    #[cfg(not(windows))]
    {
        empty_hotkey_conflict_report_with_overrides(overrides)
    }
}

/// Probes all 19 default viewer hotkeys against Windows global hotkey registrations with zero residue.
/// Deterministic (does not read host `%APPDATA%`); callers wanting persisted overrides should call
/// `probe_hotkey_conflicts_with_overrides(&load_hotkey_overrides())`.
pub fn probe_hotkey_conflicts() -> HotkeyConflictReport {
    probe_hotkey_conflicts_with_overrides(&HotkeyOverrides::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn unique_temp_dir(tag: &str) -> PathBuf {
        static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sw5_hotkeys_test_{}_{}_{}",
            tag,
            std::process::id(),
            TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create isolated temp dir");
        dir
    }

    #[test]
    fn t_hk_01_deduplicated_19_registry_invariants_and_roundtrip() {
        assert_eq!(VIEWER_HOTKEYS.len(), 21);
        let mut ids = HashSet::new();
        let mut actions = HashSet::new();
        let mut combos = HashSet::new();
        let mut mod_vks = HashSet::new();
        let mut enum_actions = HashSet::new();
        let valid_cats: HashSet<&str> =
            ["view", "display", "quality", "audio", "remote", "session"]
                .into_iter()
                .collect();

        for spec in VIEWER_HOTKEYS {
            assert!(ids.insert(spec.id), "duplicate hotkey id: {}", spec.id);
            assert!(
                actions.insert(spec.action),
                "duplicate hotkey action: {}",
                spec.action
            );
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
                enum_actions.insert(spec.hotkey_action),
                "duplicate HotkeyAction enum for {}",
                spec.id
            );
            assert!(
                valid_cats.contains(spec.category),
                "unexpected category: {}",
                spec.category
            );
            assert!(!spec.action.is_empty());
            assert!(!spec.conflict_suggestion.is_empty());

            // Removed legacy duplicate ID & default Ctrl+Alt+F must be absent
            assert_ne!(spec.id, "toggle_fullscreen_alt_enter");
            assert_ne!(spec.combo, "Ctrl+Alt+F");

            // Every default entry must roundtrip through parse_hotkey_combo & format_hotkey_combo
            let parsed = parse_hotkey_combo(spec.combo)
                .unwrap_or_else(|e| panic!("default combo {} failed to parse: {e}", spec.combo));
            assert_eq!(parsed.mods, spec.mods, "mods mismatch for {}", spec.id);
            assert_eq!(parsed.vk, spec.vk, "vk mismatch for {}", spec.id);
            assert_eq!(parsed.canonical, spec.combo, "canonical mismatch for {}", spec.id);
            assert_eq!(
                format_hotkey_combo(spec.mods, spec.vk).as_deref(),
                Some(spec.combo)
            );

            // Must NEVER contain bare F5..F9, F12, Win/Meta, Ctrl+Alt+Del, Alt+Tab, Alt+F4
            assert_ne!(spec.mods & (HK_MOD_CONTROL | HK_MOD_ALT), 0);
            assert_eq!(spec.mods & 0x0008, 0, "MOD_WIN shortcuts must never be registered");
            assert_ne!(spec.vk, 0x7B, "F12 must never be registered");
            assert!(!(spec.mods == (HK_MOD_CONTROL | HK_MOD_ALT) && spec.vk == 0x2E));
            assert!(!((spec.mods == HK_MOD_ALT || spec.mods == (HK_MOD_ALT | HK_MOD_SHIFT)) && spec.vk == 0x09));
            assert!(!(spec.mods == HK_MOD_ALT && spec.vk == 0x73));
        }

        let fs_spec = find_hotkey_spec("toggle_fullscreen").expect("toggle_fullscreen must exist");
        assert_eq!(fs_spec.combo, "Alt+Enter");
        assert_eq!(fs_spec.mods, HK_MOD_ALT);
        assert_eq!(fs_spec.vk, 0x0D);
        assert_eq!(fs_spec.action, "切换无边框全屏");
    }

    #[test]
    fn t_hk_02_parse_format_full_key_matrix_and_rejections() {
        // 1. All 26 letters
        for (idx, ch) in ('A'..='Z').enumerate() {
            let expected = format!("Ctrl+Alt+{ch}");
            let p = parse_hotkey_combo(&format!("alt + control + {}", ch.to_ascii_lowercase()))
                .expect("letter must parse");
            assert_eq!(p.mods, HK_MOD_CONTROL | HK_MOD_ALT);
            assert_eq!(p.vk, 0x41 + idx as u32);
            assert_eq!(p.canonical, expected);
            assert_eq!(format_hotkey_combo(p.mods, p.vk).as_deref(), Some(expected.as_str()));
        }

        // 2. All 10 main keyboard digits
        for d in 0u32..=9 {
            let expected = format!("Ctrl+Shift+{d}");
            let p = parse_hotkey_combo(&format!("shift+ctrl+{d}")).expect("digit must parse");
            assert_eq!(p.mods, HK_MOD_CONTROL | HK_MOD_SHIFT);
            assert_eq!(p.vk, 0x30 + d);
            assert_eq!(p.canonical, expected);
            assert_eq!(format_hotkey_combo(p.mods, p.vk).as_deref(), Some(expected.as_str()));
        }

        // 3. Function keys F1..F11
        for n in 1u32..=11 {
            let expected = format!("Ctrl+Alt+F{n}");
            let p = parse_hotkey_combo(&format!("ctrl+alt+f{n}")).expect("F1..F11 must parse");
            assert_eq!(p.vk, 0x70 + (n - 1));
            assert_eq!(p.canonical, expected);
            assert_eq!(format_hotkey_combo(p.mods, p.vk).as_deref(), Some(expected.as_str()));
        }

        // 4. All 14 control/editing/navigation/arrow keys + aliases
        let named_cases: &[(&str, u32, &str)] = &[
            ("alt+return", 0x0D, "Alt+Enter"),
            ("ctrl+alt+back", 0x08, "Ctrl+Alt+Backspace"),
            ("ctrl+tab", 0x09, "Ctrl+Tab"),
            ("ctrl+alt+spacebar", 0x20, "Ctrl+Alt+Space"),
            ("ctrl+alt+ins", 0x2D, "Ctrl+Alt+Insert"),
            ("ctrl+del", 0x2E, "Ctrl+Delete"),
            ("ctrl+alt+home", 0x24, "Ctrl+Alt+Home"),
            ("ctrl+alt+end", 0x23, "Ctrl+Alt+End"),
            ("ctrl+alt+pgup", 0x21, "Ctrl+Alt+PageUp"),
            ("ctrl+alt+pgdn", 0x22, "Ctrl+Alt+PageDown"),
            ("ctrl+alt+pgdown", 0x22, "Ctrl+Alt+PageDown"),
            ("ctrl+alt+arrowup", 0x26, "Ctrl+Alt+Up"),
            ("ctrl+alt+arrowdown", 0x28, "Ctrl+Alt+Down"),
            ("ctrl+alt+arrowleft", 0x25, "Ctrl+Alt+Left"),
            ("ctrl+alt+arrowright", 0x27, "Ctrl+Alt+Right"),
        ];
        for &(raw, vk, expected) in named_cases {
            let p = parse_hotkey_combo(raw).unwrap_or_else(|e| panic!("{raw} failed: {e}"));
            assert_eq!(p.vk, vk, "vk mismatch for {raw}");
            assert_eq!(p.canonical, expected, "canonical mismatch for {raw}");
            assert_eq!(format_hotkey_combo(p.mods, p.vk).as_deref(), Some(expected));
        }

        // 5. All 11 OEM symbol keys + aliases
        let oem_cases: &[(&str, &str, u32, &str)] = &[
            ("[", "bracketleft", 0xDB, "["),
            ("]", "rbracket", 0xDD, "]"),
            ("-", "minus", 0xBD, "-"),
            ("=", "equals", 0xBB, "="),
            (";", "semicolon", 0xBA, ";"),
            ("'", "quote", 0xDE, "'"),
            (",", "comma", 0xBC, ","),
            (".", "period", 0xBE, "."),
            ("/", "slash", 0xBF, "/"),
            ("\\", "backslash", 0xDC, "\\"),
            ("`", "backquote", 0xC0, "`"),
        ];
        for &(sym, alias, vk, canonical_key) in oem_cases {
            let expected = format!("Ctrl+Alt+{canonical_key}");
            let p1 = parse_hotkey_combo(&format!("ctrl+alt+{sym}")).expect("oem sym");
            let p2 = parse_hotkey_combo(&format!("alt+ctrl+{alias}")).expect("oem alias");
            assert_eq!(p1.vk, vk);
            assert_eq!(p2.vk, vk);
            assert_eq!(p1.canonical, expected);
            assert_eq!(p2.canonical, expected);
            assert_eq!(format_hotkey_combo(p1.mods, p1.vk).as_deref(), Some(expected.as_str()));
        }

        // 6. Canonical modifier ordering: Shift+Alt+Ctrl+p -> Ctrl+Alt+Shift+P
        let ordered = parse_hotkey_combo("  shift + menu + control + p  ").expect("order");
        assert_eq!(ordered.canonical, "Ctrl+Alt+Shift+P");
        assert_eq!(ordered.mods, HK_MOD_CONTROL | HK_MOD_ALT | HK_MOD_SHIFT);
        assert_eq!(ordered.vk, 0x50);

        // 7. Strict rejections
        let rejected_cases = [
            "",
            "   ",
            "F5",
            "A",
            "Enter",
            "Shift+A",
            "Shift+F5",
            "Ctrl+Alt",
            "Ctrl+Alt+A+B",
            "Ctrl+Ctrl+P",
            "Alt+alt+Enter",
            "Ctrl++A",
            "+A",
            "Ctrl+",
            "Win+P",
            "Meta+P",
            "Ctrl+Win+P",
            "Super+A",
            "Cmd+C",
            "F12",
            "Ctrl+Alt+F12",
            "Ctrl+Alt+Del",
            "Ctrl+Alt+Delete",
            "Alt+Tab",
            "Alt+Shift+Tab",
            "Alt+F4",
            "Ctrl+Alt+Escape",
            "Ctrl+Alt+Numpad1",
        ];
        for raw in rejected_cases {
            assert!(
                parse_hotkey_combo(raw).is_err(),
                "invalid/reserved combo '{raw}' MUST be rejected"
            );
        }

        // 8. format_hotkey_combo rejects bare / Shift-only / MOD_WIN / unsupported VK
        assert_eq!(format_hotkey_combo(0, 0x41), None);
        assert_eq!(format_hotkey_combo(HK_MOD_SHIFT, 0x41), None);
        assert_eq!(format_hotkey_combo(HK_MOD_CONTROL | 0x0008, 0x41), None);
        assert_eq!(format_hotkey_combo(HK_MOD_CONTROL | HK_MOD_ALT, 0x7B), None); // F12
        assert_eq!(format_hotkey_combo(HK_MOD_CONTROL | HK_MOD_ALT, 0x61), None); // Numpad1

        // 9. ResolvedHotkeys combo_for / display_combo_for & format_conflict_summary
        let mut sample_ov = HotkeyOverrides::default();
        sample_ov
            .overrides
            .insert("toggle_passthrough".to_string(), "Ctrl+Alt+Shift+P".to_string());
        sample_ov
            .overrides
            .insert("switch_next_monitor".to_string(), String::new());
        let resolved = ResolvedHotkeys::from_overrides(&sample_ov);
        assert_eq!(resolved.combo_for("toggle_fullscreen"), Some("Alt+Enter"));
        assert_eq!(
            resolved.combo_for("toggle_passthrough"),
            Some("Ctrl+Alt+Shift+P")
        );
        assert_eq!(resolved.combo_for("switch_next_monitor"), None);
        assert_eq!(resolved.display_combo_for("switch_next_monitor"), "已禁用");
        assert_eq!(resolved.display_combo_for("toggle_passthrough"), "Ctrl+Alt+Shift+P");
        assert_eq!(resolved.combo_for("unknown_id"), None);

        let mut mock_rep = empty_hotkey_conflict_report_with_overrides(&sample_ov);
        assert_eq!(format_conflict_summary(&mock_rep, 3), None);
        // Simulate 4 conflicted enabled items + 1 disabled item (must never appear in summary)
        for id in [
            "toggle_fullscreen",
            "toggle_hud",
            "toggle_passthrough",
            "cycle_resolution",
        ] {
            let item = mock_rep.items.iter_mut().find(|i| i.id == id).unwrap();
            item.conflicted = true;
        }
        mock_rep.conflict_count = 4;
        assert_eq!(
            format_conflict_summary(&mock_rep, 3).as_deref(),
            Some("Alt+Enter、Ctrl+Alt+T、Ctrl+Alt+Shift+P 等 4 项")
        );
    }

    #[test]
    fn t_hk_03_validate_overrides_conflicts_disable_and_single_reset_protection() {
        let dir = unique_temp_dir("validate");
        let path = dir.join("hotkeys.json");
        let empty = HotkeyOverrides::default();

        // Empty / whitespace -> disable Ok(None)
        assert_eq!(
            validate_hotkey_override(&empty, "switch_next_monitor", "").unwrap(),
            None
        );
        assert_eq!(
            validate_hotkey_override(&empty, "switch_next_monitor", "   ").unwrap(),
            None
        );

        // Valid custom binding & idempotent self-save
        let custom = validate_hotkey_override(&empty, "toggle_passthrough", "shift+alt+ctrl+p")
            .expect("valid custom");
        assert_eq!(custom.unwrap().canonical, "Ctrl+Alt+Shift+P");
        let self_same = validate_hotkey_override(&empty, "toggle_passthrough", "Ctrl+Alt+P")
            .expect("idempotent self-save");
        assert_eq!(self_same.unwrap().canonical, "Ctrl+Alt+P");

        // Unknown id rejected
        assert!(validate_hotkey_override(&empty, "toggle_fullscreen_alt_enter", "Ctrl+Alt+F").is_err());

        // Collision with another default item rejected with Chinese action name
        let err = validate_hotkey_override(&empty, "toggle_passthrough", "Ctrl+Alt+R")
            .expect_err("duplicate with cycle_resolution must fail");
        assert!(err.contains("Ctrl+Alt+R"));
        assert!(err.contains("切换远程屏幕分辨率"));

        // Disable toggle_fullscreen -> frees Alt+Enter for toggle_hud!
        let r1 = save_hotkey_override_at(&path, "toggle_fullscreen", "").expect("disable fs");
        assert_eq!(r1.customized_count, 1);
        let r2 = save_hotkey_override_at(&path, "toggle_hud", "Alt+Enter")
            .expect("rebind toggle_hud to freed Alt+Enter");
        assert_eq!(r2.customized_count, 2);

        // Now another item cannot take Alt+Enter either (collides with customized toggle_hud)
        let dup_custom = save_hotkey_override_at(&path, "toggle_passthrough", "Alt+Enter")
            .expect_err("duplicate with customized toggle_hud must fail");
        assert!(dup_custom.contains("展开/收起顶部悬浮工具条"));

        // Single-item reset of toggle_fullscreen MUST fail because Alt+Enter is now held by toggle_hud!
        let reset_err = reset_hotkey_overrides_at(&path, Some("toggle_fullscreen"))
            .expect_err("single reset colliding with customized item must fail");
        assert!(reset_err.contains("Alt+Enter"));
        assert!(reset_err.contains("展开/收起顶部悬浮工具条"));

        // Full reset clears both cleanly
        let r_all = reset_hotkey_overrides_at(&path, None).expect("full reset must succeed");
        assert_eq!(r_all.customized_count, 0);
        assert_eq!(
            r_all
                .items
                .iter()
                .find(|i| i.id == "toggle_fullscreen")
                .unwrap()
                .combo,
            "Alt+Enter"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn t_hk_04_atomic_persistence_sparse_cleanup_and_corruption_recovery() {
        let dir = unique_temp_dir("persist");
        let path = dir.join("nested").join("hotkeys.json");

        // 1. Missing file returns empty defaults silently
        assert_eq!(load_hotkey_overrides_from(&path), HotkeyOverrides::default());

        // 2. Write standard {version:1, overrides}, zero lingering .tmp files, clean roundtrip
        let mut ov = HotkeyOverrides::default();
        ov.overrides
            .insert("toggle_passthrough".to_string(), "shift+alt+ctrl+p".to_string());
        ov.overrides
            .insert("switch_next_monitor".to_string(), String::new());
        ov.overrides
            .insert("toggle_fullscreen".to_string(), "Alt+Enter".to_string()); // equals default -> stripped
        save_hotkey_overrides_to(&path, &ov).expect("atomic save");

        let raw = fs::read_to_string(&path).expect("read written file");
        let parsed_json: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(parsed_json["version"], 1);
        assert_eq!(parsed_json["overrides"]["toggle_passthrough"], "Ctrl+Alt+Shift+P");
        assert_eq!(parsed_json["overrides"]["switch_next_monitor"], "");
        assert!(parsed_json["overrides"].get("toggle_fullscreen").is_none());

        // Confirm zero leftover .tmp files in parent dir
        let parent_files: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(parent_files, vec!["hotkeys.json"]);

        let loaded = load_hotkey_overrides_from(&path);
        assert_eq!(loaded.overrides.len(), 2);
        assert_eq!(
            loaded.overrides.get("toggle_passthrough").map(String::as_str),
            Some("Ctrl+Alt+Shift+P")
        );
        assert_eq!(
            loaded.overrides.get("switch_next_monitor").map(String::as_str),
            Some("")
        );

        // 3. Saving back to default strips entry cleanly (sparse invariant)
        let _ = save_hotkey_override_at(&path, "toggle_passthrough", "Ctrl+Alt+P")
            .expect("revert to default via save");
        let loaded2 = load_hotkey_overrides_from(&path);
        assert!(!loaded2.overrides.contains_key("toggle_passthrough"));
        assert_eq!(loaded2.overrides.len(), 1);

        // 4. Corrupted/truncated JSON safely falls back to defaults with zero panic
        fs::write(&path, "{ \"version\": 1, \"overrides\": { \"broken").unwrap();
        assert_eq!(load_hotkey_overrides_from(&path), HotkeyOverrides::default());

        // 5. Flat map compatibility + skipping invalid/deprecated entries while preserving valid ones
        fs::write(
            &path,
            r#"{
                "toggle_fullscreen_alt_enter": "Ctrl+Alt+F",
                "toggle_hud": "F5",
                "cycle_resolution": "Win+R",
                "toggle_passthrough": "ctrl+alt+shift+p",
                "switch_next_monitor": ""
            }"#,
        )
        .unwrap();
        let cleaned = load_hotkey_overrides_from(&path);
        assert_eq!(cleaned.overrides.len(), 2);
        assert_eq!(
            cleaned.overrides.get("toggle_passthrough").map(String::as_str),
            Some("Ctrl+Alt+Shift+P")
        );
        assert_eq!(
            cleaned.overrides.get("switch_next_monitor").map(String::as_str),
            Some("")
        );

        // 6. Manual valid A <-> B swap is preserved intact
        fs::write(
            &path,
            r#"{
                "version": 1,
                "overrides": {
                    "toggle_hud": "Ctrl+Alt+P",
                    "toggle_passthrough": "Ctrl+Alt+T"
                }
            }"#,
        )
        .unwrap();
        let swapped = load_hotkey_overrides_from(&path);
        assert_eq!(
            swapped.overrides.get("toggle_hud").map(String::as_str),
            Some("Ctrl+Alt+P")
        );
        assert_eq!(
            swapped.overrides.get("toggle_passthrough").map(String::as_str),
            Some("Ctrl+Alt+T")
        );

        // 7. Manual duplicate key auto-resolves without ambiguity (default holder wins, else earlier entry)
        fs::write(
            &path,
            r#"{
                "version": 1,
                "overrides": {
                    "toggle_hud": "Ctrl+Alt+R",
                    "toggle_passthrough": "Ctrl+Alt+F",
                    "switch_next_monitor": "Ctrl+Alt+F"
                }
            }"#,
        )
        .unwrap();
        let resolved_ov = load_hotkey_overrides_from(&path);
        // toggle_hud collided with cycle_resolution's default Ctrl+Alt+R -> dropped
        assert!(!resolved_ov.overrides.contains_key("toggle_hud"));
        // toggle_passthrough & switch_next_monitor both wanted Ctrl+Alt+F -> earlier toggle_passthrough wins
        assert_eq!(
            resolved_ov.overrides.get("toggle_passthrough").map(String::as_str),
            Some("Ctrl+Alt+F")
        );
        assert!(!resolved_ov.overrides.contains_key("switch_next_monitor"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn t_hk_05_live_win32_probe_with_overrides_rebind_disable_and_zero_residue() {
        use std::sync::mpsc;
        use windows::Win32::{
            Foundation::HWND,
            UI::Input::KeyboardAndMouse::{
                RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
            },
        };

        // 1. Baseline 20-item scan
        let baseline = probe_hotkey_conflicts();
        assert_eq!(baseline.total_count, 21);
        assert_eq!(baseline.customized_count, 0);
        assert_eq!(
            baseline.conflict_count,
            baseline.items.iter().filter(|i| i.conflicted).count()
        );
        let free_item = baseline
            .items
            .iter()
            .find(|i| !i.conflicted)
            .expect("at least one viewer hotkey must be free on the test machine");
        let target_spec = find_hotkey_spec(&free_item.id).expect("spec must exist");

        // Pick a free custom combo not in VIEWER_HOTKEYS and not occupied by the host OS
        let candidate_customs = [
            "Ctrl+Alt+Shift+F9",
            "Ctrl+Alt+Shift+F10",
            "Ctrl+Alt+Shift+F11",
            "Ctrl+Alt+Shift+9",
            "Ctrl+Alt+Shift+8",
        ];
        let free_custom = candidate_customs
            .iter()
            .map(|c| parse_hotkey_combo(c).unwrap())
            .find(|p| unsafe {
                let ok = RegisterHotKey(
                    HWND::default(),
                    0x7F02,
                    HOT_KEY_MODIFIERS(p.mods | MOD_NOREPEAT.0),
                    p.vk,
                )
                .is_ok();
                if ok {
                    let _ = UnregisterHotKey(HWND::default(), 0x7F02);
                }
                ok
            })
            .expect("at least one candidate custom hotkey must be free");

        // 2. Helper thread occupies target_spec's default global hotkey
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

        // 3. Default probe detects conflict
        let during = probe_hotkey_conflicts();
        assert_eq!(during.total_count, 21);
        assert!(during.conflict_count >= 1);
        let item_during = during
            .items
            .iter()
            .find(|i| i.id == target_spec.id)
            .expect("target item present");
        assert!(item_during.conflicted);
        assert!(!item_during.customized);
        assert!(!item_during.disabled);
        assert!(!item_during.suggestion.is_empty());

        // 4. Rebinding to a free custom combo clears the conflict
        let mut ov_rebound = HotkeyOverrides::default();
        ov_rebound
            .overrides
            .insert(target_spec.id.to_string(), free_custom.canonical.clone());
        let rebound_report = probe_hotkey_conflicts_with_overrides(&ov_rebound);
        assert_eq!(rebound_report.total_count, 21);
        assert_eq!(rebound_report.customized_count, 1);
        let item_rebound = rebound_report
            .items
            .iter()
            .find(|i| i.id == target_spec.id)
            .unwrap();
        assert_eq!(item_rebound.combo, free_custom.canonical);
        assert_eq!(item_rebound.default_combo, target_spec.combo);
        assert!(!item_rebound.conflicted);
        assert!(item_rebound.customized);
        assert!(!item_rebound.disabled);
        assert!(item_rebound.suggestion.is_empty());

        // 5. Disabling via "" marks disabled=true, customized=true, conflicted=false, suggestion=""
        let mut ov_disabled = HotkeyOverrides::default();
        ov_disabled
            .overrides
            .insert(target_spec.id.to_string(), String::new());
        let disabled_report = probe_hotkey_conflicts_with_overrides(&ov_disabled);
        assert_eq!(disabled_report.total_count, 21);
        assert_eq!(disabled_report.customized_count, 1);
        let item_disabled = disabled_report
            .items
            .iter()
            .find(|i| i.id == target_spec.id)
            .unwrap();
        assert_eq!(item_disabled.combo, "");
        assert_eq!(item_disabled.default_combo, target_spec.combo);
        assert!(!item_disabled.conflicted);
        assert!(item_disabled.customized);
        assert!(item_disabled.disabled);
        assert!(item_disabled.suggestion.is_empty());

        // 6. Release foreign hotkey and join helper thread
        let _ = release_tx.send(());
        holder.join().expect("helper thread must exit cleanly");

        // 7. Re-probe after release -> conflict cleared
        let after = probe_hotkey_conflicts();
        let item_after = after
            .items
            .iter()
            .find(|i| i.id == target_spec.id)
            .expect("target item present");
        assert!(!item_after.conflicted);
        assert!(item_after.suggestion.is_empty());

        // 8. Prove ZERO RESIDUE on both default and custom hotkeys
        unsafe {
            RegisterHotKey(
                HWND::default(),
                0x7F01,
                HOT_KEY_MODIFIERS(mods | MOD_NOREPEAT.0),
                vk,
            )
            .expect("probe must leave zero default hotkey residue");
            UnregisterHotKey(HWND::default(), 0x7F01)
                .expect("post-check default unregister must succeed");

            RegisterHotKey(
                HWND::default(),
                0x7F03,
                HOT_KEY_MODIFIERS(free_custom.mods | MOD_NOREPEAT.0),
                free_custom.vk,
            )
            .expect("probe must leave zero custom hotkey residue");
            UnregisterHotKey(HWND::default(), 0x7F03)
                .expect("post-check custom unregister must succeed");
        }
    }

    #[test]
    fn t_hk_06_hot_reload_watcher_detects_edit_disable_delete_and_passthrough_safety() {
        let unique = format!(
            "sw_hk_watch_{}_{}",
            std::process::id(),
            HOTKEY_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hotkeys.json");

        // 1. Initial watcher on missing file -> default 20 entries including toggle_privacy_curtain
        let initial = ResolvedHotkeys::defaults();
        assert_eq!(
            initial.combo_for("toggle_privacy_curtain"),
            Some("Ctrl+Alt+B")
        );
        assert_eq!(
            initial.lookup(HK_MOD_CONTROL | HK_MOD_ALT, 0x42, false),
            Some(HotkeyAction::TogglePrivacyCurtain)
        );
        assert!(initial.has_passthrough_toggle_binding());

        let mut watcher = HotkeyFileWatcher::from_path(path.clone(), initial);
        assert!(watcher.poll_if_changed().is_none());

        // 2. Write custom override rebinding privacy curtain & disabling toggle_passthrough
        let mut ov = HotkeyOverrides::default();
        ov.overrides.insert(
            "toggle_privacy_curtain".to_string(),
            "Ctrl+Alt+Shift+B".to_string(),
        );
        ov.overrides
            .insert("toggle_passthrough".to_string(), String::new());
        save_hotkey_overrides_to(&path, &ov).unwrap();

        let reloaded = watcher
            .poll_if_changed()
            .expect("watcher must detect newly written hotkeys.json");
        assert_eq!(
            reloaded.combo_for("toggle_privacy_curtain"),
            Some("Ctrl+Alt+Shift+B")
        );
        assert!(
            !reloaded.has_passthrough_toggle_binding(),
            "disabled toggle_passthrough must signal passthrough escape guard"
        );
        // Immediate second poll with untouched file -> None (zero churn)
        assert!(watcher.poll_if_changed().is_none());

        // 3. Delete hotkeys.json (reset to defaults) -> watcher restores defaults cleanly
        fs::remove_file(&path).unwrap();
        let restored = watcher
            .poll_if_changed()
            .expect("watcher must detect deletion and revert to defaults");
        assert_eq!(
            restored.combo_for("toggle_privacy_curtain"),
            Some("Ctrl+Alt+B")
        );
        assert!(restored.has_passthrough_toggle_binding());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hotkeys_21_unique_and_relative_mouse_escapes_passthrough() {
        assert_eq!(VIEWER_HOTKEYS.len(), 21);
        assert_eq!(VIEWER_HOTKEYS[3].id, "toggle_relative_mouse");
        assert_eq!(VIEWER_HOTKEYS[3].combo, "Ctrl+Alt+G");
        assert_eq!(VIEWER_HOTKEYS[3].mods, HK_MOD_CONTROL | HK_MOD_ALT);
        assert_eq!(VIEWER_HOTKEYS[3].vk, 0x47);
        assert_eq!(VIEWER_HOTKEYS[3].action, "开启/退出相对鼠标模式 (3D/游戏)");
        assert_eq!(VIEWER_HOTKEYS[3].category, "view");
        assert_eq!(VIEWER_HOTKEYS[3].hotkey_action, HotkeyAction::ToggleRelativeMouse);

        let resolved = ResolvedHotkeys::defaults();
        assert_eq!(resolved.combo_for("toggle_relative_mouse"), Some("Ctrl+Alt+G"));

        // Normal mode: Ctrl+Alt+G toggles relative mouse
        assert_eq!(
            resolved.lookup_with_modes(HK_MOD_CONTROL | HK_MOD_ALT, 0x47, false, false),
            Some(HotkeyAction::ToggleRelativeMouse)
        );
        // Passthrough mode with relative mouse OFF: Ctrl+Alt+G passes through to remote (None)
        assert_eq!(
            resolved.lookup_with_modes(HK_MOD_CONTROL | HK_MOD_ALT, 0x47, true, false),
            None
        );
        // Passthrough mode with relative mouse ON: Ctrl+Alt+G MUST STILL ESCAPE!
        assert_eq!(
            resolved.lookup_with_modes(HK_MOD_CONTROL | HK_MOD_ALT, 0x47, true, true),
            Some(HotkeyAction::ToggleRelativeMouse)
        );
        // Passthrough toggle always escapes regardless of relative_mouse_mode
        assert_eq!(
            resolved.lookup_with_modes(HK_MOD_CONTROL | HK_MOD_ALT, 0x50, true, true),
            Some(HotkeyAction::TogglePassthrough)
        );
        // Other shortcuts stay suppressed in passthrough mode even when relative_mouse_mode is ON
        assert_eq!(
            resolved.lookup_with_modes(HK_MOD_CONTROL | HK_MOD_ALT, 0x54, true, true),
            None
        );
    }
}
