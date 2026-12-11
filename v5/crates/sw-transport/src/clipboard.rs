//! Loop-free bidirectional UTF-8 clipboard synchronization helper.
//!
//! On Windows, uses lightweight `GetClipboardSequenceNumber()` polling (~50ns, zero clipboard lock!)
//! to detect local `Ctrl+C` updates, converts `CF_UNICODETEXT` <-> UTF-8, and tracks the last
//! applied content hash so incoming remote clipboard updates NEVER echo back in a ping-pong loop.

use std::path::PathBuf;
use sw_proto::ClipboardTextPacket;

/// Fast non-cryptographic 64-bit FNV-1a hash for clipboard deduplication.
pub fn hash_clipboard_text(text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in text.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Stateful, loop-free clipboard synchronizer shared by both `sw-host` and `sw-client`.
pub struct ClipboardSync {
    last_seq: u32,
    last_hash: u64,
    tx_seq: u32,
}

impl Default for ClipboardSync {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardSync {
    pub fn new() -> Self {
        let initial_seq = platform::clipboard_seq_number();
        let initial_hash = platform::read_clipboard_utf8()
            .map(|s| hash_clipboard_text(&s))
            .unwrap_or(0);
        Self {
            last_seq: initial_seq,
            last_hash: initial_hash,
            tx_seq: 1,
        }
    }

    /// Checks whether the local OS clipboard changed since the last poll/apply.
    /// Returns `Some(ClipboardTextPacket)` only for genuine new local text (bounded to 48 KiB).
    pub fn poll_local_change(&mut self) -> Option<ClipboardTextPacket> {
        let seq = platform::clipboard_seq_number();
        if seq == self.last_seq {
            return None;
        }
        self.last_seq = seq;
        let text = platform::read_clipboard_utf8()?;
        if text.is_empty() {
            return None;
        }
        let truncated = truncate_utf8_bytes(&text, ClipboardTextPacket::MAX_BYTES);
        let h = hash_clipboard_text(truncated);
        if h == self.last_hash {
            return None;
        }
        self.last_hash = h;
        let pkt = ClipboardTextPacket {
            seq: self.tx_seq,
            text: truncated.to_string(),
        };
        self.tx_seq = self.tx_seq.wrapping_add(1);
        Some(pkt)
    }

    /// Reads the current local clipboard immediately (for explicit 1-click "Send Clipboard" button).
    pub fn capture_current_now(&mut self) -> Option<ClipboardTextPacket> {
        let text = platform::read_clipboard_utf8()?;
        if text.is_empty() {
            return None;
        }
        let truncated = truncate_utf8_bytes(&text, ClipboardTextPacket::MAX_BYTES);
        self.last_hash = hash_clipboard_text(truncated);
        self.last_seq = platform::clipboard_seq_number();
        let pkt = ClipboardTextPacket {
            seq: self.tx_seq,
            text: truncated.to_string(),
        };
        self.tx_seq = self.tx_seq.wrapping_add(1);
        Some(pkt)
    }

    /// Applies incoming remote clipboard text without triggering a local echo loop.
    /// Returns `true` if the OS clipboard was updated.
    pub fn apply_remote(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let truncated = truncate_utf8_bytes(text, ClipboardTextPacket::MAX_BYTES);
        let h = hash_clipboard_text(truncated);
        if h == self.last_hash {
            return false;
        }
        if platform::write_clipboard_utf8(truncated) {
            self.last_hash = h;
            self.last_seq = platform::clipboard_seq_number();
            true
        } else {
            false
        }
    }
}

/// Reads file/folder paths currently stored on the OS clipboard (`CF_HDROP` on Windows).
///
/// Returns an empty `Vec` if the clipboard holds no files or on unsupported platforms.
pub fn read_clipboard_files() -> Vec<PathBuf> {
    platform::read_clipboard_files()
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(windows)]
mod platform {
    use core::ffi::c_void;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::time::Duration;

    const CF_UNICODETEXT: u32 = 13;
    const CF_HDROP: u32 = 15;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const MAX_CLIPBOARD_FILES: u32 = 64;
    const MAX_CLIPBOARD_PATH_CHARS: u32 = 4096;

    #[link(name = "user32")]
    extern "system" {
        fn GetClipboardSequenceNumber() -> u32;
        fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *mut c_void;
        fn SetClipboardData(format: u32, mem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GlobalFree(mem: *mut c_void) -> *mut c_void;
        fn GlobalLock(mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(mem: *mut c_void) -> i32;
        fn GlobalSize(mem: *mut c_void) -> usize;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn DragQueryFileW(
            hdrop: *mut c_void,
            i_file: u32,
            lpsz_file: *mut u16,
            cch: u32,
        ) -> u32;
    }

    /// RAII guard guaranteeing `CloseClipboard()` is ALWAYS invoked even on early return or panic.
    struct ClipboardGuard;

    impl ClipboardGuard {
        fn open_with_retry(attempts: usize, delay: Duration) -> Option<Self> {
            for attempt in 0..attempts.max(1) {
                if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                    return Some(Self);
                }
                if attempt + 1 < attempts {
                    std::thread::sleep(delay);
                }
            }
            None
        }
    }

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    pub fn clipboard_seq_number() -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    pub fn read_clipboard_utf8() -> Option<String> {
        let _guard = ClipboardGuard::open_with_retry(1, Duration::ZERO)?;
        unsafe {
            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle.is_null() {
                return None;
            }
            let bytes = GlobalSize(handle);
            if bytes < 2 {
                return None;
            }
            let ptr = GlobalLock(handle) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let max_u16 = (bytes / 2).min(64 * 1024);
            let slice = std::slice::from_raw_parts(ptr, max_u16);
            let nul = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let text = String::from_utf16_lossy(&slice[..nul]);
            let _ = GlobalUnlock(handle);
            Some(text)
        }
    }

    pub fn write_clipboard_utf8(text: &str) -> bool {
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.push(0);
        let byte_len = wide.len() * std::mem::size_of::<u16>();

        let Some(_guard) = ClipboardGuard::open_with_retry(2, Duration::from_millis(10)) else {
            return false;
        };
        unsafe {
            if EmptyClipboard() == 0 {
                return false;
            }
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if hmem.is_null() {
                return false;
            }
            let dst = GlobalLock(hmem) as *mut u16;
            if dst.is_null() {
                let _ = GlobalFree(hmem);
                return false;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                let _ = GlobalFree(hmem);
                return false;
            }
            true
        }
    }

    /// Reads file/folder paths from the Windows `CF_HDROP` clipboard format.
    ///
    /// SAFETY: The handle returned by `GetClipboardData(CF_HDROP)` is owned by the Windows
    /// clipboard manager — we MUST NOT call `DragFinish()` on it (doing so corrupts clipboard memory).
    pub fn read_clipboard_files() -> Vec<PathBuf> {
        let Some(_guard) = ClipboardGuard::open_with_retry(3, Duration::from_millis(15)) else {
            return Vec::new();
        };
        unsafe {
            let hdrop = GetClipboardData(CF_HDROP);
            if hdrop.is_null() {
                return Vec::new();
            }
            let count = DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0)
                .min(MAX_CLIPBOARD_FILES);
            let mut paths = Vec::with_capacity(count as usize);
            for idx in 0..count {
                let needed = DragQueryFileW(hdrop, idx, std::ptr::null_mut(), 0);
                if needed == 0 || needed > MAX_CLIPBOARD_PATH_CHARS {
                    continue;
                }
                let mut buf = vec![0u16; (needed as usize) + 1];
                let copied = DragQueryFileW(hdrop, idx, buf.as_mut_ptr(), buf.len() as u32);
                if copied > 0 {
                    let len = (copied as usize).min(buf.len());
                    let os = OsString::from_wide(&buf[..len]);
                    paths.push(PathBuf::from(os));
                }
            }
            paths
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use std::path::PathBuf;

    pub fn clipboard_seq_number() -> u32 {
        0
    }
    pub fn read_clipboard_utf8() -> Option<String> {
        None
    }
    pub fn write_clipboard_utf8(_text: &str) -> bool {
        false
    }
    pub fn read_clipboard_files() -> Vec<PathBuf> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_truncation_preserves_multibyte_chinese_boundaries() {
        let s = "丝滑远控SilkWarp中文剪贴板测试";
        for cap in 1..=s.len() {
            let cut = truncate_utf8_bytes(s, cap);
            assert!(cut.len() <= cap);
            assert!(s.starts_with(cut));
        }
    }

    #[test]
    fn clipboard_hash_deduplicates_identical_text() {
        let a = hash_clipboard_text("hello SilkWarp v5");
        let b = hash_clipboard_text("hello SilkWarp v5");
        let c = hash_clipboard_text("hello SilkWarp v5!");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }
}
