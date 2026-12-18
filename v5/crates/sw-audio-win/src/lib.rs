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
        decode_ima_adpcm, encode_ima_adpcm, AudioCodec, AudioFramePacket, MicDtxGate,
        DEFAULT_CHANNELS, DEFAULT_SAMPLE_RATE,
    };
    use windows::core::HSTRING;
    use windows::Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Media::Audio::{
            eCapture, eCommunications, eConsole, eRender, Endpoints::IAudioEndpointVolume,
            IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
            MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
            WAVE_FORMAT_PCM,
        },
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
            STGM_READ,
        },
    };

    /// Describes an active Windows WASAPI playback endpoint selectable by the client viewer.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AudioOutputDevice {
        pub id: String,
        pub name: String,
        pub is_default: bool,
    }

    /// Describes an active Windows WASAPI microphone/capture endpoint.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AudioInputDevice {
        pub id: String,
        pub name: String,
        pub is_default: bool,
    }

    /// Enumerates all active Windows audio capture (microphone) endpoints with default placed first.
    pub fn list_audio_input_devices() -> Vec<AudioInputDevice> {
        let mut devices = Vec::new();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return devices;
            };
            let default_id = enumerator
                .GetDefaultAudioEndpoint(eCapture, eCommunications)
                .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                .ok()
                .and_then(|d| read_endpoint_id_and_name(&d))
                .map(|(id, _)| id);
            let Ok(collection) = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
                return devices;
            };
            let count = collection.GetCount().unwrap_or(0);
            for i in 0..count {
                if let Ok(dev) = collection.Item(i) {
                    if let Some((id, name)) = read_endpoint_id_and_name(&dev) {
                        let is_default = default_id.as_deref() == Some(id.as_str());
                        devices.push(AudioInputDevice {
                            id,
                            name,
                            is_default,
                        });
                    }
                }
            }
        }
        devices.sort_by(|a, b| b.is_default.cmp(&a.is_default).then_with(|| a.name.cmp(&b.name)));
        devices
    }

    fn read_endpoint_id_and_name(dev: &IMMDevice) -> Option<(String, String)> {
        unsafe {
            let raw_id = dev.GetId().ok()?;
            let id = raw_id.to_string().ok().unwrap_or_default();
            CoTaskMemFree(Some(raw_id.0.cast()));
            if id.is_empty() {
                return None;
            }
            let name = dev
                .OpenPropertyStore(STGM_READ)
                .ok()
                .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName).ok())
                .map(|pv| pv.to_string())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "音频输出设备".to_string());
            Some((id, name))
        }
    }

    /// Enumerates all active Windows audio render endpoints with default device placed first.
    pub fn list_audio_output_devices() -> Vec<AudioOutputDevice> {
        let mut devices = Vec::new();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return devices;
            };
            let default_id = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .ok()
                .and_then(|d| read_endpoint_id_and_name(&d))
                .map(|(id, _)| id);

            let Ok(collection) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
                return devices;
            };
            let count = collection.GetCount().unwrap_or(0);
            for i in 0..count {
                if let Ok(dev) = collection.Item(i) {
                    if let Some((id, name)) = read_endpoint_id_and_name(&dev) {
                        let is_default = default_id.as_deref() == Some(id.as_str());
                        devices.push(AudioOutputDevice {
                            id,
                            name,
                            is_default,
                        });
                    }
                }
            }
        }
        devices.sort_by_key(|d| !d.is_default);
        devices
    }

    /// Applies integer fixed-point volume scaling (`0..=150%`) with saturation clamping (0ms overhead).
    #[inline]
    pub fn apply_volume_pcm(samples: &mut [i16], volume_percent: u8) {
        let vol = volume_percent.min(150);
        if vol == 100 {
            return;
        }
        if vol == 0 {
            samples.fill(0);
            return;
        }
        let gain = i32::from(vol);
        for s in samples.iter_mut() {
            let scaled = (i32::from(*s) * gain) / 100;
            *s = scaled.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        }
    }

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

    /// Maximum backward sequence distance (`-32..0`) treated as stale/duplicate packet.
    /// Any larger backward jump (`diff < -32`, e.g., peer restarted capture stream and reset `seq`)
    /// clears pending reorder buffers and resyncs playback immediately to avoid multi-second silence.
    const AUDIO_SEQ_DEDUP_WINDOW: i32 = 32;

    /// Pure-Rust audio packet reorder & resync queue shared by [`WasapiAudioPlayer`] and unit tests.
    #[derive(Debug, Default)]
    pub(crate) struct AudioReorderQueue {
        next_expected_seq: Option<u32>,
        reorder_buf: BTreeMap<u32, AudioFramePacket>,
    }

    impl AudioReorderQueue {
        pub(crate) fn push(&mut self, pkt: AudioFramePacket) -> Vec<AudioFramePacket> {
            let mut ready = Vec::new();
            match self.next_expected_seq {
                None => {
                    self.next_expected_seq = Some(pkt.seq.wrapping_add(1));
                    ready.push(pkt);
                    return ready;
                }
                Some(expected) => {
                    let diff = pkt.seq.wrapping_sub(expected) as i32;
                    if diff < -AUDIO_SEQ_DEDUP_WINDOW {
                        // Large backward jump (e.g., sender restarted mic/loopback capture stream):
                        // drop stale buffered frames and resync immediately!
                        self.reorder_buf.clear();
                        self.next_expected_seq = Some(pkt.seq.wrapping_add(1));
                        ready.push(pkt);
                        return ready;
                    }
                    if diff < 0 {
                        // Short-window (-32..0) duplicate or stale reordered packet already skipped past.
                        return ready;
                    }
                    if diff == 0 {
                        ready.push(pkt);
                        self.next_expected_seq = Some(expected.wrapping_add(1));
                    } else if diff <= 3 {
                        // Minor UDP reordering: hold briefly (max 3 packets / 30ms) so in-order playback avoids clicks.
                        self.reorder_buf.insert(pkt.seq, pkt);
                    } else {
                        // Large forward jump (e.g. DTX resume or burst drop): drain any buffered frames and resync immediately.
                        ready.extend(std::mem::take(&mut self.reorder_buf).into_values());
                        self.next_expected_seq = Some(pkt.seq.wrapping_add(1));
                        ready.push(pkt);
                        return ready;
                    }
                }
            }

            // Drain any contiguous packets that are now ready in sequence.
            while let Some(expected) = self.next_expected_seq {
                if let Some(next_pkt) = self.reorder_buf.remove(&expected) {
                    ready.push(next_pkt);
                    self.next_expected_seq = Some(expected.wrapping_add(1));
                } else {
                    break;
                }
            }
            // Bound reorder queue to <= 2 buffered frames (~20ms) so audio latency never grows.
            while self.reorder_buf.len() > 2 {
                if let Some((&oldest_seq, _)) = self.reorder_buf.iter().next() {
                    if let Some(p) = self.reorder_buf.remove(&oldest_seq) {
                        ready.push(p);
                        self.next_expected_seq = Some(oldest_seq.wrapping_add(1));
                    }
                } else {
                    break;
                }
            }
            ready
        }

        #[cfg(test)]
        pub(crate) fn buffered_len(&self) -> usize {
            self.reorder_buf.len()
        }

        #[cfg(test)]
        pub(crate) fn next_expected_seq(&self) -> Option<u32> {
            self.next_expected_seq
        }
    }

    /// Low-latency WASAPI render playback sink with compact 3-packet sequence reorder protection,
    /// live local volume scaling (`0..=150%`), and selectable output endpoint.
    pub struct WasapiAudioPlayer {
        audio_client: IAudioClient,
        render_client: IAudioRenderClient,
        buffer_frames: u32,
        reorder: AudioReorderQueue,
        volume_percent: u8,
        device_id: String,
        device_name: String,
    }

    unsafe impl Send for WasapiAudioPlayer {}

    impl WasapiAudioPlayer {
        pub fn new() -> Result<Self> {
            Self::new_for_device(None, 100)
        }

        fn init_player_on_device(device: IMMDevice, volume_percent: u8) -> Result<Self> {
            unsafe {
                let (device_id, device_name) = read_endpoint_id_and_name(&device)
                    .unwrap_or_else(|| (String::new(), "默认输出".to_string()));
                let audio_client: IAudioClient = device
                    .Activate(CLSCTX_ALL, None)
                    .context("activate WASAPI render IAudioClient failed")?;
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
                    reorder: AudioReorderQueue::default(),
                    volume_percent: volume_percent.min(150),
                    device_id,
                    device_name,
                })
            }
        }

        pub fn new_for_device(device_id: Option<&str>, volume_percent: u8) -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                if let Some(id) = device_id.map(str::trim).filter(|s| !s.is_empty()) {
                    let id_h = HSTRING::from(id);
                    match enumerator.GetDevice(&id_h) {
                        Ok(dev) => {
                            let state = dev.GetState().ok();
                            if state == Some(DEVICE_STATE_ACTIVE) {
                                match Self::init_player_on_device(dev, volume_percent) {
                                    Ok(player) => return Ok(player),
                                    Err(err) => {
                                        tracing::warn!(
                                            device_id = id,
                                            %err,
                                            "Requested WASAPI audio endpoint failed to initialize; falling back to default render device"
                                        );
                                    }
                                }
                            } else {
                                tracing::warn!(
                                    device_id = id,
                                    ?state,
                                    "Requested WASAPI audio endpoint is not active; falling back to default render device"
                                );
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                device_id = id,
                                %err,
                                "Requested WASAPI audio endpoint lookup failed; falling back to default render device"
                            );
                        }
                    }
                }
                let default_device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .context("GetDefaultAudioEndpoint(eRender, eConsole) failed")?;
                Self::init_player_on_device(default_device, volume_percent)
            }
        }

        pub fn set_volume_percent(&mut self, percent: u8) {
            self.volume_percent = percent.min(150);
        }

        pub fn volume_percent(&self) -> u8 {
            self.volume_percent
        }

        pub fn device_id(&self) -> &str {
            &self.device_id
        }

        pub fn device_name(&self) -> &str {
            &self.device_name
        }

        pub fn play_packet(&mut self, pkt: &AudioFramePacket) -> Result<()> {
            for ready in self.reorder.push(pkt.clone()) {
                self.write_packet_to_wasapi(&ready)?;
            }
            Ok(())
        }

        fn write_packet_to_wasapi(&mut self, pkt: &AudioFramePacket) -> Result<()> {
            let mut pcm = match pkt.codec {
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
            apply_volume_pcm(&mut pcm, self.volume_percent);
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

    fn build_pcm_48k_mono_format() -> WAVEFORMATEX {
        let channels = 1u16;
        let bits = 16u16;
        let block_align = channels * (bits / 8);
        WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: channels,
            nSamplesPerSec: DEFAULT_SAMPLE_RATE,
            nAvgBytesPerSec: DEFAULT_SAMPLE_RATE * u32::from(block_align),
            nBlockAlign: block_align,
            wBitsPerSample: bits,
            cbSize: 0,
        }
    }

    /// Low-latency Windows WASAPI shared microphone capture (`eCapture`, 48kHz mono 16-bit PCM)
    /// with built-in [`MicDtxGate`] silence suppression and IMA-ADPCM packetization (10ms frames).
    ///
    /// Automatically stops the WASAPI capture stream and releases COM handles on `Drop`.
    pub struct WasapiMicCapture {
        audio_client: IAudioClient,
        capture_client: IAudioCaptureClient,
        device_name: String,
        pending_pcm: Vec<i16>,
        seq: u32,
        dtx: MicDtxGate,
    }

    impl WasapiMicCapture {
        pub fn new() -> Result<Self> {
            Self::new_for_device(None)
        }

        pub fn new_for_device(device_id: Option<&str>) -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .context("failed to create MMDeviceEnumerator for mic capture")?;
                let device = match device_id.map(str::trim).filter(|s| !s.is_empty()) {
                    Some(id) => {
                        let hid = HSTRING::from(id);
                        match enumerator.GetDevice(&hid) {
                            Ok(dev) if dev.GetState().ok() == Some(DEVICE_STATE_ACTIVE) => dev,
                            _ => enumerator
                                .GetDefaultAudioEndpoint(eCapture, eCommunications)
                                .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                                .context("no active WASAPI microphone capture endpoint available")?,
                        }
                    }
                    None => enumerator
                        .GetDefaultAudioEndpoint(eCapture, eCommunications)
                        .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                        .context("no active WASAPI microphone capture endpoint available")?,
                };
                let device_name = read_endpoint_id_and_name(&device)
                    .map(|(_, name)| name)
                    .unwrap_or_else(|| "默认麦克风".to_string());
                let audio_client: IAudioClient = device
                    .Activate(CLSCTX_ALL, None)
                    .context("failed to activate microphone IAudioClient")?;
                let fmt = build_pcm_48k_mono_format();
                // 30ms shared buffer (300_000 * 100ns) with Windows auto-resampler (NO loopback flag).
                let flags =
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                audio_client
                    .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 300_000, 0, &fmt, None)
                    .context("WASAPI mic IAudioClient::Initialize failed")?;
                let capture_client: IAudioCaptureClient = audio_client
                    .GetService()
                    .context("failed to acquire microphone IAudioCaptureClient")?;
                audio_client
                    .Start()
                    .context("WASAPI mic IAudioClient::Start failed")?;
                Ok(Self {
                    audio_client,
                    capture_client,
                    device_name,
                    pending_pcm: Vec::with_capacity(480 * 4),
                    seq: 0,
                    dtx: MicDtxGate::default(),
                })
            }
        }

        pub fn device_name(&self) -> &str {
            &self.device_name
        }

        /// Seeds the starting sequence number so re-opening the microphone within the same
        /// session continues monotonically without resetting `seq` back to `0`.
        pub fn set_initial_seq(&mut self, seq: u32) {
            self.seq = seq;
        }

        /// Returns the sequence number of the last emitted microphone packet (or the initial seed).
        pub fn current_seq(&self) -> u32 {
            self.seq
        }

        /// Drains pending microphone audio and returns 10ms (480 mono samples) IMA-ADPCM packets
        /// that pass the [`MicDtxGate`] voice-activity threshold (silent frames emit 0 packets).
        /// Propagates WASAPI errors (e.g. `AUDCLNT_E_DEVICE_INVALIDATED` on hot-unplug) so the
        /// caller can cleanly close capture and auto-mute.
        pub fn poll_packets(&mut self) -> Result<Vec<AudioFramePacket>> {
            unsafe {
                loop {
                    let pkt_frames = self
                        .capture_client
                        .GetNextPacketSize()
                        .context("WASAPI mic GetNextPacketSize failed")?;
                    if pkt_frames == 0 {
                        break;
                    }
                    let mut data_ptr = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;
                    self.capture_client
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                        .context("WASAPI mic GetBuffer failed")?;
                    let n_samples = num_frames as usize;
                    if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                        self.pending_pcm
                            .resize(self.pending_pcm.len() + n_samples, 0);
                    } else {
                        let slice = std::slice::from_raw_parts(data_ptr.cast::<i16>(), n_samples);
                        self.pending_pcm.extend_from_slice(slice);
                    }
                    self.capture_client
                        .ReleaseBuffer(num_frames)
                        .context("WASAPI mic ReleaseBuffer failed")?;
                }
            }

            const SAMPLES_PER_10MS_MONO: usize = 480;
            let mut out = Vec::new();
            while self.pending_pcm.len() >= SAMPLES_PER_10MS_MONO {
                let chunk: Vec<i16> = self.pending_pcm.drain(..SAMPLES_PER_10MS_MONO).collect();
                if !self.dtx.should_transmit(&chunk) {
                    continue;
                }
                let encoded = encode_ima_adpcm(&chunk, 1);
                self.seq = self.seq.wrapping_add(1);
                out.push(AudioFramePacket {
                    seq: self.seq,
                    sample_rate: DEFAULT_SAMPLE_RATE,
                    channels: 1,
                    codec: AudioCodec::ImaAdpcm,
                    samples_per_channel: SAMPLES_PER_10MS_MONO as u16,
                    payload: encoded,
                });
            }
            Ok(out)
        }
    }

    impl Drop for WasapiMicCapture {
        fn drop(&mut self) {
            unsafe {
                let _ = self.audio_client.Stop();
            }
        }
    }
}

#[cfg(windows)]
pub use win_impl::{
    apply_volume_pcm, get_host_master_mute, list_audio_input_devices, list_audio_output_devices,
    set_host_master_mute, AudioInputDevice, AudioOutputDevice, WasapiAudioPlayer,
    WasapiLoopbackCapture, WasapiMicCapture,
};

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows::Win32::{
        Media::Audio::{
            eRender, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE, DEVICE_STATE_DISABLED,
            DEVICE_STATE_NOTPRESENT, DEVICE_STATE_UNPLUGGED,
        },
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
        },
    };

    #[test]
    fn wasapi_mute_query_does_not_panic() {
        // On machines with an active audio endpoint this returns Ok(bool);
        // headless CI without audio hardware returns Err gracefully without panicking.
        let _ = get_host_master_mute();
        let _ = list_audio_output_devices();
    }

    #[test]
    fn volume_scaling_handles_mute_unity_and_boost_saturation() {
        let mut s = [0i16, 1000, -1000, 30_000, -30_000];
        apply_volume_pcm(&mut s, 100);
        assert_eq!(s, [0, 1000, -1000, 30_000, -30_000]);

        apply_volume_pcm(&mut s, 150);
        assert_eq!(s, [0, 1500, -1500, i16::MAX, i16::MIN]);

        // Values above 150% (including u8::MAX = 255) must clamp strictly to 150% without overflow.
        let mut s_max = [0i16, 1000, -1000, 30_000, -30_000];
        apply_volume_pcm(&mut s_max, 255);
        assert_eq!(s_max, [0, 1500, -1500, i16::MAX, i16::MIN]);

        apply_volume_pcm(&mut s, 0);
        assert_eq!(s, [0, 0, 0, 0, 0]);
    }

    #[test]
    fn new_for_device_falls_back_to_default_for_invalid_and_inactive_endpoints() {
        // Gracefully skip on headless hosts without an active default render endpoint.
        let Ok(default_player) = WasapiAudioPlayer::new_for_device(None, 255) else {
            eprintln!("No active default WASAPI render endpoint; skipping fallback hardware test");
            return;
        };
        assert_eq!(default_player.volume_percent(), 150);
        let default_name = default_player.device_name().to_string();
        assert!(!default_name.is_empty());
        drop(default_player);

        // 1. Nonexistent/invalid endpoint ID must safely fall back to the default render endpoint.
        let mut invalid_fallback = WasapiAudioPlayer::new_for_device(
            Some("{0.0.0.00000000}.{00000000-0000-0000-0000-invalid00000}"),
            255,
        )
        .expect("invalid device_id must fall back to default active endpoint");
        assert_eq!(invalid_fallback.volume_percent(), 150);
        assert_eq!(invalid_fallback.device_name(), default_name);
        invalid_fallback.set_volume_percent(255);
        assert_eq!(invalid_fallback.volume_percent(), 150);
        drop(invalid_fallback);

        // 2. Enumerate real inactive endpoints on this host (NOTPRESENT | UNPLUGGED | DISABLED)
        //    and verify EVERY ONE falls back cleanly to the default active render device (no 0x88890004).
        let inactive_endpoints: Vec<(String, u32)> = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return;
            };
            let mask = DEVICE_STATE(
                DEVICE_STATE_NOTPRESENT.0 | DEVICE_STATE_UNPLUGGED.0 | DEVICE_STATE_DISABLED.0,
            );
            let Ok(collection) = enumerator.EnumAudioEndpoints(eRender, mask) else {
                return;
            };
            let count = collection.GetCount().unwrap_or(0);
            let mut found = Vec::new();
            for i in 0..count {
                if let Ok(dev) = collection.Item(i) {
                    let state = dev.GetState().map(|s| s.0).unwrap_or(0);
                    if let Ok(raw_id) = dev.GetId() {
                        let id = raw_id.to_string().unwrap_or_default();
                        CoTaskMemFree(Some(raw_id.0.cast()));
                        if !id.is_empty() {
                            found.push((id, state));
                        }
                    }
                }
            }
            found
        };

        println!(
            "Checked invalid endpoint ID + {} host inactive WASAPI endpoint(s) for default fallback",
            inactive_endpoints.len()
        );
        for (inactive_id, state) in &inactive_endpoints {
            let player = WasapiAudioPlayer::new_for_device(Some(inactive_id), 120)
                .unwrap_or_else(|err| {
                    panic!("inactive endpoint (state={state}) failed to fall back to default: {err}")
                });
            assert_eq!(player.volume_percent(), 120);
            assert_eq!(player.device_name(), default_name);
            println!("  [OK] inactive WASAPI endpoint state={state} safely fell back to default active device");
        }
    }

    #[test]
    fn wasapi_mic_capture_and_input_enum_graceful_on_headless() {
        // Enumeration must NEVER panic even on headless runners with 0 capture endpoints.
        let inputs = list_audio_input_devices();
        if let Some(first) = inputs.first() {
            assert!(!first.id.is_empty());
        }
        // Opening mic capture on machines without a microphone or denied permissions must return
        // Err cleanly instead of panicking; on hosts with an active mic, polling and Drop must be clean.
        if let Ok(mut mic) = WasapiMicCapture::new() {
            assert!(!mic.device_name().is_empty());
            assert_eq!(mic.current_seq(), 0);
            mic.set_initial_seq(4200);
            assert_eq!(mic.current_seq(), 4200);
            let _ = mic.poll_packets();
            drop(mic);
        }
    }

    #[test]
    fn audio_reorder_queue_dedups_short_window_and_resyncs_on_stream_restart() {
        use sw_proto::audio::{AudioCodec, AudioFramePacket, DEFAULT_SAMPLE_RATE};

        let make_pkt = |seq: u32| AudioFramePacket {
            seq,
            sample_rate: DEFAULT_SAMPLE_RATE,
            channels: 1,
            codec: AudioCodec::ImaAdpcm,
            samples_per_channel: 480,
            payload: vec![0u8; 4],
        };

        let mut q = win_impl::AudioReorderQueue::default();

        // 1. In-order startup & advance to seq 6000 (next_expected = 6001)
        assert_eq!(
            q.push(make_pkt(1)).into_iter().map(|p| p.seq).collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(
            q.push(make_pkt(6000)).into_iter().map(|p| p.seq).collect::<Vec<_>>(),
            vec![6000]
        );
        assert_eq!(q.next_expected_seq(), Some(6001));

        // 2. Short-window backward duplicates (-32..0: seq 6000 down to 5969) MUST be dropped!
        //    diff = 6000 - 6001 = -1 (drop), diff = 5969 - 6001 = -32 (boundary: still drop!)
        assert!(q.push(make_pkt(6000)).is_empty());
        assert!(q.push(make_pkt(5990)).is_empty());
        assert!(q.push(make_pkt(5969)).is_empty());
        assert_eq!(q.next_expected_seq(), Some(6001));

        // 3. Minor out-of-order (diff = +1 -> seq 6002 buffered), then large backward jump
        //    (e.g. sender restarted mic capture at seq = 1, diff = -6000 < -32) MUST clear
        //    stale reorder_buf and immediately resync & play seq 1!
        assert!(q.push(make_pkt(6002)).is_empty());
        assert_eq!(q.buffered_len(), 1);
        assert_eq!(
            q.push(make_pkt(1)).into_iter().map(|p| p.seq).collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(q.buffered_len(), 0);
        assert_eq!(q.next_expected_seq(), Some(2));
        // Subsequent packets after restart play smoothly in order!
        assert_eq!(
            q.push(make_pkt(2)).into_iter().map(|p| p.seq).collect::<Vec<_>>(),
            vec![2]
        );

        // 4. Exact boundary test at diff = -33 (< -32): immediate resync!
        assert_eq!(
            q.push(make_pkt(100)).into_iter().map(|p| p.seq).collect::<Vec<_>>(),
            vec![100]
        );
        assert_eq!(q.next_expected_seq(), Some(101));
        // diff = 69 - 101 = -32 -> dropped
        assert!(q.push(make_pkt(69)).is_empty());
        assert_eq!(q.next_expected_seq(), Some(101));
        // diff = 68 - 101 = -33 < -32 -> resyncs immediately!
        assert_eq!(
            q.push(make_pkt(68)).into_iter().map(|p| p.seq).collect::<Vec<_>>(),
            vec![68]
        );
        assert_eq!(q.next_expected_seq(), Some(69));

        // 5. Normal u32 wraparound: expected = 5, stale seq = u32::MAX -> diff = -6 (deduped)
        assert_eq!(
            q.push(make_pkt(4)).into_iter().map(|p| p.seq).collect::<Vec<_>>(),
            vec![4]
        );
        assert_eq!(q.next_expected_seq(), Some(5));
        assert!(q.push(make_pkt(u32::MAX)).is_empty());
        assert_eq!(q.next_expected_seq(), Some(5));
    }
}
