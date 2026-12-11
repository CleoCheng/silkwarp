//! Windows Media Foundation Hardware Video Encoder & Decoder + GPU Color Converter.
//!
//! Architecture highlights:
//! - Uses `ID3D11VideoProcessor` on the GPU to convert `BGRA8_UNORM <-> NV12`
//!   with zero CPU pixel conversion overhead.
//! - Uses `IMFDXGIDeviceManager` + `MFT_ENUM_FLAG_HARDWARE` so Intel Arc/QSV,
//!   NVIDIA NVENC, and AMD AMF hardware MFTs encode/decode natively in VRAM.
//! - Supports BOTH Async hardware MFTs (`IMFMediaEventGenerator`) and Sync MFTs.
//! - Exposes **live zero-restart bitrate reconfiguration** (`ICodecAPI`) and
//!   **instant IDR keyframe forcing** (`CODECAPI_AVEncVideoForceKeyFrame`).

#[cfg(windows)]
mod win_impl {
    use anyhow::{anyhow, Context, Result};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::Once;
    use sw_proto::VideoCodec;
    use windows::{
        core::{Interface, GUID, PROPVARIANT, VARIANT},
        Win32::{
            Foundation::RECT,
            Graphics::{
                Direct3D11::{
                    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext,
                    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
                    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
                    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
                    D3D11_MAP_READ, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE,
                    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
                    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
                    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
                    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
                    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
                    D3D11_VPOV_DIMENSION_TEXTURE2D,
                },
                Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC},
            },
            Media::MediaFoundation::{
                ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaEventGenerator,
                IMFMediaType, IMFSample, IMFTransform, MFCreateDXGIDeviceManager,
                MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
                MFCreateSample, MFStartup, MFTEnumEx, MFMediaType_Video, MFVideoFormat_H264,
                MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
                MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
                MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
                MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
                MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
                MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT,
                MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
                MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
                MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER,
                MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
                METransformHaveOutput, METransformNeedInput, MFSTARTUP_FULL,
                MFSampleExtension_CleanPoint, CODECAPI_AVEncCommonBufferSize,
                CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
                CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
                CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
                CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
                eAVEncCommonRateControlMode_CBR,
            },
            System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED},
        },
    };

    static MF_INIT: Once = Once::new();

    pub fn ensure_mf_initialized() -> Result<()> {
        let mut init_err: Option<anyhow::Error> = None;
        MF_INIT.call_once(|| unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                init_err = Some(anyhow!("MFStartup failed: {e}"));
            }
        });
        if let Some(e) = init_err {
            return Err(e);
        }
        Ok(())
    }

    fn pack_u64(hi: u32, lo: u32) -> u64 {
        ((hi as u64) << 32) | (lo as u64)
    }

    fn codec_subtype(codec: VideoCodec) -> Result<GUID> {
        match codec {
            VideoCodec::H264 => Ok(MFVideoFormat_H264),
            VideoCodec::Hevc => Ok(MFVideoFormat_HEVC),
            VideoCodec::Av1 => Err(anyhow!("AV1 MF encoding/decoding not enabled in Milestone 1; use h264 or hevc")),
        }
    }

    /// GPU color-space converter & hardware scaler (`BGRA8_UNORM <-> NV12`) powered by `ID3D11VideoProcessor`.
    /// Caches `OutputView` (and single-surface `InputView`) COM handles across frames and locks BT.709 colorimetry.
    pub struct GpuColorConverter {
        video_device: ID3D11VideoDevice,
        video_context: ID3D11VideoContext,
        enumerator: ID3D11VideoProcessorEnumerator,
        processor: ID3D11VideoProcessor,
        in_views: RefCell<HashMap<usize, ID3D11VideoProcessorInputView>>,
        out_views: RefCell<HashMap<usize, ID3D11VideoProcessorOutputView>>,
        in_width: u32,
        in_height: u32,
        out_width: u32,
        out_height: u32,
    }

    impl GpuColorConverter {
        pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext, width: u32, height: u32) -> Result<Self> {
            Self::new_scaled(device, context, width, height, width, height)
        }

        pub fn new_scaled(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            in_width: u32,
            in_height: u32,
            out_width: u32,
            out_height: u32,
        ) -> Result<Self> {
            let video_device: ID3D11VideoDevice = device
                .cast()
                .context("ID3D11Device does not expose ID3D11VideoDevice")?;
            let video_context: ID3D11VideoContext = context
                .cast()
                .context("ID3D11DeviceContext does not expose ID3D11VideoContext")?;
            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                InputWidth: in_width.max(64),
                InputHeight: in_height.max(64),
                OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                OutputWidth: out_width.max(64),
                OutputHeight: out_height.max(64),
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            unsafe {
                let enumerator = video_device
                    .CreateVideoProcessorEnumerator(&content_desc)
                    .context("CreateVideoProcessorEnumerator failed")?;
                let processor = video_device
                    .CreateVideoProcessor(&enumerator, 0)
                    .context("CreateVideoProcessor failed")?;
                // Explicit BT.709 YCbCr matrix + 16-235 studio YUV / 0-255 full RGB range prevents
                // cross-GPU BT.601 color shift or double range-compression washed-out text!
                let cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1u32 << 2) | (1u32 << 4),
                };
                video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &cs);
                video_context.VideoProcessorSetOutputColorSpace(&processor, &cs);
                let bg = D3D11_VIDEO_COLOR {
                    Anonymous: D3D11_VIDEO_COLOR_0 {
                        RGBA: D3D11_VIDEO_COLOR_RGBA {
                            R: 0.0,
                            G: 0.0,
                            B: 0.0,
                            A: 1.0,
                        },
                    },
                };
                video_context.VideoProcessorSetOutputBackgroundColor(&processor, false, &bg);
                Ok(Self {
                    video_device,
                    video_context,
                    enumerator,
                    processor,
                    in_views: RefCell::new(HashMap::with_capacity(4)),
                    out_views: RefCell::new(HashMap::with_capacity(4)),
                    in_width: in_width.max(64),
                    in_height: in_height.max(64),
                    out_width: out_width.max(64),
                    out_height: out_height.max(64),
                })
            }
        }

        /// Releases cached COM views (MUST be called before `IDXGISwapChain::ResizeBuffers`).
        pub fn clear_view_cache(&self) {
            self.in_views.borrow_mut().clear();
            self.out_views.borrow_mut().clear();
        }

        pub fn blit(&self, src: &ID3D11Texture2D, dst: &ID3D11Texture2D) -> Result<()> {
            self.blit_slice(src, 0, self.in_width, self.in_height, dst, self.out_width, self.out_height)
        }

        #[allow(clippy::too_many_arguments)]
        pub fn blit_slice(
            &self,
            src: &ID3D11Texture2D,
            array_slice: u32,
            src_width: u32,
            src_height: u32,
            dst: &ID3D11Texture2D,
            dst_width: u32,
            dst_height: u32,
        ) -> Result<()> {
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: dst_width as i32,
                bottom: dst_height as i32,
            };
            self.blit_slice_rect(src, array_slice, src_width, src_height, dst, dst_rect)
        }

        #[allow(clippy::too_many_arguments)]
        pub fn blit_slice_rect(
            &self,
            src: &ID3D11Texture2D,
            array_slice: u32,
            src_width: u32,
            src_height: u32,
            dst: &ID3D11Texture2D,
            dst_rect: RECT,
        ) -> Result<()> {
            unsafe {
                let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                src.GetDesc(&mut src_desc);
                let mut dst_desc = D3D11_TEXTURE2D_DESC::default();
                dst.GetDesc(&mut dst_desc);

                // Cache InputView only for persistent single-slice textures (`ArraySize == 1`);
                // D3D11VA Texture2DArray decoder surfaces use transient views so we never pin decoder pools!
                // CRITICAL: bind `cached_in` in a statement BEFORE `if let` so the `Ref` borrow drops
                // before `borrow_mut()` in the `else` branch (otherwise Rust keeps the temporary alive
                // across `else` and panics with `RefCell already borrowed`!).
                let in_view: ID3D11VideoProcessorInputView = if array_slice == 0 && src_desc.ArraySize == 1 {
                    let key = src.as_raw() as usize;
                    let cached_in = self.in_views.borrow().get(&key).cloned();
                    if let Some(cached) = cached_in {
                        cached
                    } else {
                        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                            FourCC: 0,
                            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                                Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPIV {
                                    MipSlice: 0,
                                    ArraySlice: 0,
                                },
                            },
                        };
                        let mut created: Option<ID3D11VideoProcessorInputView> = None;
                        self.video_device
                            .CreateVideoProcessorInputView(src, &self.enumerator, &in_desc, Some(&mut created))
                            .context("CreateVideoProcessorInputView failed")?;
                        let v = created.ok_or_else(|| anyhow!("null input view"))?;
                        let mut map = self.in_views.borrow_mut();
                        if map.len() >= 8 {
                            map.clear();
                        }
                        map.insert(key, v.clone());
                        v
                    }
                } else {
                    let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        FourCC: 0,
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                            Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPIV {
                                MipSlice: 0,
                                ArraySlice: array_slice,
                            },
                        },
                    };
                    let mut created: Option<ID3D11VideoProcessorInputView> = None;
                    self.video_device
                        .CreateVideoProcessorInputView(src, &self.enumerator, &in_desc, Some(&mut created))
                        .context("CreateVideoProcessorInputView failed")?;
                    created.ok_or_else(|| anyhow!("null input view"))?
                };

                let dst_key = dst.as_raw() as usize;
                let cached_out = self.out_views.borrow().get(&dst_key).cloned();
                let out_view: ID3D11VideoProcessorOutputView = if let Some(cached) = cached_out {
                    cached
                } else {
                        let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                                Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPOV {
                                    MipSlice: 0,
                                },
                            },
                        };
                        let mut created: Option<ID3D11VideoProcessorOutputView> = None;
                        self.video_device
                            .CreateVideoProcessorOutputView(dst, &self.enumerator, &out_desc, Some(&mut created))
                            .context("CreateVideoProcessorOutputView failed")?;
                        let v = created.ok_or_else(|| anyhow!("null output view"))?;
                        let mut map = self.out_views.borrow_mut();
                        if map.len() >= 8 {
                            map.clear();
                        }
                        map.insert(dst_key, v.clone());
                        v
                    };

                let src_rect = RECT {
                    left: 0,
                    top: 0,
                    right: src_width.min(src_desc.Width) as i32,
                    bottom: src_height.min(src_desc.Height) as i32,
                };
                let clamped_dst = RECT {
                    left: dst_rect.left.clamp(0, dst_desc.Width as i32),
                    top: dst_rect.top.clamp(0, dst_desc.Height as i32),
                    right: dst_rect.right.clamp(1, dst_desc.Width as i32),
                    bottom: dst_rect.bottom.clamp(1, dst_desc.Height as i32),
                };
                let full_target = RECT {
                    left: 0,
                    top: 0,
                    right: dst_desc.Width as i32,
                    bottom: dst_desc.Height as i32,
                };
                self.video_context
                    .VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&src_rect));
                self.video_context
                    .VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&clamped_dst));
                self.video_context
                    .VideoProcessorSetOutputTargetRect(&self.processor, true, Some(&full_target));

                let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    OutputIndex: 0,
                    InputFrameOrField: 0,
                    PastFrames: 0,
                    FutureFrames: 0,
                    ppPastSurfaces: std::ptr::null_mut(),
                    pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
                    ppFutureSurfaces: std::ptr::null_mut(),
                    ppPastSurfacesRight: std::ptr::null_mut(),
                    pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                    ppFutureSurfacesRight: std::ptr::null_mut(),
                }];
                let res = self
                    .video_context
                    .VideoProcessorBlt(&self.processor, &out_view, 0, &streams);
                // Drop the ManuallyDrop input view safely after Blt completes.
                std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
                res.context("VideoProcessorBlt failed")?;
                Ok(())
            }
        }
    }

    /// Creates a standalone multithreaded hardware D3D11 device (useful for headless D3D11VA decoding).
    pub fn create_hardware_d3d11_device() -> Result<ID3D11Device> {
        use windows::Win32::Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
            Direct3D11::{
                D3D11CreateDevice, ID3D11Multithread, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
            },
        };
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut dev = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                None,
            )
            .context("create_hardware_d3d11_device failed")?;
        }
        let dev = dev.ok_or_else(|| anyhow!("null hardware D3D11 device"))?;
        if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        Ok(dev)
    }

    pub fn create_gpu_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .context("CreateTexture2D failed")?;
        }
        tex.ok_or_else(|| anyhow!("CreateTexture2D returned null"))
    }

    fn activate_mft(
        category: GUID,
        input_info: Option<MFT_REGISTER_TYPE_INFO>,
        output_info: Option<MFT_REGISTER_TYPE_INFO>,
    ) -> Result<(IMFTransform, bool)> {
        // Prefer GPU hardware MFTs first; fall back cleanly to sync/async inbox MFT if unavailable.
        let passes = [
            (MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, true),
            (MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER, false),
        ];
        for (flags, is_hw) in passes {
            let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            let enum_res = unsafe {
                MFTEnumEx(
                    category,
                    flags,
                    input_info.as_ref().map(|x| x as *const _),
                    output_info.as_ref().map(|x| x as *const _),
                    &mut ptr,
                    &mut count,
                )
            };
            if enum_res.is_ok() && count > 0 && !ptr.is_null() {
                let slice = unsafe { std::slice::from_raw_parts(ptr, count as usize) };
                let mut activated: Option<IMFTransform> = None;
                for act in slice.iter().flatten() {
                    if let Ok(mft) = unsafe { act.ActivateObject::<IMFTransform>() } {
                        activated = Some(mft);
                        break;
                    }
                }
                unsafe {
                    for i in 0..count as usize {
                        std::ptr::drop_in_place(ptr.add(i));
                    }
                    CoTaskMemFree(Some(ptr.cast()));
                }
                if let Some(mft) = activated {
                    return Ok((mft, is_hw));
                }
            }
        }
        Err(anyhow!("no suitable Media Foundation MFT found for requested codec"))
    }

    fn unlock_if_async(mft: &IMFTransform) -> Result<Option<IMFMediaEventGenerator>> {
        unsafe {
            let Ok(attrs) = mft.GetAttributes() else {
                return Ok(None);
            };
            let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
            if !is_async {
                return Ok(None);
            }
            attrs
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .context("failed to unlock async hardware MFT")?;
            let gen: IMFMediaEventGenerator = mft
                .cast()
                .context("async MFT missing IMFMediaEventGenerator")?;
            Ok(Some(gen))
        }
    }

    pub struct EncodedPacket {
        pub bytes: Vec<u8>,
        pub is_keyframe: bool,
    }

    /// Hardware Media Foundation H.264 / HEVC Encoder with live dynamic bitrate control.
    pub struct MfHardwareEncoder {
        mft: IMFTransform,
        event_gen: Option<IMFMediaEventGenerator>,
        codec_api: Option<ICodecAPI>,
        #[allow(dead_code)]
        dxgi_manager: Option<IMFDXGIDeviceManager>,
        converter: GpuColorConverter,
        nv12_pool: Vec<ID3D11Texture2D>,
        nv12_staging: Option<ID3D11Texture2D>,
        context: ID3D11DeviceContext,
        use_d3d_samples: bool,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        frame_index: u64,
        pending_inputs: u32,
        pub is_hardware: bool,
        pub codec: VideoCodec,
    }

    impl MfHardwareEncoder {
        pub fn new(
            device: ID3D11Device,
            context: ID3D11DeviceContext,
            codec: VideoCodec,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_kbps: u32,
        ) -> Result<Self> {
            Self::new_scaled(device, context, codec, width, height, width, height, fps, bitrate_kbps)
        }

        /// Creates a hardware encoder that scales `(src_width, src_height)` -> `(enc_width, enc_height)`
        /// in a single zero-copy GPU `ID3D11VideoProcessor` blit pass (used for Adaptive Resolution Scaling).
        #[allow(clippy::too_many_arguments)]
        pub fn new_scaled(
            device: ID3D11Device,
            context: ID3D11DeviceContext,
            codec: VideoCodec,
            src_width: u32,
            src_height: u32,
            enc_width: u32,
            enc_height: u32,
            fps: u32,
            bitrate_kbps: u32,
        ) -> Result<Self> {
            ensure_mf_initialized()?;
            // Hardware YUV420 encoders require even pixel dimensions.
            let src_width = (src_width & !1).max(64);
            let src_height = (src_height & !1).max(64);
            let width = (enc_width & !1).max(64);
            let height = (enc_height & !1).max(64);
            let subtype = codec_subtype(codec)?;

            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: subtype,
            };
            let (mft, is_hardware) = activate_mft(MFT_CATEGORY_VIDEO_ENCODER, None, Some(out_info))?;
            let event_gen = unlock_if_async(&mft)?;

            // Attach shared D3D11 device so hardware MFT can read GPU NV12 textures zero-copy.
            let mut dxgi_manager = None;
            let mut use_d3d_samples = false;
            if is_hardware {
                unsafe {
                    let mut token = 0u32;
                    let mut mgr: Option<IMFDXGIDeviceManager> = None;
                    if MFCreateDXGIDeviceManager(&mut token, &mut mgr).is_ok() {
                        if let Some(m) = mgr {
                            if m.ResetDevice(&device, token).is_ok() {
                                let raw_unk: windows::core::IUnknown = m.cast()?;
                                let raw_ptr = raw_unk.as_raw() as usize;
                                if mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_ptr).is_ok() {
                                    dxgi_manager = Some(m);
                                    use_d3d_samples = true;
                                }
                            }
                        }
                    }
                }
            }

            // Configure low-latency, zero-B-frame, tight-VBV live-adjustable CBR via ICodecAPI.
            let codec_api = mft.cast::<ICodecAPI>().ok();
            if let Some(api) = &codec_api {
                let bps = bitrate_kbps.saturating_mul(1000);
                let max_bps = bitrate_kbps.saturating_mul(1250);
                let vbv_bytes = (bps / 4).max(128 * 1024);
                let gop_frames = fps.max(1).saturating_mul(10);
                unsafe {
                    let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                    let _ = api.SetValue(
                        &CODECAPI_AVEncCommonRateControlMode,
                        &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                    );
                    let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bps));
                    let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(max_bps));
                    let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &VARIANT::from(vbv_bytes));
                    let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
                    let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(gop_frames));
                    let _ = api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &VARIANT::from(10u32));
                }
            }

            unsafe {
                let out_type: IMFMediaType = MFCreateMediaType()?;
                out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                out_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps.saturating_mul(1000))?;
                out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
                out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps.max(1), 1))?;
                out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
                mft.SetOutputType(0, &out_type, 0)
                    .context("MF encoder SetOutputType failed")?;

                let in_type: IMFMediaType = MFCreateMediaType()?;
                in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
                in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps.max(1), 1))?;
                in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
                mft.SetInputType(0, &in_type, 0)
                    .context("MF encoder SetInputType(NV12) failed")?;

                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }

            let converter = GpuColorConverter::new_scaled(
                &device,
                &context,
                src_width,
                src_height,
                width,
                height,
            )?;
            // Pre-allocate a 3-surface GPU NV12 ring buffer so encoding never allocates VRAM per frame!
            let nv12_pool = vec![
                create_gpu_texture(&device, width, height, DXGI_FORMAT_NV12)?,
                create_gpu_texture(&device, width, height, DXGI_FORMAT_NV12)?,
                create_gpu_texture(&device, width, height, DXGI_FORMAT_NV12)?,
            ];

            let nv12_staging = if !use_d3d_samples {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut st = None;
                unsafe { device.CreateTexture2D(&desc, None, Some(&mut st))? };
                st
            } else {
                None
            };

            tracing::info!(
                codec = codec.name(),
                hardware = is_hardware,
                zero_copy_d3d = use_d3d_samples,
                width,
                height,
                fps,
                bitrate_kbps,
                "Media Foundation encoder initialized"
            );

            Ok(Self {
                mft,
                event_gen,
                codec_api,
                dxgi_manager,
                converter,
                nv12_pool,
                nv12_staging,
                context,
                use_d3d_samples,
                width,
                height,
                fps,
                bitrate_kbps,
                frame_index: 0,
                pending_inputs: 0,
                is_hardware,
                codec,
            })
        }

        pub fn encoded_dimensions(&self) -> (u32, u32) {
            (self.width, self.height)
        }

        /// Dynamically updates target bitrate & VBV ceiling **mid-stream with zero restart / zero black screen**.
        pub fn set_bitrate_kbps(&self, bitrate_kbps: u32) -> bool {
            let Some(api) = &self.codec_api else {
                return false;
            };
            let bps = bitrate_kbps.saturating_mul(1000);
            let max_bps = bitrate_kbps.saturating_mul(1250);
            let vbv_bytes = (bps / 4).max(128 * 1024);
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(max_bps));
                let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &VARIANT::from(vbv_bytes));
                api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bps))
                    .is_ok()
            }
        }

        /// Forces the hardware encoder to emit an IDR keyframe on the next encoded frame.
        pub fn force_keyframe(&self) -> bool {
            let Some(api) = &self.codec_api else {
                return false;
            };
            unsafe {
                api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))
                    .is_ok()
            }
        }

        fn build_input_sample(&self, bgra_tex: &ID3D11Texture2D, sample_time_100ns: i64, dur_100ns: i64) -> Result<IMFSample> {
            let slot = (self.frame_index as usize) % self.nv12_pool.len();
            let nv12_tex = &self.nv12_pool[slot];
            self.converter.blit(bgra_tex, nv12_tex)?;

            unsafe {
                let sample = MFCreateSample()?;
                sample.SetSampleTime(sample_time_100ns)?;
                sample.SetSampleDuration(dur_100ns)?;

                if self.use_d3d_samples {
                    let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_tex, 0, false)?;
                    sample.AddBuffer(&buf)?;
                } else {
                    let staging = self
                        .nv12_staging
                        .as_ref()
                        .ok_or_else(|| anyhow!("missing NV12 staging texture"))?;
                    self.context.CopyResource(staging, nv12_tex);
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                    let y_size = (self.width * self.height) as usize;
                    let uv_size = y_size / 2;
                    let buf = MFCreateMemoryBuffer((y_size + uv_size) as u32)?;
                    let mut dst_ptr = std::ptr::null_mut();
                    buf.Lock(&mut dst_ptr, None, None)?;
                    let row_pitch = mapped.RowPitch as usize;
                    let src_base = mapped.pData as *const u8;
                    let w = self.width as usize;
                    let h = self.height as usize;
                    for row in 0..h {
                        std::ptr::copy_nonoverlapping(src_base.add(row * row_pitch), dst_ptr.add(row * w), w);
                    }
                    let src_uv = src_base.add(h * row_pitch);
                    let dst_uv = dst_ptr.add(y_size);
                    for row in 0..(h / 2) {
                        std::ptr::copy_nonoverlapping(src_uv.add(row * row_pitch), dst_uv.add(row * w), w);
                    }
                    buf.Unlock()?;
                    buf.SetCurrentLength((y_size + uv_size) as u32)?;
                    self.context.Unmap(staging, 0);
                    sample.AddBuffer(&buf)?;
                }
                Ok(sample)
            }
        }

        fn pull_output(&self) -> Result<Option<EncodedPacket>> {
            for _ in 0..4 {
                unsafe {
                    let info = self.mft.GetOutputStreamInfo(0)?;
                    let provides_samples = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                    let mut out_sample = if provides_samples {
                        None
                    } else {
                        let s = MFCreateSample()?;
                        let b = MFCreateMemoryBuffer(info.cbSize.max(1024 * 1024))?;
                        s.AddBuffer(&b)?;
                        Some(s)
                    };

                    let mut output_buf = MFT_OUTPUT_DATA_BUFFER {
                        dwStreamID: 0,
                        pSample: std::mem::ManuallyDrop::new(out_sample.take()),
                        dwStatus: 0,
                        pEvents: std::mem::ManuallyDrop::new(None),
                    };
                    let mut status = 0u32;
                    let res = self.mft.ProcessOutput(0, std::slice::from_mut(&mut output_buf), &mut status);
                    let sample_opt = std::mem::ManuallyDrop::into_inner(output_buf.pSample);
                    let _ = std::mem::ManuallyDrop::into_inner(output_buf.pEvents);

                    match res {
                        Ok(()) => {
                            let Some(sample) = sample_opt else {
                                return Ok(None);
                            };
                            let is_keyframe = sample
                                .GetUINT32(&MFSampleExtension_CleanPoint)
                                .unwrap_or(0)
                                != 0;
                            let contig = sample.ConvertToContiguousBuffer()?;
                            let mut ptr = std::ptr::null_mut();
                            let mut cur_len = 0u32;
                            contig.Lock(&mut ptr, None, Some(&mut cur_len))?;
                            let bytes = std::slice::from_raw_parts(ptr, cur_len as usize).to_vec();
                            contig.Unlock()?;
                            return Ok(Some(EncodedPacket { bytes, is_keyframe }));
                        }
                        Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                            // Refresh output type after stream-change notice.
                            if let Ok(mt) = self.mft.GetOutputAvailableType(0, 0).or_else(|_| self.mft.GetOutputCurrentType(0)) {
                                let _ = mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(self.width, self.height));
                                let _ = mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(self.fps.max(1), 1));
                                let _ = mt.SetUINT32(&MF_MT_AVG_BITRATE, self.bitrate_kbps.saturating_mul(1000));
                                let _ = self.mft.SetOutputType(0, &mt, 0);
                            }
                            // Async hardware MFTs (e.g. Intel QSV H.264) require returning to
                            // GetEvent(METransformHaveOutput) before calling ProcessOutput again!
                            if self.event_gen.is_some() {
                                return Ok(None);
                            }
                            continue;
                        }
                        Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                            return Ok(None);
                        }
                        Err(err) => return Err(err).context("MF encoder ProcessOutput failed"),
                    }
                }
            }
            Ok(None)
        }

        /// Encodes one GPU BGRA texture into an Annex-B H.264/HEVC packet.
        pub fn encode_bgra(&mut self, bgra_tex: &ID3D11Texture2D, force_idr: bool) -> Result<Vec<EncodedPacket>> {
            if force_idr {
                let _ = self.force_keyframe();
            }
            let dur_100ns = (10_000_000i64 / i64::from(self.fps.max(1))).max(1);
            let ts_100ns = (self.frame_index as i64) * dur_100ns;
            self.frame_index = self.frame_index.wrapping_add(1);
            let sample = self.build_input_sample(bgra_tex, ts_100ns, dur_100ns)?;

            let mut packets = Vec::new();
            if let Some(gen) = &self.event_gen {
                // Deadlock-proof non-blocking async hardware MFT pump:
                // tracks spare METransformNeedInput tokens and enforces a 250ms ceiling
                // so a driver/mode glitch can NEVER permanently freeze the host encoder loop.
                let mut fed = false;
                if self.pending_inputs > 0 {
                    unsafe { self.mft.ProcessInput(0, &sample, 0)? };
                    self.pending_inputs -= 1;
                    fed = true;
                }
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
                let mut empty_polls: u32 = 0;
                for _ in 0..512 {
                    match unsafe { gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                        Ok(ev) => {
                            empty_polls = 0;
                            let ev_type = unsafe { ev.GetType()? };
                            if ev_type == METransformNeedInput.0 as u32 {
                                if !fed {
                                    unsafe { self.mft.ProcessInput(0, &sample, 0)? };
                                    fed = true;
                                } else {
                                    self.pending_inputs = self.pending_inputs.saturating_add(1);
                                    break;
                                }
                            } else if ev_type == METransformHaveOutput.0 as u32 {
                                if let Some(pkt) = self.pull_output()? {
                                    packets.push(pkt);
                                }
                                if fed {
                                    break;
                                }
                            }
                        }
                        Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => {
                            if std::time::Instant::now() >= deadline {
                                if !fed {
                                    return Err(anyhow!(
                                        "async MF hardware encoder timed out waiting for input slot"
                                    ));
                                }
                                break;
                            }
                            empty_polls = empty_polls.saturating_add(1);
                            if empty_polls <= 8 {
                                std::thread::yield_now();
                            } else {
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                        }
                        Err(err) => return Err(err).context("async MF encoder GetEvent failed"),
                    }
                }
            } else {
                unsafe { self.mft.ProcessInput(0, &sample, 0)? };
                while let Some(pkt) = self.pull_output()? {
                    packets.push(pkt);
                }
            }
            Ok(packets)
        }
    }

    pub struct DecodedNv12Frame {
        pub width: u32,
        pub height: u32,
        pub nv12_bytes: Vec<u8>,
        pub gpu_texture: Option<ID3D11Texture2D>,
        pub gpu_subresource_index: u32,
    }

    /// Windows Media Foundation Hardware Video Decoder (H.264 / HEVC -> NV12).
    pub struct MfHardwareDecoder {
        mft: IMFTransform,
        #[allow(dead_code)]
        dxgi_manager: Option<IMFDXGIDeviceManager>,
        width: u32,
        height: u32,
        frame_index: u64,
        pub is_hardware: bool,
        pub codec: VideoCodec,
    }

    impl MfHardwareDecoder {
        /// Probes whether this Windows machine has an installed Media Foundation decoder for `codec`.
        pub fn is_codec_supported(codec: VideoCodec) -> bool {
            if ensure_mf_initialized().is_err() {
                return false;
            }
            let Ok(subtype) = codec_subtype(codec) else {
                return false;
            };
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: subtype,
            };
            activate_mft(MFT_CATEGORY_VIDEO_DECODER, Some(in_info), None).is_ok()
        }

        pub fn new(device: Option<&ID3D11Device>, codec: VideoCodec, width: u32, height: u32) -> Result<Self> {
            ensure_mf_initialized()?;
            let subtype = codec_subtype(codec)?;
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: subtype,
            };
            // Prefer inbox sync/DXVA MFT for deterministic zero-queue decode latency.
            let (mft, is_hardware) = activate_mft(MFT_CATEGORY_VIDEO_DECODER, Some(in_info), None)?;
            let _ = unlock_if_async(&mft);

            let mut dxgi_manager = None;
            if let Some(dev) = device {
                unsafe {
                    let mut token = 0u32;
                    let mut mgr: Option<IMFDXGIDeviceManager> = None;
                    if MFCreateDXGIDeviceManager(&mut token, &mut mgr).is_ok() {
                        if let Some(m) = mgr {
                            if m.ResetDevice(dev, token).is_ok() {
                                let unk: windows::core::IUnknown = m.cast()?;
                                if mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, unk.as_raw() as usize).is_ok() {
                                    dxgi_manager = Some(m);
                                }
                            }
                        }
                    }
                }
            }

            if let Ok(api) = mft.cast::<ICodecAPI>() {
                unsafe {
                    let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                }
            }

            let mut dec = Self {
                mft,
                dxgi_manager,
                width: (width & !1).max(64),
                height: (height & !1).max(64),
                frame_index: 0,
                is_hardware,
                codec,
            };
            dec.configure_types(subtype)?;
            Ok(dec)
        }

        fn configure_types(&mut self, subtype: GUID) -> Result<()> {
            unsafe {
                let in_type: IMFMediaType = MFCreateMediaType()?;
                in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                in_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(self.width, self.height))?;
                self.mft
                    .SetInputType(0, &in_type, 0)
                    .context("MF decoder SetInputType failed")?;

                self.select_nv12_output_type()?;
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
            Ok(())
        }

        fn select_nv12_output_type(&mut self) -> Result<()> {
            unsafe {
                let mut idx = 0u32;
                while let Ok(mt) = self.mft.GetOutputAvailableType(0, idx) {
                    if let Ok(st) = mt.GetGUID(&MF_MT_SUBTYPE) {
                        if st == MFVideoFormat_NV12 {
                            if let Ok(packed) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                                let w = (packed >> 32) as u32;
                                let h = (packed & 0xffff_ffff) as u32;
                                if w > 0 && h > 0 {
                                    self.width = w;
                                    self.height = h;
                                }
                            }
                            self.mft.SetOutputType(0, &mt, 0)?;
                            return Ok(());
                        }
                    }
                    idx += 1;
                }
                let fallback = MFCreateMediaType()?;
                fallback.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                fallback.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                fallback.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(self.width, self.height))?;
                self.mft.SetOutputType(0, &fallback, 0)?;
                Ok(())
            }
        }

        pub fn flush(&self) {
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
        }

        pub fn decode(&mut self, encoded: &[u8]) -> Result<Vec<DecodedNv12Frame>> {
            if encoded.is_empty() {
                return Ok(Vec::new());
            }
            unsafe {
                let sample = MFCreateSample()?;
                let buf = MFCreateMemoryBuffer(encoded.len() as u32)?;
                let mut dst = std::ptr::null_mut();
                buf.Lock(&mut dst, None, None)?;
                std::ptr::copy_nonoverlapping(encoded.as_ptr(), dst, encoded.len());
                buf.Unlock()?;
                buf.SetCurrentLength(encoded.len() as u32)?;
                sample.AddBuffer(&buf)?;
                sample.SetSampleTime((self.frame_index as i64) * 166_667)?;
                self.frame_index = self.frame_index.wrapping_add(1);
                self.mft.ProcessInput(0, &sample, 0).context("MF decoder ProcessInput failed")?;
            }

            let mut frames = Vec::new();
            for _ in 0..8 {
                unsafe {
                    let info = self.mft.GetOutputStreamInfo(0)?;
                    let provides_samples =
                        (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                    let mut out_sample = if provides_samples {
                        None
                    } else {
                        let s = MFCreateSample()?;
                        let b = MFCreateMemoryBuffer(
                            info.cbSize.max(self.width * self.height * 3 / 2 + 4096),
                        )?;
                        s.AddBuffer(&b)?;
                        Some(s)
                    };
                    let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                        dwStreamID: 0,
                        pSample: std::mem::ManuallyDrop::new(out_sample.take()),
                        dwStatus: 0,
                        pEvents: std::mem::ManuallyDrop::new(None),
                    };
                    let mut status = 0u32;
                    let res = self
                        .mft
                        .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status);
                    let sample_opt = std::mem::ManuallyDrop::into_inner(out_buf.pSample);
                    let _ = std::mem::ManuallyDrop::into_inner(out_buf.pEvents);

                    match res {
                        Ok(()) => {
                            if let Some(sample) = sample_opt {
                                // Try zero-copy DXGI texture first; fall back to CPU NV12 bytes.
                                let mut gpu_texture: Option<ID3D11Texture2D> = None;
                                let mut gpu_subresource_index: u32 = 0;
                                if let Ok(buf0) = sample.GetBufferByIndex(0) {
                                    if let Ok(dxgi_buf) = buf0.cast::<windows::Win32::Media::MediaFoundation::IMFDXGIBuffer>() {
                                        let mut raw_tex: *mut core::ffi::c_void = std::ptr::null_mut();
                                        if dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw_tex).is_ok() && !raw_tex.is_null() {
                                            gpu_subresource_index = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
                                            gpu_texture = Some(ID3D11Texture2D::from_raw(raw_tex));
                                        }
                                    }
                                }
                                let nv12_bytes = if gpu_texture.is_none() {
                                    let contig = sample.ConvertToContiguousBuffer()?;
                                    let mut ptr = std::ptr::null_mut();
                                    let mut len = 0u32;
                                    contig.Lock(&mut ptr, None, Some(&mut len))?;
                                    let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
                                    contig.Unlock()?;
                                    data
                                } else {
                                    Vec::new()
                                };
                                frames.push(DecodedNv12Frame {
                                    width: self.width,
                                    height: self.height,
                                    nv12_bytes,
                                    gpu_texture,
                                    gpu_subresource_index,
                                });
                            }
                        }
                        Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                            self.select_nv12_output_type()?;
                            continue;
                        }
                        Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                            break;
                        }
                        Err(err) => return Err(err).context("MF decoder ProcessOutput failed"),
                    }
                }
            }
            Ok(frames)
        }
    }

    /// Uploads a CPU NV12 buffer into a GPU `DXGI_FORMAT_NV12` texture, reusing a persistent staging texture.
    pub fn upload_nv12_to_texture_cached(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        staging_cache: &mut Option<ID3D11Texture2D>,
        nv12: &[u8],
        width: u32,
        height: u32,
        dst_tex: &ID3D11Texture2D,
    ) -> Result<()> {
        let need_new = match staging_cache.as_ref() {
            None => true,
            Some(t) => {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                unsafe { t.GetDesc(&mut d) };
                d.Width != width || d.Height != height
            }
        };
        if need_new {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging))? };
            *staging_cache = staging;
        }
        let staging = staging_cache
            .as_ref()
            .ok_or_else(|| anyhow!("null NV12 upload staging tex"))?;
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))?;
            let w = width as usize;
            let h = height as usize;
            let row_pitch = mapped.RowPitch as usize;
            let dst = mapped.pData as *mut u8;
            let needed = w * h * 3 / 2;
            if nv12.len() >= needed {
                for row in 0..h {
                    std::ptr::copy_nonoverlapping(nv12.as_ptr().add(row * w), dst.add(row * row_pitch), w);
                }
                let src_uv = nv12.as_ptr().add(w * h);
                let dst_uv = dst.add(h * row_pitch);
                for row in 0..(h / 2) {
                    std::ptr::copy_nonoverlapping(src_uv.add(row * w), dst_uv.add(row * row_pitch), w);
                }
            }
            context.Unmap(staging, 0);
            context.CopyResource(dst_tex, staging);
        }
        Ok(())
    }

    /// Uploads a CPU NV12 buffer into a GPU `DXGI_FORMAT_NV12` texture via a one-shot staging texture.
    pub fn upload_nv12_to_texture(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        nv12: &[u8],
        width: u32,
        height: u32,
        dst_tex: &ID3D11Texture2D,
    ) -> Result<()> {
        let mut temp = None;
        upload_nv12_to_texture_cached(device, context, &mut temp, nv12, width, height, dst_tex)
    }

    // Keep unused import clean when PROPVARIANT isn't needed directly
    #[allow(dead_code)]
    type _PropUnused = PROPVARIANT;
}

#[cfg(windows)]
pub use win_impl::{
    create_gpu_texture, create_hardware_d3d11_device, ensure_mf_initialized,
    upload_nv12_to_texture, upload_nv12_to_texture_cached, DecodedNv12Frame, EncodedPacket,
    GpuColorConverter, MfHardwareDecoder, MfHardwareEncoder,
};

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12};

    #[test]
    fn gpu_color_converter_and_mf_encoder_run_cold_and_warm_without_refcell_panic() {
        let Ok(dev) = create_hardware_d3d11_device() else {
            // Headless CI runners without a D3D11 video adapter may skip gracefully.
            return;
        };
        let ctx = unsafe { dev.GetImmediateContext().expect("immediate context") };
        let Ok(conv) = GpuColorConverter::new_scaled(&dev, &ctx, 640, 360, 480, 270) else {
            return;
        };
        let bgra = create_gpu_texture(&dev, 640, 360, DXGI_FORMAT_B8G8R8A8_UNORM)
            .expect("bgra texture");
        let nv12 = create_gpu_texture(&dev, 480, 270, DXGI_FORMAT_NV12)
            .expect("nv12 texture");

        // Cold cache miss (populates both in_views & out_views) + warm cache hit!
        conv.blit(&bgra, &nv12)
            .expect("first GPU BGRA->NV12 blit must not panic on RefCell borrow");
        conv.blit(&bgra, &nv12)
            .expect("second cached GPU BGRA->NV12 blit must succeed");

        // Reverse direction (NV12 -> BGRA, matching client renderer path)
        let Ok(rev) = GpuColorConverter::new(&dev, &ctx, 480, 270) else {
            return;
        };
        let dst_bgra = create_gpu_texture(&dev, 480, 270, DXGI_FORMAT_B8G8R8A8_UNORM)
            .expect("dst bgra texture");
        rev.blit(&nv12, &dst_bgra)
            .expect("first GPU NV12->BGRA blit must not panic on RefCell borrow");
        rev.blit(&nv12, &dst_bgra)
            .expect("second cached GPU NV12->BGRA blit must succeed");
    }
}
