//! SudoVDA lightweight virtual display driver auto-deployment, security verification,
//! and offline local package (`.zip` / `SudoVDA.inf`) import engine.
//!
//! Security invariants:
//! - Strict HTTPS allowlist (`api.github.com`, `github.com`, `objects.githubusercontent.com`,
//!   `release-assets.githubusercontent.com`) enforced on initial URL AND every redirect hop
//!   (max 5 hops, no userinfo, no non-443 ports, no IP literals) to prevent SSRF / downgrade.
//! - Hard 32 MiB streaming download cap + isolated RAII `VdaTempDirGuard` (zero leftover files).
//! - Pure-Rust ZIP extractor (`flate2`) blocking Zip Slip, drive/ADS colons, reserved Windows
//!   device names, Unix/Windows symlink entries, Zip Bombs (32 MiB single / 64 MiB total / 256
//!   entries enforced on actual decompressed bytes), and CRC-32 mismatches.
//! - Driver package integrity validation (`SudoVDA.inf` UTF-8/UTF-16 + DER `.cat` + MZ/PE
//!   `.dll`/`.sys`) and offline-safe Windows Authenticode (`WinVerifyTrust`) verification.

use crate::{
    APP_VERSION, VIRTUAL_DISPLAY_GUIDE_URL, VirtualDisplayActionResult,
};
#[cfg(any(windows, test))]
use crate::{
    classify_pnputil_exit_code, PnpUtilOutcome,
};
#[cfg(windows)]
use crate::{
    probe_virtual_display_driver_sync, strip_win_verbatim_prefix, win_native,
};
use flate2::read::DeflateDecoder;
use flate2::Crc;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use url::{Host, Url};

pub(crate) const VDA_DEPLOY_PROGRESS_EVENT: &str = "v5://vda-deploy-progress";
pub(crate) const VDA_MAX_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const VDA_MAX_ZIP_ENTRIES: usize = 256;
pub(crate) const VDA_MAX_EXTRACT_SINGLE_FILE_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const VDA_MAX_EXTRACT_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const VDA_MAX_INF_BYTES: u64 = 1024 * 1024;
const VDA_MAX_CAT_BYTES: u64 = 4 * 1024 * 1024;
const VDA_MAX_BIN_BYTES: u64 = 32 * 1024 * 1024;
const VDA_MAX_SEARCH_DEPTH: usize = 4;

const ALLOWED_VDA_HOSTS: [&str; 4] = [
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

#[cfg(windows)]
const VDA_RELEASE_SOURCES: [&str; 2] = [
    "https://api.github.com/repos/SudoMaker/SudoVDA/releases?per_page=5",
    "https://api.github.com/repos/ClassicOldSong/Apollo/releases?per_page=5",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VirtualDisplayDeployProgress {
    /// `"probing" | "downloading" | "verifying" | "installing" | "rechecking" | "done" | "fallback"`
    pub stage: String,
    /// `0..=100`
    pub percent: u8,
    pub bytes_downloaded: u64,
    pub bytes_total: u64,
    pub message: String,
}

pub(crate) fn emit_progress(
    app: &AppHandle,
    stage: &str,
    percent: u8,
    bytes_downloaded: u64,
    bytes_total: u64,
    message: impl Into<String>,
) {
    let payload = VirtualDisplayDeployProgress {
        stage: stage.to_string(),
        percent: percent.min(100),
        bytes_downloaded,
        bytes_total,
        message: message.into(),
    };
    let _ = app.emit(VDA_DEPLOY_PROGRESS_EVENT, &payload);
}

/* ========================================================================== */
/* A. System Proxy Discovery & Parser                                         */
/* ========================================================================== */

fn normalize_proxy_entry(raw: &str, default_scheme: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("{default_scheme}://{trimmed}")
    };
    let parsed = Url::parse(&candidate).ok()?;
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https" | "socks5" | "socks5h") {
        return None;
    }
    if parsed.host_str().is_none_or(|h| h.is_empty()) {
        return None;
    }
    // Require an explicit port for host:port proxy strings without scheme
    if !trimmed.contains("://") && parsed.port().is_none() {
        return None;
    }
    Some(candidate)
}

/// Parses Windows WinINet `ProxyServer` registry strings or standard proxy URLs:
/// 1. Bare `host:port` (e.g. `127.0.0.1:7890`) -> `Some("http://127.0.0.1:7890")`
/// 2. Single scheme URL (`http://`, `https://`, `socks5://`, `socks5h://`) -> normalized
/// 3. WinINet semicolon map (`http=...;https=...;socks=...`) -> priority `https` > `http` > `socks`
pub(crate) fn parse_windows_proxy_server(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    if trimmed.contains('=') {
        let mut https_val: Option<String> = None;
        let mut http_val: Option<String> = None;
        let mut socks_val: Option<String> = None;
        for part in trimmed.split(';') {
            let p = part.trim();
            if p.is_empty() {
                continue;
            }
            let Some((k, v)) = p.split_once('=') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "https" => {
                    // WinINet `https=host:port` uses HTTP CONNECT over TCP unless `https://` is explicit
                    if let Some(u) = normalize_proxy_entry(val, "http") {
                        https_val = Some(u);
                    }
                }
                "http" => {
                    if let Some(u) = normalize_proxy_entry(val, "http") {
                        http_val = Some(u);
                    }
                }
                "socks" | "socks5" | "socks5h" => {
                    if let Some(u) = normalize_proxy_entry(val, "socks5h") {
                        socks_val = Some(u);
                    }
                }
                _ => {}
            }
        }
        return https_val.or(http_val).or(socks_val);
    }

    normalize_proxy_entry(trimmed, "http")
}

#[cfg(windows)]
fn discover_system_proxy_url() -> Option<String> {
    if let Some(raw) = win_vda::read_windows_proxy_server() {
        if let Some(parsed) = parse_windows_proxy_server(&raw) {
            return Some(parsed);
        }
    }
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            if let Some(parsed) = parse_windows_proxy_server(&val) {
                return Some(parsed);
            }
        }
    }
    None
}

/* ========================================================================== */
/* B. Strict HTTPS Allowlist & Anti-SSRF HTTP Client                          */
/* ========================================================================== */

/// Strictly validates a SudoVDA download / API / redirect URL against the official GitHub
/// HTTPS allowlist (blocks HTTP downgrade, userinfo spoofing, non-443 ports, IP literals,
/// trailing-dot hosts, and any third-party domain).
pub(crate) fn is_allowed_vda_download_url(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw) else {
        return false;
    };
    if u.scheme() != "https" {
        return false;
    }
    if !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    if !matches!(u.port(), None | Some(443)) {
        return false;
    }
    let Some(Host::Domain(host)) = u.host() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    ALLOWED_VDA_HOSTS.contains(&lower.as_str())
}

#[cfg(windows)]
fn build_vda_http_client(timeout_secs: u64) -> Result<reqwest::Client, String> {
    let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            attempt.error("SudoVDA 下载重定向次数超限（>= 5 跳）")
        } else if !is_allowed_vda_download_url(attempt.url().as_str()) {
            attempt.error("已拦截非白名单或非 HTTPS 重定向目标")
        } else {
            attempt.follow()
        }
    });

    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(timeout_secs))
        .user_agent(format!("SilkWarp-v5/{APP_VERSION}"))
        .redirect(redirect_policy);

    if let Some(proxy_url) = discover_system_proxy_url() {
        if let Ok(proxy) = reqwest::Proxy::all(&proxy_url) {
            builder = builder.proxy(proxy);
        }
    }

    builder
        .build()
        .map_err(|e| format!("初始化 SudoVDA 安全下载客户端失败: {e}"))
}

/* ========================================================================== */
/* C. Official GitHub Release Asset Selector                                  */
/* ========================================================================== */

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GitHubReleaseAsset {
    pub name: String,
    pub size: u64,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GitHubRelease {
    #[serde(default)]
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub assets: Vec<GitHubReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectedVdaAsset {
    pub tag_name: String,
    pub name: String,
    pub size: u64,
    pub download_url: String,
}

fn is_arch_incompatible(lower_name: &str, host_arch: &str) -> bool {
    let has_arm64 = lower_name.contains("arm64") || lower_name.contains("aarch64");
    let has_x64 = lower_name.contains("x64")
        || lower_name.contains("amd64")
        || lower_name.contains("x86_64");
    let has_x86_32 = lower_name.contains("win32")
        || lower_name.contains("i386")
        || lower_name.contains("i686")
        || (lower_name.contains("x86") && !lower_name.contains("x86_64"));

    match host_arch {
        "x86_64" => has_arm64 || has_x86_32,
        "aarch64" => (has_x64 || has_x86_32) && !has_arm64,
        _ => false,
    }
}

/// Selects the highest-priority official SudoVDA `.zip` asset matching the host architecture
/// and security limits (`<= 32 MiB`, allowlisted HTTPS URL, non-draft, never `.exe`/`.msi`).
pub(crate) fn select_vda_release_asset(
    releases: &[GitHubRelease],
    host_arch: &str,
) -> Option<SelectedVdaAsset> {
    let mut best: Option<(u8, SelectedVdaAsset)> = None;

    for rel in releases {
        if rel.draft {
            continue;
        }
        for asset in &rel.assets {
            let lower = asset.name.trim().to_ascii_lowercase();
            if !lower.ends_with(".zip") {
                continue;
            }
            if asset.size == 0 || asset.size > VDA_MAX_DOWNLOAD_BYTES {
                continue;
            }
            if !is_allowed_vda_download_url(&asset.browser_download_url) {
                continue;
            }
            if [
                "linux", "macos", "darwin", "pdb", "symbols", "source", "src",
            ]
            .iter()
            .any(|bad| lower.contains(bad))
            {
                continue;
            }
            if is_arch_incompatible(&lower, host_arch) {
                continue;
            }

            let tier = if lower.contains("sudovda") {
                2u8
            } else if lower.contains("vda")
                || (lower.contains("virtual") && lower.contains("display"))
                || (lower.contains("apollo") && lower.contains("portable"))
            {
                1u8
            } else {
                continue;
            };

            let candidate = SelectedVdaAsset {
                tag_name: rel.tag_name.clone(),
                name: asset.name.clone(),
                size: asset.size,
                download_url: asset.browser_download_url.clone(),
            };

            let replace = match &best {
                None => true,
                Some((best_tier, _)) => tier > *best_tier,
            };
            if replace {
                best = Some((tier, candidate));
            }
        }
    }

    best.map(|(_, asset)| asset)
}

/* ========================================================================== */
/* D. Isolated Temp Directory RAII Guard                                      */
/* ========================================================================== */

pub(crate) struct VdaTempDirGuard(PathBuf);

impl VdaTempDirGuard {
    pub(crate) fn create() -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!(
            "silkwarp_vda_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).map_err(|e| format!("创建驱动部署隔离临时目录失败: {e}"))?;
        Ok(Self(dir))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for VdaTempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/* ========================================================================== */
/* E. Pure-Rust Anti-Zip-Slip / Anti-Zip-Bomb / Anti-Symlink ZIP Extractor    */
/* ========================================================================== */

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or("").trim_end_matches(' ');
    if stem.is_empty() || stem.len() > 4 || !stem.is_ascii() {
        return false;
    }
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Strictly validates a ZIP archive entry path against Zip Slip (`..`), absolute paths,
/// Windows drive letters / NTFS ADS (`:`), control chars, and DOS reserved device names.
pub(crate) fn validate_zip_entry_relative_path(raw: &str, allow_dir_trailing_slash: bool) -> Result<PathBuf, String> {
    if raw.is_empty() || raw.contains('\0') || raw.chars().any(char::is_control) {
        return Err("压缩包内包含空路径或控制字符，已拒绝解压".to_string());
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(format!("检测到绝对路径 ZIP 条目（Zip Slip 拦截）：{raw}"));
    }
    if normalized.contains(':') {
        return Err(format!("检测到盘符或 NTFS 数据流路径（Zip Slip 拦截）：{raw}"));
    }

    let trimmed = if allow_dir_trailing_slash {
        normalized.trim_end_matches('/')
    } else {
        normalized.as_str()
    };
    if trimmed.is_empty() {
        return Err(format!("压缩包路径无效：{raw}"));
    }

    let mut rel = PathBuf::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("检测到路径穿越 ZIP 条目（Zip Slip 拦截）：{raw}"));
        }
        if is_windows_reserved_name(seg) {
            return Err(format!("检测到 Windows 保留设备名条目（安全拦截）：{raw}"));
        }
        rel.push(seg);
    }
    Ok(rel)
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(buf.get(off..off + 2)?.try_into().ok()?))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
}

/// Safely extracts a Store/Deflate ZIP archive into `dest_dir` with full Zip Slip,
/// symlink-entry (Unix `host_os=3` & macOS `host_os=19`, plus Windows reparse points),
/// Zip Bomb (streamed byte-count cap), and CRC-32 verification.
pub(crate) fn safe_extract_vda_zip(zip_path: &Path, dest_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let meta = fs::symlink_metadata(zip_path)
        .map_err(|e| format!("无法读取驱动压缩包元数据: {e}"))?;
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return Err("驱动压缩包路径不是有效的常规文件".to_string());
    }
    if meta.len() < 22 || meta.len() > VDA_MAX_DOWNLOAD_BYTES {
        return Err("驱动压缩包大小超出安全范围（必须为 22B..=32 MiB）".to_string());
    }

    // Open handle directly and cap read at `VDA_MAX_DOWNLOAD_BYTES + 1` to eliminate TOCTOU
    // underflow (file shrunk < 22B) or unbounded memory amplification (file grown > 32 MiB).
    let file = File::open(zip_path).map_err(|e| format!("打开驱动压缩包失败: {e}"))?;
    if let Ok(fd_meta) = file.metadata() {
        if !fd_meta.is_file() {
            return Err("驱动压缩包路径不是有效的常规文件".to_string());
        }
    }
    let cap_hint = usize::try_from(meta.len().min(VDA_MAX_DOWNLOAD_BYTES)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap_hint);
    file.take(VDA_MAX_DOWNLOAD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取驱动压缩包失败: {e}"))?;

    safe_extract_vda_zip_bytes(&bytes, dest_dir)
}

/// Core pure-Rust ZIP extractor operating on an in-memory buffer with strict size, boundary,
/// symlink, Zip Slip, Zip Bomb, and CRC-32 checks.
pub(crate) fn safe_extract_vda_zip_bytes(
    bytes: &[u8],
    dest_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    let file_len = bytes.len();
    if file_len < 22 || (file_len as u64) > VDA_MAX_DOWNLOAD_BYTES {
        return Err("驱动压缩包大小超出安全范围（必须为 22B..=32 MiB）".to_string());
    }

    // Locate End of Central Directory (EOCD: 0x06054B50) from the tail.
    let min_eocd_pos = file_len.saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (min_eocd_pos..=file_len - 22).rev() {
        if read_u32_le(bytes, pos) == Some(0x0605_4B50) {
            let comment_len = usize::from(read_u16_le(bytes, pos + 20).unwrap_or(u16::MAX));
            if pos + 22 + comment_len == file_len {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd_pos = eocd_pos.ok_or_else(|| "文件不是有效的标准 ZIP 压缩包（缺少 EOCD）".to_string())?;

    let disk_num = read_u16_le(bytes, eocd_pos + 4).unwrap_or(u16::MAX);
    let cd_disk = read_u16_le(bytes, eocd_pos + 6).unwrap_or(u16::MAX);
    let cd_entries = read_u16_le(bytes, eocd_pos + 10).unwrap_or(u16::MAX);
    let cd_size = read_u32_le(bytes, eocd_pos + 12).unwrap_or(u32::MAX) as usize;
    let cd_offset = read_u32_le(bytes, eocd_pos + 16).unwrap_or(u32::MAX) as usize;

    if disk_num != 0 || cd_disk != 0 || cd_entries == u16::MAX || cd_offset == u32::MAX as usize {
        return Err("不支持分卷或 ZIP64 扩展压缩包，请导入标准驱动 ZIP 包".to_string());
    }
    if usize::from(cd_entries) > VDA_MAX_ZIP_ENTRIES {
        return Err(format!(
            "压缩包条目数（{cd_entries}）超过安全上限（{VDA_MAX_ZIP_ENTRIES}），已拒绝解压"
        ));
    }
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| "ZIP 中央目录偏移溢出".to_string())?;
    if cd_end > eocd_pos {
        return Err("ZIP 中央目录超出文件边界，压缩包已损坏".to_string());
    }

    fs::create_dir_all(dest_dir).map_err(|e| format!("创建解压目标目录失败: {e}"))?;

    let mut extracted_files = Vec::new();
    let mut total_extracted: u64 = 0;
    let mut cursor = cd_offset;

    for _ in 0..cd_entries {
        if cursor.checked_add(46).is_none_or(|end| end > cd_end)
            || read_u32_le(bytes, cursor) != Some(0x0201_4B50)
        {
            return Err("ZIP 中央目录条目头无效".to_string());
        }
        let version_made_by = read_u16_le(bytes, cursor + 4).unwrap();
        let flags = read_u16_le(bytes, cursor + 8).unwrap();
        let method = read_u16_le(bytes, cursor + 10).unwrap();
        let expected_crc = read_u32_le(bytes, cursor + 16).unwrap();
        let comp_size = read_u32_le(bytes, cursor + 20).unwrap() as usize;
        let name_len = usize::from(read_u16_le(bytes, cursor + 28).unwrap());
        let extra_len = usize::from(read_u16_le(bytes, cursor + 30).unwrap());
        let comment_len = usize::from(read_u16_le(bytes, cursor + 32).unwrap());
        let external_attr = read_u32_le(bytes, cursor + 38).unwrap();
        let local_hdr_offset = read_u32_le(bytes, cursor + 42).unwrap() as usize;

        let name_start = cursor + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| "ZIP 条目名称偏移溢出".to_string())?;
        let next_cursor = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| "ZIP 条目扩展头偏移溢出".to_string())?;
        if next_cursor > cd_end {
            return Err("ZIP 条目名称或扩展头越界".to_string());
        }
        cursor = next_cursor;

        if (flags & 0x0001) != 0 {
            return Err("不支持加密 ZIP 压缩包".to_string());
        }

        // Block Unix (host_os=3) & macOS (host_os=19) S_IFLNK symlink entries and Windows reparse-point attributes.
        let host_os = version_made_by >> 8;
        if matches!(host_os, 3 | 19) && ((external_attr >> 16) & 0o170000) == 0o120000 {
            return Err("压缩包包含符号链接条目（安全拦截），已拒绝整个压缩包".to_string());
        }
        if matches!(host_os, 0 | 10 | 11 | 14) && (external_attr & 0x0400) != 0 {
            return Err("压缩包包含 Windows 重解析点条目（安全拦截），已拒绝整个压缩包".to_string());
        }

        let raw_name = std::str::from_utf8(&bytes[name_start..name_end])
            .map_err(|_| "ZIP 条目文件名不是有效的 UTF-8".to_string())?;
        let is_dir = raw_name.ends_with('/') || raw_name.ends_with('\\');
        if is_dir {
            let trimmed_dir = raw_name.trim_end_matches(['/', '\\']);
            if !trimmed_dir.is_empty() {
                let rel = validate_zip_entry_relative_path(raw_name, true)?;
                let target_dir = dest_dir.join(rel);
                fs::create_dir_all(&target_dir)
                    .map_err(|e| format!("创建解压子目录失败: {e}"))?;
            }
            continue;
        }

        if method != 0 && method != 8 {
            return Err(format!("不支持的 ZIP 压缩算法（method={method}）"));
        }

        let rel = validate_zip_entry_relative_path(raw_name, false)?;

        // Validate Local File Header (0x04034B50) using checked_add to prevent 32-bit wraparound.
        if local_hdr_offset
            .checked_add(30)
            .is_none_or(|end| end > cd_offset)
            || read_u32_le(bytes, local_hdr_offset) != Some(0x0403_4B50)
        {
            return Err("ZIP 本地文件头损坏或越界".to_string());
        }
        let lfh_name_len = usize::from(read_u16_le(bytes, local_hdr_offset + 26).unwrap());
        let lfh_extra_len = usize::from(read_u16_le(bytes, local_hdr_offset + 28).unwrap());
        let data_start = local_hdr_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(lfh_name_len))
            .and_then(|v| v.checked_add(lfh_extra_len))
            .ok_or_else(|| "ZIP 文件数据偏移溢出".to_string())?;
        let data_end = data_start
            .checked_add(comp_size)
            .ok_or_else(|| "ZIP 文件数据长度溢出".to_string())?;
        if data_end > cd_offset {
            return Err("ZIP 压缩数据超出中央目录边界".to_string());
        }

        let target_path = dest_dir.join(&rel);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建解压父目录失败: {e}"))?;
        }

        let comp_slice = &bytes[data_start..data_end];
        let mut out_file =
            File::create(&target_path).map_err(|e| format!("创建解压输出文件失败: {e}"))?;
        let mut crc = Crc::new();
        let mut entry_written: u64 = 0;
        let mut chunk_buf = [0u8; 16 * 1024];

        let mut copy_checked = |reader: &mut dyn Read| -> Result<(), String> {
            loop {
                let n = reader
                    .read(&mut chunk_buf)
                    .map_err(|e| format!("解压 ZIP 文件流失败: {e}"))?;
                if n == 0 {
                    break;
                }
                entry_written = entry_written.saturating_add(n as u64);
                if entry_written > VDA_MAX_EXTRACT_SINGLE_FILE_BYTES {
                    return Err(
                        "检测到异常高压缩比文件（单文件超过 32 MiB，疑似 Zip Bomb），已中止解压"
                            .to_string(),
                    );
                }
                total_extracted = total_extracted.saturating_add(n as u64);
                if total_extracted > VDA_MAX_EXTRACT_TOTAL_BYTES {
                    return Err(
                        "压缩包解压总大小超过 64 MiB 安全上限（疑似 Zip Bomb），已中止解压"
                            .to_string(),
                    );
                }
                crc.update(&chunk_buf[..n]);
                out_file
                    .write_all(&chunk_buf[..n])
                    .map_err(|e| format!("写入解压文件失败: {e}"))?;
            }
            Ok(())
        };

        if method == 0 {
            let mut r = comp_slice.take(VDA_MAX_EXTRACT_SINGLE_FILE_BYTES + 1);
            copy_checked(&mut r)?;
        } else {
            let mut r = DeflateDecoder::new(comp_slice).take(VDA_MAX_EXTRACT_SINGLE_FILE_BYTES + 1);
            copy_checked(&mut r)?;
        }

        out_file
            .flush()
            .map_err(|e| format!("刷新解压文件失败: {e}"))?;
        drop(out_file);

        if crc.sum() != expected_crc {
            return Err(format!(
                "文件 {raw_name} 的 CRC-32 校验不匹配（可能已损坏或被篡改）"
            ));
        }
        extracted_files.push(target_path);
    }

    Ok(extracted_files)
}

/* ========================================================================== */
/* F. Driver Package Integrity & Authenticode Verification                    */
/* ========================================================================== */

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedVdaPackage {
    pub inf_path: PathBuf,
    pub cat_path: PathBuf,
    pub binary_paths: Vec<PathBuf>,
}

/// Decodes INF text supporting UTF-8 (with optional BOM), UTF-16LE (BOM), and UTF-16BE (BOM).
#[allow(unknown_lints, clippy::chunks_exact_to_as_chunks)]
pub(crate) fn decode_inf_text(raw: &[u8]) -> Result<String, String> {
    if raw.starts_with(&[0xFF, 0xFE]) {
        let body = &raw[2..];
        if !body.len().is_multiple_of(2) {
            return Err("SudoVDA.inf UTF-16LE 字节长度无效".to_string());
        }
        let u16s: Vec<u16> = body
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16(&u16s).map_err(|_| "SudoVDA.inf UTF-16LE 解码失败".to_string());
    }
    if raw.starts_with(&[0xFE, 0xFF]) {
        let body = &raw[2..];
        if !body.len().is_multiple_of(2) {
            return Err("SudoVDA.inf UTF-16BE 字节长度无效".to_string());
        }
        let u16s: Vec<u16> = body
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16(&u16s).map_err(|_| "SudoVDA.inf UTF-16BE 解码失败".to_string());
    }
    let body = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    std::str::from_utf8(body)
        .map(ToOwned::to_owned)
        .map_err(|_| "SudoVDA.inf 编码无效（既非 UTF-8 也非 UTF-16）".to_string())
}

/// Validates standard Windows PE header (`MZ` magic + `e_lfanew` -> `PE\0\0`).
pub(crate) fn is_valid_pe_binary(bytes: &[u8]) -> bool {
    if bytes.len() < 64 || &bytes[0..2] != b"MZ" {
        return false;
    }
    let e_lfanew = u32::from_le_bytes([bytes[60], bytes[61], bytes[62], bytes[63]]) as usize;
    e_lfanew
        .checked_add(4)
        .is_some_and(|end| end <= bytes.len() && &bytes[e_lfanew..end] == b"PE\0\0")
}

fn find_sudovda_inf_recursive(dir: &Path, depth: usize) -> Option<PathBuf> {
    if depth > VDA_MAX_SEARCH_DEPTH {
        return None;
    }
    let dir_meta = fs::symlink_metadata(dir).ok()?;
    if is_symlink_or_reparse(&dir_meta) || !dir_meta.is_dir() {
        return None;
    }

    let entries = fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_symlink_or_reparse(&meta) {
            continue;
        }
        if meta.is_file() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.eq_ignore_ascii_case("SudoVDA.inf") {
                    return Some(path);
                }
            }
        } else if meta.is_dir() {
            subdirs.push(path);
        }
    }
    subdirs.sort();
    for sub in subdirs {
        if let Some(found) = find_sudovda_inf_recursive(&sub, depth + 1) {
            return Some(found);
        }
    }
    None
}

fn parse_inf_catalog_files(inf_text: &str) -> Vec<String> {
    let mut cats = Vec::new();
    for line in inf_text.lines() {
        let no_comment = line.split(';').next().unwrap_or("").trim();
        let Some((lhs, rhs)) = no_comment.split_once('=') else {
            continue;
        };
        let key_lower = lhs.trim().to_ascii_lowercase();
        if key_lower == "catalogfile" || key_lower.starts_with("catalogfile.") {
            let val = rhs.trim().trim_matches('"').trim();
            if !val.is_empty() {
                cats.push(val.to_string());
            }
        }
    }
    cats
}

/// Validates a SudoVDA driver directory (extracted ZIP or local INF parent dir):
/// requires non-symlink `SudoVDA.inf` (UTF-8/UTF-16 with `[Version]` + `CatalogFile` +
/// SudoVDA/IddCx signature), DER `0x30` `.cat` catalog, and at least one valid MZ/PE `.dll`/`.sys`.
pub(crate) fn validate_vda_driver_dir(root_dir: &Path) -> Result<ValidatedVdaPackage, String> {
    let inf_path = find_sudovda_inf_recursive(root_dir, 0)
        .ok_or_else(|| "驱动包内未找到 SudoVDA.inf 文件".to_string())?;
    let inf_meta = fs::symlink_metadata(&inf_path)
        .map_err(|e| format!("无法读取 SudoVDA.inf 元数据: {e}"))?;
    if is_symlink_or_reparse(&inf_meta) || !inf_meta.is_file() {
        return Err("SudoVDA.inf 不是有效的常规文件".to_string());
    }
    if inf_meta.len() == 0 || inf_meta.len() > VDA_MAX_INF_BYTES {
        return Err("SudoVDA.inf 文件大小异常（超过 1 MiB 或为空）".to_string());
    }

    let inf_raw = fs::read(&inf_path).map_err(|e| format!("读取 SudoVDA.inf 失败: {e}"))?;
    let inf_text = decode_inf_text(&inf_raw)?;
    let inf_lower = inf_text.to_ascii_lowercase();
    if !inf_lower.contains("[version]")
        || !inf_lower.contains("catalogfile")
        || !(inf_lower.contains("sudovda")
            || inf_lower.contains("sudomaker")
            || inf_lower.contains("iddcx"))
    {
        return Err("SudoVDA.inf 内容校验未通过（缺少有效的 [Version] / CatalogFile / SudoVDA 声明）".to_string());
    }

    let inf_dir = inf_path
        .parent()
        .ok_or_else(|| "无法定位 SudoVDA.inf 所在目录".to_string())?;

    // Check any CatalogFile references in SudoVDA.inf
    let referenced_cats = parse_inf_catalog_files(&inf_text);
    let mut chosen_cat: Option<PathBuf> = None;
    for cat_ref in &referenced_cats {
        if cat_ref.contains('/') || cat_ref.contains('\\') || cat_ref.contains("..") || cat_ref.contains(':') {
            return Err(format!("SudoVDA.inf 引用的编录路径不安全：{cat_ref}"));
        }
        let candidate = inf_dir.join(cat_ref);
        let meta = fs::symlink_metadata(&candidate).map_err(|_| {
            format!("驱动包缺少 SudoVDA.inf 引用的签名编录文件：{cat_ref}")
        })?;
        if is_symlink_or_reparse(&meta) || !meta.is_file() {
            return Err(format!("签名编录文件不是有效的常规文件：{cat_ref}"));
        }
        if chosen_cat.is_none() {
            chosen_cat = Some(candidate);
        }
    }

    // Collect `.cat` and `.dll`/`.sys` files in the same directory as `SudoVDA.inf`
    let mut fallback_cat: Option<PathBuf> = None;
    let mut binary_paths: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(inf_dir)
        .map_err(|e| format!("读取驱动包目录失败: {e}"))?
        .flatten()
    {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_symlink_or_reparse(&meta) || !meta.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "cat" => {
                if fallback_cat.is_none() {
                    fallback_cat = Some(path);
                }
            }
            "dll" | "sys" => {
                if meta.len() == 0 || meta.len() > VDA_MAX_BIN_BYTES {
                    return Err(format!(
                        "驱动二进制 {} 大小超出安全范围",
                        path.file_name().and_then(|n| n.to_str()).unwrap_or("")
                    ));
                }
                let bin_bytes = fs::read(&path)
                    .map_err(|e| format!("读取驱动二进制文件失败: {e}"))?;
                if !is_valid_pe_binary(&bin_bytes) {
                    return Err(format!(
                        "驱动二进制 {} 不是有效的 Windows PE 文件（缺少 MZ/PE 文件头）",
                        path.file_name().and_then(|n| n.to_str()).unwrap_or("")
                    ));
                }
                binary_paths.push(path);
            }
            _ => {}
        }
    }

    let cat_path = chosen_cat
        .or(fallback_cat)
        .ok_or_else(|| "驱动包缺少签名编录文件（.cat）".to_string())?;
    let cat_meta = fs::symlink_metadata(&cat_path)
        .map_err(|e| format!("无法读取 .cat 签名编录元数据: {e}"))?;
    if is_symlink_or_reparse(&cat_meta) || !cat_meta.is_file() {
        return Err("签名编录文件（.cat）不是有效的常规文件".to_string());
    }
    if cat_meta.len() == 0 || cat_meta.len() > VDA_MAX_CAT_BYTES {
        return Err("签名编录文件（.cat）大小异常（必须为 1B..=4 MiB）".to_string());
    }
    let cat_head = fs::read(&cat_path).map_err(|e| format!("读取 .cat 签名编录失败: {e}"))?;
    if cat_head.first() != Some(&0x30) {
        return Err("签名编录文件（.cat）格式无效（非 ASN.1 DER PKCS#7 签名结构）".to_string());
    }

    if binary_paths.is_empty() {
        return Err("驱动包缺少有效的驱动二进制文件（.dll 或 .sys）".to_string());
    }

    Ok(ValidatedVdaPackage {
        inf_path,
        cat_path,
        binary_paths,
    })
}

/// Classifies a `WinVerifyTrust` `HRESULT` status code into a deterministic Chinese security verdict.
pub(crate) fn classify_authenticode_status(hr: u32) -> Result<(), &'static str> {
    match hr {
        0x0000_0000 => Ok(()),
        0x800B_0100 => Err("驱动包缺少有效的 Windows Authenticode 数字签名"),
        0x8009_6010 => Err("驱动包文件哈希与数字签名不一致（可能已损坏或被篡改）"),
        0x800B_0101 => Err("驱动包数字签名已过期，请从官方发布页下载最新签名驱动"),
        _ => Err("驱动包数字签名未受 Windows 信任，已拒绝安装以保障系统安全"),
    }
}

/* ========================================================================== */
/* G. Local Package Import Validation                                         */
/* ========================================================================== */

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalVdaPackageKind {
    Zip(PathBuf),
    Inf(PathBuf),
}

/// Strictly validates a user-supplied local driver package path: accepts ONLY regular non-symlink
/// `.zip` (`<= 32 MiB`) or `SudoVDA.inf`, rejecting `.exe`/`.msi`/`.bat`/`.ps1` and symlinks.
pub(crate) fn validate_local_import_package_path(raw: &str) -> Result<LocalVdaPackageKind, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().any(char::is_control) {
        return Err("请选择有效的本地 SudoVDA 驱动包（.zip）或 SudoVDA.inf 文件".to_string());
    }
    let path = Path::new(trimmed);
    let meta = fs::symlink_metadata(path)
        .map_err(|_| "所选驱动包路径不存在或无法访问".to_string())?;
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return Err("出于安全考虑，仅允许导入常规本地文件（不支持目录或符号链接）".to_string());
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "驱动包文件名无效".to_string())?;
    let lower_name = file_name.to_ascii_lowercase();
    let canon = fs::canonicalize(path).map_err(|e| format!("无法规范化驱动包路径: {e}"))?;

    if lower_name.ends_with(".zip") {
        if meta.len() < 22 || meta.len() > VDA_MAX_DOWNLOAD_BYTES {
            return Err("驱动 ZIP 压缩包大小超出允许范围（最大 32 MiB）".to_string());
        }
        return Ok(LocalVdaPackageKind::Zip(canon));
    }
    if lower_name == "sudovda.inf" {
        if meta.len() == 0 || meta.len() > VDA_MAX_INF_BYTES {
            return Err("SudoVDA.inf 文件大小异常".to_string());
        }
        return Ok(LocalVdaPackageKind::Inf(canon));
    }
    Err("仅支持导入 .zip 驱动压缩包或 SudoVDA.inf 文件（已拒绝任意可执行文件或其他格式）".to_string())
}

/* ========================================================================== */
/* H. Windows Native FFI (Registry Proxy, WinVerifyTrust, GetOpenFileNameW)   */
/* ========================================================================== */

#[cfg(windows)]
mod win_vda {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_READ: u32 = 0x20019;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_DWORD: u32 = 4;

    const INVALID_HANDLE_VALUE: isize = -1;
    const WTD_UI_NONE: u32 = 2;
    const WTD_REVOKE_NONE: u32 = 0;
    const WTD_CHOICE_FILE: u32 = 1;
    const WTD_STATEACTION_VERIFY: u32 = 1;
    const WTD_STATEACTION_CLOSE: u32 = 2;
    const WTD_REVOCATION_CHECK_NONE: u32 = 0x0000_0010;
    const WTD_CACHE_ONLY_URL_RETRIEVAL: u32 = 0x0000_1000;

    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
    const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
    const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
    const OFN_EXPLORER: u32 = 0x0008_0000;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const WINTRUST_ACTION_GENERIC_VERIFY_V2: Guid = Guid {
        data1: 0x00AA_C56B,
        data2: 0xCD44,
        data3: 0x11D0,
        data4: [0x8C, 0xC2, 0x00, 0xC0, 0x4F, 0xC2, 0x95, 0xEE],
    };

    #[repr(C)]
    pub(super) struct WinTrustFileInfo {
        cb_struct: u32,
        pcwsz_file_path: *const u16,
        h_file: isize,
        pg_known_subject: *const Guid,
    }

    #[repr(C)]
    pub(super) struct WinTrustData {
        cb_struct: u32,
        p_policy_callback_data: *mut core::ffi::c_void,
        p_sip_client_data: *mut core::ffi::c_void,
        dw_ui_choice: u32,
        fdw_revocation_checks: u32,
        dw_union_choice: u32,
        p_file: *mut WinTrustFileInfo,
        dw_state_action: u32,
        h_wvt_state_data: isize,
        pwsz_url_reference: *const u16,
        dw_prov_flags: u32,
        dw_ui_context: u32,
    }

    #[repr(C)]
    pub(super) struct OpenFileNameW {
        l_struct_size: u32,
        hwnd_owner: isize,
        h_instance: isize,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: isize,
        lpfn_hook: isize,
        lp_template_name: *const u16,
        pv_reserved: *mut core::ffi::c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            lp_value_name: *const u16,
            lp_reserved: *const u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    #[link(name = "wintrust")]
    extern "system" {
        fn WinVerifyTrust(
            hwnd: isize,
            pg_action_id: *const Guid,
            p_wvt_data: *mut core::ffi::c_void,
        ) -> i32;
    }

    #[link(name = "comdlg32")]
    extern "system" {
        fn GetOpenFileNameW(lpofn: *mut OpenFileNameW) -> i32;
    }

    struct RegKeyGuard(isize);
    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn path_to_wide_null(p: &Path) -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub(super) fn read_windows_proxy_server() -> Option<String> {
        let subkey = to_wide_null(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
        let mut raw_key: isize = 0;
        let open_rc =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut raw_key) };
        if open_rc != 0 || raw_key == 0 {
            return None;
        }
        let key = RegKeyGuard(raw_key);

        let enable_name = to_wide_null("ProxyEnable");
        let mut val_type: u32 = 0;
        let mut proxy_enable: u32 = 0;
        let mut dword_len: u32 = std::mem::size_of::<u32>() as u32;
        let rc_en = unsafe {
            RegQueryValueExW(
                key.0,
                enable_name.as_ptr(),
                std::ptr::null(),
                &mut val_type,
                (&mut proxy_enable as *mut u32).cast::<u8>(),
                &mut dword_len,
            )
        };
        if rc_en != 0 || val_type != REG_DWORD || proxy_enable != 1 {
            return None;
        }

        let srv_name = to_wide_null("ProxyServer");
        let mut srv_type: u32 = 0;
        let mut needed: u32 = 0;
        let rc_sz = unsafe {
            RegQueryValueExW(
                key.0,
                srv_name.as_ptr(),
                std::ptr::null(),
                &mut srv_type,
                std::ptr::null_mut(),
                &mut needed,
            )
        };
        if rc_sz != 0
            || (srv_type != REG_SZ && srv_type != REG_EXPAND_SZ)
            || !(2..=8192).contains(&needed)
        {
            return None;
        }
        let mut wide = vec![0u16; (needed as usize).div_ceil(2)];
        let mut buf_bytes = (wide.len() * 2) as u32;
        let rc_val = unsafe {
            RegQueryValueExW(
                key.0,
                srv_name.as_ptr(),
                std::ptr::null(),
                &mut srv_type,
                wide.as_mut_ptr().cast::<u8>(),
                &mut buf_bytes,
            )
        };
        if rc_val != 0 {
            return None;
        }
        let used_u16 = (buf_bytes as usize / 2).min(wide.len());
        let nul = wide[..used_u16]
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(used_u16);
        Some(String::from_utf16_lossy(&wide[..nul]))
    }

    pub(super) fn verify_windows_authenticode(file_path: &Path) -> Result<(), String> {
        let clean = strip_win_verbatim_prefix(
            &fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_path_buf()),
        );
        let wide_path = path_to_wide_null(Path::new(&clean));
        let mut file_info = WinTrustFileInfo {
            cb_struct: std::mem::size_of::<WinTrustFileInfo>() as u32,
            pcwsz_file_path: wide_path.as_ptr(),
            h_file: 0,
            pg_known_subject: std::ptr::null(),
        };
        let mut trust_data = WinTrustData {
            cb_struct: std::mem::size_of::<WinTrustData>() as u32,
            p_policy_callback_data: std::ptr::null_mut(),
            p_sip_client_data: std::ptr::null_mut(),
            dw_ui_choice: WTD_UI_NONE,
            fdw_revocation_checks: WTD_REVOKE_NONE,
            dw_union_choice: WTD_CHOICE_FILE,
            p_file: &mut file_info,
            dw_state_action: WTD_STATEACTION_VERIFY,
            h_wvt_state_data: 0,
            pwsz_url_reference: std::ptr::null(),
            dw_prov_flags: WTD_REVOCATION_CHECK_NONE | WTD_CACHE_ONLY_URL_RETRIEVAL,
            dw_ui_context: 0,
        };

        let action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let status = unsafe {
            WinVerifyTrust(
                INVALID_HANDLE_VALUE,
                &action,
                (&mut trust_data as *mut WinTrustData).cast(),
            )
        } as u32;

        // Always close WinVerifyTrust state handle to prevent handle leaks.
        trust_data.dw_state_action = WTD_STATEACTION_CLOSE;
        unsafe {
            let _ = WinVerifyTrust(
                INVALID_HANDLE_VALUE,
                &action,
                (&mut trust_data as *mut WinTrustData).cast(),
            );
        }

        classify_authenticode_status(status).map_err(|msg| msg.to_string())
    }

    pub(super) fn pick_vda_package_dialog() -> Option<String> {
        let filter: Vec<u16> = "SudoVDA 驱动包 (*.zip;*.inf)\0*.zip;*.inf\0ZIP 压缩包 (*.zip)\0*.zip\0驱动 INF 文件 (*.inf)\0*.inf\0\0"
            .encode_utf16()
            .collect();
        let title = to_wide_null("选择本地 SudoVDA 虚拟屏驱动包（.zip 或 SudoVDA.inf）");
        let mut file_buf = vec![0u16; 4096];

        let mut ofn = OpenFileNameW {
            l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
            hwnd_owner: 0,
            h_instance: 0,
            lpstr_filter: filter.as_ptr(),
            lpstr_custom_filter: std::ptr::null_mut(),
            n_max_cust_filter: 0,
            n_filter_index: 1,
            lpstr_file: file_buf.as_mut_ptr(),
            n_max_file: file_buf.len() as u32,
            lpstr_file_title: std::ptr::null_mut(),
            n_max_file_title: 0,
            lpstr_initial_dir: std::ptr::null(),
            lpstr_title: title.as_ptr(),
            flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_EXPLORER,
            n_file_offset: 0,
            n_file_extension: 0,
            lpstr_def_ext: std::ptr::null(),
            l_cust_data: 0,
            lpfn_hook: 0,
            lp_template_name: std::ptr::null(),
            pv_reserved: std::ptr::null_mut(),
            dw_reserved: 0,
            flags_ex: 0,
        };

        let ok = unsafe { GetOpenFileNameW(&mut ofn) };
        if ok == 0 {
            return None;
        }
        let nul = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
        if nul == 0 {
            return None;
        }
        Some(OsString::from_wide(&file_buf[..nul]).to_string_lossy().into_owned())
    }
}

/* ========================================================================== */
/* I. Deployment & Import Orchestration (Tauri Commands Backing Logic)        */
/* ========================================================================== */

#[cfg(any(windows, test))]
pub(crate) fn build_deploy_pnputil_result(
    success_action: &str,
    source_label: &str,
    outcome: PnpUtilOutcome,
    recheck_installed: bool,
    recheck_version: &str,
    browser_opened: bool,
    allow_guide_fallback: bool,
) -> Result<VirtualDisplayActionResult, String> {
    let guide_url = VIRTUAL_DISPLAY_GUIDE_URL.to_string();
    match outcome {
        PnpUtilOutcome::Success => {
            if recheck_installed {
                Ok(VirtualDisplayActionResult {
                    action: success_action.to_string(),
                    installed: true,
                    version: recheck_version.to_string(),
                    message: format!(
                        "已通过{source_label}完成 SudoVDA 虚拟屏驱动部署（v{recheck_version}），无头受控已就绪。"
                    ),
                    guide_url,
                })
            } else if allow_guide_fallback {
                let hint = if browser_opened {
                    "已为您打开官方发布页，您也可使用「导入本地包（.zip/.inf）」完成离线部署。"
                } else {
                    "请访问官方发布页或使用「导入本地包（.zip/.inf）」安装完整签名驱动后点击「复检状态」。"
                };
                Ok(VirtualDisplayActionResult {
                    action: "opened_guide".to_string(),
                    installed: false,
                    version: String::new(),
                    message: format!(
                        "驱动 INF 已注册（pnputil 退出码 0），但暂未检测到 SudoVDA 虚拟显示设备；{hint}"
                    ),
                    guide_url,
                })
            } else {
                Err("驱动 INF 已注册（pnputil 退出码 0），但复检尚未检测到 SudoVDA 虚拟显示设备；请尝试重启 Windows 或检查设备管理器。".to_string())
            }
        }
        PnpUtilOutcome::RebootRequired => Ok(VirtualDisplayActionResult {
            action: "reboot_required".to_string(),
            installed: recheck_installed,
            version: if recheck_installed {
                recheck_version.to_string()
            } else {
                String::new()
            },
            message: if recheck_installed {
                format!(
                    "已通过{source_label}注册 SudoVDA 驱动（v{recheck_version}，退出码 3010），系统建议重启 Windows 以确保完全生效。"
                )
            } else {
                format!(
                    "已通过{source_label}注册 SudoVDA 驱动（退出码 3010），需重启 Windows 后生效；重启后点击「复检状态」即可确认就绪。"
                )
            },
            guide_url,
        }),
        PnpUtilOutcome::NoUpdateNeeded => {
            if recheck_installed {
                Ok(VirtualDisplayActionResult {
                    action: success_action.to_string(),
                    installed: true,
                    version: recheck_version.to_string(),
                    message: format!(
                        "驱动存储中已存在该版本（v{recheck_version}，退出码 259），SudoVDA 虚拟屏已就绪。"
                    ),
                    guide_url,
                })
            } else if allow_guide_fallback {
                Ok(VirtualDisplayActionResult {
                    action: "opened_guide".to_string(),
                    installed: false,
                    version: String::new(),
                    message: "本机驱动存储已存在该驱动包（退出码 259），但尚未检测到 SudoVDA 虚拟显示设备；已打开官方发布页兜底，也可点击「导入本地包（.zip/.inf）」。".to_string(),
                    guide_url,
                })
            } else {
                Err("本机驱动存储已存在该驱动包（pnputil 退出码 259），但未检测到 SudoVDA 虚拟显示设备；请尝试重启系统后复检。".to_string())
            }
        }
        PnpUtilOutcome::Failed(code) => {
            if allow_guide_fallback {
                Ok(VirtualDisplayActionResult {
                    action: "opened_guide".to_string(),
                    installed: false,
                    version: String::new(),
                    message: format!(
                        "驱动注册未完成（pnputil 退出码 {code} / 0x{code:08X}），已自动回退并打开官方发布页；也可使用下方「导入本地包（.zip/.inf）」离线部署。"
                    ),
                    guide_url,
                })
            } else {
                Err(format!(
                    "本地驱动包注册失败（pnputil 退出码 {code} / 0x{code:08X}），请确认驱动包签名有效并以管理员权限重试。"
                ))
            }
        }
    }
}

#[cfg(windows)]
fn fallback_open_guide(app: &AppHandle, detail: &str) -> VirtualDisplayActionResult {
    let opened = win_native::open_url_in_browser(VIRTUAL_DISPLAY_GUIDE_URL).is_ok();
    let suffix = if opened {
        "已为您打开官方发布页；也可使用下方「导入本地包（.zip/.inf）」完成离线部署。"
    } else {
        "请手动访问官方发布页下载驱动，或使用下方「导入本地包（.zip/.inf）」完成离线部署。"
    };
    let msg = format!("{detail}；{suffix}");
    emit_progress(app, "fallback", 100, 0, 0, &msg);
    VirtualDisplayActionResult {
        action: "opened_guide".to_string(),
        installed: false,
        version: String::new(),
        message: msg,
        guide_url: VIRTUAL_DISPLAY_GUIDE_URL.to_string(),
    }
}

#[cfg(windows)]
async fn install_verified_inf_and_recheck(
    app: &AppHandle,
    inf_path: PathBuf,
    success_action: &'static str,
    source_label: &'static str,
    allow_guide_fallback: bool,
) -> Result<VirtualDisplayActionResult, String> {
    let clean_inf = strip_win_verbatim_prefix(
        &fs::canonicalize(&inf_path).unwrap_or_else(|_| inf_path.clone()),
    );
    emit_progress(
        app,
        "installing",
        82,
        0,
        0,
        "正在请求管理员权限注册 SudoVDA 驱动（pnputil /add-driver /install）...",
    );

    let inf_for_pnp = clean_inf.clone();
    let exit_res = tauri::async_runtime::spawn_blocking(move || {
        let pnputil = win_native::pnputil_exe_path();
        let args = vec![
            "/add-driver".to_string(),
            inf_for_pnp,
            "/install".to_string(),
        ];
        win_native::run_elevated_and_wait(&pnputil, &args, 45_000)
    })
    .await
    .map_err(|e| format!("驱动注册工作线程异常: {e}"))?;

    let exit_code = match exit_res {
        Ok(c) => c,
        Err(err) => {
            if allow_guide_fallback {
                return Ok(fallback_open_guide(app, &err));
            }
            emit_progress(app, "fallback", 100, 0, 0, &err);
            return Err(err);
        }
    };

    let outcome = classify_pnputil_exit_code(exit_code);
    emit_progress(
        app,
        "rechecking",
        92,
        0,
        0,
        "驱动注册命令已返回，正在复检 SudoVDA 虚拟显示设备状态...",
    );

    let (recheck_installed, recheck_version, browser_opened) =
        tauri::async_runtime::spawn_blocking(move || {
            match outcome {
                PnpUtilOutcome::Success | PnpUtilOutcome::NoUpdateNeeded => {
                    for _ in 0..3 {
                        std::thread::sleep(Duration::from_millis(400));
                        let recheck = probe_virtual_display_driver_sync();
                        if recheck.installed {
                            return (true, recheck.version, false);
                        }
                    }
                    let opened = allow_guide_fallback
                        && win_native::open_url_in_browser(VIRTUAL_DISPLAY_GUIDE_URL).is_ok();
                    (false, String::new(), opened)
                }
                PnpUtilOutcome::RebootRequired => {
                    let recheck = probe_virtual_display_driver_sync();
                    (recheck.installed, recheck.version, false)
                }
                PnpUtilOutcome::Failed(_) => {
                    let opened = allow_guide_fallback
                        && win_native::open_url_in_browser(VIRTUAL_DISPLAY_GUIDE_URL).is_ok();
                    (false, String::new(), opened)
                }
            }
        })
        .await
        .map_err(|e| format!("驱动复检工作线程异常: {e}"))?;

    let res = build_deploy_pnputil_result(
        success_action,
        source_label,
        outcome,
        recheck_installed,
        &recheck_version,
        browser_opened,
        allow_guide_fallback,
    );

    match &res {
        Ok(ok) => {
            let final_stage = if ok.action == "opened_guide" {
                "fallback"
            } else {
                "done"
            };
            emit_progress(app, final_stage, 100, 0, 0, &ok.message);
        }
        Err(err) => {
            emit_progress(app, "fallback", 100, 0, 0, err);
        }
    }
    res
}

pub(crate) async fn auto_deploy_virtual_display_driver(
    app: AppHandle,
) -> Result<VirtualDisplayActionResult, String> {
    #[cfg(not(windows))]
    {
        emit_progress(
            &app,
            "done",
            100,
            0,
            0,
            "无头虚拟屏驱动（SudoVDA IddCx）仅适用于 Windows 受控端",
        );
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
        emit_progress(&app, "probing", 5, 0, 0, "正在检测本机 SudoVDA 虚拟屏驱动与预置驱动包...");
        let initial = tauri::async_runtime::spawn_blocking(probe_virtual_display_driver_sync)
            .await
            .map_err(|e| format!("探测虚拟屏驱动状态失败: {e}"))?;

        if initial.installed {
            let msg = format!(
                "SudoVDA 无头虚拟屏驱动已就绪（协议 v{}），无显示器或息屏时将按需自动拉起虚拟屏。",
                initial.version
            );
            emit_progress(&app, "done", 100, 0, 0, &msg);
            return Ok(VirtualDisplayActionResult {
                action: "already_installed".to_string(),
                installed: true,
                version: initial.version,
                message: msg,
                guide_url: VIRTUAL_DISPLAY_GUIDE_URL.to_string(),
            });
        }

        // Fast-path: use pre-bundled local SudoVDA driver package if present & verified.
        if initial.local_package_found && !initial.local_package_path.is_empty() {
            emit_progress(
                &app,
                "verifying",
                70,
                0,
                0,
                "检测到本机预置 SudoVDA 驱动包，正在校验完整性与数字签名...",
            );
            let local_inf_path = PathBuf::from(&initial.local_package_path);
            let local_verify = tauri::async_runtime::spawn_blocking(move || {
                let parent = local_inf_path
                    .parent()
                    .ok_or_else(|| "本机预置驱动路径无效".to_string())?;
                let pkg = validate_vda_driver_dir(parent)?;
                win_vda::verify_windows_authenticode(&pkg.cat_path)?;
                Ok::<PathBuf, String>(pkg.inf_path)
            })
            .await
            .map_err(|e| format!("校验本机预置驱动包线程异常: {e}"))?;

            if let Ok(verified_inf) = local_verify {
                return install_verified_inf_and_recheck(
                    &app,
                    verified_inf,
                    "installed_local",
                    "本机预置驱动包",
                    true,
                )
                .await;
            }
        }

        // Online auto-fetch from official allowlisted GitHub Releases
        emit_progress(
            &app,
            "probing",
            10,
            0,
            0,
            "正在查询官方 GitHub Releases 检索最新 SudoVDA 签名驱动包...",
        );
        let api_client = match build_vda_http_client(20) {
            Ok(c) => c,
            Err(e) => return Ok(fallback_open_guide(&app, &e)),
        };

        let mut selected: Option<SelectedVdaAsset> = None;
        for src_url in VDA_RELEASE_SOURCES {
            if !is_allowed_vda_download_url(src_url) {
                continue;
            }
            let Ok(resp) = api_client
                .get(src_url)
                .header("Accept", "application/vnd.github+json")
                .send()
                .await
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(releases) = resp.json::<Vec<GitHubRelease>>().await else {
                continue;
            };
            if let Some(asset) = select_vda_release_asset(&releases, std::env::consts::ARCH) {
                selected = Some(asset);
                break;
            }
        }

        let Some(asset) = selected else {
            return Ok(fallback_open_guide(
                &app,
                "未能在官方 GitHub Releases 检索到可直接自动安装的 SudoVDA .zip 签名驱动包（当前网络受限或上游仅提供独立安装程序）",
            ));
        };

        // Create isolated RAII temp workspace; kept alive until AFTER pnputil & recheck complete!
        let temp_guard = VdaTempDirGuard::create()?;
        let zip_path = temp_guard.path().join("sudovda-driver.zip");
        let extract_dir = temp_guard.path().join("extracted");

        let dl_client = match build_vda_http_client(90) {
            Ok(c) => c,
            Err(e) => return Ok(fallback_open_guide(&app, &e)),
        };

        emit_progress(
            &app,
            "downloading",
            15,
            0,
            asset.size,
            format!("正在从官方源下载 {} ({})...", asset.name, asset.tag_name),
        );

        let mut resp = match dl_client.get(&asset.download_url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                return Ok(fallback_open_guide(
                    &app,
                    &format!("官方驱动包下载返回异常状态 HTTP {}", r.status().as_u16()),
                ));
            }
            Err(_) => {
                return Ok(fallback_open_guide(
                    &app,
                    "从官方源下载驱动包超时或网络中断",
                ));
            }
        };

        let content_len = resp.content_length().unwrap_or(asset.size);
        if content_len > VDA_MAX_DOWNLOAD_BYTES {
            return Ok(fallback_open_guide(
                &app,
                "远端驱动包体积超过 32 MiB 安全上限，已中止下载",
            ));
        }

        let mut zip_file =
            File::create(&zip_path).map_err(|e| format!("创建临时驱动下载文件失败: {e}"))?;
        let mut downloaded: u64 = 0;
        let mut last_emit = Instant::now();
        let mut last_pct: u8 = 15;

        while let Some(chunk) = match resp.chunk().await {
            Ok(c) => c,
            Err(_) => {
                drop(zip_file);
                return Ok(fallback_open_guide(
                    &app,
                    "流式下载官方驱动包中断",
                ));
            }
        } {
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            if downloaded > VDA_MAX_DOWNLOAD_BYTES {
                drop(zip_file);
                let _ = fs::remove_file(&zip_path);
                return Ok(fallback_open_guide(
                    &app,
                    "驱动包实际下载体积超过 32 MiB 安全上限，已立即中止并清理",
                ));
            }
            if zip_file.write_all(&chunk).is_err() {
                drop(zip_file);
                return Ok(fallback_open_guide(&app, "写入临时驱动压缩包失败"));
            }
            let pct = downloaded
                .saturating_mul(50)
                .checked_div(content_len)
                .map_or(40, |frac| 15u8.saturating_add(frac.min(50) as u8));
            if last_emit.elapsed() >= Duration::from_millis(120)
                || pct.saturating_sub(last_pct) >= 2
            {
                last_emit = Instant::now();
                last_pct = pct;
                emit_progress(
                    &app,
                    "downloading",
                    pct,
                    downloaded,
                    content_len.max(downloaded),
                    format!("正在下载官方签名驱动包 {}...", asset.name),
                );
            }
        }
        let _ = zip_file.flush();
        drop(zip_file);

        emit_progress(
            &app,
            "verifying",
            70,
            downloaded,
            content_len.max(downloaded),
            "下载完成，正在执行防路径穿越解压、完整性与 Windows 数字签名校验...",
        );

        let zip_for_verify = zip_path.clone();
        let ext_for_verify = extract_dir.clone();
        let verify_res = tauri::async_runtime::spawn_blocking(move || {
            safe_extract_vda_zip(&zip_for_verify, &ext_for_verify)?;
            let pkg = validate_vda_driver_dir(&ext_for_verify)?;
            win_vda::verify_windows_authenticode(&pkg.cat_path)?;
            Ok::<ValidatedVdaPackage, String>(pkg)
        })
        .await
        .map_err(|e| format!("驱动包安全校验工作线程异常: {e}"))?;

        let pkg = match verify_res {
            Ok(p) => p,
            Err(reason) => {
                drop(temp_guard);
                return Ok(fallback_open_guide(
                    &app,
                    &format!("在线驱动包安全校验未通过（{reason}）"),
                ));
            }
        };

        // Keep `temp_guard` alive across elevated pnputil execution and post-install recheck!
        let result = install_verified_inf_and_recheck(
            &app,
            pkg.inf_path,
            "installed_online",
            "官方在线驱动包",
            true,
        )
        .await;
        drop(temp_guard);
        result
    }
}

pub(crate) async fn import_virtual_display_driver_package(
    app: AppHandle,
    package_path: String,
) -> Result<VirtualDisplayActionResult, String> {
    #[cfg(not(windows))]
    {
        let _ = package_path;
        emit_progress(
            &app,
            "done",
            100,
            0,
            0,
            "无头虚拟屏驱动（SudoVDA IddCx）仅适用于 Windows 受控端",
        );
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
        emit_progress(
            &app,
            "verifying",
            70,
            0,
            0,
            "正在校验所选本地驱动包格式、完整性与 Windows Authenticode 数字签名...",
        );

        let kind = match validate_local_import_package_path(&package_path) {
            Ok(k) => k,
            Err(e) => {
                emit_progress(&app, "fallback", 100, 0, 0, &e);
                return Err(e);
            }
        };

        let temp_guard = match &kind {
            LocalVdaPackageKind::Zip(_) => Some(VdaTempDirGuard::create()?),
            LocalVdaPackageKind::Inf(_) => None,
        };
        let extract_dir = temp_guard.as_ref().map(|g| g.path().join("extracted"));

        let verify_res = tauri::async_runtime::spawn_blocking(move || {
            let pkg = match kind {
                LocalVdaPackageKind::Zip(zip_p) => {
                    let ext = extract_dir.ok_or_else(|| "临时解压目录初始化失败".to_string())?;
                    safe_extract_vda_zip(&zip_p, &ext)?;
                    validate_vda_driver_dir(&ext)?
                }
                LocalVdaPackageKind::Inf(inf_p) => {
                    let parent = inf_p
                        .parent()
                        .ok_or_else(|| "无法定位 SudoVDA.inf 所在目录".to_string())?;
                    validate_vda_driver_dir(parent)?
                }
            };
            win_vda::verify_windows_authenticode(&pkg.cat_path)?;
            Ok::<ValidatedVdaPackage, String>(pkg)
        })
        .await
        .map_err(|e| format!("本地驱动包校验线程异常: {e}"))?;

        let pkg = match verify_res {
            Ok(p) => p,
            Err(err) => {
                drop(temp_guard);
                emit_progress(&app, "fallback", 100, 0, 0, &err);
                return Err(err);
            }
        };

        let result = install_verified_inf_and_recheck(
            &app,
            pkg.inf_path,
            "installed_imported",
            "本地导入驱动包",
            false,
        )
        .await;
        drop(temp_guard);
        result
    }
}

pub(crate) async fn pick_virtual_display_driver_package() -> Result<Option<String>, String> {
    #[cfg(not(windows))]
    {
        Ok(None)
    }
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(win_vda::pick_vda_package_dialog)
            .await
            .map_err(|e| format!("打开本地驱动包文件选择框异常: {e}"))
    }
}

pub(crate) async fn open_virtual_display_guide() -> Result<VirtualDisplayActionResult, String> {
    #[cfg(not(windows))]
    {
        Ok(VirtualDisplayActionResult {
            action: "opened_guide".to_string(),
            installed: false,
            version: String::new(),
            message: format!("请访问官方 SudoVDA（Apollo）发布页：{VIRTUAL_DISPLAY_GUIDE_URL}"),
            guide_url: VIRTUAL_DISPLAY_GUIDE_URL.to_string(),
        })
    }
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(|| {
            win_native::open_url_in_browser(VIRTUAL_DISPLAY_GUIDE_URL)?;
            Ok(VirtualDisplayActionResult {
                action: "opened_guide".to_string(),
                installed: false,
                version: String::new(),
                message: "已为您打开官方 SudoVDA（Apollo）签名驱动发布页；下载后可直接安装或使用「导入本地包（.zip/.inf）」部署。".to_string(),
                guide_url: VIRTUAL_DISPLAY_GUIDE_URL.to_string(),
            })
        })
        .await
        .map_err(|e| format!("打开官方发布页工作线程异常: {e}"))?
    }
}

/* ========================================================================== */
/* Pure-Rust Deterministic Unit Tests (T-VDA-01 .. T-VDA-06, Zero Network)    */
/* ========================================================================== */

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;

    struct SyntheticZipEntry<'a> {
        name: &'a str,
        data: &'a [u8],
        deflate: bool,
        version_made_by: u16,
        external_attr: u32,
        corrupt_crc: bool,
    }

    fn build_synthetic_zip(entries: &[SyntheticZipEntry<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for e in entries {
            let local_offset = out.len() as u32;
            let mut crc = Crc::new();
            crc.update(e.data);
            let mut crc_val = crc.sum();
            if e.corrupt_crc {
                crc_val ^= 0xDEAD_BEEF;
            }

            let (method, payload): (u16, Vec<u8>) = if e.deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
                enc.write_all(e.data).unwrap();
                (8, enc.finish().unwrap())
            } else {
                (0, e.data.to_vec())
            };

            let name_bytes = e.name.as_bytes();
            let comp_len = payload.len() as u32;
            let uncomp_len = e.data.len() as u32;

            // Local File Header
            out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // mod time
            out.extend_from_slice(&0u16.to_le_bytes()); // mod date
            out.extend_from_slice(&crc_val.to_le_bytes());
            out.extend_from_slice(&comp_len.to_le_bytes());
            out.extend_from_slice(&uncomp_len.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&payload);

            // Central Directory Header
            cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
            cd.extend_from_slice(&e.version_made_by.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
            cd.extend_from_slice(&0u16.to_le_bytes()); // flags
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc_val.to_le_bytes());
            cd.extend_from_slice(&comp_len.to_le_bytes());
            cd.extend_from_slice(&uncomp_len.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // extra
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
            cd.extend_from_slice(&0u16.to_le_bytes()); // int attr
            cd.extend_from_slice(&e.external_attr.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);

        // EOCD
        out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn synthetic_pe_stub() -> Vec<u8> {
        let mut pe = vec![0u8; 128];
        pe[0] = b'M';
        pe[1] = b'Z';
        pe[60..64].copy_from_slice(&64u32.to_le_bytes());
        pe[64..68].copy_from_slice(b"PE\0\0");
        pe
    }

    #[test]
    fn vda_download_url_allowlist_blocks_ssrf_and_downgrade() {
        // Allowed 4 official GitHub HTTPS domains
        assert!(is_allowed_vda_download_url(
            "https://api.github.com/repos/SudoMaker/SudoVDA/releases?per_page=5"
        ));
        assert!(is_allowed_vda_download_url(
            "https://github.com/SudoMaker/SudoVDA/releases/download/v1.0/SudoVDA.zip"
        ));
        assert!(is_allowed_vda_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset-123/asset.zip"
        ));
        assert!(is_allowed_vda_download_url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/asset.zip"
        ));
        assert!(is_allowed_vda_download_url("https://GITHUB.COM:443/SudoMaker/SudoVDA"));

        // Blocked: HTTP downgrade, arbitrary domains, suffix/prefix spoofing, trailing dot,
        // userinfo spoofing, non-443 ports, private/link-local/loopback IPv4 & IPv6 literals
        for bad in [
            "http://github.com/SudoMaker/SudoVDA/releases",
            "http://api.github.com/repos/SudoMaker/SudoVDA/releases",
            "file:///C:/Windows/System32/drivers/etc/hosts",
            "https://evil.example.com/SudoVDA.zip",
            "https://evil-github.com/SudoVDA.zip",
            "https://github.com.evil.com/SudoVDA.zip",
            "https://github.com./SudoMaker/SudoVDA.zip",
            "https://github.com@evil.com/SudoVDA.zip",
            "https://user:pass@github.com/SudoVDA.zip",
            "https://github.com:8443/SudoVDA.zip",
            "https://127.0.0.1/SudoVDA.zip",
            "https://169.254.169.254/latest/meta-data/",
            "https://[::1]/SudoVDA.zip",
            "not-a-url",
        ] {
            assert!(
                !is_allowed_vda_download_url(bad),
                "URL must be blocked by SSRF allowlist: {bad}"
            );
        }
    }

    #[test]
    fn vda_windows_proxy_parser_handles_all_wininet_formats() {
        assert_eq!(
            parse_windows_proxy_server("127.0.0.1:7890"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            parse_windows_proxy_server("http://127.0.0.1:7890"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            parse_windows_proxy_server("https://proxy.example.invalid:8443"),
            Some("https://proxy.example.invalid:8443".to_string())
        );
        assert_eq!(
            parse_windows_proxy_server("socks5://127.0.0.1:1080"),
            Some("socks5://127.0.0.1:1080".to_string())
        );
        // Priority: https > http > socks
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:7890;https=127.0.0.1:7891;socks=127.0.0.1:7892"),
            Some("http://127.0.0.1:7891".to_string())
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:7890;socks=127.0.0.1:7892"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            parse_windows_proxy_server("socks=127.0.0.1:7892"),
            Some("socks5h://127.0.0.1:7892".to_string())
        );
        assert_eq!(parse_windows_proxy_server(""), None);
        assert_eq!(parse_windows_proxy_server("   "), None);
        assert_eq!(parse_windows_proxy_server("ftp://127.0.0.1:21"), None);
        assert_eq!(parse_windows_proxy_server("invalid-no-port"), None);
    }

    #[test]
    fn vda_release_asset_selector_prefers_sudovda_zip_and_rejects_exe_or_oversized() {
        let releases = vec![
            GitHubRelease {
                tag_name: "v9.9.9-draft".to_string(),
                draft: true,
                assets: vec![GitHubReleaseAsset {
                    name: "SudoVDA-x64.zip".to_string(),
                    size: 1024 * 512,
                    browser_download_url:
                        "https://github.com/SudoMaker/SudoVDA/releases/download/v9/SudoVDA-x64.zip"
                            .to_string(),
                }],
            },
            GitHubRelease {
                tag_name: "v1.4.2".to_string(),
                draft: false,
                assets: vec![
                    GitHubReleaseAsset {
                        name: "Apollo-Setup.exe".to_string(),
                        size: 5 * 1024 * 1024,
                        browser_download_url:
                            "https://github.com/ClassicOldSong/Apollo/releases/download/v1/Apollo-Setup.exe"
                                .to_string(),
                    },
                    GitHubReleaseAsset {
                        name: "SudoVDA-arm64.zip".to_string(),
                        size: 1024 * 512,
                        browser_download_url:
                            "https://github.com/SudoMaker/SudoVDA/releases/download/v1.4.2/SudoVDA-arm64.zip"
                                .to_string(),
                    },
                    GitHubReleaseAsset {
                        name: "SudoVDA-x64-huge.zip".to_string(),
                        size: VDA_MAX_DOWNLOAD_BYTES + 1,
                        browser_download_url:
                            "https://github.com/SudoMaker/SudoVDA/releases/download/v1.4.2/SudoVDA-x64-huge.zip"
                                .to_string(),
                    },
                    GitHubReleaseAsset {
                        name: "Apollo-portable-x64.zip".to_string(),
                        size: 4 * 1024 * 1024,
                        browser_download_url:
                            "https://github.com/ClassicOldSong/Apollo/releases/download/v1.4.2/Apollo-portable-x64.zip"
                                .to_string(),
                    },
                    GitHubReleaseAsset {
                        name: "SudoVDA-x64.zip".to_string(),
                        size: 2 * 1024 * 1024,
                        browser_download_url:
                            "https://github.com/SudoMaker/SudoVDA/releases/download/v1.4.2/SudoVDA-x64.zip"
                                .to_string(),
                    },
                ],
            },
        ];

        let picked = select_vda_release_asset(&releases, "x86_64").expect("should pick SudoVDA-x64.zip");
        assert_eq!(picked.tag_name, "v1.4.2");
        assert_eq!(picked.name, "SudoVDA-x64.zip");

        // Release with only .exe returns None -> triggers graceful guide fallback
        let exe_only = vec![GitHubRelease {
            tag_name: "v2.0".to_string(),
            draft: false,
            assets: vec![GitHubReleaseAsset {
                name: "Apollo-Installer.exe".to_string(),
                size: 10 * 1024 * 1024,
                browser_download_url:
                    "https://github.com/ClassicOldSong/Apollo/releases/download/v2/Apollo-Installer.exe"
                        .to_string(),
            }],
        }];
        assert_eq!(select_vda_release_asset(&exe_only, "x86_64"), None);
    }

    #[test]
    fn vda_zip_extractor_blocks_zip_slip_symlinks_zip_bomb_and_bad_crc() {
        let guard = VdaTempDirGuard::create().unwrap();

        // 1. Valid Store + Deflate archive extracts cleanly
        let good_zip = build_synthetic_zip(&[
            SyntheticZipEntry {
                name: "sudovda/SudoVDA.inf",
                data: b"[Version]\r\nCatalogFile=SudoVDA.cat\r\nProvider=SudoMaker\r\n",
                deflate: false,
                version_made_by: 20,
                external_attr: 0,
                corrupt_crc: false,
            },
            SyntheticZipEntry {
                name: "sudovda/SudoVDA.dll",
                data: &synthetic_pe_stub(),
                deflate: true,
                version_made_by: 20,
                external_attr: 0,
                corrupt_crc: false,
            },
        ]);
        let good_zip_path = guard.path().join("good.zip");
        fs::write(&good_zip_path, &good_zip).unwrap();
        let good_out = guard.path().join("good_out");
        let extracted = safe_extract_vda_zip(&good_zip_path, &good_out).expect("good zip extracts");
        assert_eq!(extracted.len(), 2);
        assert!(good_out.join("sudovda").join("SudoVDA.inf").is_file());
        assert_eq!(
            fs::read(good_out.join("sudovda").join("SudoVDA.dll")).unwrap(),
            synthetic_pe_stub()
        );

        // 2. Zip Slip / drive letter / absolute / reserved Windows device names blocked
        for evil_name in [
            "../evil.dll",
            "sub/../../evil.dll",
            r"C:\evil.inf",
            "/abs/path/SudoVDA.inf",
            "SudoVDA.inf:ads",
            "sub/NUL.inf",
            "CON",
        ] {
            let evil_zip = build_synthetic_zip(&[SyntheticZipEntry {
                name: evil_name,
                data: b"evil",
                deflate: false,
                version_made_by: 20,
                external_attr: 0,
                corrupt_crc: false,
            }]);
            let p = guard.path().join("evil_slip.zip");
            fs::write(&p, &evil_zip).unwrap();
            let err = safe_extract_vda_zip(&p, &guard.path().join("slip_out"));
            assert!(err.is_err(), "Zip Slip entry must be blocked: {evil_name}");
        }

        // 3. Unix (host_os=3) AND macOS (host_os=19) S_IFLNK symlink entries blocked
        for host_os in [3u16, 19u16] {
            let sym_zip = build_synthetic_zip(&[SyntheticZipEntry {
                name: "link.inf",
                data: b"/etc/passwd",
                deflate: false,
                version_made_by: (host_os << 8) | 20,
                external_attr: 0o120777u32 << 16,
                corrupt_crc: false,
            }]);
            let sym_path = guard.path().join(format!("sym_{host_os}.zip"));
            fs::write(&sym_path, &sym_zip).unwrap();
            assert!(
                safe_extract_vda_zip(&sym_path, &guard.path().join(format!("sym_out_{host_os}")))
                    .is_err(),
                "S_IFLNK symlink entry with host_os={host_os} must be rejected"
            );
        }

        // 3b. TOCTOU / truncated (< 22B) and oversized (> 32 MiB) ZIP buffers & files rejected without panic
        let tiny_path = guard.path().join("tiny.zip");
        fs::write(&tiny_path, b"PK\x05\x06short").unwrap();
        assert!(
            safe_extract_vda_zip(&tiny_path, &guard.path().join("tiny_out")).is_err(),
            "ZIP < 22B file must be rejected cleanly"
        );
        assert!(
            safe_extract_vda_zip_bytes(&[0u8; 0], &guard.path().join("empty_out")).is_err(),
            "empty ZIP buffer (simulating TOCTOU shrink to 0B) must never underflow"
        );
        assert!(
            safe_extract_vda_zip_bytes(&[0u8; 21], &guard.path().join("short21_out")).is_err(),
            "21-byte ZIP buffer (simulating TOCTOU shrink < 22B) must never underflow"
        );
        let oversized_buf = vec![0u8; (VDA_MAX_DOWNLOAD_BYTES as usize) + 1];
        assert!(
            safe_extract_vda_zip_bytes(&oversized_buf, &guard.path().join("oversized_out")).is_err(),
            "ZIP buffer > 32 MiB (simulating TOCTOU growth) must be rejected"
        );
        let oversized_path = guard.path().join("oversized.zip");
        fs::write(&oversized_path, &oversized_buf).unwrap();
        assert!(
            safe_extract_vda_zip(&oversized_path, &guard.path().join("oversized_file_out")).is_err(),
            "ZIP file > 32 MiB must be rejected cleanly"
        );

        // 3c. Crafted local_hdr_offset near u32::MAX (prevents 32-bit `local_hdr_offset + 30` wraparound)
        let mut wrap_zip = build_synthetic_zip(&[SyntheticZipEntry {
            name: "SudoVDA.inf",
            data: b"[Version]\nCatalogFile=SudoVDA.cat\nSudoVDA",
            deflate: false,
            version_made_by: 20,
            external_attr: 0,
            corrupt_crc: false,
        }]);
        let cd_sig_pos = wrap_zip
            .windows(4)
            .position(|w| w == 0x0201_4B50u32.to_le_bytes())
            .expect("central directory header present");
        // Overwrite `local_hdr_offset` (offset +42 inside CD entry) with 0xFFFF_FFF0
        wrap_zip[cd_sig_pos + 42..cd_sig_pos + 46].copy_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
        let wrap_path = guard.path().join("wrap_offset.zip");
        fs::write(&wrap_path, &wrap_zip).unwrap();
        assert!(
            safe_extract_vda_zip(&wrap_path, &guard.path().join("wrap_out")).is_err(),
            "crafted near-u32::MAX local_hdr_offset must be rejected safely via checked_add"
        );

        // 4. Zip Bomb (> 32 MiB single-file decompressed from tiny Deflate stream of zeros!)
        let bomb_zeros = vec![0u8; (VDA_MAX_EXTRACT_SINGLE_FILE_BYTES as usize) + 65_536];
        let bomb_zip = build_synthetic_zip(&[SyntheticZipEntry {
            name: "bomb.bin",
            data: &bomb_zeros,
            deflate: true,
            version_made_by: 20,
            external_attr: 0,
            corrupt_crc: false,
        }]);
        assert!(
            (bomb_zip.len() as u64) < 512 * 1024,
            "compressed bomb should be tiny (<512KB) to verify streaming limit"
        );
        let bomb_path = guard.path().join("bomb.zip");
        fs::write(&bomb_path, &bomb_zip).unwrap();
        assert!(
            safe_extract_vda_zip(&bomb_path, &guard.path().join("bomb_out")).is_err(),
            "Zip Bomb > 32 MiB single file must be rejected"
        );

        // 4b. Multi-entry Zip Bomb (> 64 MiB total across 3 entries of 24 MiB each)
        let chunk_24m = vec![0u8; 24 * 1024 * 1024];
        let total_bomb_zip = build_synthetic_zip(&[
            SyntheticZipEntry {
                name: "a.bin",
                data: &chunk_24m,
                deflate: true,
                version_made_by: 20,
                external_attr: 0,
                corrupt_crc: false,
            },
            SyntheticZipEntry {
                name: "b.bin",
                data: &chunk_24m,
                deflate: true,
                version_made_by: 20,
                external_attr: 0,
                corrupt_crc: false,
            },
            SyntheticZipEntry {
                name: "c.bin",
                data: &chunk_24m,
                deflate: true,
                version_made_by: 20,
                external_attr: 0,
                corrupt_crc: false,
            },
        ]);
        let total_bomb_path = guard.path().join("total_bomb.zip");
        fs::write(&total_bomb_path, &total_bomb_zip).unwrap();
        assert!(
            safe_extract_vda_zip(&total_bomb_path, &guard.path().join("total_bomb_out")).is_err(),
            "Zip Bomb > 64 MiB total extracted must be rejected"
        );

        // 4c. Too many ZIP entries (> 256) rejected
        let many_names: Vec<String> = (0..=VDA_MAX_ZIP_ENTRIES)
            .map(|i| format!("f_{i}.txt"))
            .collect();
        let many_entries: Vec<SyntheticZipEntry<'_>> = many_names
            .iter()
            .map(|n| SyntheticZipEntry {
                name: n.as_str(),
                data: b"x",
                deflate: false,
                version_made_by: 20,
                external_attr: 0,
                corrupt_crc: false,
            })
            .collect();
        let many_zip = build_synthetic_zip(&many_entries);
        let many_path = guard.path().join("many.zip");
        fs::write(&many_path, &many_zip).unwrap();
        assert!(
            safe_extract_vda_zip(&many_path, &guard.path().join("many_out")).is_err(),
            "ZIP with > 256 entries must be rejected"
        );

        // 5. Corrupted CRC-32 rejected
        let bad_crc_zip = build_synthetic_zip(&[SyntheticZipEntry {
            name: "SudoVDA.inf",
            data: b"[Version]\nCatalogFile=SudoVDA.cat\nSudoVDA",
            deflate: true,
            version_made_by: 20,
            external_attr: 0,
            corrupt_crc: true,
        }]);
        let crc_path = guard.path().join("bad_crc.zip");
        fs::write(&crc_path, &bad_crc_zip).unwrap();
        assert!(
            safe_extract_vda_zip(&crc_path, &guard.path().join("crc_out")).is_err(),
            "CRC-32 mismatch must be rejected"
        );
    }

    #[test]
    fn vda_driver_dir_validator_requires_inf_cat_and_pe_binary() {
        let guard = VdaTempDirGuard::create().unwrap();

        // 1. Valid UTF-8 SudoVDA.inf + DER 0x30 .cat + MZ/PE .dll passes
        let ok_utf8 = guard.path().join("ok_utf8");
        fs::create_dir_all(&ok_utf8).unwrap();
        fs::write(
            ok_utf8.join("SudoVDA.inf"),
            "[Version]\r\nCatalogFile = SudoVDA.cat\r\nProvider = SudoMaker\r\n",
        )
        .unwrap();
        fs::write(ok_utf8.join("SudoVDA.cat"), [0x30, 0x82, 0x01, 0x00]).unwrap();
        fs::write(ok_utf8.join("SudoVDA.dll"), synthetic_pe_stub()).unwrap();
        let pkg = validate_vda_driver_dir(&ok_utf8).expect("valid UTF-8 driver dir must pass");
        assert_eq!(pkg.binary_paths.len(), 1);

        // 2. Valid UTF-16LE (BOM) SudoVDA.inf also passes
        let ok_u16 = guard.path().join("ok_utf16");
        fs::create_dir_all(&ok_u16).unwrap();
        let mut u16_bytes = vec![0xFFu8, 0xFEu8];
        for unit in "[Version]\r\nCatalogFile.NTamd64=sudovda.cat\r\nClass=Display\r\nIddCx\r\n"
            .encode_utf16()
        {
            u16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(ok_u16.join("SudoVDA.inf"), &u16_bytes).unwrap();
        fs::write(ok_u16.join("sudovda.cat"), [0x30, 0x03, 0x01, 0x01]).unwrap();
        fs::write(ok_u16.join("SudoVDA.sys"), synthetic_pe_stub()).unwrap();
        assert!(validate_vda_driver_dir(&ok_u16).is_ok());

        // 3. Missing .cat rejected
        let no_cat = guard.path().join("no_cat");
        fs::create_dir_all(&no_cat).unwrap();
        fs::write(
            no_cat.join("SudoVDA.inf"),
            "[Version]\r\nCatalogFile=SudoVDA.cat\r\nSudoVDA\r\n",
        )
        .unwrap();
        fs::write(no_cat.join("SudoVDA.dll"), synthetic_pe_stub()).unwrap();
        assert!(validate_vda_driver_dir(&no_cat).is_err());

        // 4. Missing .dll/.sys rejected
        let no_bin = guard.path().join("no_bin");
        fs::create_dir_all(&no_bin).unwrap();
        fs::write(
            no_bin.join("SudoVDA.inf"),
            "[Version]\r\nCatalogFile=SudoVDA.cat\r\nSudoVDA\r\n",
        )
        .unwrap();
        fs::write(no_bin.join("SudoVDA.cat"), [0x30, 0x82]).unwrap();
        assert!(validate_vda_driver_dir(&no_bin).is_err());

        // 5. Forged non-PE binary rejected
        let bad_pe = guard.path().join("bad_pe");
        fs::create_dir_all(&bad_pe).unwrap();
        fs::write(
            bad_pe.join("SudoVDA.inf"),
            "[Version]\r\nCatalogFile=SudoVDA.cat\r\nSudoVDA\r\n",
        )
        .unwrap();
        fs::write(bad_pe.join("SudoVDA.cat"), [0x30, 0x82]).unwrap();
        fs::write(bad_pe.join("SudoVDA.dll"), b"NOT_A_PE_BINARY_123456").unwrap();
        assert!(validate_vda_driver_dir(&bad_pe).is_err());

        // 6. Invalid INF content rejected
        let bad_inf = guard.path().join("bad_inf");
        fs::create_dir_all(&bad_inf).unwrap();
        fs::write(bad_inf.join("SudoVDA.inf"), "random garbage text").unwrap();
        fs::write(bad_inf.join("SudoVDA.cat"), [0x30, 0x82]).unwrap();
        fs::write(bad_inf.join("SudoVDA.dll"), synthetic_pe_stub()).unwrap();
        assert!(validate_vda_driver_dir(&bad_inf).is_err());
    }

    #[test]
    fn vda_authenticode_status_classifier_and_local_import_validation() {
        // 1. Authenticode status classification
        assert!(classify_authenticode_status(0x0000_0000).is_ok());
        assert!(classify_authenticode_status(0x800B_0100)
            .unwrap_err()
            .contains("缺少有效"));
        assert!(classify_authenticode_status(0x8009_6010)
            .unwrap_err()
            .contains("哈希"));
        assert!(classify_authenticode_status(0x800B_0101)
            .unwrap_err()
            .contains("过期"));
        assert!(classify_authenticode_status(0x800B_0109)
            .unwrap_err()
            .contains("未受 Windows 信任"));

        // 2. Local import validation + VdaTempDirGuard guaranteed cleanup
        let leaked_path: PathBuf;
        {
            let guard = VdaTempDirGuard::create().unwrap();
            leaked_path = guard.path().to_path_buf();
            assert!(leaked_path.exists());

            let exe_file = guard.path().join("installer.exe");
            let ps1_file = guard.path().join("install.ps1");
            let other_inf = guard.path().join("random.inf");
            let valid_inf = guard.path().join("SudoVDA.inf");
            let valid_zip = guard.path().join("SudoVDA-x64.zip");

            fs::write(&exe_file, b"MZ...").unwrap();
            fs::write(&ps1_file, b"echo hi").unwrap();
            fs::write(&other_inf, b"[Version]").unwrap();
            fs::write(&valid_inf, b"[Version]\nCatalogFile=SudoVDA.cat\nSudoVDA").unwrap();
            fs::write(&valid_zip, vec![0u8; 64]).unwrap();

            assert!(validate_local_import_package_path(exe_file.to_str().unwrap()).is_err());
            assert!(validate_local_import_package_path(ps1_file.to_str().unwrap()).is_err());
            assert!(validate_local_import_package_path(other_inf.to_str().unwrap()).is_err());
            assert!(
                validate_local_import_package_path(
                    guard.path().join("missing.zip").to_str().unwrap()
                )
                .is_err()
            );

            assert!(matches!(
                validate_local_import_package_path(valid_zip.to_str().unwrap()),
                Ok(LocalVdaPackageKind::Zip(_))
            ));
            assert!(matches!(
                validate_local_import_package_path(valid_inf.to_str().unwrap()),
                Ok(LocalVdaPackageKind::Inf(_))
            ));
        }
        assert!(
            !leaked_path.exists(),
            "VdaTempDirGuard must unconditionally clean temp dir on drop"
        );

        // 3. Progress event JSON camelCase contract & pnputil deploy result outcomes
        let progress = VirtualDisplayDeployProgress {
            stage: "downloading".to_string(),
            percent: 42,
            bytes_downloaded: 1024,
            bytes_total: 4096,
            message: "下载中".to_string(),
        };
        let p_json = serde_json::to_value(&progress).unwrap();
        assert_eq!(p_json["stage"], "downloading");
        assert_eq!(p_json["percent"], 42);
        assert_eq!(p_json["bytesDownloaded"], 1024);
        assert_eq!(p_json["bytesTotal"], 4096);
        assert_eq!(p_json["message"], "下载中");

        let online_ok = build_deploy_pnputil_result(
            "installed_online",
            "官方在线驱动包",
            PnpUtilOutcome::Success,
            true,
            "1.4.2",
            false,
            true,
        )
        .unwrap();
        assert_eq!(online_ok.action, "installed_online");
        assert!(online_ok.installed);

        let auto_fallback = build_deploy_pnputil_result(
            "installed_online",
            "官方在线驱动包",
            PnpUtilOutcome::Failed(5),
            false,
            "",
            true,
            true,
        )
        .unwrap();
        assert_eq!(auto_fallback.action, "opened_guide");
        assert!(!auto_fallback.installed);

        let import_err = build_deploy_pnputil_result(
            "installed_imported",
            "本地导入驱动包",
            PnpUtilOutcome::Failed(5),
            false,
            "",
            false,
            false,
        );
        assert!(import_err.is_err());
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn vda_win64_ffi_struct_sizes_match_sdk() {
        assert_eq!(std::mem::size_of::<win_vda::WinTrustFileInfo>(), 32);
        assert_eq!(std::mem::size_of::<win_vda::WinTrustData>(), 80);
        assert_eq!(std::mem::size_of::<win_vda::OpenFileNameW>(), 152);
    }
}
