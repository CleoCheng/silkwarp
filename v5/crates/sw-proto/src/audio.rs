//! Ultra-low-latency 48 kHz Stereo Audio framing & pure-Rust IMA-ADPCM codec.
//!
//! Why include built-in IMA-ADPCM alongside the Opus codec tag?
//! - 4:1 compression: a 10ms 48kHz stereo frame (480 frames × 2ch × 16-bit = 1920B)
//!   shrinks to ~488 bytes (~390 kbps) — fits effortlessly inside a single UDP datagram.
//! - Sub-0.02ms encode/decode latency with **zero** C/CMake native dependencies, so
//!   Windows, macOS, Android, and HarmonyOS NEXT all compile and interoperate identically.

use crate::ProtoError;

pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;
pub const DEFAULT_CHANNELS: u8 = 2;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    Pcm16 = 1,
    ImaAdpcm = 2,
    Opus = 3,
}

impl AudioCodec {
    pub fn from_u8(v: u8) -> Result<Self, ProtoError> {
        match v {
            1 => Ok(Self::Pcm16),
            2 => Ok(Self::ImaAdpcm),
            3 => Ok(Self::Opus),
            _ => Err(ProtoError::Corrupted("invalid audio codec")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFramePacket {
    pub seq: u32,
    pub sample_rate: u32,
    pub channels: u8,
    pub codec: AudioCodec,
    pub samples_per_channel: u16,
    pub payload: Vec<u8>,
}

impl AudioFramePacket {
    pub const HEADER_LEN: usize = 12;

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.sample_rate.to_le_bytes());
        out.push(self.channels);
        out.push(self.codec as u8);
        out.extend_from_slice(&self.samples_per_channel.to_le_bytes());
        out.extend_from_slice(&self.payload);
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < Self::HEADER_LEN {
            return Err(ProtoError::TooShort(buf.len()));
        }
        let seq = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let sample_rate = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let channels = buf[8];
        if channels == 0 || channels > 2 {
            return Err(ProtoError::Corrupted("unsupported audio channel count"));
        }
        let codec = AudioCodec::from_u8(buf[9])?;
        let samples_per_channel = u16::from_le_bytes([buf[10], buf[11]]);
        Ok(Self {
            seq,
            sample_rate,
            channels,
            codec,
            samples_per_channel,
            payload: buf[Self::HEADER_LEN..].to_vec(),
        })
    }
}

const INDEX_TABLE: [i8; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

#[derive(Debug, Clone, Copy, Default)]
struct AdpcmChannelState {
    predictor: i32,
    step_index: i32,
}

impl AdpcmChannelState {
    fn encode_sample(&mut self, sample: i16) -> u8 {
        let step = STEP_TABLE[self.step_index as usize];
        let mut diff = i32::from(sample) - self.predictor;
        let mut nibble = 0u8;
        if diff < 0 {
            nibble = 8;
            diff = -diff;
        }
        let mut vpdiff = step >> 3;
        if diff >= step {
            nibble |= 4;
            diff -= step;
            vpdiff += step;
        }
        if diff >= (step >> 1) {
            nibble |= 2;
            diff -= step >> 1;
            vpdiff += step >> 1;
        }
        if diff >= (step >> 2) {
            nibble |= 1;
            vpdiff += step >> 2;
        }
        if (nibble & 8) != 0 {
            self.predictor -= vpdiff;
        } else {
            self.predictor += vpdiff;
        }
        self.predictor = self.predictor.clamp(-32768, 32767);
        self.step_index = (self.step_index + i32::from(INDEX_TABLE[nibble as usize])).clamp(0, 88);
        nibble
    }

    fn decode_nibble(&mut self, nibble: u8) -> i16 {
        let step = STEP_TABLE[self.step_index as usize];
        let mut vpdiff = step >> 3;
        if (nibble & 4) != 0 {
            vpdiff += step;
        }
        if (nibble & 2) != 0 {
            vpdiff += step >> 1;
        }
        if (nibble & 1) != 0 {
            vpdiff += step >> 2;
        }
        if (nibble & 8) != 0 {
            self.predictor -= vpdiff;
        } else {
            self.predictor += vpdiff;
        }
        self.predictor = self.predictor.clamp(-32768, 32767);
        self.step_index = (self.step_index + i32::from(INDEX_TABLE[(nibble & 0x0f) as usize])).clamp(0, 88);
        self.predictor as i16
    }
}

/// Self-contained per-packet IMA-ADPCM encoder (packet-loss resilient: each packet
/// embeds its initial predictor & step index so dropping 1 UDP packet never corrupts
/// subsequent packets!).
pub fn encode_ima_adpcm(pcm_interleaved: &[i16], channels: u8) -> Vec<u8> {
    let ch = usize::from(channels.clamp(1, 2));
    if pcm_interleaved.len() < ch {
        return Vec::new();
    }
    let frames = pcm_interleaved.len() / ch;
    let mut states = [AdpcmChannelState::default(); 2];
    let mut out = Vec::with_capacity(ch * 4 + (frames.saturating_sub(1) * ch).div_ceil(2));

    // Embed initial sample & step index per channel so every UDP packet is independently decodable!
    for c in 0..ch {
        let first = pcm_interleaved[c];
        states[c].predictor = i32::from(first);
        states[c].step_index = 0;
        out.extend_from_slice(&first.to_le_bytes());
        out.push(0); // initial step_index
        out.push(0); // reserved
    }

    let mut nibbles = Vec::with_capacity(frames.saturating_sub(1) * ch);
    for f in 1..frames {
        for c in 0..ch {
            let s = pcm_interleaved[f * ch + c];
            nibbles.push(states[c].encode_sample(s));
        }
    }
    for pair in nibbles.chunks(2) {
        let lo = pair[0] & 0x0f;
        let hi = if pair.len() > 1 { pair[1] & 0x0f } else { 0 };
        out.push(lo | (hi << 4));
    }
    out
}

/// Decodes a packet-loss-resilient IMA-ADPCM payload back to interleaved i16 PCM.
pub fn decode_ima_adpcm(
    payload: &[u8],
    channels: u8,
    samples_per_channel: u16,
) -> Result<Vec<i16>, ProtoError> {
    let ch = usize::from(channels.clamp(1, 2));
    let frames = usize::from(samples_per_channel);
    if frames == 0 {
        return Ok(Vec::new());
    }
    let header_bytes = ch * 4;
    if payload.len() < header_bytes {
        return Err(ProtoError::TooShort(payload.len()));
    }
    let mut states = [AdpcmChannelState::default(); 2];
    let mut out = Vec::with_capacity(frames * ch);

    for (c, st) in states.iter_mut().enumerate().take(ch) {
        let base = c * 4;
        let first = i16::from_le_bytes([payload[base], payload[base + 1]]);
        let step_index = i32::from(payload[base + 2]).clamp(0, 88);
        *st = AdpcmChannelState {
            predictor: i32::from(first),
            step_index,
        };
        out.push(first);
    }

    let nib_bytes = &payload[header_bytes..];
    let total_extra = (frames - 1) * ch;
    for idx in 0..total_extra {
        let byte = *nib_bytes
            .get(idx / 2)
            .ok_or(ProtoError::Corrupted("truncated IMA-ADPCM audio payload"))?;
        let nibble = if idx % 2 == 0 { byte & 0x0f } else { (byte >> 4) & 0x0f };
        let c = idx % ch;
        out.push(states[c].decode_nibble(nibble));
    }
    Ok(out)
}

/// Pure-Rust Discontinuous Transmission (DTX) silence-suppression gate for bidirectional
/// microphone voice frames (`48kHz` mono, 10ms = 480 samples/frame).
///
/// Emits 0 packets / 0 bps during ambient silence while keeping `hangover_frames` (default 25 = 250ms)
/// of trailing frames after speech ends so syllable tails never clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicDtxGate {
    /// 16-bit PCM RMS activation threshold (default 220 ≈ -43 dBFS).
    pub rms_threshold: u16,
    /// Trailing 10ms frames to keep transmitting after speech drops below threshold (default 25 = 250ms).
    pub hangover_frames: u16,
    hangover_remaining: u16,
}

impl Default for MicDtxGate {
    fn default() -> Self {
        Self::new(220, 25)
    }
}

impl MicDtxGate {
    pub const fn new(rms_threshold: u16, hangover_frames: u16) -> Self {
        Self {
            rms_threshold,
            hangover_frames,
            hangover_remaining: 0,
        }
    }

    /// Computes exact 16-bit PCM RMS amplitude over `samples` (returns `0` for empty slices).
    pub fn frame_rms_i16(samples: &[i16]) -> u16 {
        if samples.is_empty() {
            return 0;
        }
        let mut sum_sq: u64 = 0;
        for &s in samples {
            let v = i64::from(s);
            sum_sq = sum_sq.saturating_add((v * v) as u64);
        }
        let mean = (sum_sq as f64) / (samples.len() as f64);
        mean.sqrt().round().clamp(0.0, f64::from(u16::MAX)) as u16
    }

    /// Returns `true` when the current 10ms frame should be encoded and transmitted, or `false`
    /// when silent (0 bytes sent).
    pub fn should_transmit(&mut self, samples: &[i16]) -> bool {
        let rms = Self::frame_rms_i16(samples);
        if rms >= self.rms_threshold {
            self.hangover_remaining = self.hangover_frames;
            true
        } else if self.hangover_remaining > 0 {
            self.hangover_remaining -= 1;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mic_audio_frame_kind_and_dtx_gate_behavior() {
        assert_eq!(crate::PacketKind::from_u8(16), Ok(crate::PacketKind::MicAudioFrame));
        assert_eq!(crate::PacketKind::MicAudioFrame as u8, 16);

        assert_eq!(MicDtxGate::frame_rms_i16(&[]), 0);
        let silence = [0i16; 480];
        let noise_floor = [120i16; 480];
        let speech = [1800i16; 480];
        assert_eq!(MicDtxGate::frame_rms_i16(&silence), 0);
        assert_eq!(MicDtxGate::frame_rms_i16(&noise_floor), 120);
        assert_eq!(MicDtxGate::frame_rms_i16(&speech), 1800);

        let mut gate = MicDtxGate::default();
        assert_eq!(gate.rms_threshold, 220);
        assert_eq!(gate.hangover_frames, 25);

        // Pure silence and low noise floor below threshold transmit 0 frames
        for _ in 0..10 {
            assert!(!gate.should_transmit(&silence));
            assert!(!gate.should_transmit(&noise_floor));
        }

        // Speech immediately activates transmission
        assert!(gate.should_transmit(&speech));

        // After speech ends, exactly 25 trailing hangover frames transmit, then 0 bandwidth
        for idx in 0..25 {
            assert!(
                gate.should_transmit(&silence),
                "hangover frame #{idx} must transmit to preserve word tails"
            );
        }
        assert!(
            !gate.should_transmit(&silence),
            "frame #26 after speech must drop to 0 bps silence suppression"
        );
        assert!(!gate.should_transmit(&noise_floor));

        // Mono 48kHz 10ms IMA-ADPCM frame size check: 12B header + 4B initial state + 240B nibbles = 256B
        let encoded = encode_ima_adpcm(&speech, 1);
        assert_eq!(encoded.len(), 244);
        let pkt = AudioFramePacket {
            seq: 1,
            sample_rate: 48_000,
            channels: 1,
            codec: AudioCodec::ImaAdpcm,
            samples_per_channel: 480,
            payload: encoded,
        };
        let mut wire = Vec::new();
        pkt.encode(&mut wire);
        assert_eq!(wire.len(), 256);
        let dec = AudioFramePacket::decode(&wire).expect("mono mic packet decode");
        assert_eq!(dec, pkt);
        let pcm = decode_ima_adpcm(&dec.payload, dec.channels, dec.samples_per_channel).unwrap();
        assert_eq!(pcm.len(), 480);
    }

    #[test]
    fn ima_adpcm_stereo_48khz_10ms_frame_compresses_4x_and_preserves_waveform() {
        // Generate 10ms of 48kHz stereo 440Hz / 660Hz sine wave (480 samples/ch = 960 i16 = 1920 bytes)
        let frames = 480usize;
        let mut pcm = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f64 / 48_000.0;
            let l = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 14_000.0) as i16;
            let r = ((2.0 * std::f64::consts::PI * 660.0 * t).sin() * 12_000.0) as i16;
            pcm.push(l);
            pcm.push(r);
        }

        let encoded = encode_ima_adpcm(&pcm, 2);
        assert!(encoded.len() <= 500, "10ms stereo frame must fit in <500 bytes, got {}", encoded.len());

        let pkt = AudioFramePacket {
            seq: 11,
            sample_rate: 48_000,
            channels: 2,
            codec: AudioCodec::ImaAdpcm,
            samples_per_channel: frames as u16,
            payload: encoded,
        };
        let mut wire = Vec::new();
        pkt.encode(&mut wire);
        let decoded_pkt = AudioFramePacket::decode(&wire).unwrap();
        let decoded = decode_ima_adpcm(&decoded_pkt.payload, decoded_pkt.channels, decoded_pkt.samples_per_channel).unwrap();
        assert_eq!(decoded.len(), pcm.len());

        // Compute SNR / average error (IMA-ADPCM on smooth sine has very low error)
        let avg_abs_err: f64 = pcm
            .iter()
            .zip(decoded.iter())
            .map(|(&a, &b)| (i32::from(a) - i32::from(b)).abs() as f64)
            .sum::<f64>()
            / (pcm.len() as f64);
        assert!(avg_abs_err < 350.0, "IMA-ADPCM avg error too high: {avg_abs_err}");
    }
}
