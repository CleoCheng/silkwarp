//! Low-latency Windows WASAPI Loopback capture, render playback, and host mute control.
#![allow(unknown_lints, clippy::chunks_exact_to_as_chunks)]
//!
//! Captures system desktop audio in 48 kHz 16-bit stereo shared loopback mode
//! (`AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`),
//! compresses 10ms frames via packet-loss-resilient IMA-ADPCM (~390 kbps, <0.02ms CPU),
//! and plays them on the client through a low-latency WASAPI render buffer.

#[cfg(windows)]
mod win_impl {
    use anyhow::{Context, Result};
    use std::collections::BTreeMap;
    use sw_proto::audio::{
        decode_ima_adpcm, encode_ima_adpcm, AudioCodec, AudioFramePacket, DEFAULT_CHANNELS,
        DEFAULT_SAMPLE_RATE,
    };
    use windows::Win32::{
        Media::Audio::{
            eConsole, eRender, Endpoints::IAudioEndpointVolume, IAudioCaptureClient,
            IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX, WAVE_FORMAT_PCM,
        },
        System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED},
    };

    const FRAME_SAMPLES: usize = 480; // 10 ms @ 48 kHz

    fn build_pcm_48k_stereo_format() -> WAVEFORMATEX {
        let channels = u16::from(DEFAULT_CHANNELS);
        let bits_per_sample = 16u16;
        let block_align = channels * (bits_per_sample / 8);
        WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: channels,
            nSamplesPerSec: DEFAULT_SAMPLE_RATE,
            nAvgBytesPerSec: DEFAULT_SAMPLE_RATE * u32::from(block_align),
            nBlockAlign: block_align,
            wBitsPerSample: bits_per_sample,
            cbSize: 0,
        }
    }

    /// Reads or updates the default Windows audio render endpoint's master mute flag.
    pub fn get_host_master_mute() -> Result<bool> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let vol: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)?;
            Ok(vol.GetMute()?.as_bool())
        }
    }

    pub fn set_host_master_mute(muted: bool) -> Result<()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let vol: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)?;
            vol.SetMute(muted, std::ptr::null())?;
            Ok(())
        }
    }

    /// Captures desktop playback audio via WASAPI loopback and emits 10ms IMA-ADPCM packets
    /// with automatic silence suppression (DTX) to save ~380 kbps on idle/weak links.
    pub struct WasapiLoopbackCapture {
        audio_client: IAudioClient,
        capture_client: IAudioCaptureClient,
        pending_pcm: Vec<i16>,
        seq: u32,
        silent_frames_streak: u32,
    }

    // SAFETY: Driven exclusively from its dedicated host capture thread.
    unsafe impl Send for WasapiLoopbackCapture {}

    impl WasapiLoopbackCapture {
        pub fn new() -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .context("create MMDeviceEnumerator")?;
                let device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .context("GetDefaultAudioEndpoint(eRender) failed")?;
                let audio_client: IAudioClient = device
                    .Activate(CLSCTX_ALL, None)
                    .context("activate WASAPI IAudioClient")?;

                let fmt = build_pcm_48k_stereo_format();
                let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                // 30 ms buffer duration in 100-ns units
                audio_client
                    .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 300_000, 0, &fmt, None)
                    .context("WASAPI loopback Initialize failed")?;

                let capture_client: IAudioCaptureClient = audio_client
                    .GetService()
                    .context("GetService<IAudioCaptureClient> failed")?;
                audio_client.Start().context("WASAPI loopback Start failed")?;

                Ok(Self {
                    audio_client,
                    capture_client,
                    pending_pcm: Vec::with_capacity(FRAME_SAMPLES * 4),
                    seq: 1,
                    silent_frames_streak: 0,
                })
            }
        }

        /// Drains all available WASAPI loopback packets into 10ms encoded `AudioFramePacket`s.
        pub fn poll_packets(&mut self) -> Result<Vec<AudioFramePacket>> {
            let mut out = Vec::new();
            unsafe {
                loop {
                    let pkt_len = self.capture_client.GetNextPacketSize().unwrap_or(0);
                    if pkt_len == 0 {
                        break;
                    }
                    let mut data_ptr = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    self.capture_client.GetBuffer(
                        &mut data_ptr,
                        &mut frames,
                        &mut flags,
                        None,
                        None,
                    )?;
                    let sample_count = (frames as usize) * usize::from(DEFAULT_CHANNELS);
                    if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                        self.pending_pcm
                            .resize(self.pending_pcm.len() + sample_count, 0);
                    } else {
                        let slice = std::slice::from_raw_parts(data_ptr.cast::<i16>(), sample_count);
                        self.pending_pcm.extend_from_slice(slice);
                    }
                    let _ = self.capture_client.ReleaseBuffer(frames);
                }
            }

            let chunk_samples = FRAME_SAMPLES * usize::from(DEFAULT_CHANNELS);
            while self.pending_pcm.len() >= chunk_samples {
                let pcm: Vec<i16> = self.pending_pcm.drain(..chunk_samples).collect();
                let is_silent = pcm.iter().all(|&s| s.unsigned_abs() <= 4);
                if is_silent {
                    self.silent_frames_streak = self.silent_frames_streak.saturating_add(1);
                    // After 100ms of pure digital silence, suppress redundant 390 kbps zero frames
                    // (emit 1 gentle keepalive frame every 250ms; snap back in 0ms on first audio!).
                    if self.silent_frames_streak > 10 && !self.silent_frames_streak.is_multiple_of(25) {
                        continue;
                    }
                } else {
                    self.silent_frames_streak = 0;
                }
                let payload = encode_ima_adpcm(&pcm, DEFAULT_CHANNELS);
                let seq = self.seq;
                self.seq = self.seq.wrapping_add(1);
                out.push(AudioFramePacket {
                    seq,
                    sample_rate: DEFAULT_SAMPLE_RATE,
                    channels: DEFAULT_CHANNELS,
                    codec: AudioCodec::ImaAdpcm,
                    samples_per_channel: FRAME_SAMPLES as u16,
                    payload,
                });
            }
            Ok(out)
        }
    }

    impl Drop for WasapiLoopbackCapture {
        fn drop(&mut self) {
            unsafe {
                let _ = self.audio_client.Stop();
            }
        }
    }

    /// Low-latency WASAPI render playback sink with compact 3-packet sequence reorder protection.
    pub struct WasapiAudioPlayer {
        audio_client: IAudioClient,
        render_client: IAudioRenderClient,
        buffer_frames: u32,
        next_expected_seq: Option<u32>,
        reorder_buf: BTreeMap<u32, AudioFramePacket>,
    }

    unsafe impl Send for WasapiAudioPlayer {}

    impl WasapiAudioPlayer {
        pub fn new() -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
                let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let fmt = build_pcm_48k_stereo_format();
                let flags =
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                // 40 ms shared playback buffer for glitch-free low-latency playback
                audio_client
                    .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 400_000, 0, &fmt, None)
                    .context("WASAPI render Initialize failed")?;
                let buffer_frames = audio_client.GetBufferSize()?;
                let render_client: IAudioRenderClient = audio_client.GetService()?;
                audio_client.Start()?;
                Ok(Self {
                    audio_client,
                    render_client,
                    buffer_frames,
                    next_expected_seq: None,
                    reorder_buf: BTreeMap::new(),
                })
            }
        }

        pub fn play_packet(&mut self, pkt: &AudioFramePacket) -> Result<()> {
            match self.next_expected_seq {
                None => {
                    self.write_packet_to_wasapi(pkt)?;
                    self.next_expected_seq = Some(pkt.seq.wrapping_add(1));
                    return Ok(());
                }
                Some(expected) => {
                    let diff = pkt.seq.wrapping_sub(expected) as i32;
                    if diff < 0 {
                        // Duplicate or stale packet already skipped past.
                        return Ok(());
                    }
                    if diff == 0 {
                        self.write_packet_to_wasapi(pkt)?;
                        self.next_expected_seq = Some(expected.wrapping_add(1));
                    } else if diff <= 3 {
                        // Minor UDP reordering: hold briefly (max 3 packets / 30ms) so in-order playback avoids clicks.
                        self.reorder_buf.insert(pkt.seq, pkt.clone());
                    } else {
                        // Large jump (e.g. DTX resume or burst drop): drain any buffered frames and resync immediately.
                        let pending: Vec<AudioFramePacket> =
                            std::mem::take(&mut self.reorder_buf).into_values().collect();
                        for p in &pending {
                            self.write_packet_to_wasapi(p)?;
                        }
                        self.write_packet_to_wasapi(pkt)?;
                        self.next_expected_seq = Some(pkt.seq.wrapping_add(1));
                        return Ok(());
                    }
                }
            }

            // Drain any contiguous packets that are now ready in sequence.
            while let Some(expected) = self.next_expected_seq {
                if let Some(next_pkt) = self.reorder_buf.remove(&expected) {
                    self.write_packet_to_wasapi(&next_pkt)?;
                    self.next_expected_seq = Some(expected.wrapping_add(1));
                } else {
                    break;
                }
            }
            // Bound reorder queue to <= 2 buffered frames (~20ms) so audio latency never grows.
            while self.reorder_buf.len() > 2 {
                if let Some((&oldest_seq, _)) = self.reorder_buf.iter().next() {
                    if let Some(p) = self.reorder_buf.remove(&oldest_seq) {
                        self.write_packet_to_wasapi(&p)?;
                        self.next_expected_seq = Some(oldest_seq.wrapping_add(1));
                    }
                } else {
                    break;
                }
            }
            Ok(())
        }

        fn write_packet_to_wasapi(&mut self, pkt: &AudioFramePacket) -> Result<()> {
            let pcm = match pkt.codec {
                AudioCodec::ImaAdpcm => {
                    decode_ima_adpcm(&pkt.payload, pkt.channels, pkt.samples_per_channel)?
                }
                AudioCodec::Pcm16 => pkt
                    .payload
                    .chunks_exact(2)
                    .map(|c| i16::from_le_bytes([c[0], c[1]]))
                    .collect(),
                AudioCodec::Opus => return Ok(()),
            };
            let frames = (pcm.len() / usize::from(pkt.channels.max(1))) as u32;
            if frames == 0 {
                return Ok(());
            }
            unsafe {
                let padding = self.audio_client.GetCurrentPadding().unwrap_or(0);
                let avail = self.buffer_frames.saturating_sub(padding);
                if avail < frames {
                    // Drop oldest/overflow packet instead of building audio latency queue.
                    return Ok(());
                }
                let ptr = self.render_client.GetBuffer(frames)?;
                if !ptr.is_null() {
                    if pkt.channels == DEFAULT_CHANNELS {
                        std::ptr::copy_nonoverlapping(pcm.as_ptr(), ptr.cast::<i16>(), pcm.len());
                    } else {
                        // Mono upmix to stereo
                        let dst = std::slice::from_raw_parts_mut(
                            ptr.cast::<i16>(),
                            (frames as usize) * 2,
                        );
                        for (i, &s) in pcm.iter().take(frames as usize).enumerate() {
                            dst[i * 2] = s;
                            dst[i * 2 + 1] = s;
                        }
                    }
                }
                let _ = self.render_client.ReleaseBuffer(frames, 0);
            }
            Ok(())
        }
    }

    impl Drop for WasapiAudioPlayer {
        fn drop(&mut self) {
            unsafe {
                let _ = self.audio_client.Stop();
            }
        }
    }
}

#[cfg(windows)]
pub use win_impl::{
    get_host_master_mute, set_host_master_mute, WasapiAudioPlayer, WasapiLoopbackCapture,
};

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn wasapi_mute_query_does_not_panic() {
        // On machines with an active audio endpoint this returns Ok(bool);
        // headless CI without audio hardware returns Err gracefully without panicking.
        let _ = get_host_master_mute();
    }
}
