//! SilkWarp v5 binary wire protocol, independent cursor channel, adaptive FEC,
//! and real-time GCC-inspired Adaptive Bitrate (ABR) congestion control.
//!
//! Pure Rust with zero OS dependencies so every subsystem compiles and unit-tests
//! identically across Windows, macOS, Linux, and mobile targets.

pub mod abr;
pub mod audio;
pub mod auth;
pub mod clipboard_image;
pub mod cursor;
pub mod fec;
pub mod file_transfer;
pub mod relay;

use thiserror::Error;

/// 4-byte protocol magic `"SW5P"`.
pub const WIRE_MAGIC: [u8; 4] = *b"SW5P";
pub const PROTOCOL_VERSION: u8 = 1;
/// Fixed 20-byte packet header size.
pub const WIRE_HEADER_LEN: usize = 20;
/// Safe default payload size per video shard (fits cleanly under 1360B Mesh / 1472B LAN MTU after AEAD + headers).
pub const DEFAULT_MAX_SHARD_PAYLOAD: usize = 1140;
/// Minimum negotiated/configured streaming frame rate.
pub const MIN_TARGET_FPS: u16 = 30;
/// Maximum negotiated/configured streaming frame rate (supports 60 / 120 / 144 Hz high-refresh monitors).
pub const MAX_TARGET_FPS: u16 = 144;

/// Clamps any target FPS value into the valid SilkWarp v5 streaming range `30..=144`.
pub fn clamp_target_fps(fps: u16) -> u16 {
    fps.clamp(MIN_TARGET_FPS, MAX_TARGET_FPS)
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtoError {
    #[error("packet too short: got {0} bytes")]
    TooShort(usize),
    #[error("invalid protocol magic")]
    BadMagic,
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),
    #[error("unknown packet kind: {0}")]
    UnknownKind(u8),
    #[error("corrupted payload: {0}")]
    Corrupted(&'static str),
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}

impl VideoCodec {
    pub fn from_u8(v: u8) -> Result<Self, ProtoError> {
        match v {
            1 => Ok(Self::H264),
            2 => Ok(Self::Hevc),
            3 => Ok(Self::Av1),
            _ => Err(ProtoError::Corrupted("invalid video codec")),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketKind {
    HandshakeHello = 1,
    HandshakeAck = 2,
    VideoShard = 10,
    /// Selective shard retransmission request (Client -> Host) for 1-RTT packet-loss healing without waiting for an IDR.
    Nack = 11,
    AudioFrame = 15,
    /// Bidirectional client-to-host microphone voice frame (48kHz mono IMA-ADPCM + DTX silence suppression).
    MicAudioFrame = 16,
    CursorShape = 20,
    CursorState = 21,
    InputEvent = 30,
    TouchEvent = 31,
    ControlReconfig = 40,
    FeedbackReport = 41,
    DisplayList = 42,
    ClipboardText = 43,
    SystemAction = 44,
    /// End-to-end encrypted drag-and-drop file transfer (`Offer`/`Chunk`/`Ack`/`Cancel`).
    FileTransfer = 45,
    /// Fragmented SHA-256-verified bidirectional clipboard PNG image sync (`<= 4 MiB`).
    ClipboardImage = 46,
    Ping = 50,
    Pong = 51,
    Disconnect = 52,
}

impl PacketKind {
    pub fn from_u8(v: u8) -> Result<Self, ProtoError> {
        match v {
            1 => Ok(Self::HandshakeHello),
            2 => Ok(Self::HandshakeAck),
            10 => Ok(Self::VideoShard),
            11 => Ok(Self::Nack),
            15 => Ok(Self::AudioFrame),
            16 => Ok(Self::MicAudioFrame),
            20 => Ok(Self::CursorShape),
            21 => Ok(Self::CursorState),
            30 => Ok(Self::InputEvent),
            31 => Ok(Self::TouchEvent),
            40 => Ok(Self::ControlReconfig),
            41 => Ok(Self::FeedbackReport),
            42 => Ok(Self::DisplayList),
            43 => Ok(Self::ClipboardText),
            44 => Ok(Self::SystemAction),
            45 => Ok(Self::FileTransfer),
            46 => Ok(Self::ClipboardImage),
            50 => Ok(Self::Ping),
            51 => Ok(Self::Pong),
            52 => Ok(Self::Disconnect),
            other => Err(ProtoError::UnknownKind(other)),
        }
    }
}

/// Bitflags carried on `VideoShard` / `VideoFrameMeta`.
pub mod frame_flags {
    pub const KEYFRAME: u16 = 1 << 0;
    pub const YUV444: u16 = 1 << 1;
    /// Indicates cursor was cleanly excluded from the video texture (rendered via independent cursor channel).
    pub const CURSOR_SEPARATED: u16 = 1 << 2;
    pub const IS_PARITY_SHARD: u16 = 1 << 3;
    /// Host is actively encoding below native resolution due to network ARS.
    pub const ARS_SCALED: u16 = 1 << 4;
    /// Host is capturing via Tier-3 GDI fallback (not zero-copy DXGI/WGC).
    pub const CAPTURE_GDI_FALLBACK: u16 = 1 << 5;
    /// Host is applying a user-requested manual GPU-scale resolution override.
    pub const MANUAL_GPU_SCALED: u16 = 1 << 6;
    /// Host has an active physical-screen privacy curtain (`WDA_EXCLUDEFROMCAPTURE`).
    pub const PRIVACY_CURTAIN_ACTIVE: u16 = 1 << 7;
    /// Host is capturing via Tier-2 WGC zero-copy GPU capture.
    pub const CAPTURE_WGC_GPU: u16 = 1 << 8;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireHeader {
    pub version: u8,
    pub kind: PacketKind,
    pub flags: u16,
    pub seq: u32,
    pub timestamp_us: u64,
}

impl WireHeader {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&WIRE_MAGIC);
        out.push(self.version);
        out.push(self.kind as u8);
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.timestamp_us.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8]), ProtoError> {
        if buf.len() < WIRE_HEADER_LEN {
            return Err(ProtoError::TooShort(buf.len()));
        }
        if buf[0..4] != WIRE_MAGIC {
            return Err(ProtoError::BadMagic);
        }
        let version = buf[4];
        if version != PROTOCOL_VERSION {
            return Err(ProtoError::UnsupportedVersion(version));
        }
        let kind = PacketKind::from_u8(buf[5])?;
        let flags = u16::from_le_bytes([buf[6], buf[7]]);
        let seq = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let timestamp_us = u64::from_le_bytes([
            buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18], buf[19],
        ]);
        Ok((
            Self {
                version,
                kind,
                flags,
                seq,
                timestamp_us,
            },
            &buf[WIRE_HEADER_LEN..],
        ))
    }
}

/// Capability bitflags packed into `HandshakePayload` byte offset 59
/// (preserves exact 60B / 92B wire length and PSK `auth_tag` offset `60..92`).
pub mod handshake_flags {
    /// Bit 0: Client/Host supports independent hardware cursor channel (legacy 0x01).
    pub const INDEPENDENT_CURSOR: u8 = 1 << 0;
    /// Bit 1: Client requests / Host grants YUV 4:4:4 lossless chroma streaming.
    pub const PREFER_YUV444: u8 = 1 << 1;
}

/// Handshake payload exchanged over plaintext UDP before AEAD session keys activate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakePayload {
    pub ephemeral_pubkey: [u8; 32],
    pub session_nonce: [u8; 16],
    pub preferred_codec: VideoCodec,
    pub max_width: u16,
    pub max_height: u16,
    pub target_fps: u16,
    pub target_bitrate_kbps: u32,
    pub supports_independent_cursor: bool,
    /// Client requests / Host grants YUV 4:4:4 chroma streaming (packed in offset 59 bit 1).
    pub prefer_yuv444: bool,
    /// Optional 32-byte HMAC-SHA256 PSK authentication tag appended at offset `60..92`.
    pub auth_tag: Option<[u8; 32]>,
}

impl HandshakePayload {
    pub const ENCODED_LEN: usize = 32 + 16 + 1 + 2 + 2 + 2 + 4 + 1;
    pub const AUTH_ENCODED_LEN: usize = Self::ENCODED_LEN + auth::HANDSHAKE_AUTH_TAG_LEN;

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.ephemeral_pubkey);
        out.extend_from_slice(&self.session_nonce);
        out.push(self.preferred_codec as u8);
        out.extend_from_slice(&self.max_width.to_le_bytes());
        out.extend_from_slice(&self.max_height.to_le_bytes());
        out.extend_from_slice(&self.target_fps.to_le_bytes());
        out.extend_from_slice(&self.target_bitrate_kbps.to_le_bytes());
        let mut cap_flags = 0u8;
        if self.supports_independent_cursor {
            cap_flags |= handshake_flags::INDEPENDENT_CURSOR;
        }
        if self.prefer_yuv444 {
            cap_flags |= handshake_flags::PREFER_YUV444;
        }
        out.push(cap_flags);
        if let Some(tag) = &self.auth_tag {
            out.extend_from_slice(tag);
        }
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < Self::ENCODED_LEN {
            return Err(ProtoError::TooShort(buf.len()));
        }
        let mut ephemeral_pubkey = [0u8; 32];
        ephemeral_pubkey.copy_from_slice(&buf[0..32]);
        let mut session_nonce = [0u8; 16];
        session_nonce.copy_from_slice(&buf[32..48]);
        let preferred_codec = VideoCodec::from_u8(buf[48])?;
        let max_width = u16::from_le_bytes([buf[49], buf[50]]);
        let max_height = u16::from_le_bytes([buf[51], buf[52]]);
        let target_fps = u16::from_le_bytes([buf[53], buf[54]]);
        let target_bitrate_kbps = u32::from_le_bytes([buf[55], buf[56], buf[57], buf[58]]);
        let cap_flags = buf[59];
        let supports_independent_cursor = (cap_flags & handshake_flags::INDEPENDENT_CURSOR) != 0;
        let prefer_yuv444 = (cap_flags & handshake_flags::PREFER_YUV444) != 0;
        let auth_tag = if buf.len() == Self::ENCODED_LEN {
            None
        } else if buf.len() >= Self::AUTH_ENCODED_LEN {
            let mut tag = [0u8; 32];
            tag.copy_from_slice(&buf[Self::ENCODED_LEN..Self::AUTH_ENCODED_LEN]);
            Some(tag)
        } else {
            return Err(ProtoError::Corrupted("truncated handshake auth tag"));
        };
        Ok(Self {
            ephemeral_pubkey,
            session_nonce,
            preferred_codec,
            max_width,
            max_height,
            target_fps,
            target_bitrate_kbps,
            supports_independent_cursor,
            prefer_yuv444,
            auth_tag,
        })
    }
}

/// Metadata header placed inside every `VideoShard` packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoShardHeader {
    pub frame_id: u32,
    pub shard_idx: u16,
    pub data_shards: u16,
    pub parity_shards: u16,
    pub codec: VideoCodec,
    pub frame_flags: u16,
    pub width: u16,
    pub height: u16,
    pub original_frame_len: u32,
    pub capture_ts_us: u64,
}

impl VideoShardHeader {
    pub const ENCODED_LEN: usize = 29;

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.frame_id.to_le_bytes());
        out.extend_from_slice(&self.shard_idx.to_le_bytes());
        out.extend_from_slice(&self.data_shards.to_le_bytes());
        out.extend_from_slice(&self.parity_shards.to_le_bytes());
        out.push(self.codec as u8);
        out.extend_from_slice(&self.frame_flags.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.original_frame_len.to_le_bytes());
        out.extend_from_slice(&self.capture_ts_us.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8]), ProtoError> {
        if buf.len() < Self::ENCODED_LEN {
            return Err(ProtoError::TooShort(buf.len()));
        }
        let frame_id = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let shard_idx = u16::from_le_bytes([buf[4], buf[5]]);
        let data_shards = u16::from_le_bytes([buf[6], buf[7]]);
        let parity_shards = u16::from_le_bytes([buf[8], buf[9]]);
        let codec = VideoCodec::from_u8(buf[10])?;
        let frame_flags = u16::from_le_bytes([buf[11], buf[12]]);
        let width = u16::from_le_bytes([buf[13], buf[14]]);
        let height = u16::from_le_bytes([buf[15], buf[16]]);
        let original_frame_len = u32::from_le_bytes([buf[17], buf[18], buf[19], buf[20]]);
        let capture_ts_us = u64::from_le_bytes([
            buf[21], buf[22], buf[23], buf[24], buf[25], buf[26], buf[27], buf[28],
        ]);
        if data_shards == 0 || shard_idx >= data_shards.saturating_add(parity_shards) {
            return Err(ProtoError::Corrupted("invalid shard bounds"));
        }
        Ok((
            Self {
                frame_id,
                shard_idx,
                data_shards,
                parity_shards,
                codec,
                frame_flags,
                width,
                height,
                original_frame_len,
                capture_ts_us,
            },
            &buf[Self::ENCODED_LEN..],
        ))
    }
}

/// Parsed remote display resolution instruction carried inside [`ControlReconfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionRequest {
    /// Leave remote display resolution unchanged (`(0, 0)` or any invalid/out-of-range value).
    Unchanged,
    /// Restore the remote host's pre-session original display resolution (`(0xFFFF, 0xFFFF)`).
    RestoreOriginal,
    /// Switch the remote host's active display to `width x height` (`640..=7680` x `480..=4320`).
    Set { width: u16, height: u16 },
}

/// Parsed per-session ARS policy instruction carried inside [`ControlReconfig`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArsModeRequest {
    /// Keep the remote host's current ARS configuration unchanged (`0` or any unknown value).
    Unchanged = 0,
    /// Allow automatic network ARS (still subject to the host's `--no-ars` flag).
    AutoArs = 1,
    /// Clarity-first native lock: pin 100% native resolution, disabling automatic ARS downscaling.
    ClarityLockNative = 2,
}

/// Parsed per-session chroma subsampling request carried inside [`ControlReconfig`] byte 15.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromaModeRequest {
    Unchanged = 0,
    Yuv420 = 1,
    Yuv444 = 2,
}

/// Live no-restart stream reconfiguration message (Client -> Host).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlReconfig {
    /// New target video bitrate in kbps (`0` = unchanged).
    pub target_bitrate_kbps: u32,
    /// New target frame rate (`0` = unchanged).
    pub target_fps: u16,
    /// Request an immediate IDR keyframe (PLI).
    pub force_keyframe: bool,
    /// Request re-transmission of the active cursor bitmap.
    pub request_cursor_shape: bool,
    /// Optional monitor switch (`0xFF` = unchanged, `0..N` = target output index).
    pub monitor_index: u8,
    /// Audio mute control (`0` = unchanged, `1` = unmute stream, `2` = mute host speakers).
    pub host_mute_mode: u8,
    /// Optional target remote display width (`0` = unchanged, `0xFFFF` = restore original).
    pub target_width: u16,
    /// Optional target remote display height (`0` = unchanged, `0xFFFF` = restore original).
    pub target_height: u16,
    /// Optional ARS mode override (`0` = unchanged, `1` = auto ARS, `2` = clarity-lock native 100%).
    pub ars_mode: u8,
    /// Optional chroma mode override (`0` = unchanged, `1` = YUV 4:2:0, `2` = YUV 4:4:4).
    pub chroma_mode: u8,
}

impl Default for ControlReconfig {
    fn default() -> Self {
        Self {
            target_bitrate_kbps: 0,
            target_fps: 0,
            force_keyframe: false,
            request_cursor_shape: false,
            monitor_index: 0xFF,
            host_mute_mode: 0,
            target_width: 0,
            target_height: 0,
            ars_mode: 0,
            chroma_mode: 0,
        }
    }
}

impl ControlReconfig {
    pub const BASE_ENCODED_LEN: usize = 10;
    pub const RESOLUTION_ENCODED_LEN: usize = 14;
    pub const ARS_ENCODED_LEN: usize = 15;
    pub const ENCODED_LEN: usize = 16;
    pub const RESOLUTION_UNCHANGED: (u16, u16) = (0, 0);
    pub const RESOLUTION_RESTORE_ORIGINAL: (u16, u16) = (u16::MAX, u16::MAX);
    pub const MIN_TARGET_WIDTH: u16 = 640;
    pub const MIN_TARGET_HEIGHT: u16 = 480;
    pub const MAX_TARGET_WIDTH: u16 = 7680;
    pub const MAX_TARGET_HEIGHT: u16 = 4320;

    pub fn resolution_request(&self) -> ResolutionRequest {
        match (self.target_width, self.target_height) {
            (0, 0) => ResolutionRequest::Unchanged,
            (u16::MAX, u16::MAX) => ResolutionRequest::RestoreOriginal,
            (w, h)
                if (Self::MIN_TARGET_WIDTH..=Self::MAX_TARGET_WIDTH).contains(&w)
                    && (Self::MIN_TARGET_HEIGHT..=Self::MAX_TARGET_HEIGHT).contains(&h) =>
            {
                ResolutionRequest::Set {
                    width: w,
                    height: h,
                }
            }
            // Safely ignore half-zero (e.g. (1920, 0)) or out-of-range dimensions.
            _ => ResolutionRequest::Unchanged,
        }
    }

    pub fn ars_mode_request(&self) -> ArsModeRequest {
        match self.ars_mode {
            1 => ArsModeRequest::AutoArs,
            2 => ArsModeRequest::ClarityLockNative,
            _ => ArsModeRequest::Unchanged,
        }
    }

    pub fn chroma_mode_request(&self) -> ChromaModeRequest {
        match self.chroma_mode {
            1 => ChromaModeRequest::Yuv420,
            2 => ChromaModeRequest::Yuv444,
            _ => ChromaModeRequest::Unchanged,
        }
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.target_bitrate_kbps.to_le_bytes());
        out.extend_from_slice(&self.target_fps.to_le_bytes());
        out.push(u8::from(self.force_keyframe));
        out.push(u8::from(self.request_cursor_shape));
        out.push(self.monitor_index);
        out.push(self.host_mute_mode);
        out.extend_from_slice(&self.target_width.to_le_bytes());
        out.extend_from_slice(&self.target_height.to_le_bytes());
        out.push(self.ars_mode);
        out.push(self.chroma_mode);
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < 8 {
            return Err(ProtoError::TooShort(buf.len()));
        }
        let (target_width, target_height) = if buf.len() >= Self::RESOLUTION_ENCODED_LEN {
            (
                u16::from_le_bytes([buf[10], buf[11]]),
                u16::from_le_bytes([buf[12], buf[13]]),
            )
        } else {
            Self::RESOLUTION_UNCHANGED
        };
        Ok(Self {
            target_bitrate_kbps: u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
            target_fps: u16::from_le_bytes([buf[4], buf[5]]),
            force_keyframe: buf[6] != 0,
            request_cursor_shape: buf[7] != 0,
            monitor_index: buf.get(8).copied().unwrap_or(0xFF),
            host_mute_mode: buf.get(9).copied().unwrap_or(0),
            target_width,
            target_height,
            ars_mode: buf.get(14).copied().unwrap_or(0),
            chroma_mode: buf.get(15).copied().unwrap_or(0),
        })
    }
}

/// Host monitor descriptor shared for live multi-monitor switching across Win/macOS/Android/HarmonyOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    pub index: u8,
    pub width: u16,
    pub height: u16,
    pub refresh_hz: u16,
    pub primary: bool,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayListPacket {
    pub active_index: u8,
    pub displays: Vec<DisplayInfo>,
}

impl DisplayListPacket {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.active_index);
        out.push(self.displays.len().min(32) as u8);
        for d in self.displays.iter().take(32) {
            out.push(d.index);
            out.extend_from_slice(&d.width.to_le_bytes());
            out.extend_from_slice(&d.height.to_le_bytes());
            out.extend_from_slice(&d.refresh_hz.to_le_bytes());
            out.push(u8::from(d.primary));
            let name_bytes = d.name.as_bytes();
            let nlen = name_bytes.len().min(64);
            out.push(nlen as u8);
            out.extend_from_slice(&name_bytes[..nlen]);
        }
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < 2 {
            return Err(ProtoError::TooShort(buf.len()));
        }
        let active_index = buf[0];
        let count = usize::from(buf[1]);
        let mut off = 2usize;
        let mut displays = Vec::with_capacity(count);
        for _ in 0..count {
            if off + 9 > buf.len() {
                return Err(ProtoError::TooShort(buf.len()));
            }
            let index = buf[off];
            let width = u16::from_le_bytes([buf[off + 1], buf[off + 2]]);
            let height = u16::from_le_bytes([buf[off + 3], buf[off + 4]]);
            let refresh_hz = u16::from_le_bytes([buf[off + 5], buf[off + 6]]);
            let primary = buf[off + 7] != 0;
            let nlen = usize::from(buf[off + 8]);
            off += 9;
            if off + nlen > buf.len() {
                return Err(ProtoError::TooShort(buf.len()));
            }
            let name = String::from_utf8_lossy(&buf[off..off + nlen]).into_owned();
            off += nlen;
            displays.push(DisplayInfo {
                index,
                width,
                height,
                refresh_hz,
                primary,
                name,
            });
        }
        Ok(Self {
            active_index,
            displays,
        })
    }
}

/// Multi-touch / mobile gesture event for Android & HarmonyOS NEXT touchscreens.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhase {
    Down = 1,
    Move = 2,
    Up = 3,
    Cancel = 4,
}

impl TouchPhase {
    pub fn from_u8(v: u8) -> Result<Self, ProtoError> {
        match v {
            1 => Ok(Self::Down),
            2 => Ok(Self::Move),
            3 => Ok(Self::Up),
            4 => Ok(Self::Cancel),
            _ => Err(ProtoError::Corrupted("invalid touch phase")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchEvent {
    pub pointer_id: u8,
    pub phase: TouchPhase,
    /// Normalized coordinates `0..=65535` across the remote display.
    pub x: u16,
    pub y: u16,
    /// Normalized contact pressure `0..=65535` (supports stylus / tablet pen).
    pub pressure: u16,
}

impl TouchEvent {
    pub const ENCODED_LEN: usize = 8;

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.pointer_id);
        out.push(self.phase as u8);
        out.extend_from_slice(&self.x.to_le_bytes());
        out.extend_from_slice(&self.y.to_le_bytes());
        out.extend_from_slice(&self.pressure.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < Self::ENCODED_LEN {
            return Err(ProtoError::TooShort(buf.len()));
        }
        Ok(Self {
            pointer_id: buf[0],
            phase: TouchPhase::from_u8(buf[1])?,
            x: u16::from_le_bytes([buf[2], buf[3]]),
            y: u16::from_le_bytes([buf[4], buf[5]]),
            pressure: u16::from_le_bytes([buf[6], buf[7]]),
        })
    }
}

/// Cross-platform remote system action sent from any Win/macOS/Android/HarmonyOS client.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteSystemAction {
    LockScreen = 1,
    ShowDesktop = 2,
    TaskManager = 3,
    CtrlAltDel = 4,
    ToggleHostMute = 5,
    SwitchNextMonitor = 6,
    AltTab = 7,
    OpenExplorer = 8,
    /// Request remote host to push its clipboard `CF_HDROP` files/folders back to the client.
    PullClipboardFiles = 9,
    /// Toggle host physical-screen privacy curtain (`WDA_EXCLUDEFROMCAPTURE`).
    TogglePrivacyCurtain = 10,
    /// Idempotently enable host physical-screen privacy curtain.
    EnablePrivacyCurtain = 11,
    /// Idempotently disable host physical-screen privacy curtain.
    DisablePrivacyCurtain = 12,
}

impl RemoteSystemAction {
    pub fn from_u8(v: u8) -> Result<Self, ProtoError> {
        match v {
            1 => Ok(Self::LockScreen),
            2 => Ok(Self::ShowDesktop),
            3 => Ok(Self::TaskManager),
            4 => Ok(Self::CtrlAltDel),
            5 => Ok(Self::ToggleHostMute),
            6 => Ok(Self::SwitchNextMonitor),
            7 => Ok(Self::AltTab),
            8 => Ok(Self::OpenExplorer),
            9 => Ok(Self::PullClipboardFiles),
            10 => Ok(Self::TogglePrivacyCurtain),
            11 => Ok(Self::EnablePrivacyCurtain),
            12 => Ok(Self::DisablePrivacyCurtain),
            _ => Err(ProtoError::Corrupted("unknown system action")),
        }
    }
}

/// Bidirectional UTF-8 clipboard sync message (bounded to 48 KiB per UDP message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardTextPacket {
    pub seq: u32,
    pub text: String,
}

impl ClipboardTextPacket {
    pub const MAX_BYTES: usize = 48 * 1024;

    pub fn encode(&self, out: &mut Vec<u8>) {
        let bytes = self.text.as_bytes();
        let len = bytes.len().min(Self::MAX_BYTES);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&(len as u32).to_le_bytes());
        out.extend_from_slice(&bytes[..len]);
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < 8 {
            return Err(ProtoError::TooShort(buf.len()));
        }
        let seq = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let len = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
        if len > Self::MAX_BYTES || buf.len() < 8 + len {
            return Err(ProtoError::Corrupted("invalid clipboard payload length"));
        }
        let text = String::from_utf8_lossy(&buf[8..8 + len]).into_owned();
        Ok(Self { seq, text })
    }
}

/// Periodic receiver telemetry driving the host's real-time GCC-ABR controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedbackReport {
    /// Highest frame ID fully decoded by the client.
    pub acked_frame_id: u32,
    /// Estimated RTT in microseconds.
    pub rtt_us: u32,
    /// Smoothed one-way inter-arrival delay gradient in microseconds (signed).
    pub delay_gradient_us: i32,
    /// Packet loss ratio in permille (0..=1000, where 10 = 1.0%).
    pub loss_permille: u16,
    /// Measured client receive throughput in kbps.
    pub rx_bitrate_kbps: u32,
    /// Client requests an immediate IDR keyframe due to unrecoverable frame loss.
    pub request_pli: bool,
}

impl FeedbackReport {
    pub const ENCODED_LEN: usize = 19;

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.acked_frame_id.to_le_bytes());
        out.extend_from_slice(&self.rtt_us.to_le_bytes());
        out.extend_from_slice(&self.delay_gradient_us.to_le_bytes());
        out.extend_from_slice(&self.loss_permille.to_le_bytes());
        out.extend_from_slice(&self.rx_bitrate_kbps.to_le_bytes());
        out.push(u8::from(self.request_pli));
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < Self::ENCODED_LEN {
            return Err(ProtoError::TooShort(buf.len()));
        }
        Ok(Self {
            acked_frame_id: u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
            rtt_us: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            delay_gradient_us: i32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            loss_permille: u16::from_le_bytes([buf[12], buf[13]]),
            rx_bitrate_kbps: u32::from_le_bytes([buf[14], buf[15], buf[16], buf[17]]),
            request_pli: buf[18] != 0,
        })
    }
}

/// Low-latency remote input event (Client -> Host).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// Absolute pointer move normalized to `0..=65535` across the active desktop.
    MouseMoveAbs { x: u16, y: u16 },
    /// Raw relative pointer delta (for 3D / high-refresh gaming).
    MouseMoveRel { dx: i16, dy: i16 },
    /// Mouse button press/release (`0=left, 1=right, 2=middle, 3=x1, 4=x2`).
    MouseButton { button: u8, down: bool },
    /// High-resolution vertical/horizontal mouse wheel ticks.
    MouseWheel { dx: i16, dy: i16 },
    /// Hardware keyboard scancode event.
    Key { scancode: u16, extended: bool, down: bool },
}

impl InputEvent {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match *self {
            Self::MouseMoveAbs { x, y } => {
                out.push(1);
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
            }
            Self::MouseMoveRel { dx, dy } => {
                out.push(2);
                out.extend_from_slice(&dx.to_le_bytes());
                out.extend_from_slice(&dy.to_le_bytes());
            }
            Self::MouseButton { button, down } => {
                out.push(3);
                out.push(button);
                out.push(u8::from(down));
            }
            Self::MouseWheel { dx, dy } => {
                out.push(4);
                out.extend_from_slice(&dx.to_le_bytes());
                out.extend_from_slice(&dy.to_le_bytes());
            }
            Self::Key {
                scancode,
                extended,
                down,
            } => {
                out.push(5);
                out.extend_from_slice(&scancode.to_le_bytes());
                out.push(u8::from(extended));
                out.push(u8::from(down));
            }
        }
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.is_empty() {
            return Err(ProtoError::TooShort(0));
        }
        match buf[0] {
            1 => {
                if buf.len() < 5 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::MouseMoveAbs {
                    x: u16::from_le_bytes([buf[1], buf[2]]),
                    y: u16::from_le_bytes([buf[3], buf[4]]),
                })
            }
            2 => {
                if buf.len() < 5 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::MouseMoveRel {
                    dx: i16::from_le_bytes([buf[1], buf[2]]),
                    dy: i16::from_le_bytes([buf[3], buf[4]]),
                })
            }
            3 => {
                if buf.len() < 3 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::MouseButton {
                    button: buf[1],
                    down: buf[2] != 0,
                })
            }
            4 => {
                if buf.len() < 5 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::MouseWheel {
                    dx: i16::from_le_bytes([buf[1], buf[2]]),
                    dy: i16::from_le_bytes([buf[3], buf[4]]),
                })
            }
            5 => {
                if buf.len() < 5 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::Key {
                    scancode: u16::from_le_bytes([buf[1], buf[2]]),
                    extended: buf[3] != 0,
                    down: buf[4] != 0,
                })
            }
            _ => Err(ProtoError::Corrupted("unknown input event tag")),
        }
    }
}

/// Selective video shard retransmission request (`PacketKind::Nack`, Client -> Host).
/// Allows 1-RTT recovery of lost shards on fluctuating links without forcing a massive IDR keyframe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NackPacket {
    pub frame_id: u32,
    pub missing_shards: Vec<u16>,
}

impl NackPacket {
    pub const MAX_SHARDS_PER_PACKET: usize = 48;

    pub fn encode(&self, out: &mut Vec<u8>) {
        let count = self.missing_shards.len().min(Self::MAX_SHARDS_PER_PACKET);
        out.extend_from_slice(&self.frame_id.to_le_bytes());
        out.extend_from_slice(&(count as u16).to_le_bytes());
        for &idx in self.missing_shards.iter().take(count) {
            out.extend_from_slice(&idx.to_le_bytes());
        }
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < 6 {
            return Err(ProtoError::TooShort(buf.len()));
        }
        let frame_id = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let count = usize::from(u16::from_le_bytes([buf[4], buf[5]]));
        if count == 0 || count > Self::MAX_SHARDS_PER_PACKET || buf.len() < 6 + count * 2 {
            return Err(ProtoError::Corrupted("invalid NACK shard list"));
        }
        let mut missing_shards = Vec::with_capacity(count);
        for i in 0..count {
            let off = 6 + i * 2;
            missing_shards.push(u16::from_le_bytes([buf[off], buf[off + 1]]));
        }
        Ok(Self {
            frame_id,
            missing_shards,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_header_round_trips_and_rejects_bad_magic() {
        let hdr = WireHeader {
            version: PROTOCOL_VERSION,
            kind: PacketKind::VideoShard,
            flags: frame_flags::KEYFRAME | frame_flags::CURSOR_SEPARATED,
            seq: 42,
            timestamp_us: 1_700_000_000_123,
        };
        let mut buf = Vec::new();
        hdr.encode(&mut buf);
        buf.extend_from_slice(b"hello");

        let (decoded, rest) = WireHeader::decode(&buf).expect("valid header");
        assert_eq!(decoded, hdr);
        assert_eq!(rest, b"hello");

        buf[0] = b'X';
        assert_eq!(WireHeader::decode(&buf), Err(ProtoError::BadMagic));
    }

    #[test]
    fn handshake_reconfig_feedback_and_input_round_trip() {
        let hs = HandshakePayload {
            ephemeral_pubkey: [0xAB; 32],
            session_nonce: [0xCD; 16],
            preferred_codec: VideoCodec::Hevc,
            max_width: 2560,
            max_height: 1440,
            target_fps: 144,
            target_bitrate_kbps: 35_000,
            supports_independent_cursor: true,
            prefer_yuv444: false,
            auth_tag: None,
        };
        let mut buf = Vec::new();
        hs.encode(&mut buf);
        assert_eq!(buf.len(), HandshakePayload::ENCODED_LEN);
        assert_eq!(HandshakePayload::decode(&buf).unwrap(), hs);

        // 92-byte authenticated HandshakePayload round-trip + truncated 61..91B rejection
        let hs_auth = HandshakePayload {
            auth_tag: Some([0x7Eu8; 32]),
            ..hs.clone()
        };
        buf.clear();
        hs_auth.encode(&mut buf);
        assert_eq!(buf.len(), HandshakePayload::AUTH_ENCODED_LEN);
        assert_eq!(HandshakePayload::decode(&buf).unwrap(), hs_auth);
        for trunc in (HandshakePayload::ENCODED_LEN + 1)..HandshakePayload::AUTH_ENCODED_LEN {
            assert!(
                HandshakePayload::decode(&buf[..trunc]).is_err(),
                "truncated auth tag length {trunc} must be rejected"
            );
        }

        let rc = ControlReconfig {
            target_bitrate_kbps: 18_500,
            target_fps: 120,
            force_keyframe: true,
            request_cursor_shape: false,
            monitor_index: 1,
            host_mute_mode: 2,
            target_width: 1920,
            target_height: 1080,
            ars_mode: 2,
            chroma_mode: 2,
        };
        buf.clear();
        rc.encode(&mut buf);
        assert_eq!(buf.len(), ControlReconfig::ENCODED_LEN);
        assert_eq!(ControlReconfig::decode(&buf).unwrap(), rc);

        let dl = DisplayListPacket {
            active_index: 0,
            displays: vec![
                DisplayInfo {
                    index: 0,
                    width: 2560,
                    height: 1440,
                    refresh_hz: 144,
                    primary: true,
                    name: "Primary Monitor".into(),
                },
                DisplayInfo {
                    index: 1,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    primary: false,
                    name: "Virtual Display".into(),
                },
            ],
        };
        buf.clear();
        dl.encode(&mut buf);
        assert_eq!(DisplayListPacket::decode(&buf).unwrap(), dl);

        let touch = TouchEvent {
            pointer_id: 1,
            phase: TouchPhase::Move,
            x: 12345,
            y: 54321,
            pressure: 32000,
        };
        buf.clear();
        touch.encode(&mut buf);
        assert_eq!(TouchEvent::decode(&buf).unwrap(), touch);

        let clip = ClipboardTextPacket {
            seq: 7,
            text: "Hello SilkWarp v5 鸿蒙/安卓/macOS!".into(),
        };
        buf.clear();
        clip.encode(&mut buf);
        assert_eq!(ClipboardTextPacket::decode(&buf).unwrap(), clip);

        let nack = NackPacket {
            frame_id: 4096,
            missing_shards: vec![2, 5, 19, 20],
        };
        buf.clear();
        nack.encode(&mut buf);
        assert_eq!(NackPacket::decode(&buf).unwrap(), nack);

        let fb = FeedbackReport {
            acked_frame_id: 998,
            rtt_us: 11_400,
            delay_gradient_us: -1_250,
            loss_permille: 15,
            rx_bitrate_kbps: 24_000,
            request_pli: true,
        };
        buf.clear();
        fb.encode(&mut buf);
        assert_eq!(FeedbackReport::decode(&buf).unwrap(), fb);

        for ev in [
            InputEvent::MouseMoveAbs { x: 32768, y: 16384 },
            InputEvent::MouseMoveRel { dx: -12, dy: 7 },
            InputEvent::MouseButton { button: 0, down: true },
            InputEvent::MouseWheel { dx: 0, dy: 120 },
            InputEvent::Key {
                scancode: 0x1E,
                extended: false,
                down: true,
            },
        ] {
            buf.clear();
            ev.encode(&mut buf);
            assert_eq!(InputEvent::decode(&buf).unwrap(), ev);
        }
    }

    #[test]
    fn remote_system_action_decodes_all_variants_including_pull_clipboard_files() {
        assert_eq!(RemoteSystemAction::from_u8(1), Ok(RemoteSystemAction::LockScreen));
        assert_eq!(RemoteSystemAction::from_u8(4), Ok(RemoteSystemAction::CtrlAltDel));
        assert_eq!(RemoteSystemAction::from_u8(7), Ok(RemoteSystemAction::AltTab));
        assert_eq!(RemoteSystemAction::from_u8(8), Ok(RemoteSystemAction::OpenExplorer));
        assert_eq!(
            RemoteSystemAction::from_u8(9),
            Ok(RemoteSystemAction::PullClipboardFiles)
        );
        assert_eq!(RemoteSystemAction::PullClipboardFiles as u8, 9);
        assert_eq!(
            RemoteSystemAction::from_u8(10),
            Ok(RemoteSystemAction::TogglePrivacyCurtain)
        );
        assert_eq!(
            RemoteSystemAction::from_u8(11),
            Ok(RemoteSystemAction::EnablePrivacyCurtain)
        );
        assert_eq!(
            RemoteSystemAction::from_u8(12),
            Ok(RemoteSystemAction::DisablePrivacyCurtain)
        );
        assert!(RemoteSystemAction::from_u8(0).is_err());
        assert!(RemoteSystemAction::from_u8(13).is_err());
        assert_eq!(PacketKind::from_u8(46), Ok(PacketKind::ClipboardImage));
        assert_eq!(frame_flags::PRIVACY_CURTAIN_ACTIVE, 1 << 7);
        assert_eq!(frame_flags::CAPTURE_WGC_GPU, 1 << 8);
        assert_eq!(clamp_target_fps(15), 30);
        assert_eq!(clamp_target_fps(60), 60);
        assert_eq!(clamp_target_fps(120), 120);
        assert_eq!(clamp_target_fps(144), 144);
        assert_eq!(clamp_target_fps(240), 144);
    }

    #[test]
    fn control_reconfig_14b_round_trip_and_legacy_10b_8b_compat() {
        // 1. 16-byte round-trip with valid resolution
        let set_rc = ControlReconfig {
            target_bitrate_kbps: 20_000,
            target_fps: 60,
            force_keyframe: true,
            request_cursor_shape: false,
            monitor_index: 0xFF,
            host_mute_mode: 0,
            target_width: 1920,
            target_height: 1080,
            ars_mode: 0,
            chroma_mode: 0,
        };
        let mut buf = Vec::new();
        set_rc.encode(&mut buf);
        assert_eq!(buf.len(), ControlReconfig::ENCODED_LEN);
        assert_eq!(ControlReconfig::BASE_ENCODED_LEN, 10);
        let decoded = ControlReconfig::decode(&buf).unwrap();
        assert_eq!(decoded, set_rc);
        assert_eq!(
            decoded.resolution_request(),
            ResolutionRequest::Set {
                width: 1920,
                height: 1080
            }
        );

        // 2. RestoreOriginal sentinel (0xFFFF, 0xFFFF)
        let restore_rc = ControlReconfig {
            target_width: u16::MAX,
            target_height: u16::MAX,
            ..ControlReconfig::default()
        };
        buf.clear();
        restore_rc.encode(&mut buf);
        assert_eq!(buf.len(), ControlReconfig::ENCODED_LEN);
        assert_eq!(
            ControlReconfig::decode(&buf).unwrap().resolution_request(),
            ResolutionRequest::RestoreOriginal
        );

        // 3. Default (0, 0) -> Unchanged
        let def_rc = ControlReconfig::default();
        assert_eq!(def_rc.monitor_index, 0xFF);
        assert_eq!(def_rc.resolution_request(), ResolutionRequest::Unchanged);

        // 4. Legacy 10-byte packet (beta.1..beta.20) decodes cleanly with (0, 0)
        buf.clear();
        set_rc.encode(&mut buf);
        let legacy_10b = ControlReconfig::decode(&buf[..10]).unwrap();
        assert_eq!(legacy_10b.target_bitrate_kbps, 20_000);
        assert_eq!(legacy_10b.target_fps, 60);
        assert!(legacy_10b.force_keyframe);
        assert_eq!(legacy_10b.monitor_index, 0xFF);
        assert_eq!(legacy_10b.target_width, 0);
        assert_eq!(legacy_10b.target_height, 0);
        assert_eq!(legacy_10b.resolution_request(), ResolutionRequest::Unchanged);

        // 5. Legacy 8-byte packet & truncated 12-byte packet also default cleanly to (0, 0)
        let legacy_8b = ControlReconfig::decode(&buf[..8]).unwrap();
        assert_eq!(legacy_8b.monitor_index, 0xFF);
        assert_eq!(legacy_8b.host_mute_mode, 0);
        assert_eq!((legacy_8b.target_width, legacy_8b.target_height), (0, 0));

        let trunc_12b = ControlReconfig::decode(&buf[..12]).unwrap();
        assert_eq!((trunc_12b.target_width, trunc_12b.target_height), (0, 0));
        assert_eq!(ControlReconfig::decode(&buf[..7]), Err(ProtoError::TooShort(7)));

        // 6. Half-zero, below-min, above-max, and half-sentinel values are safely ignored
        for (w, h) in [
            (1920, 0),
            (0, 1080),
            (320, 240),
            (639, 480),
            (640, 479),
            (9999, 5000),
            (7681, 4320),
            (7680, 4321),
            (u16::MAX, 1080),
            (1920, u16::MAX),
        ] {
            let bad = ControlReconfig {
                target_width: w,
                target_height: h,
                ..ControlReconfig::default()
            };
            assert_eq!(
                bad.resolution_request(),
                ResolutionRequest::Unchanged,
                "invalid resolution ({w}, {h}) must map to Unchanged"
            );
        }

        // Exact inclusive bounds accepted
        let min_ok = ControlReconfig {
            target_width: 640,
            target_height: 480,
            ..ControlReconfig::default()
        };
        assert_eq!(
            min_ok.resolution_request(),
            ResolutionRequest::Set {
                width: 640,
                height: 480
            }
        );
        let max_ok = ControlReconfig {
            target_width: 7680,
            target_height: 4320,
            ..ControlReconfig::default()
        };
        assert_eq!(
            max_ok.resolution_request(),
            ResolutionRequest::Set {
                width: 7680,
                height: 4320
            }
        );
    }

    #[test]
    fn control_reconfig_v15_ars_mode_roundtrip_and_legacy_compat() {
        assert_eq!(ControlReconfig::ENCODED_LEN, 16);
        assert_eq!(ControlReconfig::ARS_ENCODED_LEN, 15);
        assert_eq!(ControlReconfig::RESOLUTION_ENCODED_LEN, 14);

        // 1. 16-byte round-trip for ars_mode = 0 / 1 / 2
        for (raw, expected) in [
            (0u8, ArsModeRequest::Unchanged),
            (1u8, ArsModeRequest::AutoArs),
            (2u8, ArsModeRequest::ClarityLockNative),
        ] {
            let rc = ControlReconfig {
                target_bitrate_kbps: 35_000,
                target_fps: 60,
                force_keyframe: true,
                target_width: 3840,
                target_height: 2160,
                ars_mode: raw,
                ..ControlReconfig::default()
            };
            let mut buf = Vec::new();
            rc.encode(&mut buf);
            assert_eq!(buf.len(), ControlReconfig::ENCODED_LEN);
            let dec = ControlReconfig::decode(&buf).expect("16B decode");
            assert_eq!(dec, rc);
            assert_eq!(dec.ars_mode_request(), expected);
            assert_eq!(
                dec.resolution_request(),
                ResolutionRequest::Set {
                    width: 3840,
                    height: 2160
                }
            );
        }

        // 2. Legacy 15-byte (beta.23/24), 14-byte (beta.21/22), 10-byte, and 8-byte packets decode cleanly
        let full = ControlReconfig {
            target_bitrate_kbps: 35_000,
            target_fps: 60,
            force_keyframe: true,
            target_width: 2560,
            target_height: 1440,
            ars_mode: 2,
            chroma_mode: 2,
            ..ControlReconfig::default()
        };
        let mut buf = Vec::new();
        full.encode(&mut buf);

        let leg15 = ControlReconfig::decode(&buf[..15]).expect("legacy 15B decode");
        assert_eq!(leg15.target_width, 2560);
        assert_eq!(leg15.target_height, 1440);
        assert_eq!(leg15.ars_mode, 2);
        assert_eq!(leg15.chroma_mode, 0);
        assert_eq!(leg15.chroma_mode_request(), ChromaModeRequest::Unchanged);

        let leg14 = ControlReconfig::decode(&buf[..14]).expect("legacy 14B decode");
        assert_eq!(leg14.target_width, 2560);
        assert_eq!(leg14.target_height, 1440);
        assert_eq!(leg14.ars_mode, 0);
        assert_eq!(leg14.ars_mode_request(), ArsModeRequest::Unchanged);

        let leg10 = ControlReconfig::decode(&buf[..10]).expect("legacy 10B decode");
        assert_eq!((leg10.target_width, leg10.target_height), (0, 0));
        assert_eq!(leg10.ars_mode, 0);
        assert_eq!(leg10.ars_mode_request(), ArsModeRequest::Unchanged);

        let leg8 = ControlReconfig::decode(&buf[..8]).expect("legacy 8B decode");
        assert_eq!(leg8.ars_mode, 0);
        assert_eq!(leg8.ars_mode_request(), ArsModeRequest::Unchanged);

        // 3. Unknown/invalid ars_mode byte degrades safely to Unchanged
        for bad_mode in [3u8, 42u8, 255u8] {
            let bad = ControlReconfig {
                ars_mode: bad_mode,
                ..ControlReconfig::default()
            };
            assert_eq!(bad.ars_mode_request(), ArsModeRequest::Unchanged);
        }

        // 4. Verify new frame_flags bit positions stay disjoint
        assert_eq!(frame_flags::ARS_SCALED, 1 << 4);
        assert_eq!(frame_flags::CAPTURE_GDI_FALLBACK, 1 << 5);
        assert_eq!(frame_flags::MANUAL_GPU_SCALED, 1 << 6);
    }

    #[test]
    fn handshake_flags_and_control_reconfig_chroma_backward_compat() {
        // 1. HandshakePayload offset 59 bitfield & unchanged 60B / 92B PSK auth_tag layout
        assert_eq!(HandshakePayload::ENCODED_LEN, 60);
        assert_eq!(HandshakePayload::AUTH_ENCODED_LEN, 92);
        assert_eq!(handshake_flags::INDEPENDENT_CURSOR, 0x01);
        assert_eq!(handshake_flags::PREFER_YUV444, 0x02);

        let tag = [0xA5u8; 32];
        for (cursor, yuv444, expected_byte59) in [
            (false, false, 0x00u8),
            (true, false, 0x01u8),
            (false, true, 0x02u8),
            (true, true, 0x03u8),
        ] {
            let hs = HandshakePayload {
                ephemeral_pubkey: [0x11; 32],
                session_nonce: [0x22; 16],
                preferred_codec: VideoCodec::Av1,
                max_width: 3840,
                max_height: 2160,
                target_fps: 144,
                target_bitrate_kbps: 35_000,
                supports_independent_cursor: cursor,
                prefer_yuv444: yuv444,
                auth_tag: Some(tag),
            };
            let mut wire = Vec::new();
            hs.encode(&mut wire);
            assert_eq!(wire.len(), 92);
            assert_eq!(wire[59], expected_byte59);
            assert_eq!(&wire[60..92], &tag);
            let dec = HandshakePayload::decode(&wire).expect("92B decode");
            assert_eq!(dec, hs);

            // Legacy 60B packet without auth_tag
            let dec60 = HandshakePayload::decode(&wire[..60]).expect("60B decode");
            assert_eq!(dec60.supports_independent_cursor, cursor);
            assert_eq!(dec60.prefer_yuv444, yuv444);
            assert_eq!(dec60.auth_tag, None);
        }

        // Legacy client (byte 59 == 0x01) decoded by new host -> cursor=true, prefer_yuv444=false
        // New client (0x03) decoded by legacy host (buf[59] != 0) -> cursor=true
        let legacy_wire_byte59 = 0x01u8;
        assert!((legacy_wire_byte59 & handshake_flags::INDEPENDENT_CURSOR) != 0);
        assert!((legacy_wire_byte59 & handshake_flags::PREFER_YUV444) == 0);
        let new_wire_byte59 = handshake_flags::INDEPENDENT_CURSOR | handshake_flags::PREFER_YUV444;
        assert_eq!(new_wire_byte59, 0x03);

        // 2. ControlReconfig byte 15 chroma_mode round-trip & 8B/10B/14B/15B/16B compat
        for (raw, expected) in [
            (0u8, ChromaModeRequest::Unchanged),
            (1u8, ChromaModeRequest::Yuv420),
            (2u8, ChromaModeRequest::Yuv444),
            (3u8, ChromaModeRequest::Unchanged),
            (255u8, ChromaModeRequest::Unchanged),
        ] {
            let rc = ControlReconfig {
                target_bitrate_kbps: 25_000,
                target_fps: 120,
                force_keyframe: true,
                target_width: 2560,
                target_height: 1440,
                ars_mode: 2,
                chroma_mode: raw,
                ..ControlReconfig::default()
            };
            let mut buf = Vec::new();
            rc.encode(&mut buf);
            assert_eq!(buf.len(), 16);
            assert_eq!(buf[15], raw);
            let dec = ControlReconfig::decode(&buf).expect("16B decode");
            assert_eq!(dec, rc);
            assert_eq!(dec.chroma_mode_request(), expected);

            for legacy_len in [8usize, 10, 14, 15] {
                let leg = ControlReconfig::decode(&buf[..legacy_len]).expect("legacy decode");
                assert_eq!(leg.chroma_mode, 0);
                assert_eq!(leg.chroma_mode_request(), ChromaModeRequest::Unchanged);
            }
        }
    }
}
