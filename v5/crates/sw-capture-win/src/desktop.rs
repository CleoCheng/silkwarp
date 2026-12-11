//! Safe Windows input-desktop synchronization for `LocalSystem` service workers.
//!
//! When `sw-host` runs inside the active console user session as `LocalSystem`, Windows switches
//! the active input desktop between `"Default"` (normal user desktop) and `"Winlogon"` (lock
//! screen, UAC Secure Desktop, `Ctrl+Alt+Del` SAS screen) or `"Screen-saver"`.
//!
//! Calling `sync_thread_to_input_desktop()` attaches the calling OS thread to the currently
//! active input desktop so DXGI/GDI screen capture and `SendInput()` seamlessly penetrate
//! lock screens and UAC prompts without returning `ERROR_ACCESS_DENIED`.
//!
//! Handle-safety invariants:
//! - Every `HDESK` returned by `OpenInputDesktop()` is wrapped in RAII `OwnedDesktop` and ALWAYS
//!   closed via `CloseDesktop()` on scope exit (even after `SetThreadDesktop()` succeeds — Windows
//!   retains an internal kernel reference for the thread while the process handle table entry is freed).
//! - The system handle returned by `GetThreadDesktop(GetCurrentThreadId())` is NEVER passed to
//!   `CloseDesktop()`.

/// Returns `true` if `name` represents a non-default Windows secure desktop (e.g. `"Winlogon"`, `"Screen-saver"`).
pub fn is_secure_desktop_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("Default")
}

#[cfg(windows)]
mod win_desktop {
    use anyhow::{anyhow, Result};
    use windows::Win32::{
        Foundation::HANDLE,
        System::{
            StationsAndDesktops::{
                CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop,
                SetThreadDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK, UOI_NAME,
            },
            Threading::GetCurrentThreadId,
        },
    };

    const DESKTOP_READOBJECTS: u32 = 0x0001;
    const DESKTOP_CREATEWINDOW: u32 = 0x0002;
    const DESKTOP_CREATEMENU: u32 = 0x0004;
    const DESKTOP_HOOKCONTROL: u32 = 0x0008;
    const DESKTOP_JOURNALRECORD: u32 = 0x0010;
    const DESKTOP_JOURNALPLAYBACK: u32 = 0x0020;
    const DESKTOP_ENUMERATE: u32 = 0x0040;
    const DESKTOP_WRITEOBJECTS: u32 = 0x0080;
    const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;

    const DESKTOP_ALL_ACCESS_MASK: u32 = DESKTOP_READOBJECTS
        | DESKTOP_CREATEWINDOW
        | DESKTOP_CREATEMENU
        | DESKTOP_HOOKCONTROL
        | DESKTOP_JOURNALRECORD
        | DESKTOP_JOURNALPLAYBACK
        | DESKTOP_ENUMERATE
        | DESKTOP_WRITEOBJECTS
        | DESKTOP_SWITCHDESKTOP;

    const DESKTOP_FALLBACK_ACCESS_MASK: u32 =
        DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_SWITCHDESKTOP;

    /// RAII wrapper for `HDESK` handles acquired from `OpenInputDesktop`.
    struct OwnedDesktop(HDESK);

    impl Drop for OwnedDesktop {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseDesktop(self.0);
                }
            }
        }
    }

    fn query_desktop_name(hdesk: HDESK) -> Option<String> {
        if hdesk.is_invalid() {
            return None;
        }
        let mut buf = [0u16; 128];
        let mut needed = 0u32;
        let ok = unsafe {
            GetUserObjectInformationW(
                HANDLE(hdesk.0),
                UOI_NAME,
                Some(buf.as_mut_ptr().cast()),
                (buf.len() * std::mem::size_of::<u16>()) as u32,
                Some(&mut needed),
            )
            .is_ok()
        };
        if !ok {
            return None;
        }
        let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        if nul == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..nul]))
    }

    fn open_active_input_desktop(access: u32) -> Result<OwnedDesktop> {
        let hdesk =
            unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(access)) }
                .map_err(|e| anyhow!("OpenInputDesktop(0x{access:X}) failed: {e}"))?;
        if hdesk.is_invalid() {
            return Err(anyhow!("OpenInputDesktop returned invalid HDESK"));
        }
        Ok(OwnedDesktop(hdesk))
    }

    /// Queries the name of the current OS input desktop (e.g. `"Default"` or `"Winlogon"`).
    pub fn current_input_desktop_name() -> Option<String> {
        let desk = open_active_input_desktop(DESKTOP_READOBJECTS).ok()?;
        query_desktop_name(desk.0)
    }

    /// Queries the name of the desktop currently assigned to the calling thread.
    ///
    /// Note: `GetThreadDesktop` returns a borrowed system handle that MUST NOT be closed.
    pub fn current_thread_desktop_name() -> Option<String> {
        let hdesk = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
        query_desktop_name(hdesk)
    }

    /// Synchronizes the calling OS thread to the active Windows input desktop if it differs,
    /// returning `(switched, input_desktop_name)` using a single `OpenInputDesktop` handle.
    ///
    /// Returns:
    /// - `Ok((true, name))` if the calling thread was genuinely switched to a different desktop.
    /// - `Ok((false, name))` if the thread was already attached to the active input desktop.
    /// - `Err(_)` if opening or switching the desktop failed (e.g. non-elevated token on UAC).
    pub fn sync_thread_to_input_desktop_with_name() -> Result<(bool, Option<String>)> {
        let input_desk = open_active_input_desktop(DESKTOP_ALL_ACCESS_MASK)
            .or_else(|_| open_active_input_desktop(DESKTOP_FALLBACK_ACCESS_MASK))
            .or_else(|_| open_active_input_desktop(DESKTOP_READOBJECTS))?;

        let input_name = query_desktop_name(input_desk.0);
        let thread_name = current_thread_desktop_name();

        if let (Some(in_n), Some(th_n)) = (input_name.as_deref(), thread_name.as_deref()) {
            if in_n.eq_ignore_ascii_case(th_n) {
                return Ok((false, input_name));
            }
        }

        unsafe {
            SetThreadDesktop(input_desk.0)
                .map_err(|e| anyhow!("SetThreadDesktop({input_name:?}) failed: {e}"))?;
        }
        tracing::info!(
            from = ?thread_name,
            to = ?input_name,
            "Synchronized worker thread to active Windows input desktop"
        );
        // `OwnedDesktop::drop` closes `input_desk.0` cleanly here; Windows retains the thread's reference.
        Ok((true, input_name))
    }

    /// Synchronizes the calling OS thread to the active Windows input desktop if it differs.
    ///
    /// Returns:
    /// - `Ok(true)` if the calling thread was genuinely switched to a different desktop.
    /// - `Ok(false)` if the thread was already attached to the active input desktop.
    /// - `Err(_)` if opening or switching the desktop failed (e.g. non-elevated token on UAC).
    pub fn sync_thread_to_input_desktop() -> Result<bool> {
        sync_thread_to_input_desktop_with_name().map(|(switched, _)| switched)
    }
}

#[cfg(not(windows))]
mod win_desktop {
    use anyhow::Result;

    pub fn current_input_desktop_name() -> Option<String> {
        None
    }

    pub fn current_thread_desktop_name() -> Option<String> {
        None
    }

    pub fn sync_thread_to_input_desktop_with_name() -> Result<(bool, Option<String>)> {
        Ok((false, None))
    }

    pub fn sync_thread_to_input_desktop() -> Result<bool> {
        Ok(false)
    }
}

pub use win_desktop::{
    current_input_desktop_name, current_thread_desktop_name, sync_thread_to_input_desktop,
    sync_thread_to_input_desktop_with_name,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secure_desktop_name_classifier_handles_default_and_winlogon() {
        assert!(!is_secure_desktop_name("Default"));
        assert!(!is_secure_desktop_name("default"));
        assert!(!is_secure_desktop_name("  "));
        assert!(is_secure_desktop_name("Winlogon"));
        assert!(is_secure_desktop_name("Screen-saver"));
    }

    #[cfg(windows)]
    #[test]
    fn desktop_name_queries_and_sync_do_not_leak_or_panic() {
        let th = current_thread_desktop_name();
        let inp = current_input_desktop_name();
        assert!(th.is_some(), "thread desktop name should be readable");
        // Calling combined sync on the current interactive desktop should be a clean no-op Ok((false, Some(_))).
        let (switched, synced_name) =
            sync_thread_to_input_desktop_with_name().expect("sync_thread_to_input_desktop_with_name");
        assert_eq!(synced_name, inp);
        let switched_legacy = sync_thread_to_input_desktop().expect("sync_thread_to_input_desktop");
        if let (Some(t), Some(i)) = (&th, &inp) {
            if t.eq_ignore_ascii_case(i) {
                assert!(!switched);
                assert!(!switched_legacy);
            }
        }
    }
}
