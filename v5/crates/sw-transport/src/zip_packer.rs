//! Pure-Rust Store-mode ZIP32 directory packer with zero third-party zip dependencies.
//!
//! Designed specifically for SilkWarp v5 folder drag-and-drop & clipboard pull:
//! - Standard ZIP32 format: Local File Header (`0x04034B50`), Central Directory (`0x02014B50`),
//!   and End of Central Directory (`0x06054B50`), `compression_method = 0` (Store),
//!   `version_needed = 20`, `flags = 0x0800` (UTF-8 filenames for full CJK/Unicode support).
//! - Built-in IEEE 802.3 CRC32 (reflected polynomial `0xEDB8_8320`, 256-entry lookup table).
//! - Constant-memory 64 KiB streaming I/O with in-place Local File Header backpatching (no Data
//!   Descriptors, 100% compatible with Windows Explorer, Python `zipfile`, 7-Zip, and macOS).
//! - Strict security limits: 512 MiB total archive ceiling (including headers/CD/EOCD),
//!   max recursion depth 32, max 16,384 entries, symlink & Windows NTFS reparse-point skipping,
//!   canonical directory cycle guard, cancellation polling, and RAII `.swzip.tmp` cleanup.

use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use sw_proto::file_transfer::{sanitize_file_name, MAX_FILE_TRANSFER_BYTES};
use thiserror::Error;

/// Default total ZIP archive byte cap (matches the 512 MiB protocol transfer limit).
pub const MAX_ZIP_BYTES: u64 = MAX_FILE_TRANSFER_BYTES;
/// Default maximum directory nesting depth below the root folder.
pub const MAX_ZIP_DEPTH: usize = 32;
/// Default maximum entry count (well within ZIP32 `u16::MAX` and zip-bomb safe).
pub const MAX_ZIP_ENTRIES: usize = 16_384;

const SIG_LOCAL_FILE_HEADER: u32 = 0x0403_4B50;
const SIG_CENTRAL_DIR_HEADER: u32 = 0x0201_4B50;
const SIG_EOCD: u32 = 0x0605_4B50;

const ZIP_VERSION_20: u16 = 20;
const ZIP_FLAG_UTF8: u16 = 0x0800;
const ZIP_METHOD_STORE: u16 = 0;
const DOS_ATTR_DIR: u32 = 0x10;
const DOS_ATTR_FILE: u32 = 0x20;

const LFH_FIXED_LEN: u64 = 30;
const CDH_FIXED_LEN: u64 = 46;
const EOCD_LEN: u64 = 22;
const IO_BUF_SIZE: usize = 64 * 1024;

static TEMP_ZIP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZipPackLimits {
    pub max_total_bytes: u64,
    pub max_depth: usize,
    pub max_entries: usize,
}

impl Default for ZipPackLimits {
    fn default() -> Self {
        Self {
            max_total_bytes: MAX_ZIP_BYTES,
            max_depth: MAX_ZIP_DEPTH,
            max_entries: MAX_ZIP_ENTRIES,
        }
    }
}

#[derive(Debug, Error)]
pub enum ZipPackError {
    #[error("zip archive exceeds size limit ({limit_bytes} bytes)")]
    TooLarge { limit_bytes: u64 },
    #[error("directory nesting exceeds maximum depth ({max_depth})")]
    MaxDepthExceeded { max_depth: usize },
    #[error("directory exceeds maximum entry count ({max_entries})")]
    MaxEntriesExceeded { max_entries: usize },
    #[error("zip packing cancelled")]
    Cancelled,
    #[error("invalid path for zip packing: {0}")]
    InvalidPath(&'static str),
    #[error("zip I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// RAII guard for a temporary `.swzip.tmp` file; automatically unlinks the file on drop.
///
/// NOTE: On Windows, any open `File` handle referencing `path` MUST be dropped BEFORE this
/// guard drops so `remove_file` succeeds immediately.
#[derive(Debug)]
pub struct TempZipGuard {
    path: PathBuf,
}

impl TempZipGuard {
    fn build_random_temp_path(dir: &Path) -> PathBuf {
        let seq = TEMP_ZIP_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut nonce = [0u8; 16];
        OsRng.fill_bytes(&mut nonce);
        let mut hex = String::with_capacity(32);
        for b in nonce {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        dir.join(format!(
            "silkwarp_pack_{}_{}_{}.swzip.tmp",
            std::process::id(),
            seq,
            hex
        ))
    }

    fn create_temp_in(dir: &Path) -> std::io::Result<(Self, File)> {
        const MAX_ATTEMPTS: usize = 16;
        for _ in 0..MAX_ATTEMPTS {
            let path = Self::build_random_temp_path(dir);
            match OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&path)
            {
                Ok(file) => return Ok((Self { path }, file)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to create unique temporary zip archive after retries",
        ))
    }

    fn new_temp() -> std::io::Result<(Self, File)> {
        Self::create_temp_in(&std::env::temp_dir())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempZipGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Completed Store-mode ZIP32 archive ready for chunked UDP transfer.
#[derive(Debug)]
pub struct PackedZip {
    pub temp_file: TempZipGuard,
    pub archive_name: String,
    pub total_size: u64,
    pub sha256: [u8; 32],
    pub entry_count: usize,
}

struct CentralDirEntry {
    name_bytes: Vec<u8>,
    crc32: u32,
    size: u32,
    dos_time: u16,
    dos_date: u16,
    external_attr: u32,
    local_header_offset: u32,
}

/// Pure-Rust IEEE 802.3 CRC32 (reflected polynomial `0xEDB8_8320`) with a 256-entry lookup table.
pub struct Crc32Hasher {
    state: u32,
}

fn crc32_table() -> &'static [u32; 256] {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                if (c & 1) != 0 {
                    c = 0xEDB8_8320 ^ (c >> 1);
                } else {
                    c >>= 1;
                }
            }
            *slot = c;
        }
        table
    })
}

impl Default for Crc32Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32Hasher {
    pub fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        let table = crc32_table();
        let mut crc = self.state;
        for &b in bytes {
            let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
            crc = table[idx] ^ (crc >> 8);
        }
        self.state = crc;
    }

    pub fn finalize(self) -> u32 {
        !self.state
    }
}

pub fn crc32_bytes(data: &[u8]) -> u32 {
    let mut h = Crc32Hasher::new();
    h.update(data);
    h.finalize()
}

/// Converts a `SystemTime` to MS-DOS `(time, date)` fields (UTC, clamped to 1980-01-01..2107-12-31).
fn system_time_to_dos(mtime: Option<SystemTime>) -> (u16, u16) {
    // Default valid DOS date: 1980-01-01 00:00:00
    const DEFAULT_DOS: (u16, u16) = (0x0000, 0x0021);
    let Some(st) = mtime else {
        return DEFAULT_DOS;
    };
    let Ok(dur) = st.duration_since(UNIX_EPOCH) else {
        return DEFAULT_DOS;
    };
    let secs = dur.as_secs();
    let days = (secs / 86_400) as i64;
    let sod = (secs % 86_400) as u32;
    let hour = (sod / 3600).min(23) as u16;
    let minute = ((sod % 3600) / 60).min(59) as u16;
    let second = (sod % 60).min(59) as u16;

    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01 -> proleptic Gregorian UTC)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u16;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u16;
    if month <= 2 {
        year += 1;
    }

    if year < 1980 {
        return DEFAULT_DOS;
    }
    let dos_year = (year.min(2107) - 1980) as u16;
    let dos_time = (hour << 11) | (minute << 5) | (second / 2);
    let dos_date = (dos_year << 9) | (month << 5) | day;
    (dos_time, dos_date)
}

pub(crate) fn is_symlink_or_reparse(meta: &Metadata) -> bool {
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

/// Validates a single path segment for safe inclusion inside a ZIP relative path.
fn validate_entry_component(raw: &str) -> Result<&str, ZipPackError> {
    if raw.is_empty()
        || raw == "."
        || raw == ".."
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains('\0')
    {
        return Err(ZipPackError::InvalidPath("unsafe directory entry component"));
    }
    Ok(raw)
}

fn build_safe_root_and_archive_name(root_dir: &Path) -> Result<(String, String), ZipPackError> {
    let raw_name = root_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(ZipPackError::InvalidPath("directory has no valid UTF-8 name"))?;
    let mut safe_root = sanitize_file_name(raw_name)
        .ok_or(ZipPackError::InvalidPath("directory name failed sanitization"))?;
    // Reserve space for `.zip` within the 180-byte protocol filename budget.
    if safe_root.len() > 170 {
        let mut cut = 170;
        while cut > 0 && !safe_root.is_char_boundary(cut) {
            cut -= 1;
        }
        safe_root.truncate(cut);
        safe_root = safe_root.trim_end_matches([' ', '.']).to_string();
    }
    if safe_root.is_empty() {
        return Err(ZipPackError::InvalidPath("sanitized directory name is empty"));
    }
    let archive_name = sanitize_file_name(&format!("{safe_root}.zip"))
        .ok_or(ZipPackError::InvalidPath("archive name failed sanitization"))?;
    Ok((safe_root, archive_name))
}

struct ZipWriterState {
    file: File,
    offset: u64,
    cd_bytes: u64,
    entries: Vec<CentralDirEntry>,
    limits: ZipPackLimits,
    io_buf: Vec<u8>,
}

impl ZipWriterState {
    fn check_budget(&self, extra_data_bytes: u64, extra_cd_bytes: u64) -> Result<(), ZipPackError> {
        let projected = self
            .offset
            .saturating_add(extra_data_bytes)
            .saturating_add(self.cd_bytes)
            .saturating_add(extra_cd_bytes)
            .saturating_add(EOCD_LEN);
        if projected > self.limits.max_total_bytes {
            return Err(ZipPackError::TooLarge {
                limit_bytes: self.limits.max_total_bytes,
            });
        }
        if projected > u64::from(u32::MAX) {
            return Err(ZipPackError::TooLarge {
                limit_bytes: u64::from(u32::MAX),
            });
        }
        Ok(())
    }

    fn check_entry_cap(&self) -> Result<(), ZipPackError> {
        if self.entries.len() >= self.limits.max_entries || self.entries.len() >= usize::from(u16::MAX) {
            return Err(ZipPackError::MaxEntriesExceeded {
                max_entries: self.limits.max_entries,
            });
        }
        Ok(())
    }

    fn write_local_header(
        &mut self,
        name_bytes: &[u8],
        dos_time: u16,
        dos_date: u16,
        crc32: u32,
        size: u32,
    ) -> Result<u64, ZipPackError> {
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| ZipPackError::InvalidPath("zip entry path exceeds u16 length"))?;
        let lfh_offset = self.offset;
        let mut hdr = [0u8; 30];
        hdr[0..4].copy_from_slice(&SIG_LOCAL_FILE_HEADER.to_le_bytes());
        hdr[4..6].copy_from_slice(&ZIP_VERSION_20.to_le_bytes());
        hdr[6..8].copy_from_slice(&ZIP_FLAG_UTF8.to_le_bytes());
        hdr[8..10].copy_from_slice(&ZIP_METHOD_STORE.to_le_bytes());
        hdr[10..12].copy_from_slice(&dos_time.to_le_bytes());
        hdr[12..14].copy_from_slice(&dos_date.to_le_bytes());
        hdr[14..18].copy_from_slice(&crc32.to_le_bytes());
        hdr[18..22].copy_from_slice(&size.to_le_bytes());
        hdr[22..26].copy_from_slice(&size.to_le_bytes());
        hdr[26..28].copy_from_slice(&name_len.to_le_bytes());
        hdr[28..30].copy_from_slice(&0u16.to_le_bytes());

        self.file.write_all(&hdr)?;
        self.file.write_all(name_bytes)?;
        self.offset = self
            .offset
            .saturating_add(LFH_FIXED_LEN)
            .saturating_add(name_bytes.len() as u64);
        Ok(lfh_offset)
    }

    fn write_dir_entry(
        &mut self,
        rel_dir_with_slash: &str,
        mtime: Option<SystemTime>,
    ) -> Result<(), ZipPackError> {
        self.check_entry_cap()?;
        let name_bytes = rel_dir_with_slash.as_bytes();
        let entry_lfh = LFH_FIXED_LEN.saturating_add(name_bytes.len() as u64);
        let entry_cdh = CDH_FIXED_LEN.saturating_add(name_bytes.len() as u64);
        self.check_budget(entry_lfh, entry_cdh)?;

        let (dos_time, dos_date) = system_time_to_dos(mtime);
        let lfh_offset = self.write_local_header(name_bytes, dos_time, dos_date, 0, 0)?;
        self.cd_bytes = self.cd_bytes.saturating_add(entry_cdh);
        self.entries.push(CentralDirEntry {
            name_bytes: name_bytes.to_vec(),
            crc32: 0,
            size: 0,
            dos_time,
            dos_date,
            external_attr: DOS_ATTR_DIR,
            local_header_offset: lfh_offset as u32,
        });
        Ok(())
    }

    fn write_file_entry(
        &mut self,
        rel_file_path: &str,
        src_path: &Path,
        meta: &Metadata,
        cancel_flag: &AtomicBool,
    ) -> Result<(), ZipPackError> {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(ZipPackError::Cancelled);
        }
        self.check_entry_cap()?;

        let name_bytes = rel_file_path.as_bytes();
        let declared_size = meta.len();
        let entry_lfh = LFH_FIXED_LEN.saturating_add(name_bytes.len() as u64);
        let entry_cdh = CDH_FIXED_LEN.saturating_add(name_bytes.len() as u64);
        // Fast pre-flight rejection before reading a huge file!
        self.check_budget(entry_lfh.saturating_add(declared_size), entry_cdh)?;

        let mut src = File::open(src_path)?;
        let (dos_time, dos_date) = system_time_to_dos(meta.modified().ok());
        let lfh_offset = self.write_local_header(name_bytes, dos_time, dos_date, 0, 0)?;

        let mut crc = Crc32Hasher::new();
        let mut written_bytes = 0u64;
        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                return Err(ZipPackError::Cancelled);
            }
            let n = src.read(&mut self.io_buf)?;
            if n == 0 {
                break;
            }
            // Live streaming budget enforcement in case the source file grew while being packed.
            self.check_budget(n as u64, entry_cdh)?;
            crc.update(&self.io_buf[..n]);
            self.file.write_all(&self.io_buf[..n])?;
            self.offset = self.offset.saturating_add(n as u64);
            written_bytes = written_bytes.saturating_add(n as u64);
        }

        let final_crc = crc.finalize();
        let final_size = u32::try_from(written_bytes).map_err(|_| ZipPackError::TooLarge {
            limit_bytes: self.limits.max_total_bytes,
        })?;

        // Backpatch CRC32 + compressed_size + uncompressed_size directly in the Local File Header.
        let end_pos = self.offset;
        let mut patch = [0u8; 12];
        patch[0..4].copy_from_slice(&final_crc.to_le_bytes());
        patch[4..8].copy_from_slice(&final_size.to_le_bytes());
        patch[8..12].copy_from_slice(&final_size.to_le_bytes());
        self.file.seek(SeekFrom::Start(lfh_offset + 14))?;
        self.file.write_all(&patch)?;
        self.file.seek(SeekFrom::Start(end_pos))?;

        self.cd_bytes = self.cd_bytes.saturating_add(entry_cdh);
        self.entries.push(CentralDirEntry {
            name_bytes: name_bytes.to_vec(),
            crc32: final_crc,
            size: final_size,
            dos_time,
            dos_date,
            external_attr: DOS_ATTR_FILE,
            local_header_offset: lfh_offset as u32,
        });
        Ok(())
    }

    fn finish_and_hash(mut self, cancel_flag: &AtomicBool) -> Result<(u64, [u8; 32], usize), ZipPackError> {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(ZipPackError::Cancelled);
        }
        let cd_offset = u32::try_from(self.offset).map_err(|_| ZipPackError::TooLarge {
            limit_bytes: self.limits.max_total_bytes,
        })?;
        let mut cd_written = 0u64;
        for entry in &self.entries {
            let mut hdr = [0u8; 46];
            let name_len = entry.name_bytes.len() as u16;
            hdr[0..4].copy_from_slice(&SIG_CENTRAL_DIR_HEADER.to_le_bytes());
            hdr[4..6].copy_from_slice(&ZIP_VERSION_20.to_le_bytes());
            hdr[6..8].copy_from_slice(&ZIP_VERSION_20.to_le_bytes());
            hdr[8..10].copy_from_slice(&ZIP_FLAG_UTF8.to_le_bytes());
            hdr[10..12].copy_from_slice(&ZIP_METHOD_STORE.to_le_bytes());
            hdr[12..14].copy_from_slice(&entry.dos_time.to_le_bytes());
            hdr[14..16].copy_from_slice(&entry.dos_date.to_le_bytes());
            hdr[16..20].copy_from_slice(&entry.crc32.to_le_bytes());
            hdr[20..24].copy_from_slice(&entry.size.to_le_bytes());
            hdr[24..28].copy_from_slice(&entry.size.to_le_bytes());
            hdr[28..30].copy_from_slice(&name_len.to_le_bytes());
            hdr[30..32].copy_from_slice(&0u16.to_le_bytes()); // extra len
            hdr[32..34].copy_from_slice(&0u16.to_le_bytes()); // comment len
            hdr[34..36].copy_from_slice(&0u16.to_le_bytes()); // disk start
            hdr[36..38].copy_from_slice(&0u16.to_le_bytes()); // internal attrs
            hdr[38..42].copy_from_slice(&entry.external_attr.to_le_bytes());
            hdr[42..46].copy_from_slice(&entry.local_header_offset.to_le_bytes());
            self.file.write_all(&hdr)?;
            self.file.write_all(&entry.name_bytes)?;
            cd_written = cd_written
                .saturating_add(CDH_FIXED_LEN)
                .saturating_add(entry.name_bytes.len() as u64);
        }

        let cd_size = u32::try_from(cd_written).map_err(|_| ZipPackError::TooLarge {
            limit_bytes: self.limits.max_total_bytes,
        })?;
        let entry_count = self.entries.len();
        let entry_count_u16 = u16::try_from(entry_count).map_err(|_| {
            ZipPackError::MaxEntriesExceeded {
                max_entries: self.limits.max_entries,
            }
        })?;

        let mut eocd = [0u8; 22];
        eocd[0..4].copy_from_slice(&SIG_EOCD.to_le_bytes());
        eocd[4..6].copy_from_slice(&0u16.to_le_bytes());
        eocd[6..8].copy_from_slice(&0u16.to_le_bytes());
        eocd[8..10].copy_from_slice(&entry_count_u16.to_le_bytes());
        eocd[10..12].copy_from_slice(&entry_count_u16.to_le_bytes());
        eocd[12..16].copy_from_slice(&cd_size.to_le_bytes());
        eocd[16..20].copy_from_slice(&cd_offset.to_le_bytes());
        eocd[20..22].copy_from_slice(&0u16.to_le_bytes());
        self.file.write_all(&eocd)?;
        self.file.flush()?;

        let total_size = self
            .offset
            .saturating_add(cd_written)
            .saturating_add(EOCD_LEN);
        if total_size > self.limits.max_total_bytes {
            return Err(ZipPackError::TooLarge {
                limit_bytes: self.limits.max_total_bytes,
            });
        }

        // Compute exact final SHA-256 over the finished archive bytes on disk.
        self.file.seek(SeekFrom::Start(0))?;
        let mut hasher = Sha256::new();
        let mut hashed_bytes = 0u64;
        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                return Err(ZipPackError::Cancelled);
            }
            let n = self.file.read(&mut self.io_buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&self.io_buf[..n]);
            hashed_bytes = hashed_bytes.saturating_add(n as u64);
        }
        let sha256: [u8; 32] = hasher.finalize().into();
        // `self.file` is dropped right here before `TempZipGuard` is ever dropped!
        Ok((hashed_bytes, sha256, entry_count))
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_directory(
    dir_path: &Path,
    rel_prefix: &str,
    depth: usize,
    visited_dirs: &mut HashSet<PathBuf>,
    writer: &mut ZipWriterState,
    cancel_flag: &AtomicBool,
) -> Result<(), ZipPackError> {
    if cancel_flag.load(Ordering::Relaxed) {
        return Err(ZipPackError::Cancelled);
    }
    if depth > writer.limits.max_depth {
        return Err(ZipPackError::MaxDepthExceeded {
            max_depth: writer.limits.max_depth,
        });
    }

    let mut children: Vec<fs::DirEntry> = Vec::new();
    for entry in fs::read_dir(dir_path)? {
        children.push(entry?);
    }
    children.sort_by_key(|e| e.file_name());

    for entry in children {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(ZipPackError::Cancelled);
        }
        let child_path = entry.path();
        let meta = match fs::symlink_metadata(&child_path) {
            Ok(m) => m,
            Err(err) => {
                tracing::debug!(%err, path = %child_path.display(), "Skipping unreadable directory entry");
                continue;
            }
        };
        if is_symlink_or_reparse(&meta) {
            tracing::debug!(path = %child_path.display(), "Skipping symlink / NTFS reparse point during ZIP pack");
            continue;
        }
        let Some(name_str) = entry.file_name().to_str().map(str::to_string) else {
            return Err(ZipPackError::InvalidPath("non-UTF-8 directory entry name"));
        };
        let comp = validate_entry_component(&name_str)?;
        let rel_path = format!("{rel_prefix}{comp}");

        if meta.is_dir() {
            if depth + 1 > writer.limits.max_depth {
                return Err(ZipPackError::MaxDepthExceeded {
                    max_depth: writer.limits.max_depth,
                });
            }
            let canon = fs::canonicalize(&child_path).unwrap_or_else(|_| child_path.clone());
            if !visited_dirs.insert(canon) {
                tracing::debug!(path = %child_path.display(), "Skipping cyclic directory reference during ZIP pack");
                continue;
            }
            let dir_entry_name = format!("{rel_path}/");
            writer.write_dir_entry(&dir_entry_name, meta.modified().ok())?;
            walk_directory(
                &child_path,
                &dir_entry_name,
                depth + 1,
                visited_dirs,
                writer,
                cancel_flag,
            )?;
        } else if meta.is_file() {
            writer.write_file_entry(&rel_path, &child_path, &meta, cancel_flag)?;
        }
    }
    Ok(())
}

/// Packs `root_dir` into a standard Store-mode ZIP32 archive in the system temp directory.
///
/// The returned `PackedZip` owns a `TempZipGuard` that automatically deletes the `.swzip.tmp`
/// file when dropped (and any error or cancellation deletes the temporary file immediately).
pub fn pack_directory_to_zip(
    root_dir: &Path,
    limits: ZipPackLimits,
    cancel_flag: &AtomicBool,
) -> Result<PackedZip, ZipPackError> {
    if cancel_flag.load(Ordering::Relaxed) {
        return Err(ZipPackError::Cancelled);
    }
    let root_meta = fs::symlink_metadata(root_dir)?;
    if is_symlink_or_reparse(&root_meta) {
        return Err(ZipPackError::InvalidPath(
            "refusing to pack symlink or NTFS reparse point root",
        ));
    }
    if !root_meta.is_dir() {
        return Err(ZipPackError::InvalidPath("target path is not a directory"));
    }

    let (safe_root, archive_name) = build_safe_root_and_archive_name(root_dir)?;

    // CRITICAL drop order: `temp_guard` is declared BEFORE `writer` (which owns `File`),
    // so on any error path Rust closes `File` first and then `TempZipGuard::drop` unlinks it cleanly!
    let (temp_guard, file) = TempZipGuard::new_temp()?;

    let mut writer = ZipWriterState {
        file,
        offset: 0,
        cd_bytes: 0,
        entries: Vec::new(),
        limits,
        io_buf: vec![0u8; IO_BUF_SIZE],
    };

    let mut visited_dirs = HashSet::new();
    let root_canon = fs::canonicalize(root_dir).unwrap_or_else(|_| root_dir.to_path_buf());
    visited_dirs.insert(root_canon);

    let root_prefix = format!("{safe_root}/");
    writer.write_dir_entry(&root_prefix, root_meta.modified().ok())?;
    walk_directory(
        root_dir,
        &root_prefix,
        0,
        &mut visited_dirs,
        &mut writer,
        cancel_flag,
    )?;

    let (total_size, sha256, entry_count) = writer.finish_and_hash(cancel_flag)?;
    Ok(PackedZip {
        temp_file: temp_guard,
        archive_name,
        total_size,
        sha256,
        entry_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            let id = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "silkwarp_zip_test_{}_{}_{}",
                tag,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("create test dir");
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Minimal structural parser verifying ZIP32 LFH / CD / EOCD / UTF-8 flags / CRC32 / contents.
    fn parse_zip_entries(bytes: &[u8]) -> Vec<(String, u16, u16, u32, Vec<u8>)> {
        assert!(bytes.len() >= 22);
        let eocd_off = bytes.len() - 22;
        assert_eq!(
            u32::from_le_bytes(bytes[eocd_off..eocd_off + 4].try_into().unwrap()),
            SIG_EOCD
        );
        let total_entries = u16::from_le_bytes(bytes[eocd_off + 10..eocd_off + 12].try_into().unwrap()) as usize;
        let cd_size = u32::from_le_bytes(bytes[eocd_off + 12..eocd_off + 16].try_into().unwrap()) as usize;
        let cd_off = u32::from_le_bytes(bytes[eocd_off + 16..eocd_off + 20].try_into().unwrap()) as usize;
        assert_eq!(cd_off + cd_size, eocd_off);

        let mut cur = cd_off;
        let mut out = Vec::with_capacity(total_entries);
        for _ in 0..total_entries {
            assert_eq!(
                u32::from_le_bytes(bytes[cur..cur + 4].try_into().unwrap()),
                SIG_CENTRAL_DIR_HEADER
            );
            let flags = u16::from_le_bytes(bytes[cur + 8..cur + 10].try_into().unwrap());
            let method = u16::from_le_bytes(bytes[cur + 10..cur + 12].try_into().unwrap());
            let crc = u32::from_le_bytes(bytes[cur + 16..cur + 20].try_into().unwrap());
            let comp_sz = u32::from_le_bytes(bytes[cur + 20..cur + 24].try_into().unwrap()) as usize;
            let uncomp_sz = u32::from_le_bytes(bytes[cur + 24..cur + 28].try_into().unwrap()) as usize;
            let nlen = u16::from_le_bytes(bytes[cur + 28..cur + 30].try_into().unwrap()) as usize;
            let lfh_off = u32::from_le_bytes(bytes[cur + 42..cur + 46].try_into().unwrap()) as usize;
            assert_eq!(comp_sz, uncomp_sz);
            let name = std::str::from_utf8(&bytes[cur + 46..cur + 46 + nlen])
                .expect("utf-8 zip entry name")
                .to_string();

            // Cross-check Local File Header matches Central Directory identically
            assert_eq!(
                u32::from_le_bytes(bytes[lfh_off..lfh_off + 4].try_into().unwrap()),
                SIG_LOCAL_FILE_HEADER
            );
            let lfh_flags = u16::from_le_bytes(bytes[lfh_off + 6..lfh_off + 8].try_into().unwrap());
            let lfh_crc = u32::from_le_bytes(bytes[lfh_off + 14..lfh_off + 18].try_into().unwrap());
            let lfh_sz = u32::from_le_bytes(bytes[lfh_off + 18..lfh_off + 22].try_into().unwrap()) as usize;
            let lfh_nlen = u16::from_le_bytes(bytes[lfh_off + 26..lfh_off + 28].try_into().unwrap()) as usize;
            assert_eq!(lfh_flags, flags);
            assert_eq!(lfh_crc, crc);
            assert_eq!(lfh_sz, comp_sz);
            assert_eq!(lfh_nlen, nlen);
            let data_start = lfh_off + 30 + lfh_nlen;
            let data = bytes[data_start..data_start + lfh_sz].to_vec();
            assert_eq!(crc32_bytes(&data), crc);

            out.push((name, flags, method, crc, data));
            cur += 46 + nlen;
        }
        assert_eq!(cur, eocd_off);
        out
    }

    #[test]
    fn ieee_crc32_matches_standard_test_vector() {
        assert_eq!(crc32_bytes(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_bytes(b""), 0x0000_0000);
    }

    #[test]
    fn packs_utf8_chinese_nested_and_empty_dirs_and_cleans_temp_on_drop() {
        let td = TestDir::new("utf8");
        let root = td.path().join("项目资料_测试");
        let empty_sub = root.join("空文件夹");
        let nested_sub = root.join("子目录").join("二级");
        fs::create_dir_all(&empty_sub).unwrap();
        fs::create_dir_all(&nested_sub).unwrap();
        fs::write(root.join("说明.txt"), "SilkWarp 中文文件夹打包测试!".as_bytes()).unwrap();
        let bin_payload: Vec<u8> = (0..150_000u32).map(|i| ((i * 29 + 7) & 0xFF) as u8).collect();
        fs::write(nested_sub.join("二进制数据.bin"), &bin_payload).unwrap();

        let cancel = AtomicBool::new(false);
        let temp_path;
        {
            let packed = pack_directory_to_zip(&root, ZipPackLimits::default(), &cancel)
                .expect("pack utf-8 dir");
            assert_eq!(packed.archive_name, "项目资料_测试.zip");
            assert_eq!(packed.entry_count, 6);
            temp_path = packed.temp_file.path().to_path_buf();
            assert!(temp_path.exists());

            let raw = fs::read(&temp_path).unwrap();
            assert_eq!(raw.len() as u64, packed.total_size);
            let expected_sha: [u8; 32] = Sha256::digest(&raw).into();
            assert_eq!(packed.sha256, expected_sha);

            let entries = parse_zip_entries(&raw);
            assert_eq!(entries.len(), 6);
            for (_, flags, method, _, _) in &entries {
                assert_eq!(*flags & ZIP_FLAG_UTF8, ZIP_FLAG_UTF8);
                assert_eq!(*method, ZIP_METHOD_STORE);
            }
            let names: Vec<&str> = entries.iter().map(|e| e.0.as_str()).collect();
            assert!(names.contains(&"项目资料_测试/"));
            assert!(names.contains(&"项目资料_测试/空文件夹/"));
            assert!(names.contains(&"项目资料_测试/说明.txt"));
            assert!(names.contains(&"项目资料_测试/子目录/二级/二进制数据.bin"));

            let bin_entry = entries
                .iter()
                .find(|e| e.0 == "项目资料_测试/子目录/二级/二进制数据.bin")
                .unwrap();
            assert_eq!(bin_entry.4, bin_payload);
        }

        // RAII TempZipGuard must unlink `.swzip.tmp` cleanly upon drop.
        assert!(!temp_path.exists());
    }

    #[test]
    fn enforces_size_depth_entry_limits_and_cancellation() {
        let td = TestDir::new("limits");

        // 1. Size ceiling rejection (also checks default constant is 512 MiB)
        assert_eq!(MAX_ZIP_BYTES, 512 * 1024 * 1024);
        let big_dir = td.path().join("big");
        fs::create_dir_all(&big_dir).unwrap();
        fs::write(big_dir.join("data.bin"), vec![0xAAu8; 4096]).unwrap();
        let small_limit = ZipPackLimits {
            max_total_bytes: 2048,
            ..Default::default()
        };
        let err = pack_directory_to_zip(&big_dir, small_limit, &AtomicBool::new(false))
            .expect_err("must reject archive exceeding max_total_bytes");
        assert!(matches!(err, ZipPackError::TooLarge { .. }));

        // 2. Depth > max_depth rejection (strictly enforced at default 32 and custom depth)
        let depth_root = td.path().join("deep");
        let mut cur = depth_root.clone();
        for i in 0..34 {
            cur = cur.join(format!("d{i}"));
        }
        fs::create_dir_all(&cur).unwrap();
        let depth_err =
            pack_directory_to_zip(&depth_root, ZipPackLimits::default(), &AtomicBool::new(false))
                .expect_err("depth > 32 must be rejected");
        assert!(matches!(
            depth_err,
            ZipPackError::MaxDepthExceeded { max_depth: 32 }
        ));

        // 3. Entry count limit
        let many_dir = td.path().join("many");
        fs::create_dir_all(&many_dir).unwrap();
        for i in 0..5 {
            fs::write(many_dir.join(format!("f{i}.txt")), b"x").unwrap();
        }
        let ent_err = pack_directory_to_zip(
            &many_dir,
            ZipPackLimits {
                max_entries: 3,
                ..Default::default()
            },
            &AtomicBool::new(false),
        )
        .expect_err("must reject excess entries");
        assert!(matches!(ent_err, ZipPackError::MaxEntriesExceeded { .. }));

        // 4. Cancellation flag aborts immediately
        let cancel_err =
            pack_directory_to_zip(&big_dir, ZipPackLimits::default(), &AtomicBool::new(true))
                .expect_err("must abort when cancelled");
        assert!(matches!(cancel_err, ZipPackError::Cancelled));

        // 5. Path component validator blocks traversal / separators / NUL
        assert!(validate_entry_component("..").is_err());
        assert!(validate_entry_component(".").is_err());
        assert!(validate_entry_component("a/b").is_err());
        assert!(validate_entry_component("a\\b").is_err());
        assert!(validate_entry_component("a\0b").is_err());
        assert_eq!(validate_entry_component("正常.txt").unwrap(), "正常.txt");
    }

    #[test]
    fn skips_symlink_or_reparse_cycle_without_infinite_recursion() {
        let td = TestDir::new("symlink");
        let root = td.path().join("cycle_root");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("ok.txt"), b"safe").unwrap();

        let link_path = sub.join("loop_back");
        let created_link = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&root, &link_path).is_ok()
            }
            #[cfg(windows)]
            {
                // Try NTFS directory symlink first; if unprivileged without Developer Mode,
                // create an NTFS directory junction via `cmd /c mklink /J` (requires zero admin!).
                std::os::windows::fs::symlink_dir(&root, &link_path).is_ok()
                    || std::process::Command::new("cmd")
                        .args(["/C", "mklink", "/J"])
                        .arg(&link_path)
                        .arg(&root)
                        .output()
                        .map(|o| o.status.success())
                        .unwrap_or(false)
            }
        };

        let packed = pack_directory_to_zip(&root, ZipPackLimits::default(), &AtomicBool::new(false))
            .expect("directory containing cyclic symlink/junction must pack cleanly by skipping link");
        let raw = fs::read(packed.temp_file.path()).unwrap();
        let entries = parse_zip_entries(&raw);
        let names: Vec<&str> = entries.iter().map(|e| e.0.as_str()).collect();
        assert!(names.contains(&"cycle_root/sub/ok.txt"));
        if created_link {
            assert!(
                !names.iter().any(|n| n.contains("loop_back")),
                "cyclic symlink/junction must be skipped, got: {names:?}"
            );
            // Remove junction cleanly before TempDir teardown.
            let _ = fs::remove_dir(&link_path).or_else(|_| fs::remove_file(&link_path));
        }
    }

    #[test]
    fn temp_zip_guard_creates_unpredictable_unique_files_with_create_new_and_cleans_on_drop() {
        let td = TestDir::new("rand_tmp");
        let (p1, p2);
        {
            let (g1, f1) = TempZipGuard::create_temp_in(td.path()).expect("create first temp zip");
            let (g2, f2) = TempZipGuard::create_temp_in(td.path()).expect("create second temp zip");
            p1 = g1.path().to_path_buf();
            p2 = g2.path().to_path_buf();
            assert_ne!(p1, p2, "consecutive temp zip paths must be distinct");
            assert!(p1.exists() && p2.exists());

            // Verify 32-hex-char CSPRNG nonce suffix is present before `.swzip.tmp`.
            let name1 = p1.file_name().unwrap().to_str().unwrap();
            assert!(name1.starts_with("silkwarp_pack_"));
            assert!(name1.ends_with(".swzip.tmp"));
            let stem = name1.trim_end_matches(".swzip.tmp");
            let nonce_part = stem.rsplit('_').next().unwrap();
            assert_eq!(nonce_part.len(), 32);
            assert!(nonce_part.chars().all(|c| c.is_ascii_hexdigit()));

            // Verify `create_new(true)` refuses to overwrite an already-created path.
            let dup = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&p1);
            assert_eq!(
                dup.unwrap_err().kind(),
                std::io::ErrorKind::AlreadyExists
            );

            // Drop OS file handles BEFORE guards drop (Windows unlink invariant).
            drop(f1);
            drop(f2);
        }
        assert!(!p1.exists(), "TempZipGuard must remove first temp file on drop");
        assert!(!p2.exists(), "TempZipGuard must remove second temp file on drop");
    }
}
