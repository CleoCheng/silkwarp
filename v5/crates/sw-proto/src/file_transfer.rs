//! End-to-end encrypted chunked file transfer protocol over SilkWarp v5 UDP sessions.
//!
//! Designed to work identically across Direct LAN, Public P2P, and Zero-Knowledge Public Relay
//! without requiring any extra TCP ports or firewall rules:
//! - Sender sends `Offer` (metadata + full SHA-256 + sanitized basename) and paces `Chunk` packets
//!   in a small sliding window so video/input latency is never impacted.
//! - Receiver buffers slightly out-of-order chunks, writes sequentially to a `.swpart` file,
//!   replies with cumulative `Ack` packets, verifies exact SHA-256 on completion, and atomically
//!   renames into a non-overwriting file on the remote Desktop.

use crate::ProtoError;

/// Payload size per UDP file chunk (fits safely inside a single 1360B MTU datagram after AEAD + headers).
pub const FILE_CHUNK_SIZE: u16 = 1024;
/// Hard safety ceiling (512 MiB) per drag-and-drop file transfer to guard disk & memory.
pub const MAX_FILE_TRANSFER_BYTES: u64 = 512 * 1024 * 1024;
/// High-bit namespace separator for full-duplex bidirectional file transfer IDs:
/// - `Client -> Host`: bit 31 = `0` (`0x0000_0001..=0x7FFF_FFFF`)
/// - `Host -> Client`: bit 31 = `1` (`0x8000_0001..=0xFFFF_FFFF`)
/// - `0x8000_0000` (`TRANSFER_ID_HOST_BIT`) is reserved for host-side non-transfer status acks
///   (such as `NoClipboardFiles` or `RejectTooLarge`).
pub const TRANSFER_ID_HOST_BIT: u32 = 0x8000_0000;

const TAG_OFFER: u8 = 1;
const TAG_CHUNK: u8 = 2;
const TAG_ACK: u8 = 3;
const TAG_CANCEL: u8 = 4;

/// Direction of a `PacketKind::FileTransfer` stream, encoded in bit 31 of `transfer_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    ClientToHost,
    HostToClient,
}

impl TransferDirection {
    #[inline]
    pub const fn is_host_originated(transfer_id: u32) -> bool {
        (transfer_id & TRANSFER_ID_HOST_BIT) != 0
    }

    #[inline]
    pub const fn from_transfer_id(transfer_id: u32) -> Self {
        if Self::is_host_originated(transfer_id) {
            Self::HostToClient
        } else {
            Self::ClientToHost
        }
    }

    /// Tags a local sequence number into this direction's non-zero transfer ID namespace
    /// (guaranteeing `0` and `TRANSFER_ID_HOST_BIT` are never emitted as active transfer IDs).
    #[inline]
    pub const fn tag_transfer_id(self, seq: u32) -> u32 {
        let masked = seq & !TRANSFER_ID_HOST_BIT;
        let non_zero = if masked == 0 { 1 } else { masked };
        match self {
            Self::ClientToHost => non_zero,
            Self::HostToClient => non_zero | TRANSFER_ID_HOST_BIT,
        }
    }
}

/// Returns `true` if `transfer_id` belongs to the `Host -> Client` namespace (bit 31 set).
#[inline]
pub const fn is_host_originated(transfer_id: u32) -> bool {
    TransferDirection::is_host_originated(transfer_id)
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTransferStatus {
    Accept = 1,
    Progress = 2,
    Complete = 3,
    RejectTooLarge = 4,
    RejectHashMismatch = 5,
    RejectIoError = 6,
    Cancelled = 7,
    /// Host replied to `PullClipboardFiles` indicating no files/folders are on the remote clipboard.
    NoClipboardFiles = 8,
}

impl FileTransferStatus {
    pub fn from_u8(v: u8) -> Result<Self, ProtoError> {
        match v {
            1 => Ok(Self::Accept),
            2 => Ok(Self::Progress),
            3 => Ok(Self::Complete),
            4 => Ok(Self::RejectTooLarge),
            5 => Ok(Self::RejectHashMismatch),
            6 => Ok(Self::RejectIoError),
            7 => Ok(Self::Cancelled),
            8 => Ok(Self::NoClipboardFiles),
            _ => Err(ProtoError::Corrupted("invalid file transfer status")),
        }
    }
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    // Windows resolves DOS device names even with extensions (`CON.txt`, `nul.tar.gz`)
    // or trailing spaces before the first dot (`CON .txt`).
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ');
    if stem.is_empty() || stem.len() > 4 || !stem.is_ascii() {
        return false;
    }
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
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

/// Strictly sanitizes a remote filename to a safe basename (blocks path traversal, Windows illegal
/// chars, and reserved Windows DOS device names).
pub fn sanitize_file_name(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if base.is_empty() || base == "." || base == ".." {
        return None;
    }
    let mut cleaned = String::with_capacity(base.len().min(180));
    for ch in base.chars() {
        if ch.is_control() {
            continue;
        }
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim_matches(|c: char| c == ' ' || c == '.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    // Bound UTF-8 byte length to 180 bytes on a valid char boundary.
    let mut out = trimmed.to_string();
    if out.len() > 180 {
        let mut cut = 180;
        while cut > 0 && !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out = out.trim_end_matches([' ', '.']).to_string();
    }
    if out.is_empty() {
        return None;
    }
    if is_windows_reserved_device_name(&out) {
        out.insert(0, '_');
        if out.len() > 180 {
            let mut cut = 180;
            while cut > 0 && !out.is_char_boundary(cut) {
                cut -= 1;
            }
            out.truncate(cut);
            out = out.trim_end_matches([' ', '.']).to_string();
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileTransferPacket {
    Offer {
        transfer_id: u32,
        total_size: u64,
        chunk_size: u16,
        total_chunks: u32,
        sha256: [u8; 32],
        file_name: String,
    },
    Chunk {
        transfer_id: u32,
        chunk_idx: u32,
        data: Vec<u8>,
    },
    Ack {
        transfer_id: u32,
        next_expected_chunk: u32,
        status: FileTransferStatus,
    },
    Cancel {
        transfer_id: u32,
    },
}

impl FileTransferPacket {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::Offer {
                transfer_id,
                total_size,
                chunk_size,
                total_chunks,
                sha256,
                file_name,
            } => {
                out.push(TAG_OFFER);
                out.extend_from_slice(&transfer_id.to_le_bytes());
                out.extend_from_slice(&total_size.to_le_bytes());
                out.extend_from_slice(&chunk_size.to_le_bytes());
                out.extend_from_slice(&total_chunks.to_le_bytes());
                out.extend_from_slice(sha256);
                let name_bytes = file_name.as_bytes();
                let nlen = name_bytes.len().min(240) as u16;
                out.extend_from_slice(&nlen.to_le_bytes());
                out.extend_from_slice(&name_bytes[..usize::from(nlen)]);
            }
            Self::Chunk {
                transfer_id,
                chunk_idx,
                data,
            } => {
                out.push(TAG_CHUNK);
                out.extend_from_slice(&transfer_id.to_le_bytes());
                out.extend_from_slice(&chunk_idx.to_le_bytes());
                let dlen = data.len().min(u16::MAX as usize) as u16;
                out.extend_from_slice(&dlen.to_le_bytes());
                out.extend_from_slice(&data[..usize::from(dlen)]);
            }
            Self::Ack {
                transfer_id,
                next_expected_chunk,
                status,
            } => {
                out.push(TAG_ACK);
                out.extend_from_slice(&transfer_id.to_le_bytes());
                out.extend_from_slice(&next_expected_chunk.to_le_bytes());
                out.push(*status as u8);
            }
            Self::Cancel { transfer_id } => {
                out.push(TAG_CANCEL);
                out.extend_from_slice(&transfer_id.to_le_bytes());
            }
        }
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.is_empty() {
            return Err(ProtoError::TooShort(0));
        }
        match buf[0] {
            TAG_OFFER => {
                if buf.len() < 1 + 4 + 8 + 2 + 4 + 32 + 2 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                let transfer_id = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
                let total_size = u64::from_le_bytes([
                    buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11], buf[12],
                ]);
                let chunk_size = u16::from_le_bytes([buf[13], buf[14]]);
                let total_chunks = u32::from_le_bytes([buf[15], buf[16], buf[17], buf[18]]);
                let mut sha256 = [0u8; 32];
                sha256.copy_from_slice(&buf[19..51]);
                let nlen = usize::from(u16::from_le_bytes([buf[51], buf[52]]));
                if buf.len() < 53 + nlen {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                let raw_name = std::str::from_utf8(&buf[53..53 + nlen])
                    .map_err(|_| ProtoError::Corrupted("invalid utf-8 file name"))?;
                let file_name = sanitize_file_name(raw_name)
                    .ok_or(ProtoError::Corrupted("unsafe or empty file name"))?;
                if chunk_size == 0 || chunk_size > 4096 {
                    return Err(ProtoError::Corrupted("invalid file chunk size"));
                }
                Ok(Self::Offer {
                    transfer_id,
                    total_size,
                    chunk_size,
                    total_chunks,
                    sha256,
                    file_name,
                })
            }
            TAG_CHUNK => {
                if buf.len() < 11 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                let transfer_id = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
                let chunk_idx = u32::from_le_bytes([buf[5], buf[6], buf[7], buf[8]]);
                let dlen = usize::from(u16::from_le_bytes([buf[9], buf[10]]));
                if buf.len() < 11 + dlen {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::Chunk {
                    transfer_id,
                    chunk_idx,
                    data: buf[11..11 + dlen].to_vec(),
                })
            }
            TAG_ACK => {
                if buf.len() < 10 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                let transfer_id = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
                let next_expected_chunk = u32::from_le_bytes([buf[5], buf[6], buf[7], buf[8]]);
                let status = FileTransferStatus::from_u8(buf[9])?;
                Ok(Self::Ack {
                    transfer_id,
                    next_expected_chunk,
                    status,
                })
            }
            TAG_CANCEL => {
                if buf.len() < 5 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                let transfer_id = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
                Ok(Self::Cancel { transfer_id })
            }
            _ => Err(ProtoError::Corrupted("unknown file transfer packet tag")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_file_name_blocks_path_traversal_and_illegal_chars() {
        assert_eq!(sanitize_file_name("../../Windows/System32/evil.exe"), Some("evil.exe".into()));
        assert_eq!(sanitize_file_name("C:\\Users\\demo\\报告:2026*.pdf"), Some("报告_2026_.pdf".into()));
        assert_eq!(sanitize_file_name(".."), None);
        assert_eq!(sanitize_file_name("   ...  "), None);
    }

    #[test]
    fn sanitize_file_name_prefixes_windows_reserved_device_names() {
        for reserved in [
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ] {
            assert_eq!(
                sanitize_file_name(reserved),
                Some(format!("_{reserved}")),
                "reserved name {reserved} must be prefixed"
            );
            let lower_ext = format!("{}.txt", reserved.to_ascii_lowercase());
            assert_eq!(
                sanitize_file_name(&lower_ext),
                Some(format!("_{lower_ext}")),
                "lowercase reserved stem {lower_ext} must be prefixed"
            );
        }

        // Mixed-case, multi-dot, path-prefixed, and trailing-space-before-dot variants
        assert_eq!(sanitize_file_name("Nul.tar.gz"), Some("_Nul.tar.gz".into()));
        assert_eq!(sanitize_file_name("C:\\temp\\Con.log"), Some("_Con.log".into()));
        assert_eq!(sanitize_file_name("CON .txt"), Some("_CON .txt".into()));
        assert_eq!(sanitize_file_name("...aux..."), Some("_aux".into()));

        // Similar non-reserved names must remain untouched
        assert_eq!(sanitize_file_name("COM0.txt"), Some("COM0.txt".into()));
        assert_eq!(sanitize_file_name("LPT0"), Some("LPT0".into()));
        assert_eq!(sanitize_file_name("COM10.bin"), Some("COM10.bin".into()));
        assert_eq!(sanitize_file_name("console.log"), Some("console.log".into()));
        assert_eq!(sanitize_file_name("null.json"), Some("null.json".into()));
        assert_eq!(sanitize_file_name("_CON.txt"), Some("_CON.txt".into()));
    }

    #[test]
    fn file_transfer_packets_round_trip_cleanly() {
        let mut buf = Vec::new();
        let offer = FileTransferPacket::Offer {
            transfer_id: 42,
            total_size: 4096,
            chunk_size: FILE_CHUNK_SIZE,
            total_chunks: 4,
            sha256: [0xAB; 32],
            file_name: "测试文档.docx".into(),
        };
        offer.encode(&mut buf);
        assert_eq!(FileTransferPacket::decode(&buf).unwrap(), offer);

        buf.clear();
        let chunk = FileTransferPacket::Chunk {
            transfer_id: 42,
            chunk_idx: 3,
            data: vec![1, 2, 3, 4, 5],
        };
        chunk.encode(&mut buf);
        assert_eq!(FileTransferPacket::decode(&buf).unwrap(), chunk);

        buf.clear();
        let ack = FileTransferPacket::Ack {
            transfer_id: 42,
            next_expected_chunk: 4,
            status: FileTransferStatus::Complete,
        };
        ack.encode(&mut buf);
        assert_eq!(FileTransferPacket::decode(&buf).unwrap(), ack);

        buf.clear();
        let cancel = FileTransferPacket::Cancel { transfer_id: 42 };
        cancel.encode(&mut buf);
        assert_eq!(FileTransferPacket::decode(&buf).unwrap(), cancel);
    }

    #[test]
    fn transfer_direction_isolates_duplex_namespaces_and_round_trips_no_clipboard_files() {
        assert_eq!(TRANSFER_ID_HOST_BIT, 0x8000_0000);
        assert_eq!(
            TransferDirection::ClientToHost.tag_transfer_id(0),
            0x0000_0001
        );
        assert_eq!(
            TransferDirection::ClientToHost.tag_transfer_id(42),
            0x0000_002A
        );
        assert_eq!(
            TransferDirection::ClientToHost.tag_transfer_id(0x8000_0005),
            0x0000_0005
        );
        assert_eq!(
            TransferDirection::HostToClient.tag_transfer_id(0),
            0x8000_0001
        );
        assert_eq!(
            TransferDirection::HostToClient.tag_transfer_id(42),
            0x8000_002A
        );
        assert_eq!(
            TransferDirection::HostToClient.tag_transfer_id(u32::MAX),
            u32::MAX
        );

        assert!(!is_host_originated(1));
        assert!(!is_host_originated(0x7FFF_FFFF));
        assert!(is_host_originated(TRANSFER_ID_HOST_BIT));
        assert!(is_host_originated(0x8000_0001));
        assert_eq!(
            TransferDirection::from_transfer_id(7),
            TransferDirection::ClientToHost
        );
        assert_eq!(
            TransferDirection::from_transfer_id(0x8000_0007),
            TransferDirection::HostToClient
        );

        let mut buf = Vec::new();
        let empty_clip_ack = FileTransferPacket::Ack {
            transfer_id: TRANSFER_ID_HOST_BIT,
            next_expected_chunk: 0,
            status: FileTransferStatus::NoClipboardFiles,
        };
        empty_clip_ack.encode(&mut buf);
        assert_eq!(FileTransferPacket::decode(&buf).unwrap(), empty_clip_ack);
        assert_eq!(
            FileTransferStatus::from_u8(8),
            Ok(FileTransferStatus::NoClipboardFiles)
        );
        assert!(FileTransferStatus::from_u8(9).is_err());
    }
}
