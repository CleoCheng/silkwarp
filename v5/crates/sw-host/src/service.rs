//! Optional Windows System Service mode (`SilkWarpV5HostSvc`) for `sw-host`.
//!
//! Architecture:
//! - Single binary (`sw-host.exe`) implements SCM registration/uninstallation/status queries,
//!   a Session 0 `LocalSystem` supervisor (`--service-run`), and an active-console-session
//!   `SYSTEM` worker (`--service-worker`) launched via `WTSGetActiveConsoleSessionId` +
//!   `OpenProcessToken` -> `DuplicateTokenEx` -> `SetTokenInformation(TokenSessionId)` ->
//!   `CreateProcessAsUserW` on `winsta0\default`.
//! - Security & privacy:
//!   - `networkSecret` NEVER appears in SCM `lpBinaryPathName`, worker command lines, or logs.
//!   - Service executable is staged into ACL-hardened `%ProgramData%\SilkWarpV5\bin\sw-host.exe`
//!     (never registered from user-writable `%LOCALAPPDATA%`), preventing local privilege
//!     escalation to `NT AUTHORITY\SYSTEM` and avoiding file locks during non-elevated updates.
//!   - `%ProgramData%\SilkWarpV5`, `bin/`, and `logs/` are verified against symlinks / NTFS
//!     reparse points and locked to Owner=`Administrators` (`BA`) with protected non-inherited
//!     DACL `D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)` strictly via handle-based `SetSecurityInfo`
//!     after `GetFileInformationByHandle` validation (zero path-based `SetNamedSecurityInfoW`).
//!   - All foreign entries in `%ProgramData%\SilkWarpV5\bin\` (pre-planted `.dll`, `.local`,
//!     `.manifest`, subdirectories, reparse points) are purged after locking `bin/` and re-verified
//!     empty of foreign files immediately before service start/reload.
//!   - `service-config.json` and staged `sw-host.exe` are written via CSPRNG-named temporary
//!     files opened with `CREATE_NEW` + explicit `SECURITY_ATTRIBUTES` (`D:P(A;;FA;;;SY)(A;;FA;;;BA)`),
//!     then atomically moved into a fresh MFT inode and Owner+DACL hardened by handle. Fresh
//!     installs, legacy path migrations, and NTFS hard links (`nNumberOfLinks > 1`) unconditionally
//!     force restaging into a brand-new inode to isolate any pre-opened attacker handles.
//!   - All Win32 handles (`HANDLE`, `SC_HANDLE`, `HKEY`, `PSECURITY_DESCRIPTOR`) use RAII Drop guards.
//!   - `SendSAS(FALSE)` is dynamically resolved from `sas.dll` via
//!     `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` + `GetProcAddress` and cached in a
//!     process-lifetime `OnceLock` (zero DLL search-order hijacking or static link risk).

#![cfg_attr(not(windows), allow(dead_code))]

use anyhow::{anyhow, Context, Result};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as StdOrdering};
use std::sync::Arc;

pub const SERVICE_NAME: &str = "SilkWarpV5HostSvc";
pub const SERVICE_DISPLAY_NAME: &str = "SilkWarp v5 Native Host Service";
pub const SERVICE_DESCRIPTION: &str =
    "SilkWarp v5 原生受控系统服务（支持锁屏/UAC 安全桌面穿透与 Ctrl+Alt+Del）";
pub const SERVICE_MUTEX_NAME: &str = "Global\\SilkWarpV5HostServiceActive";
pub const CONFIG_ACL_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";
pub const PROTECTED_DIR_ACL_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
pub const PROTECTED_DIR_OWNER_DACL_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
pub const PROTECTED_FILE_OWNER_DACL_SDDL: &str = "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)";
pub const MUTEX_ACL_SDDL: &str = "D:(A;;0x001F0001;;;SY)(A;;0x001F0001;;;BA)(A;;0x00100000;;;AU)";
pub const INVALID_SESSION_ID: u32 = 0xFFFF_FFFF;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_schema_version() -> u32 {
    1
}
fn default_bind() -> String {
    "0.0.0.0:19850".to_string()
}
fn default_codec() -> String {
    "hevc".to_string()
}
fn default_fps() -> u16 {
    60
}
fn default_bitrate_kbps() -> u32 {
    20_000
}
fn default_true() -> bool {
    true
}

/// Persistent ACL-protected host service configuration (`service-config.json`).
///
/// `fmt::Debug` unconditionally redacts `network_secret` as `"[REDACTED]"` so secrets never
/// leak into diagnostics or tracing output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceHostConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default = "default_codec")]
    pub codec: String,
    #[serde(default = "default_fps")]
    pub fps: u16,
    #[serde(default = "default_bitrate_kbps")]
    pub bitrate_kbps: u32,
    #[serde(default)]
    pub monitor: u32,
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    #[serde(default)]
    pub mute_host_on_connect: bool,
    #[serde(default = "default_true")]
    pub ars_enabled: bool,
    #[serde(default)]
    pub relay_endpoints: Vec<String>,
    #[serde(default)]
    pub host_id: String,
    #[serde(default)]
    pub network_secret: String,
    #[serde(default)]
    pub mic_device: String,
}

impl Default for ServiceHostConfig {
    fn default() -> Self {
        Self {
            schema_version: default_schema_version(),
            bind: default_bind(),
            codec: default_codec(),
            fps: default_fps(),
            bitrate_kbps: default_bitrate_kbps(),
            monitor: 0,
            audio_enabled: true,
            mute_host_on_connect: false,
            ars_enabled: true,
            relay_endpoints: Vec::new(),
            host_id: String::new(),
            network_secret: String::new(),
            mic_device: String::new(),
        }
    }
}

impl fmt::Debug for ServiceHostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceHostConfig")
            .field("schema_version", &self.schema_version)
            .field("bind", &self.bind)
            .field("codec", &self.codec)
            .field("fps", &self.fps)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("monitor", &self.monitor)
            .field("audio_enabled", &self.audio_enabled)
            .field("mute_host_on_connect", &self.mute_host_on_connect)
            .field("ars_enabled", &self.ars_enabled)
            .field("relay_endpoints_count", &self.relay_endpoints.len())
            .field("host_id", &self.host_id)
            .field("mic_device", &self.mic_device)
            .field("network_secret", &"[REDACTED]")
            .finish()
    }
}

impl ServiceHostConfig {
    /// Validates and clamps numeric/network fields into safe operational bounds.
    pub fn validate_and_normalize(&mut self) -> Result<SocketAddr> {
        let trimmed_bind = self.bind.trim().to_string();
        let addr: SocketAddr = trimmed_bind
            .parse()
            .with_context(|| format!("invalid service bind address: '{trimmed_bind}'"))?;
        self.bind = addr.to_string();
        self.schema_version = 1;
        self.codec = match self.codec.trim().to_ascii_lowercase().as_str() {
            "av1" => "av1".to_string(),
            "h264" | "avc" => "h264".to_string(),
            _ => "hevc".to_string(),
        };
        self.fps = self.fps.clamp(30, 144);
        self.bitrate_kbps = self.bitrate_kbps.clamp(800, 80_000);
        self.relay_endpoints = self
            .relay_endpoints
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self.host_id = self.host_id.trim().to_string();
        self.network_secret = self.network_secret.trim().to_string();
        self.mic_device = self.mic_device.trim().to_string();
        Ok(addr)
    }
}

/// JSON status payload printed by `sw-host --service-status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatusReport {
    pub installed: bool,
    pub running: bool,
    pub state: String,
    pub start_type: String,
    pub binary_path: String,
    pub config_path: String,
    pub pid: u32,
}

pub fn default_program_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(pd) = std::env::var("ProgramData") {
            let trimmed = pd.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("SilkWarpV5");
            }
        }
        PathBuf::from(r"C:\ProgramData\SilkWarpV5")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/var/lib/silkwarp-v5")
    }
}

pub fn default_service_config_path() -> PathBuf {
    default_program_data_dir().join("service-config.json")
}

pub fn default_service_bin_dir() -> PathBuf {
    default_program_data_dir().join("bin")
}

/// Derives the protected service executable staging path inside `base_dir`
/// (`<base_dir>\bin\sw-host.exe` on Windows).
pub fn protected_service_binary_path_in(base_dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        base_dir.join("bin").join("sw-host.exe")
    }
    #[cfg(not(windows))]
    {
        base_dir.join("bin").join("sw-host")
    }
}

pub fn default_service_binary_path() -> PathBuf {
    protected_service_binary_path_in(&default_program_data_dir())
}

pub fn default_service_logs_dir() -> PathBuf {
    default_program_data_dir().join("logs")
}

/// Returns `true` if `meta` (from `fs::symlink_metadata`) represents a symbolic link or a
/// Windows NTFS reparse point (`FILE_ATTRIBUTE_REPARSE_POINT = 0x0400`, including junctions).
pub fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Rejects `path` if it exists and is a symlink or NTFS reparse point. Missing paths return `Ok(())`.
pub fn ensure_not_reparse_point(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) {
                return Err(anyhow!(
                    "refusing symlink or NTFS reparse point: {}",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(anyhow!(
            "failed to inspect symlink metadata for {}: {err}",
            path.display()
        )),
    }
}

/// Walks every path component from root down to `path`, rejecting `..` traversal components and
/// any existing symlink or NTFS reparse point along the entire prefix chain.
pub fn reject_reparse_point_in_ancestors(path: &Path) -> Result<()> {
    let mut cur = PathBuf::new();
    let mut saw_normal = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => cur.push(prefix.as_os_str()),
            Component::RootDir => cur.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(anyhow!(
                    "refusing parent-traversal component '..' in protected path: {}",
                    path.display()
                ));
            }
            Component::Normal(seg) => {
                saw_normal = true;
                cur.push(seg);
                ensure_not_reparse_point(&cur)?;
            }
        }
    }
    if !saw_normal {
        return Err(anyhow!("protected path is empty or root-only: {}", path.display()));
    }
    Ok(())
}

/// Computes the `Vec<u64>` word count guaranteeing 8-byte alignment and at least
/// `max(needed_bytes, min_struct_bytes)` bytes of capacity for Win32 variable-length structs.
pub(crate) fn aligned_u64_words_for_bytes(needed_bytes: usize, min_struct_bytes: usize) -> usize {
    needed_bytes
        .div_ceil(std::mem::size_of::<u64>())
        .max(min_struct_bytes.div_ceil(std::mem::size_of::<u64>()))
}

/// Returns `true` only for valid interactive console sessions (rejects both
/// `INVALID_SESSION_ID` `0xFFFF_FFFF` and Session 0 isolated services session).
pub(crate) fn is_interactive_console_session(session_id: u32) -> bool {
    session_id != INVALID_SESSION_ID && session_id != 0
}

/// Generates an unpredictable CSPRNG + monotonic-sequence sibling temp path inside `target`'s parent
/// directory so `CreateFileW(..., CREATE_NEW)` + `MoveFileExW` stays atomic on the same volume.
pub(crate) fn generate_random_temp_sibling_path(target: &Path) -> Result<PathBuf> {
    let parent = target
        .parent()
        .ok_or_else(|| anyhow!("target path has no parent directory: {}", target.display()))?;
    let leaf = target
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("target path has invalid file name: {}", target.display()))?;
    let seq = TEMP_FILE_SEQ.fetch_add(1, StdOrdering::Relaxed);
    let mut nonce = [0u8; 16];
    OsRng.fill_bytes(&mut nonce);
    let mut hex = String::with_capacity(32);
    for b in nonce {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(parent.join(format!(
        "{leaf}.{}.{}.{}.tmp",
        std::process::id(),
        seq,
        hex
    )))
}

/// Computes the exact SHA-256 digest of a regular file (rejecting symlinks/reparse points via
/// non-following handle verification on Windows).
pub(crate) fn compute_file_sha256_bytes(path: &Path) -> Result<[u8; 32]> {
    let mut file = {
        #[cfg(windows)]
        {
            win_svc::open_regular_file_for_read(path)?
        }
        #[cfg(not(windows))]
        {
            ensure_not_reparse_point(path)?;
            fs::File::open(path)
                .with_context(|| format!("failed to open file for SHA-256: {}", path.display()))?
        }
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("failed to read file for SHA-256: {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// Returns the hard-link count (`nNumberOfLinks` on Windows) of a regular non-reparse file.
pub(crate) fn file_hardlink_count(path: &Path) -> Result<u32> {
    win_svc::file_hardlink_count(path)
}

#[cfg(not(windows))]
fn is_directory_entry(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
        (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_dir()
    }
}

fn clear_readonly_on_regular_entry(path: &Path, meta: &fs::Metadata) -> Result<()> {
    if is_reparse_or_symlink(meta) {
        return Ok(());
    }
    #[cfg(windows)]
    {
        let _ = meta;
        win_svc::clear_readonly_by_handle(path)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = meta.permissions();
        let mode = perms.mode();
        if (mode & 0o200) == 0 {
            perms.set_mode(mode | 0o200);
            fs::set_permissions(path, perms).with_context(|| {
                format!("failed to restore owner-write permission on {}", path.display())
            })?;
        }
        Ok(())
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (path, meta);
        Ok(())
    }
}

fn remove_untrusted_entry(path: &Path, depth: usize) -> Result<()> {
    const MAX_PURGE_DEPTH: usize = 64;
    if depth > MAX_PURGE_DEPTH {
        return Err(anyhow!(
            "refusing to purge overly deep foreign directory tree (> {MAX_PURGE_DEPTH}): {}",
            path.display()
        ));
    }
    #[cfg(windows)]
    {
        win_svc::remove_untrusted_entry_by_handle(path, depth)
    }
    #[cfg(not(windows))]
    {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(anyhow!(
                    "failed to inspect foreign entry {}: {err}",
                    path.display()
                ));
            }
        };

        if is_reparse_or_symlink(&meta) {
            // NEVER recurse into or follow a symlink / reparse point.
            if is_directory_entry(&meta) {
                fs::remove_dir(path).with_context(|| {
                    format!(
                        "failed to remove foreign directory reparse point {}",
                        path.display()
                    )
                })?;
            } else {
                fs::remove_file(path).with_context(|| {
                    format!(
                        "failed to remove foreign symlink/reparse file {}",
                        path.display()
                    )
                })?;
            }
            return Ok(());
        }

        if meta.is_dir() {
            let _ = clear_readonly_on_regular_entry(path, &meta);
            let read_dir = fs::read_dir(path).with_context(|| {
                format!(
                    "failed to enumerate foreign subdirectory {}",
                    path.display()
                )
            })?;
            for child_res in read_dir {
                let child = child_res.with_context(|| {
                    format!(
                        "failed to read entry inside foreign subdirectory {}",
                        path.display()
                    )
                })?;
                remove_untrusted_entry(&child.path(), depth + 1)?;
            }
            fs::remove_dir(path).with_context(|| {
                format!("failed to remove foreign subdirectory {}", path.display())
            })
        } else {
            clear_readonly_on_regular_entry(path, &meta)?;
            fs::remove_file(path)
                .with_context(|| format!("failed to remove foreign file {}", path.display()))
        }
    }
}

/// Purges every entry inside the ACL-locked `bin_dir` except a single regular non-reparse file
/// matching `keep_file_name` (case-insensitive, e.g. `sw-host.exe`), eliminating zero-race DLL
/// search-order hijacking from pre-planted non-KnownDLLs, `.local`, `.manifest`, subdirs, or
/// reparse points. Any unremovable foreign entry aborts installation with `Err`.
pub(crate) fn purge_foreign_entries_in_bin_dir(
    bin_dir: &Path,
    keep_file_name: &str,
) -> Result<usize> {
    reject_reparse_point_in_ancestors(bin_dir)?;
    let child_names = win_svc::enumerate_dir_children_no_follow(bin_dir)?;

    let mut removed = 0usize;
    for child_name in child_names {
        let entry_path = bin_dir.join(&child_name);
        let entry_meta = fs::symlink_metadata(&entry_path).with_context(|| {
            format!(
                "inspect symlink metadata for entry in protected bin dir: {}",
                entry_path.display()
            )
        })?;
        let is_allowed_keep = !is_reparse_or_symlink(&entry_meta)
            && entry_meta.is_file()
            && child_name
                .to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(keep_file_name));
        if is_allowed_keep {
            continue;
        }
        remove_untrusted_entry(&entry_path, 0).with_context(|| {
            format!(
                "refusing to proceed with unremovable foreign entry in {}: {}",
                bin_dir.display(),
                entry_path.display()
            )
        })?;
        removed += 1;
    }
    Ok(removed)
}

/// Verifies immediately before starting/reloading the service that `bin_dir` contains ONLY
/// the regular non-reparse `allowed_file_name` (e.g. `sw-host.exe`) and zero foreign entries.
pub(crate) fn verify_bin_dir_contains_only(
    bin_dir: &Path,
    allowed_file_name: &str,
) -> Result<()> {
    reject_reparse_point_in_ancestors(bin_dir)?;
    let child_names = win_svc::enumerate_dir_children_no_follow(bin_dir)?;

    let mut saw_allowed = false;
    for child_name in child_names {
        let entry_path = bin_dir.join(&child_name);
        let meta = fs::symlink_metadata(&entry_path)
            .with_context(|| format!("verify symlink metadata for {}", entry_path.display()))?;
        let is_allowed = !is_reparse_or_symlink(&meta)
            && meta.is_file()
            && child_name
                .to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(allowed_file_name));
        if is_allowed {
            saw_allowed = true;
        } else {
            return Err(anyhow!(
                "refusing to start service with unexpected foreign entry in {}: {}",
                bin_dir.display(),
                entry_path.display()
            ));
        }
    }
    if !saw_allowed {
        return Err(anyhow!(
            "expected staged binary '{}' missing from protected bin dir {}",
            allowed_file_name,
            bin_dir.display()
        ));
    }
    Ok(())
}

/// Extracts the leading executable path from an SCM `lpBinaryPathName` command line.
pub(crate) fn extract_exe_from_service_bin_path(bin_path_cmd: &str) -> Option<&str> {
    let trimmed = bin_path_cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let exe = &rest[..end];
        if exe.is_empty() {
            None
        } else {
            Some(exe)
        }
    } else {
        let exe = trimmed.split_whitespace().next()?;
        if exe.is_empty() {
            None
        } else {
            Some(exe)
        }
    }
}

/// Returns `true` only when `service_bin_path_cmd` parses to a non-reparse executable path
/// referring to `expected_exe`.
pub(crate) fn service_bin_path_points_to_exe(
    service_bin_path_cmd: &str,
    expected_exe: &Path,
) -> bool {
    let Some(extracted) = extract_exe_from_service_bin_path(service_bin_path_cmd) else {
        return false;
    };
    let extracted_path = Path::new(extracted);
    if reject_reparse_point_in_ancestors(extracted_path).is_err() {
        return false;
    }
    paths_refer_to_same_location(extracted_path, expected_exe)
}

/// Decides whether `install_or_update_service` must atomically re-stage `sw-host.exe` into a
/// brand-new MFT inode (`CREATE_NEW` + `&sa` + `MoveFileExW`) inside the locked `bin/` directory.
///
/// Whenever `running_from_staged == false`, forces restaging if ANY of the following holds:
/// - `existing_service_bin_path.is_none()` (fresh install),
/// - existing service's `lpBinaryPathName` does not already point to `staged_exe` (migration),
/// - `staged_exe` is missing, a reparse point, unreadable, or an NTFS hard link (`nNumberOfLinks != 1`),
/// - `staged_exe` SHA-256 differs from `src_hash`.
pub(crate) fn should_stage_protected_binary(
    running_from_staged: bool,
    existing_service_bin_path: Option<&str>,
    staged_exe: &Path,
    src_hash: &[u8; 32],
) -> bool {
    if running_from_staged {
        return false;
    }
    let Some(prev_bin) = existing_service_bin_path else {
        return true;
    };
    if !service_bin_path_points_to_exe(prev_bin, staged_exe) {
        return true;
    }
    match file_hardlink_count(staged_exe) {
        Ok(1) => {}
        _ => return true,
    }
    match compute_file_sha256_bytes(staged_exe) {
        Ok(dst_hash) => dst_hash != *src_hash,
        Err(_) => true,
    }
}

/// Compares two paths after canonicalization and verbatim-prefix stripping.
pub(crate) fn paths_refer_to_same_location(a: &Path, b: &Path) -> bool {
    let ca = fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    let sa = strip_verbatim_prefix(&ca);
    let sb = strip_verbatim_prefix(&cb);
    #[cfg(windows)]
    {
        sa.eq_ignore_ascii_case(&sb)
    }
    #[cfg(not(windows))]
    {
        sa == sb
    }
}

/// Strips Windows `\\?\` verbatim path prefix from `fs::canonicalize()` output so SCM/CreateProcess
/// receive a clean standard Win32 path.
pub fn strip_verbatim_prefix(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(stripped) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{stripped}")
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.to_string()
    } else {
        raw.into_owned()
    }
}

fn validate_safe_cli_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.contains('"')
        || path.contains('\0')
        || path.chars().any(|c| c.is_control())
    {
        return Err(anyhow!("unsafe characters in service executable/config path"));
    }
    Ok(())
}

/// Builds the SCM `lpBinaryPathName` command line (`--service-run --service-config`),
/// strictly double-quoted and guaranteed to NEVER include any secret arguments.
pub fn build_service_bin_path(exe_path: &Path, config_path: &Path) -> Result<String> {
    let exe_s = strip_verbatim_prefix(exe_path);
    let cfg_s = strip_verbatim_prefix(config_path);
    validate_safe_cli_path(&exe_s)?;
    validate_safe_cli_path(&cfg_s)?;
    Ok(format!("\"{exe_s}\" --service-run --service-config \"{cfg_s}\""))
}

/// Builds the active-session worker command line (`--service-worker --service-config`),
/// strictly double-quoted and guaranteed to NEVER include any secret arguments.
pub fn build_worker_command_line(exe_path: &Path, config_path: &Path) -> Result<String> {
    let exe_s = strip_verbatim_prefix(exe_path);
    let cfg_s = strip_verbatim_prefix(config_path);
    validate_safe_cli_path(&exe_s)?;
    validate_safe_cli_path(&cfg_s)?;
    Ok(format!("\"{exe_s}\" --service-worker --service-config \"{cfg_s}\""))
}

/// Computes bounded exponential crash-loop restart backoff for the Session 0 supervisor.
pub fn compute_worker_restart_backoff(prev_secs: u64, uptime_secs: u64) -> u64 {
    if uptime_secs >= 15 {
        0
    } else if uptime_secs < 3 {
        if prev_secs == 0 {
            1
        } else {
            (prev_secs.saturating_mul(2)).min(10)
        }
    } else {
        prev_secs.min(2)
    }
}

pub fn load_service_config(path: &Path) -> Result<ServiceHostConfig> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read service config at {}", path.display()))?;
    let mut cfg: ServiceHostConfig = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse service config JSON at {}", path.display()))?;
    cfg.validate_and_normalize()?;
    Ok(cfg)
}

#[cfg(windows)]
mod win_svc {
    use super::*;
    use std::ffi::{c_void, OsString};
    use std::io::{Read, Write};
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::FromRawHandle;
    use std::sync::atomic::Ordering;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};
    use windows::{
        core::{s, w, PCWSTR, PWSTR},
        Win32::{
            Foundation::{
                CloseHandle, GetLastError, LocalFree, BOOL, BOOLEAN, ERROR_ACCESS_DENIED,
                ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_GEN_FAILURE,
                ERROR_NO_MORE_FILES, ERROR_PATH_NOT_FOUND, ERROR_SERVICE_ALREADY_RUNNING,
                ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE, HANDLE, HLOCAL,
                INVALID_HANDLE_VALUE, LUID, NO_ERROR, WAIT_OBJECT_0,
            },
            Security::{
                AdjustTokenPrivileges,
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                    SetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
                },
                AclSizeInformation, DuplicateTokenEx, GetAce, GetAclInformation,
                GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
                GetSecurityDescriptorOwner, IsWellKnownSid, LookupPrivilegeValueW,
                SecurityIdentification, SetTokenInformation, TokenPrimary, TokenSessionId,
                WinBuiltinAdministratorsSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
                ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, LUID_AND_ATTRIBUTES,
                OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
                PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SE_BACKUP_NAME,
                SE_DACL_PROTECTED, SE_PRIVILEGE_ENABLED, SE_RESTORE_NAME, SE_TAKE_OWNERSHIP_NAME, TOKEN_ACCESS_MASK, TOKEN_ADJUST_DEFAULT,
                TOKEN_ADJUST_PRIVILEGES, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
                TOKEN_DUPLICATE, TOKEN_PRIVILEGES, TOKEN_QUERY,
            },
            Storage::FileSystem::{
                CreateDirectoryW, CreateFileW, FileBasicInfo, FileDispositionInfo,
                FileFullDirectoryInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
                MoveFileExW, SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, CREATE_NEW,
                DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
                FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO,
                FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
                FILE_FULL_DIR_INFO, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY,
                FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ,
                FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, MOVEFILE_REPLACE_EXISTING,
                MOVEFILE_WRITE_THROUGH, MOVE_FILE_FLAGS, OPEN_ALWAYS, OPEN_EXISTING, READ_CONTROL,
                SYNCHRONIZE, WRITE_DAC, WRITE_OWNER,
            },
            System::{
                LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
                Registry::{
                    RegCloseKey, RegCreateKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
                    HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE,
                    REG_VALUE_TYPE,
                },
                RemoteDesktop::WTSGetActiveConsoleSessionId,
                Services::{
                    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle,
                    ControlService, CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW,
                    QueryServiceConfigW, QueryServiceStatusEx, RegisterServiceCtrlHandlerExW,
                    SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
                    QUERY_SERVICE_CONFIGW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE,
                    SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO,
                    SERVICE_ACCEPT_PARAMCHANGE, SERVICE_ACCEPT_POWEREVENT,
                    SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
                    SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
                    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_INTERROGATE,
                    SERVICE_CONTROL_PARAMCHANGE, SERVICE_CONTROL_POWEREVENT,
                    SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
                    SERVICE_DEMAND_START, SERVICE_DESCRIPTIONW, SERVICE_DISABLED,
                    SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_QUERY_CONFIG,
                    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
                    SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STATUS_PROCESS,
                    SERVICE_STOP, SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW,
                    SERVICE_WIN32_OWN_PROCESS,
                },
                Threading::{
                    CreateEventW, CreateMutexW, CreateProcessAsUserW, GetCurrentProcess,
                    OpenEventW, OpenMutexW, OpenProcessToken, ResetEvent, SetEvent,
                    TerminateProcess, WaitForMultipleObjects, WaitForSingleObject,
                    CREATE_NO_WINDOW, EVENT_MODIFY_STATE, INFINITE, NORMAL_PRIORITY_CLASS,
                    PROCESS_INFORMATION, STARTUPINFOW, SYNCHRONIZATION_ACCESS_RIGHTS,
                },
            },
        },
    };

    const MAXIMUM_ALLOWED: u32 = 0x0200_0000;

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_ptr_to_string(ptr: PWSTR) -> String {
        if ptr.is_null() {
            return String::new();
        }
        unsafe {
            let mut len = 0usize;
            while *ptr.0.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(ptr.0, len))
        }
    }

    /// RAII guard for Win32 `HANDLE`.
    pub(crate) struct OwnedHandle(pub(crate) HANDLE);

    impl OwnedHandle {
        pub(crate) fn is_valid(&self) -> bool {
            !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE
        }

        pub(crate) fn into_raw(self) -> HANDLE {
            let raw = self.0;
            std::mem::forget(self);
            raw
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if self.is_valid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    /// RAII guard for Win32 SCM `SC_HANDLE`.
    struct OwnedScHandle(SC_HANDLE);

    impl Drop for OwnedScHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseServiceHandle(self.0);
                }
            }
        }
    }

    /// RAII guard for `PSECURITY_DESCRIPTOR` allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
    pub(super) struct OwnedSecurityDescriptor(PSECURITY_DESCRIPTOR);

    impl OwnedSecurityDescriptor {
        fn from_sddl(sddl: &str) -> Result<Self> {
            let wide = to_wide_null(sddl);
            let mut sd = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(wide.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
                .map_err(|e| anyhow!("ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {e}"))?;
            }
            if sd.0.is_null() {
                return Err(anyhow!("SDDL conversion returned null security descriptor"));
            }
            Ok(Self(sd))
        }

        fn security_attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0 .0,
                bInheritHandle: BOOL(0),
            }
        }
    }

    impl Drop for OwnedSecurityDescriptor {
        fn drop(&mut self) {
            if !self.0 .0.is_null() {
                unsafe {
                    let _ = LocalFree(HLOCAL(self.0 .0));
                }
            }
        }
    }

    /// RAII guard for Win32 Registry `HKEY`.
    struct OwnedRegKey(HKEY);

    impl Drop for OwnedRegKey {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    /// Clears `FILE_ATTRIBUTE_READONLY` directly on an already-opened Win32 handle via
    /// `SetFileInformationByHandle(FileBasicInfo)` without touching timestamps or following paths.
    fn clear_readonly_on_handle(handle: HANDLE, current_attrs: u32, path: &Path) -> Result<()> {
        if (current_attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
            || (current_attrs & FILE_ATTRIBUTE_READONLY.0) == 0
        {
            return Ok(());
        }
        let next = current_attrs & !FILE_ATTRIBUTE_READONLY.0;
        let basic = FILE_BASIC_INFO {
            CreationTime: 0,
            LastAccessTime: 0,
            LastWriteTime: 0,
            ChangeTime: 0,
            FileAttributes: if next == 0 {
                FILE_ATTRIBUTE_NORMAL.0
            } else {
                next
            },
        };
        unsafe {
            SetFileInformationByHandle(
                handle,
                FileBasicInfo,
                (&basic as *const FILE_BASIC_INFO).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
            .map_err(|e| {
                anyhow!(
                    "SetFileInformationByHandle(FileBasicInfo) failed on {}: {e}",
                    path.display()
                )
            })?;
        }
        Ok(())
    }

    /// Clears `FILE_ATTRIBUTE_READONLY` on a verified non-reparse target strictly via a
    /// non-following handle (`FILE_FLAG_OPEN_REPARSE_POINT`) + `FileBasicInfo`.
    pub(super) fn clear_readonly_by_handle(path: &Path) -> Result<()> {
        let guard = match open_no_follow_handle(
            path,
            (FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES).0,
        ) {
            Ok(h) => h,
            Err(err)
                if err.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                    || err.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
            {
                return Ok(());
            }
            Err(err) => {
                return Err(anyhow!(
                    "CreateFileW(clear readonly) failed on {}: {err}",
                    path.display()
                ));
            }
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            GetFileInformationByHandle(guard.0, &mut info).map_err(|e| {
                anyhow!(
                    "GetFileInformationByHandle(clear readonly) failed on {}: {e}",
                    path.display()
                )
            })?;
        }
        clear_readonly_on_handle(guard.0, info.dwFileAttributes, path)
    }

    /// Marks an already-opened verified Win32 handle for kernel deletion on close via
    /// `SetFileInformationByHandle(FileDispositionInfo)` (zero path TOCTOU).
    pub(super) fn set_delete_disposition_on_handle(handle: HANDLE, path: &Path) -> Result<()> {
        let disp = FILE_DISPOSITION_INFO {
            DeleteFile: BOOLEAN(1),
        };
        unsafe {
            SetFileInformationByHandle(
                handle,
                FileDispositionInfo,
                (&disp as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
            .map_err(|e| {
                anyhow!(
                    "SetFileInformationByHandle(FileDispositionInfo) failed on {}: {e}",
                    path.display()
                )
            })?;
        }
        Ok(())
    }

    /// Enumerates direct child entry names strictly from an already-opened, verified non-reparse
    /// directory handle via `GetFileInformationByHandleEx(FileFullDirectoryInfo)` (never follows
    /// reparse points or swaps on path).
    fn enumerate_dir_children_by_handle(
        dir_handle: HANDLE,
        dir_path: &Path,
    ) -> Result<Vec<OsString>> {
        let mut names = Vec::new();
        // 8-byte aligned 16 KiB buffer for `FILE_FULL_DIR_INFO` structs.
        let mut buf = vec![0u64; 2048];
        let buf_bytes = (buf.len() * std::mem::size_of::<u64>()) as u32;
        loop {
            match unsafe {
                GetFileInformationByHandleEx(
                    dir_handle,
                    FileFullDirectoryInfo,
                    buf.as_mut_ptr().cast(),
                    buf_bytes,
                )
            } {
                Ok(()) => {}
                Err(err) if err.code() == ERROR_NO_MORE_FILES.to_hresult() => break,
                Err(err) => {
                    return Err(anyhow!(
                        "GetFileInformationByHandleEx(FileFullDirectoryInfo) failed on {}: {err}",
                        dir_path.display()
                    ));
                }
            }
            let base_ptr = buf.as_ptr().cast::<u8>();
            let mut offset = 0usize;
            loop {
                let remaining = (buf_bytes as usize).saturating_sub(offset);
                if remaining < std::mem::size_of::<FILE_FULL_DIR_INFO>() {
                    break;
                }
                let entry_ptr = unsafe { base_ptr.add(offset).cast::<FILE_FULL_DIR_INFO>() };
                let entry = unsafe { &*entry_ptr };
                let name_bytes = entry.FileNameLength as usize;
                let name_ptr = std::ptr::addr_of!(entry.FileName).cast::<u16>();
                let name_offset =
                    (name_ptr as usize).saturating_sub(entry_ptr as usize);
                if name_bytes % 2 == 0 && name_offset + name_bytes <= remaining {
                    let wide = unsafe { std::slice::from_raw_parts(name_ptr, name_bytes / 2) };
                    let os_name = OsString::from_wide(wide);
                    if os_name != "." && os_name != ".." {
                        names.push(os_name);
                    }
                }
                if entry.NextEntryOffset == 0 {
                    break;
                }
                offset = offset.saturating_add(entry.NextEntryOffset as usize);
            }
        }
        Ok(names)
    }

    /// Opens `dir` with `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`, validates
    /// that the handle is a regular non-reparse directory, and enumerates direct children from
    /// that exact handle.
    pub(super) fn enumerate_dir_children_no_follow(dir: &Path) -> Result<Vec<OsString>> {
        reject_reparse_point_in_ancestors(dir)?;
        let guard = open_no_follow_handle(dir, (FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).0)
            .map_err(|e| {
                anyhow!(
                    "failed to open protected directory for handle enumeration {}: {e}",
                    dir.display()
                )
            })?;
        validate_handle_target(guard.0, dir, true)?;
        enumerate_dir_children_by_handle(guard.0, dir)
    }

    /// Fully handle-based no-follow deletion for untrusted entries inside `bin/`:
    /// - Reparse points / NTFS junctions: deleted directly on the non-following handle via
    ///   `FileDispositionInfo` with ZERO recursion into targets.
    /// - Regular files: `FILE_ATTRIBUTE_READONLY` cleared via `FileBasicInfo` on the same handle,
    ///   then deleted via `FileDispositionInfo`.
    /// - Regular directories: direct children enumerated strictly from the verified directory
    ///   handle via `GetFileInformationByHandleEx(FileFullDirectoryInfo)` (never `fs::read_dir`,
    ///   never takes ownership of external objects), emptied recursively with ancestor reparse
    ///   checks, then deleted via `FileDispositionInfo` on that same handle.
    pub(super) fn remove_untrusted_entry_by_handle(path: &Path, depth: usize) -> Result<()> {
        const MAX_PURGE_DEPTH: usize = 64;
        if depth > MAX_PURGE_DEPTH {
            return Err(anyhow!(
                "refusing to purge overly deep foreign directory tree (> {MAX_PURGE_DEPTH}): {}",
                path.display()
            ));
        }
        // Check strictly parent ancestors against reparse points (the leaf itself may be a
        // planted NTFS junction/symlink that we open with FILE_FLAG_OPEN_REPARSE_POINT to unlink).
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                reject_reparse_point_in_ancestors(parent)?;
            }
        }

        let desired_full =
            (DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | FILE_LIST_DIRECTORY).0;
        let guard = match open_no_follow_handle(path, desired_full) {
            Ok(h) => h,
            Err(err)
                if err.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                    || err.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
            {
                return Ok(());
            }
            Err(err) if err.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                // Retry with minimal delete + attribute access (e.g., regular file or reparse point
                // denying read/list data).
                match open_no_follow_handle(
                    path,
                    (DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES).0,
                )
                .or_else(|_| open_no_follow_handle(path, (DELETE | FILE_READ_ATTRIBUTES).0))
                {
                    Ok(h) => h,
                    Err(e2)
                        if e2.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                            || e2.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
                    {
                        return Ok(());
                    }
                    Err(e2) => {
                        return Err(anyhow!(
                            "failed to open foreign entry for handle delete {}: {e2}",
                            path.display()
                        ));
                    }
                }
            }
            Err(err) => {
                return Err(anyhow!(
                    "failed to open foreign entry for handle delete {}: {err}",
                    path.display()
                ));
            }
        };

        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            GetFileInformationByHandle(guard.0, &mut info).map_err(|e| {
                anyhow!(
                    "GetFileInformationByHandle failed on foreign entry {}: {e}",
                    path.display()
                )
            })?;
        }

        // 1. Reparse point / symlink / NTFS junction: unlink on handle immediately, NEVER recurse.
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            set_delete_disposition_on_handle(guard.0, path)?;
            return Ok(());
        }

        // 2. Regular non-reparse file: clear readonly on same handle, then mark delete.
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
            if (info.dwFileAttributes & FILE_ATTRIBUTE_READONLY.0) != 0 {
                clear_readonly_on_handle(guard.0, info.dwFileAttributes, path)?;
            }
            set_delete_disposition_on_handle(guard.0, path)?;
            return Ok(());
        }

        // 3. Regular non-reparse directory: clear readonly on handle, enumerate direct children
        //    strictly from this verified handle, recurse, then delete directory on this handle.
        if (info.dwFileAttributes & FILE_ATTRIBUTE_READONLY.0) != 0 {
            let _ = clear_readonly_on_handle(guard.0, info.dwFileAttributes, path);
        }
        let children = enumerate_dir_children_by_handle(guard.0, path)?;
        for child_name in children {
            let child_path = path.join(&child_name);
            remove_untrusted_entry_by_handle(&child_path, depth + 1)?;
        }
        set_delete_disposition_on_handle(guard.0, path)?;
        Ok(())
    }

    /// Opens `log_path` safely for truncated write via a non-following handle
    /// (`FILE_FLAG_OPEN_REPARSE_POINT`), refusing ancestor reparse points, leaf symlinks/reparse
    /// points, directories, and hard-linked files (`nNumberOfLinks > 1`) before truncating.
    pub fn open_protected_log_file_truncate(log_path: &Path) -> Result<fs::File> {
        reject_reparse_point_in_ancestors(log_path)?;
        let parent = log_path
            .parent()
            .ok_or_else(|| anyhow!("log path has no parent directory: {}", log_path.display()))?;
        if !parent.exists() {
            return Err(anyhow!(
                "protected log directory does not exist: {}",
                parent.display()
            ));
        }
        let path_w = to_wide_null(&strip_verbatim_prefix(log_path));
        let raw = unsafe {
            CreateFileW(
                PCWSTR(path_w.as_ptr()),
                FILE_GENERIC_WRITE.0,
                FILE_SHARE_READ,
                None,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .map_err(|e| {
            anyhow!(
                "CreateFileW(protected log) failed on {}: {e}",
                log_path.display()
            )
        })?;
        if raw.is_invalid() || raw == INVALID_HANDLE_VALUE {
            return Err(anyhow!(
                "CreateFileW(protected log) returned invalid handle on {}",
                log_path.display()
            ));
        }
        let guard = OwnedHandle(raw);
        validate_handle_target(guard.0, log_path, false)?;
        let raw_handle = guard.into_raw();
        let file = unsafe { fs::File::from_raw_handle(raw_handle.0 as _) };
        file.set_len(0)
            .with_context(|| format!("truncate protected log file {}", log_path.display()))?;
        Ok(file)
    }

    /// Imports and atomically consumes a `--import-config` staging file through a SINGLE
    /// non-following handle (`FILE_FLAG_OPEN_REPARSE_POINT`):
    /// 1. Rejects ancestor reparse points BEFORE opening (never deletes on failure).
    /// 2. Opens ONCE with `FILE_GENERIC_READ | DELETE` and `FILE_SHARE_READ`.
    /// 3. Validates the opened handle is a non-reparse regular file with `nNumberOfLinks == 1`
    ///    and size `<= 1 MiB` (on ANY failure, closes handle WITHOUT setting delete disposition,
    ///    leaving hard-linked or junction targets 100% untouched).
    /// 4. Only after validation succeeds, sets `FileDispositionInfo { DeleteFile: TRUE }` on that
    ///    exact handle and reads/parses JSON from the SAME handle.
    pub(super) fn import_and_consume_staging_config(
        staging_path: &Path,
    ) -> Result<ServiceHostConfig> {
        const MAX_STAGING_CONFIG_BYTES: u64 = 1024 * 1024;
        reject_reparse_point_in_ancestors(staging_path)?;

        let path_w = to_wide_null(&strip_verbatim_prefix(staging_path));
        let raw = unsafe {
            CreateFileW(
                PCWSTR(path_w.as_ptr()),
                (FILE_GENERIC_READ | DELETE).0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .map_err(|e| {
            anyhow!(
                "CreateFileW(import-config) failed on {}: {e}",
                staging_path.display()
            )
        })?;
        if raw.is_invalid() || raw == INVALID_HANDLE_VALUE {
            return Err(anyhow!(
                "CreateFileW(import-config) returned invalid handle on {}",
                staging_path.display()
            ));
        }
        let guard = OwnedHandle(raw);
        let info = validate_handle_target(guard.0, staging_path, false)?;
        let size_bytes = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
        if size_bytes > MAX_STAGING_CONFIG_BYTES {
            return Err(anyhow!(
                "refusing oversized staging service config ({size_bytes} bytes > {MAX_STAGING_CONFIG_BYTES}): {}",
                staging_path.display()
            ));
        }

        // Only mark the verified single-link non-reparse staging file for kernel delete-on-close.
        set_delete_disposition_on_handle(guard.0, staging_path)?;

        let raw_handle = guard.into_raw();
        let mut file = unsafe { fs::File::from_raw_handle(raw_handle.0 as _) };
        let mut raw_text = String::new();
        file.read_to_string(&mut raw_text).with_context(|| {
            format!(
                "failed to read verified staging config handle {}",
                staging_path.display()
            )
        })?;
        drop(file);

        let mut cfg: ServiceHostConfig = serde_json::from_str(&raw_text).with_context(|| {
            format!(
                "failed to parse staging service config JSON at {}",
                staging_path.display()
            )
        })?;
        cfg.validate_and_normalize()?;
        Ok(cfg)
    }

    /// Safely appends one timestamped line to `log_path` via a non-following handle
    /// (`FILE_FLAG_OPEN_REPARSE_POINT`) verified by `GetFileInformationByHandle`: refuses
    /// ancestor reparse points, leaf symlinks/reparse points, directories, and hard-linked files
    /// (`nNumberOfLinks > 1`) before writing a single byte.
    pub(super) fn append_log_line_to_path(log_path: &Path, msg: &str) -> Result<()> {
        reject_reparse_point_in_ancestors(log_path)?;
        let path_w = to_wide_null(&strip_verbatim_prefix(log_path));
        let raw = unsafe {
            CreateFileW(
                PCWSTR(path_w.as_ptr()),
                (FILE_APPEND_DATA | SYNCHRONIZE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .map_err(|e| {
            anyhow!(
                "CreateFileW(log append) failed on {}: {e}",
                log_path.display()
            )
        })?;
        if raw.is_invalid() || raw == INVALID_HANDLE_VALUE {
            return Err(anyhow!(
                "CreateFileW(log append) returned invalid handle on {}",
                log_path.display()
            ));
        }
        let guard = OwnedHandle(raw);
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            GetFileInformationByHandle(guard.0, &mut info).map_err(|e| {
                anyhow!(
                    "GetFileInformationByHandle(log) failed on {}: {e}",
                    log_path.display()
                )
            })?;
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(anyhow!(
                "refusing to write log through reparse point / symlink: {}",
                log_path.display()
            ));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
            return Err(anyhow!(
                "refusing to write log to directory: {}",
                log_path.display()
            ));
        }
        if info.nNumberOfLinks > 1 {
            return Err(anyhow!(
                "refusing to write log to hard-linked file {} (nNumberOfLinks={})",
                log_path.display(),
                info.nNumberOfLinks
            ));
        }

        let raw_handle = guard.into_raw();
        let mut f = unsafe { fs::File::from_raw_handle(raw_handle.0 as _) };
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        writeln!(f, "[{ts}] {msg}")
            .with_context(|| format!("write log line to {}", log_path.display()))?;
        Ok(())
    }

    fn append_ctl_log(msg: &str) {
        let base_dir = default_program_data_dir();
        let dir = default_service_logs_dir();
        if reject_reparse_point_in_ancestors(&dir).is_err() {
            return;
        }
        if !is_dir_trusted_for_reuse(&base_dir).unwrap_or(false)
            || !is_dir_trusted_for_reuse(&dir).unwrap_or(false)
        {
            return;
        }
        let log_path = dir.join("service-ctl.log");
        let _ = append_log_line_to_path(&log_path, msg);
    }

    fn try_enable_privilege(priv_name: PCWSTR) {
        let mut token_raw = HANDLE::default();
        if unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token_raw,
            )
        }
        .is_err()
        {
            return;
        }
        let token = OwnedHandle(token_raw);
        let mut luid = LUID::default();
        if unsafe { LookupPrivilegeValueW(None, priv_name, &mut luid) }.is_err() {
            return;
        }
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        unsafe {
            let _ = AdjustTokenPrivileges(token.0, false, Some(&tp), 0, None, None);
        }
    }

    fn open_no_follow_handle(
        path: &Path,
        desired_access: u32,
    ) -> std::result::Result<OwnedHandle, windows::core::Error> {
        let path_w = to_wide_null(&strip_verbatim_prefix(path));
        let raw = unsafe {
            CreateFileW(
                PCWSTR(path_w.as_ptr()),
                desired_access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }?;
        if raw.is_invalid() || raw == INVALID_HANDLE_VALUE {
            return Err(windows::core::Error::from_win32());
        }
        Ok(OwnedHandle(raw))
    }

    /// Opens a regular non-reparse file for reading via `FILE_FLAG_OPEN_REPARSE_POINT` and
    /// verifies the opened handle via `GetFileInformationByHandle` (zero reparse TOCTOU).
    pub(super) fn open_regular_file_for_read(path: &Path) -> Result<fs::File> {
        ensure_not_reparse_point(path)?;
        let path_w = to_wide_null(&strip_verbatim_prefix(path));
        let raw = unsafe {
            CreateFileW(
                PCWSTR(path_w.as_ptr()),
                FILE_GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .map_err(|e| anyhow!("failed to open file for read {}: {e}", path.display()))?;
        if raw.is_invalid() || raw == INVALID_HANDLE_VALUE {
            return Err(anyhow!(
                "CreateFileW(read) returned invalid handle for {}",
                path.display()
            ));
        }
        let guard = OwnedHandle(raw);
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            GetFileInformationByHandle(guard.0, &mut info).map_err(|e| {
                anyhow!(
                    "GetFileInformationByHandle(read) failed on {}: {e}",
                    path.display()
                )
            })?;
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(anyhow!(
                "refusing symlink or NTFS reparse point for read: {}",
                path.display()
            ));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
            return Err(anyhow!(
                "expected regular file for read, found directory: {}",
                path.display()
            ));
        }
        let raw_handle = guard.into_raw();
        Ok(unsafe { fs::File::from_raw_handle(raw_handle.0 as _) })
    }

    /// Inspects `path` via a non-following handle (`FILE_FLAG_OPEN_REPARSE_POINT`) +
    /// `GetFileInformationByHandle`, rejecting symlinks/reparse points and directories,
    /// and returns `nNumberOfLinks`.
    pub(super) fn file_hardlink_count(path: &Path) -> Result<u32> {
        reject_reparse_point_in_ancestors(path)?;
        let guard = open_no_follow_handle(path, 0).map_err(|e| {
            anyhow!(
                "CreateFileW(OPEN_EXISTING) failed inspecting hardlink count on {}: {e}",
                path.display()
            )
        })?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            GetFileInformationByHandle(guard.0, &mut info).map_err(|e| {
                anyhow!(
                    "GetFileInformationByHandle failed on {}: {e}",
                    path.display()
                )
            })?;
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(anyhow!(
                "refusing symlink or NTFS reparse point: {}",
                path.display()
            ));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
            return Err(anyhow!(
                "expected regular file for hardlink check, found directory: {}",
                path.display()
            ));
        }
        Ok(info.nNumberOfLinks)
    }

    /// Validates an already-opened Win32 handle via `GetFileInformationByHandle`:
    /// - `(dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) == 0`,
    /// - exact file vs. directory match against `is_dir`,
    /// - `nNumberOfLinks == 1` whenever `!is_dir` (rejecting NTFS hard links).
    pub(super) fn validate_handle_target(
        handle: HANDLE,
        path: &Path,
        is_dir: bool,
    ) -> Result<BY_HANDLE_FILE_INFORMATION> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            GetFileInformationByHandle(handle, &mut info).map_err(|e| {
                anyhow!(
                    "GetFileInformationByHandle failed on {}: {e}",
                    path.display()
                )
            })?;
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(anyhow!(
                "refusing symlink or NTFS reparse point handle on {}",
                path.display()
            ));
        }
        let handle_is_dir = (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
        if handle_is_dir != is_dir {
            return Err(anyhow!(
                "object type mismatch on {} (expected is_dir={is_dir}, actual is_dir={handle_is_dir})",
                path.display()
            ));
        }
        if !is_dir && info.nNumberOfLinks != 1 {
            return Err(anyhow!(
                "refusing hard-linked file {} (nNumberOfLinks={})",
                path.display(),
                info.nNumberOfLinks
            ));
        }
        Ok(info)
    }

    pub(super) fn extract_owner_and_dacl_from_sddl(
        sddl: &str,
    ) -> Result<(OwnedSecurityDescriptor, PSID, *mut ACL)> {
        let sd = OwnedSecurityDescriptor::from_sddl(sddl)?;
        let mut owner_sid = PSID::default();
        let mut owner_defaulted = BOOL(0);
        unsafe {
            GetSecurityDescriptorOwner(sd.0, &mut owner_sid, &mut owner_defaulted)
                .map_err(|e| anyhow!("GetSecurityDescriptorOwner failed: {e}"))?;
        }
        if owner_sid.0.is_null() {
            return Err(anyhow!("SDDL did not contain a valid Owner SID"));
        }
        let mut dacl_present = BOOL(0);
        let mut dacl_ptr: *mut ACL = std::ptr::null_mut();
        let mut dacl_defaulted = BOOL(0);
        unsafe {
            GetSecurityDescriptorDacl(
                sd.0,
                &mut dacl_present,
                &mut dacl_ptr,
                &mut dacl_defaulted,
            )
            .map_err(|e| anyhow!("GetSecurityDescriptorDacl failed: {e}"))?;
        }
        if dacl_present.0 == 0 || dacl_ptr.is_null() {
            return Err(anyhow!("SDDL did not contain a valid DACL"));
        }
        Ok((sd, owner_sid, dacl_ptr))
    }

    /// Sets Owner (`Administrators` / `BA`) and explicit protected non-inherited DACL on `path`
    /// strictly via handle-based `SetSecurityInfo` (zero path-resolving `SetNamedSecurityInfoW`).
    ///
    /// Opens the target itself via `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`,
    /// validates the exact handle with `GetFileInformationByHandle` (non-reparse, exact `is_dir`,
    /// and `nNumberOfLinks == 1` for regular files), and applies Owner+DACL to that handle.
    /// On `ERROR_ACCESS_DENIED`, enables `SeTakeOwnershipPrivilege` and takes Owner via a verified
    /// `WRITE_OWNER` handle, then re-opens `WRITE_DAC | READ_CONTROL` while pinning the first
    /// handle and verifying identical volume+file index before applying the protected DACL.
    pub(super) fn apply_protected_owner_and_acl(
        path: &Path,
        owner_dacl_sddl: &str,
        is_dir: bool,
    ) -> Result<()> {
        reject_reparse_point_in_ancestors(path)?;
        let (_sd_keepalive, owner_sid, dacl_ptr) =
            extract_owner_and_dacl_from_sddl(owner_dacl_sddl)?;

        let full_sec_access = (WRITE_DAC | WRITE_OWNER | READ_CONTROL).0;
        let need_take_ownership = match open_no_follow_handle(path, full_sec_access) {
            Ok(guard) => {
                validate_handle_target(guard.0, path, is_dir)?;
                let err = unsafe {
                    SetSecurityInfo(
                        guard.0,
                        SE_FILE_OBJECT,
                        OWNER_SECURITY_INFORMATION
                            | DACL_SECURITY_INFORMATION
                            | PROTECTED_DACL_SECURITY_INFORMATION,
                        owner_sid,
                        None,
                        Some(dacl_ptr),
                        None,
                    )
                };
                if err == NO_ERROR {
                    return Ok(());
                } else if err == ERROR_ACCESS_DENIED {
                    true
                } else {
                    return Err(anyhow!(
                        "SetSecurityInfo(OWNER|DACL) failed on {}: win32={}",
                        path.display(),
                        err.0
                    ));
                }
            }
            Err(err) if err.code() == ERROR_ACCESS_DENIED.to_hresult() => true,
            Err(err) => {
                return Err(anyhow!(
                    "CreateFileW(WRITE_DAC|WRITE_OWNER|READ_CONTROL) failed on {}: {err}",
                    path.display()
                ));
            }
        };

        if need_take_ownership {
            try_enable_privilege(SE_TAKE_OWNERSHIP_NAME);
            try_enable_privilege(SE_BACKUP_NAME);
            try_enable_privilege(SE_RESTORE_NAME);

            let owner_guard = open_no_follow_handle(path, WRITE_OWNER.0).map_err(|e| {
                anyhow!(
                    "CreateFileW(WRITE_OWNER) after SeTakeOwnershipPrivilege failed on {}: {e}",
                    path.display()
                )
            })?;
            let owner_info = validate_handle_target(owner_guard.0, path, is_dir)?;

            let owner_err = unsafe {
                SetSecurityInfo(
                    owner_guard.0,
                    SE_FILE_OBJECT,
                    OWNER_SECURITY_INFORMATION,
                    owner_sid,
                    None,
                    None,
                    None,
                )
            };
            if owner_err != NO_ERROR {
                return Err(anyhow!(
                    "SetSecurityInfo(OWNER) failed on {}: win32={}",
                    path.display(),
                    owner_err.0
                ));
            }

            // Re-open with WRITE_DAC | READ_CONTROL while keeping owner_guard pinned, and verify
            // identical file identity, non-reparse, exact type, and link count before setting DACL.
            let dacl_guard =
                open_no_follow_handle(path, (WRITE_DAC | READ_CONTROL).0).map_err(|e| {
                    anyhow!(
                        "CreateFileW(WRITE_DAC|READ_CONTROL) after ownership takeover failed on {}: {e}",
                        path.display()
                    )
                })?;
            let dacl_info = validate_handle_target(dacl_guard.0, path, is_dir)?;
            if (
                dacl_info.dwVolumeSerialNumber,
                dacl_info.nFileIndexHigh,
                dacl_info.nFileIndexLow,
            ) != (
                owner_info.dwVolumeSerialNumber,
                owner_info.nFileIndexHigh,
                owner_info.nFileIndexLow,
            ) {
                return Err(anyhow!(
                    "file identity changed during ownership takeover on {} (possible TOCTOU swap)",
                    path.display()
                ));
            }

            let dacl_err = unsafe {
                SetSecurityInfo(
                    dacl_guard.0,
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(dacl_ptr),
                    None,
                )
            };
            if dacl_err != NO_ERROR {
                return Err(anyhow!(
                    "SetSecurityInfo(DACL) failed on {}: win32={}",
                    path.display(),
                    dacl_err.0
                ));
            }
        }
        Ok(())
    }

    fn is_sid_trusted_admin_or_system(sid: PSID) -> bool {
        if sid.0.is_null() {
            return false;
        }
        unsafe {
            IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
                || IsWellKnownSid(sid, WinLocalSystemSid).as_bool()
        }
    }

    /// Validates that a Win32 security descriptor has:
    /// 1. `Owner SID` strictly in `{BUILTIN\Administrators, NT AUTHORITY\SYSTEM}`,
    /// 2. `SE_DACL_PROTECTED` set in control flags (blocks inherited `Users` ACEs),
    /// 3. Non-null, non-empty DACL where EVERY ACE is `ACCESS_ALLOWED_ACE` and EVERY ACE's
    ///    Trustee SID is strictly in `{BUILTIN\Administrators, NT AUTHORITY\SYSTEM}`.
    pub(super) fn is_security_descriptor_trusted_sy_ba(sd: PSECURITY_DESCRIPTOR) -> Result<bool> {
        const ACCESS_ALLOWED_ACE_TYPE_U8: u8 = 0;

        if sd.0.is_null() {
            return Ok(false);
        }

        let mut owner_sid = PSID::default();
        let mut owner_defaulted = BOOL(0);
        unsafe {
            GetSecurityDescriptorOwner(sd, &mut owner_sid, &mut owner_defaulted)
                .map_err(|e| anyhow!("GetSecurityDescriptorOwner failed: {e}"))?;
        }
        if !is_sid_trusted_admin_or_system(owner_sid) {
            return Ok(false);
        }

        let mut control = 0u16;
        let mut revision = 0u32;
        unsafe {
            GetSecurityDescriptorControl(sd, &mut control, &mut revision)
                .map_err(|e| anyhow!("GetSecurityDescriptorControl failed: {e}"))?;
        }
        if (control & SE_DACL_PROTECTED.0) == 0 {
            return Ok(false);
        }

        let mut dacl_present = BOOL(0);
        let mut dacl_ptr: *mut ACL = std::ptr::null_mut();
        let mut dacl_defaulted = BOOL(0);
        unsafe {
            GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl_ptr, &mut dacl_defaulted)
                .map_err(|e| anyhow!("GetSecurityDescriptorDacl failed: {e}"))?;
        }
        if dacl_present.0 == 0 || dacl_ptr.is_null() {
            return Ok(false);
        }

        let mut acl_size = ACL_SIZE_INFORMATION::default();
        unsafe {
            GetAclInformation(
                dacl_ptr,
                (&mut acl_size as *mut ACL_SIZE_INFORMATION).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
            .map_err(|e| anyhow!("GetAclInformation(AclSizeInformation) failed: {e}"))?;
        }
        if acl_size.AceCount == 0 {
            return Ok(false);
        }

        for idx in 0..acl_size.AceCount {
            let mut ace_ptr: *mut c_void = std::ptr::null_mut();
            unsafe {
                GetAce(dacl_ptr, idx, &mut ace_ptr)
                    .map_err(|e| anyhow!("GetAce(idx={idx}) failed: {e}"))?;
            }
            if ace_ptr.is_null() {
                return Ok(false);
            }
            let hdr = unsafe { &*(ace_ptr.cast::<ACE_HEADER>()) };
            if hdr.AceType != ACCESS_ALLOWED_ACE_TYPE_U8
                || usize::from(hdr.AceSize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>()
            {
                return Ok(false);
            }
            let allowed = unsafe { &*(ace_ptr.cast::<ACCESS_ALLOWED_ACE>()) };
            let trustee_sid = PSID(std::ptr::addr_of!(allowed.SidStart) as *mut c_void);
            if !is_sid_trusted_admin_or_system(trustee_sid) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Returns `Ok(true)` ONLY when `dir` already exists AND passes all 3 trust invariants:
    /// 1. Non-reparse regular directory (verified on open `FILE_FLAG_OPEN_REPARSE_POINT` handle).
    /// 2. Security descriptor has `Owner ∈ {BA, SY}`, `SE_DACL_PROTECTED`, and ONLY `{SY, BA}` ACEs.
    /// 3. Re-opening with `FILE_LIST_DIRECTORY` + `FILE_SHARE_READ` (forbidding `WRITE`/`DELETE`
    ///    sharing) succeeds AND resolves to the exact same `(VolumeSerialNumber, FileIndex)` inode,
    ///    proving zero pre-held attacker `WRITE`/`DELETE` handles remain open on the directory.
    pub(super) fn is_dir_trusted_for_reuse(dir: &Path) -> Result<bool> {
        if reject_reparse_point_in_ancestors(dir).is_err() {
            return Ok(false);
        }

        let guard1 = match open_no_follow_handle(dir, (READ_CONTROL | FILE_READ_ATTRIBUTES).0) {
            Ok(h) => h,
            Err(err)
                if err.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                    || err.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
            {
                return Ok(false);
            }
            Err(_) => return Ok(false),
        };
        let Ok(info1) = validate_handle_target(guard1.0, dir, true) else {
            return Ok(false);
        };

        let mut sd_raw = PSECURITY_DESCRIPTOR::default();
        let sec_err = unsafe {
            GetSecurityInfo(
                guard1.0,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                Some(&mut sd_raw),
            )
        };
        if sec_err != NO_ERROR || sd_raw.0.is_null() {
            return Ok(false);
        }
        let sd_guard = OwnedSecurityDescriptor(sd_raw);
        if !is_security_descriptor_trusted_sy_ba(sd_guard.0)? {
            return Ok(false);
        }

        // Open same inode with `FILE_SHARE_READ` ONLY (rejects any open WRITE/DELETE handle).
        let dir_w = to_wide_null(&strip_verbatim_prefix(dir));
        let raw2 = match unsafe {
            CreateFileW(
                PCWSTR(dir_w.as_ptr()),
                (FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        } {
            Ok(h) if !h.is_invalid() && h != INVALID_HANDLE_VALUE => h,
            _ => return Ok(false),
        };
        let guard2 = OwnedHandle(raw2);
        let Ok(info2) = validate_handle_target(guard2.0, dir, true) else {
            return Ok(false);
        };
        let same_inode = info1.dwVolumeSerialNumber == info2.dwVolumeSerialNumber
            && info1.nFileIndexHigh == info2.nFileIndexHigh
            && info1.nFileIndexLow == info2.nFileIndexLow;
        Ok(same_inode)
    }

    fn generate_quarantine_sibling_path(dir: &Path) -> Result<PathBuf> {
        let parent = dir
            .parent()
            .ok_or_else(|| anyhow!("directory has no parent for quarantine: {}", dir.display()))?;
        let leaf = dir
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("directory has invalid leaf name: {}", dir.display()))?;
        let mut rnd = [0u8; 8];
        rand_core::OsRng.fill_bytes(&mut rnd);
        let mut hex = String::with_capacity(16);
        for b in rnd {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        Ok(parent.join(format!("{leaf}.untrusted.{hex}")))
    }

    /// Quarantines an untrusted pre-existing directory/entry via `MoveFileExW(dir, sibling, 0)`
    /// (fail-closed if move fails) and creates a brand-new inode at `dir` with `CreateDirectoryW`
    /// requiring strict `Ok(())` (NEVER ignoring `ERROR_ALREADY_EXISTS`).
    pub(super) fn quarantine_and_recreate_protected_dir(
        dir: &Path,
        sa: Option<&SECURITY_ATTRIBUTES>,
    ) -> Result<PathBuf> {
        let dir_w = to_wide_null(&strip_verbatim_prefix(dir));
        let quarantine_path = generate_quarantine_sibling_path(dir)?;
        let quarantine_w = to_wide_null(&strip_verbatim_prefix(&quarantine_path));
        unsafe {
            MoveFileExW(
                PCWSTR(dir_w.as_ptr()),
                PCWSTR(quarantine_w.as_ptr()),
                MOVE_FILE_FLAGS(0),
            )
            .map_err(|e| {
                anyhow!(
                    "failed to quarantine untrusted pre-existing path {} -> {}: {e}",
                    dir.display(),
                    quarantine_path.display()
                )
            })?;
        }
        // Strictly require brand-new inode creation (never ignore ERROR_ALREADY_EXISTS).
        unsafe {
            CreateDirectoryW(PCWSTR(dir_w.as_ptr()), sa.map(|s| s as *const _)).map_err(|e| {
                anyhow!(
                    "CreateDirectoryW({}) after quarantine failed (must create brand-new inode): {e}",
                    dir.display()
                )
            })?;
        }
        Ok(quarantine_path)
    }

    /// Ensures `dir` exists as a brand-new or verified trusted `SY/BA`-only protected directory
    /// with ZERO possibility of reusing an attacker pre-created directory inode holding open
    /// `DELETE`/`FILE_WRITE_ATTRIBUTES` handles:
    /// 1. Rejects any reparse point in existing ancestor chain.
    /// 2. Attempts `CreateDirectoryW(dir, Some(&sa))` directly first (atomic protected creation).
    /// 3. If `ERROR_ALREADY_EXISTS`, reuses ONLY when `is_dir_trusted_for_reuse(dir)` returns
    ///    `Ok(true)` (`Owner ∈ {BA, SY}` + `SE_DACL_PROTECTED` + ONLY `SY/BA` ACEs + `FILE_SHARE_READ`
    ///    inode check passes).
    /// 4. Otherwise quarantines the untrusted pre-existing directory to `<dir>.untrusted.<hex>` via
    ///    `MoveFileExW` and strictly creates a brand-new inode via `CreateDirectoryW(dir, Some(&sa))`,
    ///    enforces Owner=`BA` + protected DACL by handle, and verifies `is_dir_trusted_for_reuse`.
    pub fn ensure_protected_dir(dir: &Path) -> Result<()> {
        // Ensure parent exists first (never quarantining root or C:\ProgramData itself).
        if let Some(parent) = dir.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                ensure_protected_dir(parent)?;
            } else if !parent.as_os_str().is_empty() {
                reject_reparse_point_in_ancestors(parent)?;
                ensure_not_reparse_point(parent)?;
            }
        }
        reject_reparse_point_in_ancestors(dir)?;

        let dir_dacl_sd = OwnedSecurityDescriptor::from_sddl(PROTECTED_DIR_ACL_SDDL)?;
        let sa = dir_dacl_sd.security_attributes();
        let dir_w = to_wide_null(&strip_verbatim_prefix(dir));

        match unsafe { CreateDirectoryW(PCWSTR(dir_w.as_ptr()), Some(&sa)) } {
            Ok(()) => {
                apply_protected_owner_and_acl(dir, PROTECTED_DIR_OWNER_DACL_SDDL, true)?;
                if !is_dir_trusted_for_reuse(dir)? {
                    return Err(anyhow!(
                        "newly created protected directory failed trust verification: {}",
                        dir.display()
                    ));
                }
                Ok(())
            }
            Err(win_err) if win_err.code() == ERROR_ALREADY_EXISTS.to_hresult() => {
                if is_dir_trusted_for_reuse(dir)? {
                    return Ok(());
                }
                // Untrusted pre-existing directory/entry (attacker Owner, inherited Users ACE,
                // reparse point, or pre-held WRITE/DELETE handle): NEVER reuse this inode!
                let _quarantined = quarantine_and_recreate_protected_dir(dir, Some(&sa))?;
                apply_protected_owner_and_acl(dir, PROTECTED_DIR_OWNER_DACL_SDDL, true)?;
                if !is_dir_trusted_for_reuse(dir)? {
                    return Err(anyhow!(
                        "recreated protected directory failed trust verification: {}",
                        dir.display()
                    ));
                }
                Ok(())
            }
            Err(win_err) => Err(anyhow!("CreateDirectoryW({}) failed: {win_err}", dir.display())),
        }
    }

    /// Creates a brand-new sibling temporary file using a CSPRNG suffix + `CREATE_NEW` so the
    /// Windows kernel atomically applies `&sa` (`D:P(A;;FA;;;SY)(A;;FA;;;BA)`) on creation.
    fn create_new_protected_temp_file(
        target_path: &Path,
        file_sd: &OwnedSecurityDescriptor,
    ) -> Result<(PathBuf, fs::File)> {
        const MAX_ATTEMPTS: usize = 16;
        let sa = file_sd.security_attributes();
        for _ in 0..MAX_ATTEMPTS {
            let tmp_path = generate_random_temp_sibling_path(target_path)?;
            ensure_not_reparse_point(&tmp_path)?;
            let tmp_w = to_wide_null(&strip_verbatim_prefix(&tmp_path));
            match unsafe {
                CreateFileW(
                    PCWSTR(tmp_w.as_ptr()),
                    FILE_GENERIC_WRITE.0,
                    FILE_SHARE_MODE(0),
                    Some(&sa),
                    CREATE_NEW,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                    None,
                )
            } {
                Ok(raw_handle) => {
                    if raw_handle.is_invalid() || raw_handle == INVALID_HANDLE_VALUE {
                        return Err(anyhow!("CreateFileW(CREATE_NEW) returned invalid handle"));
                    }
                    let file = unsafe { fs::File::from_raw_handle(raw_handle.0 as _) };
                    return Ok((tmp_path, file));
                }
                Err(err)
                    if err.code() == ERROR_FILE_EXISTS.to_hresult()
                        || err.code() == ERROR_ALREADY_EXISTS.to_hresult() =>
                {
                    continue;
                }
                Err(err) => {
                    return Err(anyhow!(
                        "CreateFileW(CREATE_NEW) with protected ACL failed on {}: {err}",
                        tmp_path.display()
                    ));
                }
            }
        }
        Err(anyhow!(
            "failed to create unique protected temp file for {} after {MAX_ATTEMPTS} retries",
            target_path.display()
        ))
    }

    fn move_file_replace_atomic(
        tmp_path: &Path,
        dest_path: &Path,
        max_retries: usize,
    ) -> Result<()> {
        let tmp_w = to_wide_null(&strip_verbatim_prefix(tmp_path));
        let dest_w = to_wide_null(&strip_verbatim_prefix(dest_path));
        let mut last_err = None;
        for attempt in 0..=max_retries {
            reject_reparse_point_in_ancestors(dest_path)?;
            if let Ok(meta) = fs::symlink_metadata(dest_path) {
                if meta.is_dir() {
                    let _ = fs::remove_file(tmp_path);
                    return Err(anyhow!(
                        "refusing to replace directory with file at {}",
                        dest_path.display()
                    ));
                }
                let _ = clear_readonly_on_regular_entry(dest_path, &meta);
            }
            match unsafe {
                MoveFileExW(
                    PCWSTR(tmp_w.as_ptr()),
                    PCWSTR(dest_w.as_ptr()),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            } {
                Ok(()) => return Ok(()),
                Err(err) => {
                    last_err = Some(err);
                    if attempt < max_retries {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            }
        }
        let _ = fs::remove_file(tmp_path);
        Err(anyhow!(
            "MoveFileExW failed moving {} -> {}: {}",
            tmp_path.display(),
            dest_path.display(),
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error".to_string())
        ))
    }

    /// Writes `ServiceHostConfig` atomically with zero TOCTOU exposure:
    /// hardens parent directory Owner+DACL & rejects reparse points, creates a CSPRNG-named
    /// temp file with `CREATE_NEW` + explicit `D:P(A;;FA;;;SY)(A;;FA;;;BA)`, flushes & closes
    /// the handle, atomically replaces `path`, and enforces Owner=`BA` + protected DACL on `path`
    /// strictly via handle-based `SetSecurityInfo`.
    pub fn save_config_with_acl(path: &Path, cfg: &ServiceHostConfig) -> Result<()> {
        let mut normalized = cfg.clone();
        normalized.validate_and_normalize()?;
        let json = serde_json::to_string_pretty(&normalized)
            .context("serialize ServiceHostConfig failed")?;

        let parent = path
            .parent()
            .ok_or_else(|| anyhow!("service config path has no parent directory"))?;
        ensure_protected_dir(parent)?;
        reject_reparse_point_in_ancestors(path)?;

        let sd = OwnedSecurityDescriptor::from_sddl(CONFIG_ACL_SDDL)?;
        let (tmp_path, mut file) = create_new_protected_temp_file(path, &sd)?;

        let write_res = (|| -> Result<()> {
            file.write_all(json.as_bytes())?;
            file.flush()?;
            let _ = file.sync_all();
            Ok(())
        })();
        // Explicitly close the OS file handle BEFORE MoveFileExW or cleanup.
        drop(file);
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        move_file_replace_atomic(&tmp_path, path, 0)?;
        apply_protected_owner_and_acl(path, PROTECTED_FILE_OWNER_DACL_SDDL, false)?;
        Ok(())
    }

    /// Atomically copies `src_exe` into a brand-new MFT inode in the ACL-hardened
    /// `%ProgramData%\SilkWarpV5\bin\sw-host.exe` location, verifying exact SHA-256 integrity
    /// before replacement and locking Owner+DACL by handle.
    fn stage_protected_binary(
        src_exe: &Path,
        staged_exe: &Path,
        expected_sha256: &[u8; 32],
    ) -> Result<()> {
        let bin_dir = staged_exe
            .parent()
            .ok_or_else(|| anyhow!("staged service binary has no parent directory"))?;
        ensure_protected_dir(bin_dir)?;
        ensure_not_reparse_point(src_exe)?;
        reject_reparse_point_in_ancestors(staged_exe)?;

        let sd = OwnedSecurityDescriptor::from_sddl(CONFIG_ACL_SDDL)?;
        let (tmp_path, mut dst_file) = create_new_protected_temp_file(staged_exe, &sd)?;

        let copy_res = (|| -> Result<()> {
            let mut src_file = open_regular_file_for_read(src_exe)
                .with_context(|| format!("open source sw-host binary {}", src_exe.display()))?;
            let mut hasher = Sha256::new();
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = src_file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                dst_file.write_all(&buf[..n])?;
            }
            dst_file.flush()?;
            let _ = dst_file.sync_all();
            let copied_hash: [u8; 32] = hasher.finalize().into();
            if copied_hash != *expected_sha256 {
                return Err(anyhow!(
                    "staged sw-host.exe SHA-256 mismatch during copy (source changed concurrently)"
                ));
            }
            Ok(())
        })();
        drop(dst_file);
        if let Err(err) = copy_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        // Allow brief retry window after SERVICE_STOPPED while OS finishes unmapping the old image.
        move_file_replace_atomic(&tmp_path, staged_exe, 5)?;
        apply_protected_owner_and_acl(staged_exe, PROTECTED_FILE_OWNER_DACL_SDDL, false)?;
        Ok(())
    }

    /// Sets bit 0 (`Services = 1`) in `HKLM\...\Policies\System\SoftwareSASGeneration`
    /// while preserving any existing policy bits (such as Ease of Access bit `2`).
    fn ensure_software_sas_policy() -> Result<()> {
        let mut hkey = HKEY::default();
        let err = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"),
                0,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
        };
        if err != NO_ERROR {
            return Err(anyhow!(
                "RegCreateKeyExW(Policies\\System) failed: win32={}",
                err.0
            ));
        }
        let key_guard = OwnedRegKey(hkey);

        let mut cur_val: u32 = 0;
        let mut val_type = REG_VALUE_TYPE::default();
        let mut val_size = std::mem::size_of::<u32>() as u32;
        let q_err = unsafe {
            RegQueryValueExW(
                key_guard.0,
                w!("SoftwareSASGeneration"),
                None,
                Some(&mut val_type),
                Some((&mut cur_val as *mut u32).cast()),
                Some(&mut val_size),
            )
        };
        let next_val = if q_err == NO_ERROR && val_type == REG_DWORD {
            cur_val | 1
        } else {
            1
        };
        if q_err != NO_ERROR || cur_val != next_val {
            let bytes = next_val.to_le_bytes();
            let s_err = unsafe {
                RegSetValueExW(
                    key_guard.0,
                    w!("SoftwareSASGeneration"),
                    0,
                    REG_DWORD,
                    Some(&bytes),
                )
            };
            if s_err != NO_ERROR {
                return Err(anyhow!(
                    "RegSetValueExW(SoftwareSASGeneration) failed: win32={}",
                    s_err.0
                ));
            }
        }
        Ok(())
    }

    fn state_to_str(state: SERVICE_STATUS_CURRENT_STATE) -> &'static str {
        if state == SERVICE_RUNNING {
            "running"
        } else if state == SERVICE_STOPPED {
            "stopped"
        } else if state == SERVICE_START_PENDING {
            "start_pending"
        } else if state == SERVICE_STOP_PENDING {
            "stop_pending"
        } else {
            "unknown"
        }
    }

    fn query_service_process_status(svc: SC_HANDLE) -> Result<SERVICE_STATUS_PROCESS> {
        let mut ssp = SERVICE_STATUS_PROCESS::default();
        let mut bytes_needed = 0u32;
        let slice = unsafe {
            std::slice::from_raw_parts_mut(
                (&mut ssp as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
                std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
            )
        };
        unsafe {
            QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, Some(slice), &mut bytes_needed)
                .map_err(|e| anyhow!("QueryServiceStatusEx failed: {e}"))?;
        }
        Ok(ssp)
    }

    fn query_service_config_fields(svc: SC_HANDLE) -> (String, String) {
        let mut needed = 0u32;
        let _ = unsafe { QueryServiceConfigW(svc, None, 0, &mut needed) };
        if needed == 0 || needed > 64 * 1024 {
            return ("none".to_string(), String::new());
        }
        let min_bytes = std::mem::size_of::<QUERY_SERVICE_CONFIGW>();
        let words = aligned_u64_words_for_bytes(needed as usize, min_bytes);
        let mut buf = vec![0u64; words];
        let buf_bytes = (buf.len() * std::mem::size_of::<u64>()) as u32;
        let cfg_ptr = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        let mut needed_after = 0u32;
        if unsafe { QueryServiceConfigW(svc, Some(cfg_ptr), buf_bytes, &mut needed_after) }.is_err()
        {
            return ("none".to_string(), String::new());
        }
        debug_assert_eq!(
            (cfg_ptr as usize) % std::mem::align_of::<QUERY_SERVICE_CONFIGW>(),
            0
        );
        debug_assert!((buf_bytes as usize) >= min_bytes);
        let cfg = unsafe { &*cfg_ptr };
        let start_type = if cfg.dwStartType == SERVICE_AUTO_START {
            "auto"
        } else if cfg.dwStartType == SERVICE_DEMAND_START {
            "demand"
        } else if cfg.dwStartType == SERVICE_DISABLED {
            "disabled"
        } else {
            "none"
        };
        let bin_path = wide_ptr_to_string(cfg.lpBinaryPathName);
        (start_type.to_string(), bin_path)
    }

    /// Unprivileged read-only SCM status query; never crashes if service is not installed.
    pub fn query_service_status(config_path: &Path) -> ServiceStatusReport {
        let cfg_str = strip_verbatim_prefix(config_path);
        let not_installed = || ServiceStatusReport {
            installed: false,
            running: false,
            state: "not_installed".to_string(),
            start_type: "none".to_string(),
            binary_path: String::new(),
            config_path: cfg_str.clone(),
            pid: 0,
        };

        let Ok(scm_raw) = (unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }) else {
            return not_installed();
        };
        let scm = OwnedScHandle(scm_raw);
        let svc_name_w = to_wide_null(SERVICE_NAME);
        let Ok(svc_raw) = (unsafe {
            OpenServiceW(
                scm.0,
                PCWSTR(svc_name_w.as_ptr()),
                SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
            )
        }) else {
            return not_installed();
        };
        let svc = OwnedScHandle(svc_raw);
        let ssp = match query_service_process_status(svc.0) {
            Ok(s) => s,
            Err(_) => {
                return ServiceStatusReport {
                    installed: true,
                    running: false,
                    state: "unknown".to_string(),
                    start_type: "none".to_string(),
                    binary_path: String::new(),
                    config_path: cfg_str,
                    pid: 0,
                };
            }
        };
        let (start_type, binary_path) = query_service_config_fields(svc.0);
        let state = state_to_str(ssp.dwCurrentState).to_string();
        let running = ssp.dwCurrentState == SERVICE_RUNNING;
        ServiceStatusReport {
            installed: true,
            running,
            state,
            start_type,
            binary_path,
            config_path: cfg_str,
            pid: ssp.dwProcessId,
        }
    }

    fn wait_for_service_state(
        svc: SC_HANDLE,
        desired: SERVICE_STATUS_CURRENT_STATE,
        timeout: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let ssp = query_service_process_status(svc)?;
            if ssp.dwCurrentState == desired {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(anyhow!(
                    "timed out waiting for service state {:?} (current={:?})",
                    desired,
                    ssp.dwCurrentState
                ));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn configure_service_metadata_and_recovery(svc: SC_HANDLE) {
        let mut desc_w = to_wide_null(SERVICE_DESCRIPTION);
        let desc = SERVICE_DESCRIPTIONW {
            lpDescription: PWSTR(desc_w.as_mut_ptr()),
        };
        unsafe {
            let _ = ChangeServiceConfig2W(
                svc,
                SERVICE_CONFIG_DESCRIPTION,
                Some((&desc as *const SERVICE_DESCRIPTIONW).cast()),
            );
        }

        let mut actions = [
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 3_000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 5_000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 10_000,
            },
        ];
        let fa = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 86_400,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        unsafe {
            let _ = ChangeServiceConfig2W(
                svc,
                SERVICE_CONFIG_FAILURE_ACTIONS,
                Some((&fa as *const SERVICE_FAILURE_ACTIONSW).cast()),
            );
        }
    }

    /// Installs or idempotently updates `SilkWarpV5HostSvc`:
    /// 1) Hardens `%ProgramData%\SilkWarpV5`, `bin/`, and `logs/` Owner+DACL by handle (rejecting
    ///    reparse points) BEFORE writing any log or touching files inside them.
    /// 2) Purges ALL foreign entries (`.dll`, `.local`, `.manifest`, subdirs, junctions) from
    ///    `%ProgramData%\SilkWarpV5\bin\` and aborts if any foreign entry cannot be removed.
    /// 3) Inspects SCM before trusting pre-existing config/binary: on fresh installs without
    ///    `import_config_path`, overwrites `service-config.json` with a fresh inode from `fallback_cfg`.
    /// 4) Stages `current_exe()` into a fresh MFT inode at `%ProgramData%\SilkWarpV5\bin\sw-host.exe`
    ///    whenever fresh install, legacy path migration, SHA-256 mismatch, or NTFS hard link
    ///    (`nNumberOfLinks != 1`) is detected (stopping any running service before atomic swap).
    /// 5) Registers/updates `SilkWarpV5HostSvc` pointing ONLY to the hardened `ProgramData` binary,
    ///    re-verifies `bin/` contains ONLY `sw-host.exe`, and starts/reloads the service.
    pub fn install_or_update_service(
        config_path: &Path,
        import_config_path: Option<&Path>,
        fallback_cfg: &ServiceHostConfig,
    ) -> Result<()> {
        let mut logs_hardened = false;

        let result = (|| -> Result<()> {
            // 0. Harden `%ProgramData%\SilkWarpV5`, `bin/`, and `logs/` Owner+DACL & reject
            //    reparse points BEFORE writing any log or staging any file.
            let base_dir = default_program_data_dir();
            let bin_dir = default_service_bin_dir();
            let logs_dir = default_service_logs_dir();
            let staged_exe = default_service_binary_path();
            let staged_exe_name = staged_exe
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| anyhow!("staged service binary path has invalid file name"))?;

            ensure_protected_dir(&base_dir)?;
            ensure_protected_dir(&bin_dir)?;
            ensure_protected_dir(&logs_dir)?;
            logs_hardened = true;

            append_ctl_log(&format!(
                "install_or_update_service start config={} import={:?}",
                config_path.display(),
                import_config_path.map(|p| p.display().to_string())
            ));

            // 1. Purge ALL foreign entries from locked `bin/` (eliminates zero-race DLL hijacking)
            let purged = purge_foreign_entries_in_bin_dir(&bin_dir, staged_exe_name)?;
            if purged > 0 {
                append_ctl_log(&format!(
                    "Purged {purged} foreign entry(ies) from protected bin dir {}",
                    bin_dir.display()
                ));
            }

            // 2. Open SCM & inspect existing service BEFORE trusting pre-existing config or binary
            let scm_raw = unsafe { OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS) }
                .context("OpenSCManagerW(SC_MANAGER_ALL_ACCESS) failed (Administrator privileges required)")?;
            let scm = OwnedScHandle(scm_raw);
            let svc_name_w = to_wide_null(SERVICE_NAME);
            let display_name_w = to_wide_null(SERVICE_DISPLAY_NAME);

            let existing_svc =
                unsafe { OpenServiceW(scm.0, PCWSTR(svc_name_w.as_ptr()), SERVICE_ALL_ACCESS) }
                    .ok()
                    .map(OwnedScHandle);
            let existing_bin_path = existing_svc
                .as_ref()
                .map(|guard| query_service_config_fields(guard.0).1);

            // 3. Persist ACL-protected service configuration (zero CLI secret exposure!).
            //    On a fresh install (`existing_svc.is_none()`) without `import_config_path`,
            //    never blindly trust pre-planted `service-config.json` in ProgramData; write
            //    `fallback_cfg` into a fresh ACL-protected inode.
            if let Some(staging_path) = import_config_path {
                let cfg = import_and_consume_staging_config(staging_path)?;
                save_config_with_acl(config_path, &cfg)?;
            } else if existing_svc.is_none() || !config_path.exists() {
                save_config_with_acl(config_path, fallback_cfg)?;
            } else {
                // Re-validate non-reparse & single-link existing config, then re-write fresh inode
                reject_reparse_point_in_ancestors(config_path)?;
                let cfg_links = file_hardlink_count(config_path)?;
                if cfg_links != 1 {
                    return Err(anyhow!(
                        "refusing hard-linked existing service config {} (nNumberOfLinks={cfg_links})",
                        config_path.display()
                    ));
                }
                let existing = load_service_config(config_path)?;
                save_config_with_acl(config_path, &existing)?;
            }

            // 4. Enable SoftwareSASGeneration policy so SendSAS(FALSE) works out of the box
            if let Err(err) = ensure_software_sas_policy() {
                append_ctl_log(&format!("WARN: ensure_software_sas_policy failed: {err}"));
            }

            // 5. Decide whether `sw-host.exe` must be staged into a brand-new MFT inode in `bin/`
            let exe_raw = std::env::current_exe().context("resolve current_exe failed")?;
            ensure_not_reparse_point(&exe_raw)?;
            let exe_canon = fs::canonicalize(&exe_raw).unwrap_or_else(|_| exe_raw.clone());
            ensure_not_reparse_point(&exe_canon)?;
            reject_reparse_point_in_ancestors(&staged_exe)?;

            let src_hash = compute_file_sha256_bytes(&exe_canon)?;
            let running_from_staged = paths_refer_to_same_location(&exe_canon, &staged_exe)
                && file_hardlink_count(&staged_exe).is_ok_and(|n| n == 1);
            let binary_needs_stage = should_stage_protected_binary(
                running_from_staged,
                existing_bin_path.as_deref(),
                &staged_exe,
                &src_hash,
            );

            // 6. Stop running service BEFORE atomically replacing protected binary with a fresh inode
            if binary_needs_stage {
                if let Some(ref guard) = existing_svc {
                    if let Ok(ssp) = query_service_process_status(guard.0) {
                        if ssp.dwCurrentState != SERVICE_STOPPED {
                            append_ctl_log(
                                "Stopping SilkWarpV5HostSvc before upgrading protected binary",
                            );
                            let mut st = SERVICE_STATUS::default();
                            if let Err(err) =
                                unsafe { ControlService(guard.0, SERVICE_CONTROL_STOP, &mut st) }
                            {
                                if err.code() != ERROR_SERVICE_NOT_ACTIVE.to_hresult() {
                                    append_ctl_log(&format!(
                                        "WARN: ControlService(STOP) before binary upgrade returned: {err}"
                                    ));
                                }
                            }
                            wait_for_service_state(
                                guard.0,
                                SERVICE_STOPPED,
                                Duration::from_secs(15),
                            )?;
                        }
                    }
                }
                stage_protected_binary(&exe_canon, &staged_exe, &src_hash)?;
                append_ctl_log(&format!(
                    "Staged protected service binary to {}",
                    staged_exe.display()
                ));
            } else {
                // Binary matches (or already running from staged path); confirm single-link regular
                // file and re-enforce Owner+DACL strictly by handle.
                let links = file_hardlink_count(&staged_exe)?;
                if links != 1 {
                    return Err(anyhow!(
                        "refusing staged service binary with unexpected hardlink count {links}: {}",
                        staged_exe.display()
                    ));
                }
                apply_protected_owner_and_acl(&staged_exe, PROTECTED_FILE_OWNER_DACL_SDDL, false)?;
            }

            // 7. Register/update SCM lpBinaryPathName strictly against the protected ProgramData copy
            let staged_canon = fs::canonicalize(&staged_exe).unwrap_or_else(|_| staged_exe.clone());
            let cfg_canon =
                fs::canonicalize(config_path).unwrap_or_else(|_| config_path.to_path_buf());
            let bin_path_cmd = build_service_bin_path(&staged_canon, &cfg_canon)?;
            let bin_path_w = to_wide_null(&bin_path_cmd);

            let (svc, bin_path_changed) = match existing_svc {
                Some(guard) => {
                    let prev_bin = existing_bin_path.as_deref().unwrap_or("");
                    let changed = !prev_bin.eq_ignore_ascii_case(&bin_path_cmd);
                    unsafe {
                        ChangeServiceConfigW(
                            guard.0,
                            SERVICE_WIN32_OWN_PROCESS,
                            SERVICE_AUTO_START,
                            SERVICE_ERROR_NORMAL,
                            PCWSTR(bin_path_w.as_ptr()),
                            None,
                            None,
                            None,
                            None,
                            None,
                            PCWSTR(display_name_w.as_ptr()),
                        )
                        .context("ChangeServiceConfigW failed")?;
                    }
                    (guard, changed)
                }
                None => {
                    let raw = unsafe {
                        CreateServiceW(
                            scm.0,
                            PCWSTR(svc_name_w.as_ptr()),
                            PCWSTR(display_name_w.as_ptr()),
                            SERVICE_ALL_ACCESS,
                            SERVICE_WIN32_OWN_PROCESS,
                            SERVICE_AUTO_START,
                            SERVICE_ERROR_NORMAL,
                            PCWSTR(bin_path_w.as_ptr()),
                            None,
                            None,
                            None,
                            None, // LocalSystem
                            None,
                        )
                        .context("CreateServiceW failed")?
                    };
                    (OwnedScHandle(raw), false)
                }
            };

            configure_service_metadata_and_recovery(svc.0);

            // 8. Final pre-start guard: verify `bin/` contains ONLY `sw-host.exe` (zero foreign entries)
            verify_bin_dir_contains_only(&bin_dir, staged_exe_name)?;

            // 9. Start or reload service and wait up to 10s for SERVICE_RUNNING
            let ssp = query_service_process_status(svc.0)?;
            if ssp.dwCurrentState == SERVICE_RUNNING {
                if bin_path_changed || binary_needs_stage {
                    let mut st = SERVICE_STATUS::default();
                    let _ = unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) };
                    let _ = wait_for_service_state(svc.0, SERVICE_STOPPED, Duration::from_secs(10));
                    unsafe {
                        StartServiceW(svc.0, None).context("StartServiceW after update failed")?;
                    }
                    wait_for_service_state(svc.0, SERVICE_RUNNING, Duration::from_secs(10))?;
                } else {
                    let mut st = SERVICE_STATUS::default();
                    let _ = unsafe { ControlService(svc.0, SERVICE_CONTROL_PARAMCHANGE, &mut st) };
                }
            } else {
                if ssp.dwCurrentState == SERVICE_STOP_PENDING {
                    let _ = wait_for_service_state(svc.0, SERVICE_STOPPED, Duration::from_secs(10));
                }
                if let Err(err) = unsafe { StartServiceW(svc.0, None) } {
                    if err.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult() {
                        return Err(anyhow!("StartServiceW failed: {err}"));
                    }
                }
                wait_for_service_state(svc.0, SERVICE_RUNNING, Duration::from_secs(10))?;
            }
            Ok(())
        })();

        if logs_hardened {
            match &result {
                Ok(()) => append_ctl_log("install_or_update_service succeeded (SERVICE_RUNNING)"),
                Err(e) => append_ctl_log(&format!("ERROR: install_or_update_service failed: {e:#}")),
            }
        }
        result
    }

    /// Deletes a single regular non-reparse, single-link file strictly via a verified non-following
    /// handle (`FileDispositionInfo`), refusing unless its parent directory passes
    /// `is_dir_trusted_for_reuse`. Returns `Ok(true)` if marked deleted, `Ok(false)` if absent or
    /// parent untrusted.
    fn delete_single_file_by_handle_if_trusted(file_path: &Path) -> Result<bool> {
        let Some(parent) = file_path.parent() else {
            return Ok(false);
        };
        if !is_dir_trusted_for_reuse(parent)? {
            return Ok(false);
        }
        let guard = match open_no_follow_handle(
            file_path,
            (DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES).0,
        ) {
            Ok(h) => h,
            Err(err)
                if err.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                    || err.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
            {
                return Ok(false);
            }
            Err(err) => {
                return Err(anyhow!(
                    "CreateFileW(trusted delete) failed on {}: {err}",
                    file_path.display()
                ));
            }
        };
        let info = validate_handle_target(guard.0, file_path, false)?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_READONLY.0) != 0 {
            clear_readonly_on_handle(guard.0, info.dwFileAttributes, file_path)?;
        }
        set_delete_disposition_on_handle(guard.0, file_path)?;
        Ok(true)
    }

    /// Deletes an empty directory strictly via a verified non-following handle
    /// (`FileDispositionInfo`), refusing unless both the directory and its parent pass
    /// `is_dir_trusted_for_reuse`.
    fn delete_empty_dir_by_handle_if_trusted(dir_path: &Path) -> Result<bool> {
        let Some(parent) = dir_path.parent() else {
            return Ok(false);
        };
        if !is_dir_trusted_for_reuse(parent)? || !is_dir_trusted_for_reuse(dir_path)? {
            return Ok(false);
        }
        let dir_w = to_wide_null(&strip_verbatim_prefix(dir_path));
        let raw = match unsafe {
            CreateFileW(
                PCWSTR(dir_w.as_ptr()),
                (DELETE | FILE_READ_ATTRIBUTES).0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        } {
            Ok(h) if !h.is_invalid() && h != INVALID_HANDLE_VALUE => h,
            Err(err)
                if err.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                    || err.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
            {
                return Ok(false);
            }
            Err(err) => {
                return Err(anyhow!(
                    "CreateFileW(trusted dir delete) failed on {}: {err}",
                    dir_path.display()
                ));
            }
            Ok(_) => {
                return Err(anyhow!(
                    "CreateFileW(trusted dir delete) returned invalid handle on {}",
                    dir_path.display()
                ));
            }
        };
        let guard = OwnedHandle(raw);
        validate_handle_target(guard.0, dir_path, true)?;
        set_delete_disposition_on_handle(guard.0, dir_path)?;
        Ok(true)
    }

    /// Stops & deletes `SilkWarpV5HostSvc`, removes `service-config.json`, and cleans up the
    /// staged `%ProgramData%\SilkWarpV5\bin\sw-host.exe` copy strictly via handle-based
    /// `FileDispositionInfo` after verifying trusted `SY/BA` parent directories (idempotent if
    /// already absent, fail-closed on untrusted pre-created directories).
    pub fn uninstall_service(config_path: &Path) -> Result<()> {
        let base_dir = default_program_data_dir();
        let logs_dir = default_service_logs_dir();
        let can_log = is_dir_trusted_for_reuse(&base_dir).unwrap_or(false)
            && is_dir_trusted_for_reuse(&logs_dir).unwrap_or(false);

        if can_log {
            append_ctl_log(&format!(
                "uninstall_service start config={}",
                config_path.display()
            ));
        }

        let result = (|| -> Result<()> {
            {
                let scm_raw = unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }
                    .context("OpenSCManagerW failed (Administrator privileges required)")?;
                let scm = OwnedScHandle(scm_raw);
                let svc_name_w = to_wide_null(SERVICE_NAME);

                match unsafe {
                    OpenServiceW(
                        scm.0,
                        PCWSTR(svc_name_w.as_ptr()),
                        SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE.0,
                    )
                } {
                    Ok(raw) => {
                        let svc = OwnedScHandle(raw);
                        let mut st = SERVICE_STATUS::default();
                        if let Err(err) =
                            unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) }
                        {
                            if err.code() != ERROR_SERVICE_NOT_ACTIVE.to_hresult() && can_log {
                                append_ctl_log(&format!(
                                    "WARN: ControlService(STOP) returned: {err}"
                                ));
                            }
                        }
                        let _ =
                            wait_for_service_state(svc.0, SERVICE_STOPPED, Duration::from_secs(10));
                        unsafe {
                            DeleteService(svc.0).context("DeleteService failed")?;
                        }
                    }
                    Err(err) if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                        if can_log {
                            append_ctl_log("Service already absent; idempotent uninstall");
                        }
                    }
                    Err(err) => {
                        return Err(anyhow!("OpenServiceW failed: {err}"));
                    }
                }
            }

            if let Err(err) = delete_single_file_by_handle_if_trusted(config_path) {
                if can_log {
                    append_ctl_log(&format!(
                        "WARN: skipped/failed removing service config {}: {err}",
                        config_path.display()
                    ));
                }
            }

            let staged_exe = default_service_binary_path();
            let mut removed = false;
            for attempt in 0..5 {
                match delete_single_file_by_handle_if_trusted(&staged_exe) {
                    Ok(true) => {
                        removed = true;
                        break;
                    }
                    Ok(false) => break,
                    Err(_) if attempt < 4 => {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    Err(err) => {
                        if can_log {
                            append_ctl_log(&format!(
                                "WARN: failed to remove staged service binary {}: {err}",
                                staged_exe.display()
                            ));
                        }
                    }
                }
            }
            if removed && can_log {
                append_ctl_log(&format!(
                    "Removed staged service binary {}",
                    staged_exe.display()
                ));
            }

            let bin_dir = default_service_bin_dir();
            let _ = delete_empty_dir_by_handle_if_trusted(&bin_dir);
            Ok(())
        })();

        if can_log {
            match &result {
                Ok(()) => append_ctl_log("uninstall_service succeeded"),
                Err(e) => append_ctl_log(&format!("ERROR: uninstall_service failed: {e:#}")),
            }
        }
        result
    }

    /// RAII guard owning the global `Global\SilkWarpV5HostServiceActive` mutex while `--service-worker` runs.
    pub struct ServiceMutexGuard {
        _handle: OwnedHandle,
    }

    pub fn acquire_service_worker_mutex() -> Result<ServiceMutexGuard> {
        let sd = OwnedSecurityDescriptor::from_sddl(MUTEX_ACL_SDDL)?;
        let sa = sd.security_attributes();
        let name_w = to_wide_null(SERVICE_MUTEX_NAME);
        let h = unsafe { CreateMutexW(Some(&sa), false, PCWSTR(name_w.as_ptr())) }
            .context("CreateMutexW(SilkWarpV5HostServiceActive) failed")?;
        Ok(ServiceMutexGuard {
            _handle: OwnedHandle(h),
        })
    }

    /// Probes whether the system-service worker mutex is currently held (safe from unprivileged processes).
    pub fn is_service_worker_mutex_active() -> bool {
        let name_w = to_wide_null(SERVICE_MUTEX_NAME);
        // SYNCHRONIZE = 0x0010_0000
        match unsafe {
            OpenMutexW(
                SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000),
                false,
                PCWSTR(name_w.as_ptr()),
            )
        } {
            Ok(h) => {
                let _guard = OwnedHandle(h);
                true
            }
            Err(err) => err.code() == ERROR_ACCESS_DENIED.to_hresult(),
        }
    }

    /// Creates a per-PID named stop event `Global\SilkWarpV5HostWorkerStop_<pid>` and sets `stop_flag`
    /// when the Session 0 supervisor signals shutdown.
    pub fn spawn_worker_stop_listener(stop_flag: Arc<AtomicBool>) {
        let ev_name = format!("Global\\SilkWarpV5HostWorkerStop_{}", std::process::id());
        std::thread::spawn(move || {
            let Ok(sd) = OwnedSecurityDescriptor::from_sddl(CONFIG_ACL_SDDL) else {
                return;
            };
            let sa = sd.security_attributes();
            let wide = to_wide_null(&ev_name);
            let Ok(h) = (unsafe { CreateEventW(Some(&sa), true, false, PCWSTR(wide.as_ptr())) })
            else {
                return;
            };
            let guard = OwnedHandle(h);
            unsafe {
                let _ = WaitForSingleObject(guard.0, INFINITE);
            }
            stop_flag.store(true, Ordering::SeqCst);
        });
    }

    /// Dynamically loads `sas.dll` strictly from `%SystemRoot%\System32` (`LOAD_LIBRARY_SEARCH_SYSTEM32`)
    /// and invokes `SendSAS(FALSE)` (cached for process lifetime; immune to DLL search-order hijacking).
    pub fn send_sas_as_service() -> bool {
        type SendSasFn = unsafe extern "system" fn(as_user: BOOL);
        static SEND_SAS_FN: OnceLock<Option<SendSasFn>> = OnceLock::new();

        let func = *SEND_SAS_FN.get_or_init(|| unsafe {
            let hmod = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let sym = GetProcAddress(hmod, s!("SendSAS"))?;
            let f: SendSasFn = std::mem::transmute(sym);
            Some(f)
        });
        if let Some(send_sas) = func {
            unsafe {
                // as_user = FALSE (0) is required when invoked from a LocalSystem service process.
                send_sas(BOOL(0));
            }
            true
        } else {
            false
        }
    }

    // ---- Session 0 SCM Service Dispatcher & Active Console Session Supervisor ----

    static DISPATCH_CONFIG_PATH: OnceLock<PathBuf> = OnceLock::new();
    static SVC_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
    static SVC_RELOAD_REQUESTED: AtomicBool = AtomicBool::new(false);
    static SVC_STATUS_HANDLE_RAW: std::sync::atomic::AtomicIsize =
        std::sync::atomic::AtomicIsize::new(0);
    static SVC_WAKE_EVENT_RAW: std::sync::atomic::AtomicIsize =
        std::sync::atomic::AtomicIsize::new(0);

    fn report_scm_status(
        state: SERVICE_STATUS_CURRENT_STATE,
        win32_exit_code: u32,
        wait_hint_ms: u32,
    ) {
        let raw = SVC_STATUS_HANDLE_RAW.load(Ordering::Acquire);
        if raw == 0 {
            return;
        }
        let handle = SERVICE_STATUS_HANDLE(raw as *mut c_void);
        let controls = if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP
                | SERVICE_ACCEPT_SHUTDOWN
                | SERVICE_ACCEPT_SESSIONCHANGE
                | SERVICE_ACCEPT_POWEREVENT
                | SERVICE_ACCEPT_PARAMCHANGE
        } else {
            0
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: controls,
            dwWin32ExitCode: win32_exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: wait_hint_ms,
        };
        unsafe {
            let _ = SetServiceStatus(handle, &status);
        }
    }

    fn signal_supervisor_wake() {
        let raw = SVC_WAKE_EVENT_RAW.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(raw as *mut c_void));
            }
        }
    }

    unsafe extern "system" fn service_ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                SVC_STOP_REQUESTED.store(true, Ordering::SeqCst);
                report_scm_status(SERVICE_STOP_PENDING, 0, 5_000);
                signal_supervisor_wake();
                NO_ERROR.0
            }
            SERVICE_CONTROL_PARAMCHANGE => {
                SVC_RELOAD_REQUESTED.store(true, Ordering::SeqCst);
                signal_supervisor_wake();
                NO_ERROR.0
            }
            SERVICE_CONTROL_SESSIONCHANGE | SERVICE_CONTROL_POWEREVENT => {
                signal_supervisor_wake();
                NO_ERROR.0
            }
            SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
            _ => NO_ERROR.0,
        }
    }

    struct ActiveWorker {
        process: OwnedHandle,
        pid: u32,
        session_id: u32,
        started_at: Instant,
    }

    fn stop_active_worker(worker: ActiveWorker) {
        let ev_name = format!("Global\\SilkWarpV5HostWorkerStop_{}", worker.pid);
        let ev_w = to_wide_null(&ev_name);
        if let Ok(h) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(ev_w.as_ptr())) } {
            let ev_guard = OwnedHandle(h);
            unsafe {
                let _ = SetEvent(ev_guard.0);
            }
        }
        let waited = unsafe { WaitForSingleObject(worker.process.0, 2_000) };
        if waited != WAIT_OBJECT_0 {
            unsafe {
                let _ = TerminateProcess(worker.process.0, 0);
                let _ = WaitForSingleObject(worker.process.0, 2_000);
            }
        }
        // `worker.process` drops here and calls `CloseHandle` via RAII.
    }

    fn spawn_session_worker(session_id: u32, config_path: &Path) -> Result<ActiveWorker> {
        let exe_raw = std::env::current_exe().context("resolve current_exe in supervisor")?;
        ensure_not_reparse_point(&exe_raw)?;
        reject_reparse_point_in_ancestors(config_path)?;
        let exe_canon = fs::canonicalize(&exe_raw).unwrap_or(exe_raw);
        let cfg_canon = fs::canonicalize(config_path).unwrap_or_else(|_| config_path.to_path_buf());
        ensure_not_reparse_point(&exe_canon)?;
        ensure_not_reparse_point(&cfg_canon)?;
        let cmd_str = build_worker_command_line(&exe_canon, &cfg_canon)?;
        let exe_w = to_wide_null(&strip_verbatim_prefix(&exe_canon));
        let mut cmd_w = to_wide_null(&cmd_str);
        let mut desktop_w = to_wide_null(r"winsta0\default");

        let mut self_token_raw = HANDLE::default();
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE
                    | TOKEN_ASSIGN_PRIMARY
                    | TOKEN_QUERY
                    | TOKEN_ADJUST_DEFAULT
                    | TOKEN_ADJUST_SESSIONID,
                &mut self_token_raw,
            )
            .context("OpenProcessToken(LocalSystem) failed")?;
        }
        let self_token = OwnedHandle(self_token_raw);

        let mut dup_token_raw = HANDLE::default();
        unsafe {
            DuplicateTokenEx(
                self_token.0,
                TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
                None,
                SecurityIdentification,
                TokenPrimary,
                &mut dup_token_raw,
            )
            .context("DuplicateTokenEx failed")?;
        }
        let dup_token = OwnedHandle(dup_token_raw);

        unsafe {
            SetTokenInformation(
                dup_token.0,
                TokenSessionId,
                (&session_id as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
            .context("SetTokenInformation(TokenSessionId) failed")?;
        }

        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop_w.as_mut_ptr()),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessAsUserW(
                dup_token.0,
                PCWSTR(exe_w.as_ptr()),
                PWSTR(cmd_w.as_mut_ptr()),
                None,
                None,
                false,
                CREATE_NO_WINDOW | NORMAL_PRIORITY_CLASS,
                None,
                None,
                &si,
                &mut pi,
            )
            .context("CreateProcessAsUserW(worker) failed")?;
        }
        // Immediately close hThread via RAII; keep hProcess for liveness monitoring.
        let _thread_guard = OwnedHandle(pi.hThread);
        let process_guard = OwnedHandle(pi.hProcess);
        Ok(ActiveWorker {
            process: process_guard,
            pid: pi.dwProcessId,
            session_id,
            started_at: Instant::now(),
        })
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
        SVC_STOP_REQUESTED.store(false, Ordering::SeqCst);
        SVC_RELOAD_REQUESTED.store(false, Ordering::SeqCst);

        let svc_name_w = to_wide_null(SERVICE_NAME);
        let Ok(status_handle) = RegisterServiceCtrlHandlerExW(
            PCWSTR(svc_name_w.as_ptr()),
            Some(service_ctrl_handler),
            None,
        ) else {
            return;
        };
        SVC_STATUS_HANDLE_RAW.store(status_handle.0 as isize, Ordering::Release);
        report_scm_status(SERVICE_START_PENDING, 0, 5_000);

        let wake_raw = match CreateEventW(None, true, false, None) {
            Ok(h) => h,
            Err(_) => {
                let last_err = GetLastError();
                let exit_code = if last_err.0 != 0 {
                    last_err.0
                } else {
                    ERROR_GEN_FAILURE.0
                };
                report_scm_status(SERVICE_STOPPED, exit_code, 0);
                return;
            }
        };
        let wake_event = OwnedHandle(wake_raw);
        SVC_WAKE_EVENT_RAW.store(wake_event.0 .0 as isize, Ordering::Release);

        let config_path = DISPATCH_CONFIG_PATH
            .get()
            .cloned()
            .unwrap_or_else(default_service_config_path);

        report_scm_status(SERVICE_RUNNING, 0, 0);
        append_ctl_log(&format!(
            "Session 0 supervisor running; config={}",
            config_path.display()
        ));

        let mut active_worker: Option<ActiveWorker> = None;
        let mut backoff_secs: u64 = 0;
        let mut next_spawn_allowed: Option<Instant> = None;

        loop {
            // Reset manual-reset event BEFORE checking stop/reload atomics so concurrent
            // `service_ctrl_handler` wakeups can never be swallowed in a lost-wakeup window.
            let _ = ResetEvent(wake_event.0);
            if SVC_STOP_REQUESTED.load(Ordering::Acquire) {
                break;
            }

            // 1. Reap exited worker and update crash-loop backoff
            let worker_exited = active_worker
                .as_ref()
                .is_some_and(|w| WaitForSingleObject(w.process.0, 0) == WAIT_OBJECT_0);
            if worker_exited {
                if let Some(w) = active_worker.take() {
                    let uptime = w.started_at.elapsed().as_secs();
                    backoff_secs = compute_worker_restart_backoff(backoff_secs, uptime);
                    next_spawn_allowed = if backoff_secs > 0 {
                        Some(Instant::now() + Duration::from_secs(backoff_secs))
                    } else {
                        None
                    };
                    append_ctl_log(&format!(
                        "Worker pid={} session={} exited after {}s; next_backoff={}s",
                        w.pid, w.session_id, uptime, backoff_secs
                    ));
                }
            }

            // 2. Config reload request (SERVICE_CONTROL_PARAMCHANGE)
            if SVC_RELOAD_REQUESTED.swap(false, Ordering::AcqRel) {
                if let Some(w) = active_worker.take() {
                    append_ctl_log(&format!(
                        "Reloading service config; restarting worker pid={}",
                        w.pid
                    ));
                    stop_active_worker(w);
                }
                backoff_secs = 0;
                next_spawn_allowed = None;
            }

            if SVC_STOP_REQUESTED.load(Ordering::Acquire) {
                break;
            }

            // 3. Reconcile active console session (Lock/Unlock preserves active_sid -> zero disconnect!)
            // Guard both INVALID_SESSION_ID (0xFFFF_FFFF) and early-boot transient Session 0.
            let active_sid = WTSGetActiveConsoleSessionId();
            if !is_interactive_console_session(active_sid) {
                if let Some(w) = active_worker.take() {
                    append_ctl_log("No active interactive console session; stopping worker cleanly");
                    stop_active_worker(w);
                }
                let _ = WaitForSingleObject(wake_event.0, 500);
                continue;
            }

            if let Some(w) = active_worker.as_ref() {
                if w.session_id != active_sid {
                    let old_sid = w.session_id;
                    if let Some(old_w) = active_worker.take() {
                        append_ctl_log(&format!(
                            "Console session changed {} -> {}; migrating worker",
                            old_sid, active_sid
                        ));
                        stop_active_worker(old_w);
                    }
                    backoff_secs = 0;
                    next_spawn_allowed = None;
                }
            }

            if SVC_STOP_REQUESTED.load(Ordering::Acquire) {
                break;
            }

            // 4. Launch SYSTEM worker inside active console session if needed and backoff elapsed
            if active_worker.is_none()
                && next_spawn_allowed.is_none_or(|t| Instant::now() >= t)
            {
                match spawn_session_worker(active_sid, &config_path) {
                    Ok(worker) => {
                        append_ctl_log(&format!(
                            "Spawned SYSTEM worker pid={} in console session {}",
                            worker.pid, worker.session_id
                        ));
                        active_worker = Some(worker);
                    }
                    Err(err) => {
                        backoff_secs = compute_worker_restart_backoff(backoff_secs, 0);
                        next_spawn_allowed = Some(Instant::now() + Duration::from_secs(backoff_secs));
                        append_ctl_log(&format!(
                            "ERROR: spawn_session_worker(session={}) failed: {err:#}; backoff={}s",
                            active_sid, backoff_secs
                        ));
                    }
                }
            }

            // 5. Wait up to 500ms on wake_event (and worker process handle if alive)
            if let Some(w) = active_worker.as_ref() {
                let handles = [wake_event.0, w.process.0];
                let _ = WaitForMultipleObjects(&handles, false, 500);
            } else {
                let _ = WaitForSingleObject(wake_event.0, 500);
            }
        }

        if let Some(w) = active_worker.take() {
            append_ctl_log(&format!("Supervisor stopping; terminating worker pid={}", w.pid));
            stop_active_worker(w);
        }
        SVC_WAKE_EVENT_RAW.store(0, Ordering::Release);
        report_scm_status(SERVICE_STOPPED, 0, 0);
        append_ctl_log("Session 0 supervisor exited cleanly (SERVICE_STOPPED)");
    }

    pub fn run_service_dispatcher(config_path: PathBuf) -> Result<()> {
        let _ = DISPATCH_CONFIG_PATH.set(config_path);
        let mut svc_name_w = to_wide_null(SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR(svc_name_w.as_mut_ptr()),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW::default(),
        ];
        unsafe {
            StartServiceCtrlDispatcherW(table.as_ptr())
                .context("StartServiceCtrlDispatcherW failed (must be started by Windows SCM)")?;
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod win_svc {
    use super::*;

    pub struct ServiceMutexGuard;

    pub fn query_service_status(config_path: &Path) -> ServiceStatusReport {
        ServiceStatusReport {
            installed: false,
            running: false,
            state: "unsupported".to_string(),
            start_type: "none".to_string(),
            binary_path: String::new(),
            config_path: config_path.display().to_string(),
            pid: 0,
        }
    }

    pub fn install_or_update_service(
        _config_path: &Path,
        _import_config_path: Option<&Path>,
        _fallback_cfg: &ServiceHostConfig,
    ) -> Result<()> {
        Err(anyhow!("Windows service installation is only supported on Windows"))
    }

    pub fn uninstall_service(_config_path: &Path) -> Result<()> {
        Err(anyhow!("Windows service uninstallation is only supported on Windows"))
    }

    pub fn acquire_service_worker_mutex() -> Result<ServiceMutexGuard> {
        Ok(ServiceMutexGuard)
    }

    pub fn is_service_worker_mutex_active() -> bool {
        false
    }

    pub fn spawn_worker_stop_listener(_stop_flag: Arc<AtomicBool>) {}

    pub fn send_sas_as_service() -> bool {
        false
    }

    pub fn ensure_protected_dir(dir: &Path) -> Result<()> {
        reject_reparse_point_in_ancestors(dir)?;
        fs::create_dir_all(dir)
            .with_context(|| format!("create protected directory {}", dir.display()))?;
        ensure_not_reparse_point(dir)?;
        Ok(())
    }

    pub(super) fn file_hardlink_count(path: &Path) -> Result<u32> {
        reject_reparse_point_in_ancestors(path)?;
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("inspect file hardlink count: {}", path.display()))?;
        if is_reparse_or_symlink(&meta) {
            return Err(anyhow!("refusing symlink: {}", path.display()));
        }
        if !meta.is_file() {
            return Err(anyhow!("expected regular file: {}", path.display()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(meta.nlink().min(u32::MAX as u64) as u32)
        }
        #[cfg(not(unix))]
        {
            Ok(1)
        }
    }

    pub(super) fn append_log_line_to_path(log_path: &Path, msg: &str) -> Result<()> {
        use std::io::Write;
        reject_reparse_point_in_ancestors(log_path)?;
        if let Ok(meta) = fs::symlink_metadata(log_path) {
            if is_reparse_or_symlink(&meta) || meta.is_dir() {
                return Err(anyhow!("refusing untrusted log path: {}", log_path.display()));
            }
            if file_hardlink_count(log_path)? > 1 {
                return Err(anyhow!("refusing hard-linked log path: {}", log_path.display()));
            }
        }
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .with_context(|| format!("open log path {}", log_path.display()))?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        writeln!(f, "[{ts}] {msg}")?;
        Ok(())
    }

    pub(super) fn enumerate_dir_children_no_follow(dir: &Path) -> Result<Vec<std::ffi::OsString>> {
        reject_reparse_point_in_ancestors(dir)?;
        let bin_meta = fs::symlink_metadata(dir)
            .with_context(|| format!("inspect protected dir {}", dir.display()))?;
        if is_reparse_or_symlink(&bin_meta) || !bin_meta.is_dir() {
            return Err(anyhow!(
                "protected dir is not a safe regular directory: {}",
                dir.display()
            ));
        }
        let mut names = Vec::new();
        for entry_res in
            fs::read_dir(dir).with_context(|| format!("enumerate dir {}", dir.display()))?
        {
            let entry = entry_res.with_context(|| format!("read entry in {}", dir.display()))?;
            names.push(entry.file_name());
        }
        Ok(names)
    }

    pub fn open_protected_log_file_truncate(log_path: &Path) -> Result<fs::File> {
        reject_reparse_point_in_ancestors(log_path)?;
        if let Ok(meta) = fs::symlink_metadata(log_path) {
            if is_reparse_or_symlink(&meta) || meta.is_dir() {
                return Err(anyhow!(
                    "refusing untrusted log path: {}",
                    log_path.display()
                ));
            }
            if file_hardlink_count(log_path)? > 1 {
                return Err(anyhow!(
                    "refusing hard-linked log path: {}",
                    log_path.display()
                ));
            }
        }
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(log_path)
            .with_context(|| format!("open protected log path {}", log_path.display()))
    }

    pub fn run_service_dispatcher(_config_path: PathBuf) -> Result<()> {
        Err(anyhow!(
            "Windows SCM service runner is only supported on Windows"
        ))
    }
}

pub use win_svc::{
    acquire_service_worker_mutex, install_or_update_service, is_service_worker_mutex_active,
    open_protected_log_file_truncate, query_service_status, run_service_dispatcher,
    send_sas_as_service, spawn_worker_stop_listener, uninstall_service, ServiceMutexGuard,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_host_config_serde_validation_and_secret_redaction() {
        // Minimal JSON populates safe defaults cleanly
        let mut minimal: ServiceHostConfig =
            serde_json::from_str("{}").expect("empty JSON must deserialize with defaults");
        let addr = minimal.validate_and_normalize().expect("valid default bind");
        assert_eq!(addr.to_string(), "0.0.0.0:19850");
        assert_eq!(minimal.codec, "hevc");
        assert_eq!(minimal.fps, 60);
        assert_eq!(minimal.bitrate_kbps, 20_000);
        assert!(minimal.audio_enabled);
        assert!(minimal.ars_enabled);

        // Full camelCase schema round-trip + clamping + Debug secret redaction
        let raw = r#"{
            "schemaVersion": 1,
            "bind": "0.0.0.0:19850",
            "codec": "AVC",
            "fps": 240,
            "bitrateKbps": 999999,
            "monitor": 1,
            "audioEnabled": false,
            "muteHostOnConnect": true,
            "arsEnabled": false,
            "relayEndpoints": [" relay.example.invalid:19851 ", ""],
            "hostId": " sw5-unit-test ",
            "networkSecret": "super-secret-value-never-log"
        }"#;
        let mut cfg: ServiceHostConfig = serde_json::from_str(raw).expect("parse full schema");
        cfg.validate_and_normalize().expect("normalize full schema");
        assert_eq!(cfg.codec, "h264");
        assert_eq!(cfg.fps, 144);
        assert_eq!(cfg.bitrate_kbps, 80_000);
        assert_eq!(cfg.relay_endpoints, vec!["relay.example.invalid:19851"]);
        assert_eq!(cfg.host_id, "sw5-unit-test");
        assert_eq!(cfg.network_secret, "super-secret-value-never-log");

        let dbg = format!("{cfg:?}");
        assert!(
            dbg.contains("[REDACTED]"),
            "Debug output must contain [REDACTED], got: {dbg}"
        );
        assert!(
            !dbg.contains("super-secret-value-never-log"),
            "Debug output must NEVER expose networkSecret!"
        );

        // Invalid bind address must fail validation cleanly
        cfg.bind = "not-a-socket-addr".to_string();
        assert!(cfg.validate_and_normalize().is_err());
    }

    #[test]
    fn service_command_lines_quote_paths_and_never_contain_secrets_or_injection() {
        let exe = Path::new(r"\\?\C:\Program Files\SilkWarp v5\sw-host.exe");
        let cfg = Path::new(r"\\?\C:\ProgramData\SilkWarpV5\service-config.json");

        let svc_cmd = build_service_bin_path(exe, cfg).expect("service binPath");
        assert_eq!(
            svc_cmd,
            r#""C:\Program Files\SilkWarp v5\sw-host.exe" --service-run --service-config "C:\ProgramData\SilkWarpV5\service-config.json""#
        );
        assert!(!svc_cmd.contains("--secret"));

        let worker_cmd = build_worker_command_line(exe, cfg).expect("worker cmd");
        assert_eq!(
            worker_cmd,
            r#""C:\Program Files\SilkWarp v5\sw-host.exe" --service-worker --service-config "C:\ProgramData\SilkWarpV5\service-config.json""#
        );
        assert!(!worker_cmd.contains("--secret"));

        // Reject command-injection quotes
        let evil = Path::new(r#"C:\bad"path\sw-host.exe"#);
        assert!(build_service_bin_path(evil, cfg).is_err());
    }

    #[test]
    fn worker_restart_backoff_escalates_and_resets_after_stable_uptime() {
        assert_eq!(compute_worker_restart_backoff(0, 1), 1);
        assert_eq!(compute_worker_restart_backoff(1, 1), 2);
        assert_eq!(compute_worker_restart_backoff(2, 1), 4);
        assert_eq!(compute_worker_restart_backoff(4, 1), 8);
        assert_eq!(compute_worker_restart_backoff(8, 1), 10);
        assert_eq!(compute_worker_restart_backoff(10, 1), 10);
        assert_eq!(compute_worker_restart_backoff(8, 15), 0);
    }

    #[test]
    fn service_status_query_is_non_destructive_and_serializes_expected_camel_case_json() {
        let cfg_path = default_service_config_path();
        let report = query_service_status(&cfg_path);
        let json = serde_json::to_string(&report).expect("serialize ServiceStatusReport");
        assert!(json.contains("\"installed\":"));
        assert!(json.contains("\"running\":"));
        assert!(json.contains("\"state\":"));
        assert!(json.contains("\"startType\":"));
        assert!(json.contains("\"binaryPath\":"));
        assert!(json.contains("\"configPath\":"));
        assert!(json.contains("\"pid\":"));
    }

    #[test]
    fn protected_service_binary_path_targets_program_data_bin_never_localappdata() {
        let base = Path::new(r"C:\ProgramData\SilkWarpV5");
        let staged = protected_service_binary_path_in(base);
        let cfg = base.join("service-config.json");
        #[cfg(windows)]
        {
            assert_eq!(staged, PathBuf::from(r"C:\ProgramData\SilkWarpV5\bin\sw-host.exe"));
            let default_bin = default_service_binary_path();
            assert_eq!(default_bin.parent().unwrap(), default_service_bin_dir());
            assert_eq!(
                default_bin.file_name().and_then(|s| s.to_str()),
                Some("sw-host.exe")
            );
            let default_lower = default_bin.to_string_lossy().to_ascii_lowercase();
            assert!(
                !default_lower.contains("appdata\\local"),
                "protected service binary must NEVER point into user-writable LOCALAPPDATA: {default_lower}"
            );
            let bin_cmd = build_service_bin_path(&staged, &cfg).expect("build service binPath");
            assert_eq!(
                bin_cmd,
                r#""C:\ProgramData\SilkWarpV5\bin\sw-host.exe" --service-run --service-config "C:\ProgramData\SilkWarpV5\service-config.json""#
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(staged, base.join("bin").join("sw-host"));
            let bin_cmd = build_service_bin_path(&staged, &cfg).expect("build service binPath");
            assert!(bin_cmd.contains("--service-run --service-config"));
        }
    }

    #[test]
    fn reparse_point_and_parent_traversal_are_blocked_by_protected_dir_guards() {
        // Parent traversal (`..`) and root-only/empty paths must be rejected unconditionally.
        assert!(reject_reparse_point_in_ancestors(Path::new("")).is_err());
        assert!(
            reject_reparse_point_in_ancestors(Path::new(r"C:\ProgramData\SilkWarpV5\..\evil"))
                .is_err()
        );

        let root = std::env::temp_dir().join(format!(
            "silkwarp_svc_reparse_test_{}_{}",
            std::process::id(),
            TEMP_FILE_SEQ.fetch_add(1, StdOrdering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let target_dir = root.join("real_target");
        fs::create_dir_all(&target_dir).expect("create target dir");
        assert!(ensure_not_reparse_point(&target_dir).is_ok());
        assert!(reject_reparse_point_in_ancestors(&target_dir.join("bin")).is_ok());

        let link_dir = root.join("hostile_junction");
        let created_link = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link_dir)
                    .arg(&target_dir)
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target_dir, &link_dir).is_ok()
            }
        };

        #[cfg(windows)]
        assert!(created_link, "mklink /J must succeed on Windows temp directory");

        if created_link {
            assert!(
                ensure_not_reparse_point(&link_dir).is_err(),
                "ensure_not_reparse_point must reject NTFS junction / symlink"
            );
            assert!(
                reject_reparse_point_in_ancestors(&link_dir).is_err(),
                "reject_reparse_point_in_ancestors must reject junction itself"
            );
            assert!(
                reject_reparse_point_in_ancestors(&link_dir.join("nested").join("bin")).is_err(),
                "reject_reparse_point_in_ancestors must reject descendants under a junction"
            );
            assert!(
                win_svc::ensure_protected_dir(&link_dir).is_err(),
                "ensure_protected_dir must refuse a junction directory"
            );
            assert!(
                win_svc::ensure_protected_dir(&link_dir.join("bin")).is_err(),
                "ensure_protected_dir must refuse creating subdirectories beneath a junction"
            );
            let _ = fs::remove_dir(&link_dir).or_else(|_| fs::remove_file(&link_dir));
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn protected_sddl_definitions_produce_valid_owner_and_non_inherited_dacl() {
        for sddl in [PROTECTED_DIR_OWNER_DACL_SDDL, PROTECTED_FILE_OWNER_DACL_SDDL] {
            let (_sd, owner_sid, dacl_ptr) =
                win_svc::extract_owner_and_dacl_from_sddl(sddl).expect("valid owner+dacl SDDL");
            assert!(!owner_sid.0.is_null(), "Owner SID must be non-null for {sddl}");
            assert!(!dacl_ptr.is_null(), "DACL pointer must be non-null for {sddl}");
        }
    }

    #[test]
    fn aligned_u64_buffer_helper_guarantees_struct_size_and_alignment() {
        assert_eq!(aligned_u64_words_for_bytes(0, 64), 8);
        assert_eq!(aligned_u64_words_for_bytes(1, 64), 8);
        assert_eq!(aligned_u64_words_for_bytes(64, 64), 8);
        assert_eq!(aligned_u64_words_for_bytes(65, 64), 9);
        assert_eq!(aligned_u64_words_for_bytes(129, 72), 17);

        #[cfg(windows)]
        {
            use windows::Win32::System::Services::QUERY_SERVICE_CONFIGW;
            let min_bytes = std::mem::size_of::<QUERY_SERVICE_CONFIGW>();
            let words = aligned_u64_words_for_bytes(1, min_bytes);
            let mut buf = vec![0u64; words];
            let ptr = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
            assert_eq!((ptr as usize) % std::mem::align_of::<QUERY_SERVICE_CONFIGW>(), 0);
            assert!(buf.len() * std::mem::size_of::<u64>() >= min_bytes);
        }
    }

    #[test]
    fn interactive_console_session_filter_rejects_session_zero_and_invalid() {
        assert!(!is_interactive_console_session(INVALID_SESSION_ID));
        assert!(!is_interactive_console_session(0));
        assert!(is_interactive_console_session(1));
        assert!(is_interactive_console_session(2));
    }

    #[test]
    fn random_temp_sibling_paths_and_sha256_change_detection_work_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "silkwarp_svc_sha_test_{}_{}",
            std::process::id(),
            TEMP_FILE_SEQ.fetch_add(1, StdOrdering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");

        let target = dir.join("service-config.json");
        let t1 = generate_random_temp_sibling_path(&target).expect("tmp 1");
        let t2 = generate_random_temp_sibling_path(&target).expect("tmp 2");
        assert_eq!(t1.parent(), Some(dir.as_path()));
        assert_eq!(t2.parent(), Some(dir.as_path()));
        assert_ne!(t1, t2, "CSPRNG sibling temp paths must never collide");
        let name1 = t1.file_name().unwrap().to_str().unwrap();
        assert!(name1.starts_with("service-config.json."));
        assert!(name1.ends_with(".tmp"));
        let nonce = name1
            .trim_end_matches(".tmp")
            .rsplit('.')
            .next()
            .unwrap();
        assert_eq!(nonce.len(), 32);
        assert!(nonce.chars().all(|c| c.is_ascii_hexdigit()));

        let f_a = dir.join("a.bin");
        let f_b = dir.join("b.bin");
        fs::write(&f_a, b"silkwarp-v5-binary-payload-v1").unwrap();
        fs::write(&f_b, b"silkwarp-v5-binary-payload-v1").unwrap();
        let h_a = compute_file_sha256_bytes(&f_a).expect("hash a");
        let h_b = compute_file_sha256_bytes(&f_b).expect("hash b");
        assert_eq!(h_a, h_b);

        fs::write(&f_b, b"silkwarp-v5-binary-payload-v2").unwrap();
        let h_b2 = compute_file_sha256_bytes(&f_b).expect("hash b2");
        assert_ne!(h_a, h_b2);
        assert!(paths_refer_to_same_location(&f_a, &f_a));
        assert!(!paths_refer_to_same_location(&f_a, &f_b));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_foreign_entries_clears_planted_dlls_and_keeps_sw_host() {
        let root = std::env::temp_dir().join(format!(
            "silkwarp_svc_purge_bin_test_{}_{}",
            std::process::id(),
            TEMP_FILE_SEQ.fetch_add(1, StdOrdering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let bin_dir = root.join("bin");
        let victim_external = root.join("external_victim");
        fs::create_dir_all(&bin_dir).expect("create bin dir");
        fs::create_dir_all(&victim_external).expect("create external victim dir");
        let victim_sentinel = victim_external.join("do_not_delete.txt");
        fs::write(&victim_sentinel, b"must-survive").expect("write victim sentinel");

        // Pre-plant DLL hijacking artifacts + read-only DLL + .local + subdirectory + legit sw-host.exe
        let kept_exe = bin_dir.join("sw-host.exe");
        fs::write(&kept_exe, b"legitimate-sw-host-binary").expect("write sw-host.exe");
        let planted_dll = bin_dir.join("wtsapi32.dll");
        fs::write(&planted_dll, b"evil-dll").expect("write wtsapi32.dll");
        let planted_ro_dll = bin_dir.join("dxgi.dll");
        fs::write(&planted_ro_dll, b"evil-readonly-dll").expect("write dxgi.dll");
        let mut ro_perms = fs::metadata(&planted_ro_dll).unwrap().permissions();
        ro_perms.set_readonly(true);
        fs::set_permissions(&planted_ro_dll, ro_perms).expect("set dxgi.dll readonly");
        let planted_local = bin_dir.join("sw-host.exe.local");
        fs::write(&planted_local, b"").expect("write sw-host.exe.local");
        let planted_subdir = bin_dir.join("evil_subdir");
        fs::create_dir_all(&planted_subdir).expect("create evil_subdir");
        fs::write(planted_subdir.join("nested.dll"), b"nested").expect("write nested.dll");

        // Also plant a directory junction/symlink inside bin_dir pointing to external_victim
        let planted_junction = bin_dir.join("evil_junction");
        let created_junction = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&planted_junction)
                    .arg(&victim_external)
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&victim_external, &planted_junction).is_ok()
            }
        };
        #[cfg(windows)]
        assert!(created_junction, "mklink /J must succeed in temp test dir");

        let expected_removed = if created_junction { 5 } else { 4 };
        let removed =
            purge_foreign_entries_in_bin_dir(&bin_dir, "sw-host.exe").expect("purge bin dir");
        assert_eq!(removed, expected_removed);

        assert!(!planted_dll.exists(), "wtsapi32.dll must be purged");
        assert!(!planted_ro_dll.exists(), "read-only dxgi.dll must be purged");
        assert!(!planted_local.exists(), "sw-host.exe.local must be purged");
        assert!(!planted_subdir.exists(), "evil_subdir must be purged");
        assert!(
            fs::symlink_metadata(&planted_junction).is_err(),
            "evil_junction itself must be removed"
        );
        assert_eq!(
            fs::read(&victim_sentinel).expect("external target must NOT be traversed"),
            b"must-survive"
        );
        assert_eq!(
            fs::read(&kept_exe).expect("sw-host.exe must remain intact"),
            b"legitimate-sw-host-binary"
        );
        assert!(verify_bin_dir_contains_only(&bin_dir, "sw-host.exe").is_ok());

        // Planting another foreign file must be caught immediately by pre-start verification.
        let late_dll = bin_dir.join("mfplat.dll");
        fs::write(&late_dll, b"late-evil").unwrap();
        assert!(verify_bin_dir_contains_only(&bin_dir, "sw-host.exe").is_err());
        let _ = fs::remove_file(&late_dll);

        // Case-insensitive match keeps SW-HOST.EXE, while a hostile directory named sw-host.exe is purged.
        let _ = fs::remove_file(&kept_exe);
        let upper_exe = bin_dir.join("SW-HOST.EXE");
        fs::write(&upper_exe, b"upper-case-exe").unwrap();
        assert_eq!(
            purge_foreign_entries_in_bin_dir(&bin_dir, "sw-host.exe").unwrap(),
            0
        );
        assert!(verify_bin_dir_contains_only(&bin_dir, "sw-host.exe").is_ok());
        let _ = fs::remove_file(&upper_exe);

        let dir_as_exe = bin_dir.join("sw-host.exe");
        fs::create_dir(&dir_as_exe).unwrap();
        assert_eq!(
            purge_foreign_entries_in_bin_dir(&bin_dir, "sw-host.exe").unwrap(),
            1
        );
        assert!(!dir_as_exe.exists());
        assert!(verify_bin_dir_contains_only(&bin_dir, "sw-host.exe").is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn binary_stage_policy_forces_restage_on_fresh_install_migration_and_hardlinks() {
        let root = std::env::temp_dir().join(format!(
            "silkwarp_svc_stage_policy_test_{}_{}",
            std::process::id(),
            TEMP_FILE_SEQ.fetch_add(1, StdOrdering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let bin_dir = root.join("bin");
        fs::create_dir_all(&bin_dir).expect("create bin dir");

        let src_exe = root.join("src-sw-host.exe");
        let staged_exe = bin_dir.join("sw-host.exe");
        let cfg_path = root.join("service-config.json");
        let payload = b"silkwarp-v5-identical-pe-payload";
        fs::write(&src_exe, payload).expect("write src");
        fs::write(&staged_exe, payload).expect("write staged");
        let src_hash = compute_file_sha256_bytes(&src_exe).expect("hash src");

        // Regular single-link file must report nNumberOfLinks == 1.
        assert_eq!(
            file_hardlink_count(&staged_exe).expect("hardlink count on normal file"),
            1
        );
        // Directory must be rejected by file_hardlink_count.
        assert!(file_hardlink_count(&bin_dir).is_err());

        let staged_svc_cmd =
            build_service_bin_path(&staged_exe, &cfg_path).expect("staged svc cmd");
        let legacy_svc_cmd = build_service_bin_path(
            Path::new(r"C:\Users\Alice\AppData\Local\SilkWarp v5\sw-host.exe"),
            &cfg_path,
        )
        .expect("legacy svc cmd");

        // 1. Fresh install (`existing_service_bin_path = None`): MUST force new inode even with same hash!
        assert!(should_stage_protected_binary(
            false,
            None,
            &staged_exe,
            &src_hash
        ));
        // 2. Migration from old non-staged service binary path: MUST force new inode even with same hash!
        assert!(should_stage_protected_binary(
            false,
            Some(&legacy_svc_cmd),
            &staged_exe,
            &src_hash
        ));
        // 3. Existing service already pointing to staged_exe + same hash + nNumberOfLinks == 1: no restage needed!
        assert!(!should_stage_protected_binary(
            false,
            Some(&staged_svc_cmd),
            &staged_exe,
            &src_hash
        ));
        // 4. Running directly from staged_exe: never attempts self-overwrite.
        assert!(!should_stage_protected_binary(
            true,
            None,
            &staged_exe,
            &src_hash
        ));

        // 5. NTFS hard-link attack (`fs::hard_link` => nNumberOfLinks == 2): MUST detect == 2 and force restage!
        let attacker_hardlink = root.join("attacker-writable-link.exe");
        fs::hard_link(&staged_exe, &attacker_hardlink).expect("create NTFS hard link");
        assert_eq!(
            file_hardlink_count(&staged_exe).expect("hardlink count on linked staged_exe"),
            2
        );
        assert_eq!(
            file_hardlink_count(&attacker_hardlink).expect("hardlink count on attacker link"),
            2
        );
        assert!(
            should_stage_protected_binary(false, Some(&staged_svc_cmd), &staged_exe, &src_hash),
            "hard-linked staged_exe (nNumberOfLinks == 2) MUST force restage into a brand-new inode"
        );

        // Removing the attacker hard link restores nNumberOfLinks == 1.
        fs::remove_file(&attacker_hardlink).expect("unlink attacker hard link");
        assert_eq!(file_hardlink_count(&staged_exe).unwrap(), 1);
        assert!(!should_stage_protected_binary(
            false,
            Some(&staged_svc_cmd),
            &staged_exe,
            &src_hash
        ));

        // 6. Hash mismatch or missing staged binary MUST force restage.
        fs::write(&staged_exe, b"different-payload").unwrap();
        assert!(should_stage_protected_binary(
            false,
            Some(&staged_svc_cmd),
            &staged_exe,
            &src_hash
        ));
        fs::remove_file(&staged_exe).unwrap();
        assert!(should_stage_protected_binary(
            false,
            Some(&staged_svc_cmd),
            &staged_exe,
            &src_hash
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn append_ctl_log_and_handle_acl_reject_hardlinks_and_reparse_points() {
        let root = std::env::temp_dir().join(format!(
            "silkwarp_svc_log_acl_handle_test_{}_{}",
            std::process::id(),
            TEMP_FILE_SEQ.fetch_add(1, StdOrdering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let logs_dir = root.join("logs");
        fs::create_dir_all(&logs_dir).expect("create logs dir");

        // 1. Regular log file appends normally.
        let normal_log = logs_dir.join("service-ctl.log");
        win_svc::append_log_line_to_path(&normal_log, "safe-log-entry")
            .expect("normal log append must succeed");
        let content = fs::read_to_string(&normal_log).expect("read normal log");
        assert!(content.contains("safe-log-entry"));

        // 2. Hard-linked log file MUST be refused and the linked victim file MUST NOT be modified!
        let victim = root.join("victim.txt");
        fs::write(&victim, b"ORIGINAL-VICTIM-CONTENT").expect("write victim");
        let hardlinked_log = logs_dir.join("hardlinked.log");
        fs::hard_link(&victim, &hardlinked_log).expect("create hard link");
        assert_eq!(file_hardlink_count(&hardlinked_log).unwrap(), 2);

        assert!(
            win_svc::append_log_line_to_path(&hardlinked_log, "evil-log-injection").is_err(),
            "append_log_line_to_path MUST refuse hard-linked file (nNumberOfLinks > 1)"
        );
        assert_eq!(
            fs::read(&victim).expect("read victim after refused log write"),
            b"ORIGINAL-VICTIM-CONTENT",
            "victim file must remain byte-for-byte untouched when log path is a hard link"
        );

        #[cfg(windows)]
        {
            // 3. Handle-based apply_protected_owner_and_acl MUST reject hard links on the handle
            //    via GetFileInformationByHandle before SetSecurityInfo is ever called.
            assert!(
                win_svc::apply_protected_owner_and_acl(
                    &hardlinked_log,
                    PROTECTED_FILE_OWNER_DACL_SDDL,
                    false
                )
                .is_err(),
                "handle-based ACL hardening must reject hard-linked file"
            );

            // 4. Handle-based apply_protected_owner_and_acl MUST enforce is_dir strictly.
            assert!(
                win_svc::apply_protected_owner_and_acl(
                    &logs_dir,
                    PROTECTED_FILE_OWNER_DACL_SDDL,
                    false
                )
                .is_err(),
                "handle-based ACL hardening must reject directory when is_dir=false"
            );
            assert!(
                win_svc::apply_protected_owner_and_acl(
                    &normal_log,
                    PROTECTED_DIR_OWNER_DACL_SDDL,
                    true
                )
                .is_err(),
                "handle-based ACL hardening must reject regular file when is_dir=true"
            );

            // 5. NTFS Junction must be rejected by both handle ACL hardening and log appending.
            let real_target = root.join("real_target");
            fs::create_dir_all(&real_target).expect("create real_target");
            let junc_dir = root.join("junc_logs");
            let created = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junc_dir)
                .arg(&real_target)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            assert!(created, "mklink /J must succeed in temp dir");

            assert!(
                win_svc::apply_protected_owner_and_acl(
                    &junc_dir,
                    PROTECTED_DIR_OWNER_DACL_SDDL,
                    true
                )
                .is_err(),
                "handle-based ACL hardening must reject NTFS junction"
            );
            assert!(
                win_svc::append_log_line_to_path(&junc_dir.join("service-ctl.log"), "via-junction")
                    .is_err(),
                "log append must refuse writing through an ancestor NTFS junction"
            );
            assert!(
                !real_target.join("service-ctl.log").exists(),
                "no log file may be created inside junction target"
            );
            assert!(file_hardlink_count(&junc_dir).is_err());

            let _ = fs::remove_dir(&junc_dir);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn dir_trust_check_and_quarantine_rebuild_rejects_untrusted_and_conflicting_handles() {
        use windows::core::PCWSTR;
        use windows::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows::Win32::Security::PSECURITY_DESCRIPTOR;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, OPEN_EXISTING, SYNCHRONIZE,
        };

        let check_sddl = |sddl: &str| -> bool {
            let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
            let mut sd = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(wide.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
                .expect("valid test SDDL");
            }
            let res = win_svc::is_security_descriptor_trusted_sy_ba(sd).expect("trust check");
            unsafe {
                let _ = windows::Win32::Foundation::LocalFree(
                    windows::Win32::Foundation::HLOCAL(sd.0),
                );
            }
            res
        };

        // 1. Trusted SY/BA protected descriptors pass; unprotected / Users-ACE / wrong-Owner fail.
        assert!(check_sddl(PROTECTED_DIR_OWNER_DACL_SDDL));
        assert!(check_sddl("O:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"));
        assert!(
            !check_sddl("O:BAD:(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"),
            "missing SE_DACL_PROTECTED must be rejected"
        );
        assert!(
            !check_sddl("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BU)"),
            "extra BUILTIN\\Users ACE must be rejected"
        );
        assert!(
            !check_sddl("O:BUD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"),
            "non-BA/SY Owner must be rejected"
        );
        assert!(
            !check_sddl("O:BAD:P"),
            "empty protected DACL must be rejected"
        );

        // 2. Normal temp dir owned by current user / inheriting ACL must NOT be trusted for reuse.
        let root = std::env::temp_dir().join(format!(
            "silkwarp_svc_quarantine_test_{}_{}",
            std::process::id(),
            TEMP_FILE_SEQ.fetch_add(1, StdOrdering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let precreated = root.join("SilkWarpV5");
        fs::create_dir_all(&precreated).expect("create precreated dir");
        fs::write(precreated.join("planted.txt"), b"attacker-file").expect("plant file");
        assert!(
            !win_svc::is_dir_trusted_for_reuse(&precreated).expect("trust check"),
            "untrusted user-created directory must NOT be reused"
        );

        // 3. Even while an attacker holds an open DELETE + FILE_SHARE_ALL handle on `precreated`,
        //    quarantine_and_recreate_protected_dir moves it aside and creates a fresh clean inode.
        let pre_w: Vec<u16> = strip_verbatim_prefix(&precreated)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let held_raw = unsafe {
            CreateFileW(
                PCWSTR(pre_w.as_ptr()),
                (DELETE | SYNCHRONIZE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        }
        .expect("open simulated attacker DELETE handle");
        let held_guard = win_svc::OwnedHandle(held_raw);

        let quarantined = win_svc::quarantine_and_recreate_protected_dir(&precreated, None)
            .expect("quarantine and recreate must succeed");
        assert!(precreated.is_dir(), "fresh directory must exist at original path");
        assert!(
            !precreated.join("planted.txt").exists(),
            "fresh inode must NOT contain attacker's pre-planted files"
        );
        assert!(
            quarantined.join("planted.txt").is_file(),
            "old pre-created tree must have been moved to quarantine sibling"
        );
        drop(held_guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn remove_untrusted_entry_by_handle_preserves_junction_target_and_clears_readonly() {
        let root = std::env::temp_dir().join(format!(
            "silkwarp_svc_handle_del_test_{}_{}",
            std::process::id(),
            TEMP_FILE_SEQ.fetch_add(1, StdOrdering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let work = root.join("work");
        let victim = root.join("victim");
        fs::create_dir_all(&work).expect("create work");
        fs::create_dir_all(&victim).expect("create victim");
        let sentinel = victim.join("sentinel.txt");
        fs::write(&sentinel, b"DO-NOT-DELETE-ME").expect("write sentinel");

        let nested = work.join("nested_dir");
        fs::create_dir_all(nested.join("sub")).expect("create nested");
        let ro_file = nested.join("sub").join("readonly.dll");
        fs::write(&ro_file, b"ro-payload").expect("write ro_file");
        let mut perms = fs::metadata(&ro_file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro_file, perms).expect("set readonly");

        let junc_inside = nested.join("junc_to_victim");
        let created = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junc_inside)
            .arg(&victim)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(created, "mklink /J must succeed in temp dir");

        remove_untrusted_entry(&nested, 0).expect("handle-based recursive remove must succeed");
        assert!(!nested.exists(), "nested tree must be completely removed");
        assert_eq!(
            fs::read(&sentinel).expect("junction target sentinel must survive"),
            b"DO-NOT-DELETE-ME"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn import_and_consume_staging_config_consumes_valid_and_preserves_hardlink_or_junction_target()
    {
        let root = std::env::temp_dir().join(format!(
            "silkwarp_svc_import_staging_test_{}_{}",
            std::process::id(),
            TEMP_FILE_SEQ.fetch_add(1, StdOrdering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create root");

        // 1. Valid single-link staging config is parsed and atomically deleted on close.
        let valid_cfg = ServiceHostConfig {
            host_id: "host-import-test".to_string(),
            network_secret: "secret-abc".to_string(),
            ..ServiceHostConfig::default()
        };
        let staging = root.join("staging.json");
        fs::write(
            &staging,
            serde_json::to_string_pretty(&valid_cfg).expect("serialize valid cfg"),
        )
        .expect("write staging");
        let imported =
            win_svc::import_and_consume_staging_config(&staging).expect("valid staging import");
        assert_eq!(imported.host_id, "host-import-test");
        assert_eq!(imported.network_secret, "secret-abc");
        assert!(
            !staging.exists(),
            "valid staging config must be atomically consumed on handle close"
        );

        // 2. Hard-linked staging file MUST be rejected and victim file MUST remain 100% untouched.
        let victim = root.join("victim-important.json");
        let victim_bytes = br#"{"hostId":"victim-do-not-delete"}"#;
        fs::write(&victim, victim_bytes).expect("write victim");
        let hardlinked_staging = root.join("hardlinked-staging.json");
        fs::hard_link(&victim, &hardlinked_staging).expect("create hard link");
        assert!(
            win_svc::import_and_consume_staging_config(&hardlinked_staging).is_err(),
            "hard-linked staging file MUST be rejected"
        );
        assert!(
            hardlinked_staging.exists() && victim.exists(),
            "rejected hard-linked staging path MUST NOT be deleted"
        );
        assert_eq!(fs::read(&victim).expect("victim intact"), victim_bytes);

        // 3. Ancestor NTFS junction MUST be rejected and target file MUST remain 100% untouched.
        let target_dir = root.join("junction_target_dir");
        fs::create_dir_all(&target_dir).expect("create target dir");
        let target_file = target_dir.join("target.json");
        fs::write(&target_file, victim_bytes).expect("write target file");
        let junc_dir = root.join("ancestor_junction");
        let created = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junc_dir)
            .arg(&target_dir)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(created, "mklink /J must succeed in temp dir");
        let via_junction = junc_dir.join("target.json");
        assert!(
            win_svc::import_and_consume_staging_config(&via_junction).is_err(),
            "staging path through ancestor NTFS junction MUST be rejected"
        );
        assert!(
            target_file.exists(),
            "target file behind ancestor junction MUST NOT be deleted!"
        );
        assert_eq!(fs::read(&target_file).expect("target intact"), victim_bytes);

        // 4. open_protected_log_file_truncate works on normal files and rejects hard links / junctions.
        let ok_log = root.join("sw-host-service.log");
        fs::write(&ok_log, b"old-content").expect("seed ok_log");
        {
            use std::io::Write as _;
            let mut f = open_protected_log_file_truncate(&ok_log).expect("open normal log");
            f.write_all(b"new-line\n").expect("write normal log");
        }
        assert_eq!(fs::read(&ok_log).expect("read ok_log"), b"new-line\n");
        assert!(
            open_protected_log_file_truncate(&hardlinked_staging).is_err(),
            "protected log open must refuse hard-linked file"
        );
        assert_eq!(fs::read(&victim).expect("victim untouched by log open"), victim_bytes);
        assert!(
            open_protected_log_file_truncate(&via_junction).is_err(),
            "protected log open must refuse ancestor junction"
        );
        assert_eq!(
            fs::read(&target_file).expect("junction target untouched by log open"),
            victim_bytes
        );

        let _ = fs::remove_dir(&junc_dir);
        let _ = fs::remove_dir_all(&root);
    }
}
