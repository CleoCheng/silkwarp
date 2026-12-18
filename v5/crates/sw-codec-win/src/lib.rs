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
            Foundation::{RECT, S_OK},
            Graphics::{
                Direct3D11::{
                    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext,
                    ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
                    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
                    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
                    D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_READ, D3D11_MAP_WRITE,
                    D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
                    D3D11_USAGE_STAGING, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0,
                    D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_COLOR_YCbCrA,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
                    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
                    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
                    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY, D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
                    D3D11_VPOV_DIMENSION_TEXTURE2D,
                },
                Dxgi::Common::{
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_TYPE,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT, DXGI_FORMAT_NV12,
                    DXGI_RATIONAL, DXGI_SAMPLE_DESC,
                },
            },
            Media::MediaFoundation::{
                ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaEventGenerator,
                IMFMediaType, IMFSample, IMFTransform, MFCreateDXGIDeviceManager,
                MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
                MFCreateSample, MFStartup, MFTEnumEx, MFMediaType_Video, MFNominalRange_16_235,
                MFVideoChromaSubsampling_MPEG2, MFVideoFormat_H264, MFVideoFormat_HEVC,
                MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709,
                MFVideoTransFunc_709, MFVideoTransferMatrix_BT709, MF_E_NO_EVENTS_AVAILABLE,
                MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
                MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
                MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE,
                MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
                MF_MT_VIDEO_CHROMA_SITING, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES,
                MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
                MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT,
                MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
                MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
                MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER,
                MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
                METransformHaveOutput, METransformNeedInput, MFSTARTUP_FULL,
                MFSampleExtension_CleanPoint, CODECAPI_AVEncCommonBufferSize,
                CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
                CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
                CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount,
                CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame,
                CODECAPI_AVEncVideoMaxQP, CODECAPI_AVEncVideoMinQP, CODECAPI_AVLowLatencyMode,
                CODECAPI_VideoEncoderDisplayContentType, eAVEncCommonRateControlMode_CBR,
                eAVEncH264VProfile_High,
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

    /// Balanced high-sharpness / low-latency hardware MFT preset (0=blurriest/fastest, 100=slowest/sharpest).
    /// 60 sits at the top of the real-time medium-complexity tier (34..=66) across Intel QSV, NVIDIA NVENC,
    /// and AMD AMF — preserving crisp 1px UI text edges while keeping 2K/4K hardware encode <5ms.
    pub const ENCODER_QUALITY_VS_SPEED: u32 = 60;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct EncoderRateParams {
        pub mean_bps: u32,
        pub max_bps: u32,
        pub vbv_bytes: u32,
        pub min_qp: u32,
        pub static_max_qp: u32,
        pub dynamic_max_qp: u32,
    }

    pub fn compute_encoder_rate_params(bitrate_kbps: u32) -> EncoderRateParams {
        let kb = bitrate_kbps.clamp(800, 80_000);
        let mean_bps = kb.saturating_mul(1_000);
        // 1.5x peak headroom lets sharp IDR / scroll / text-dense frames allocate crisp bits without macroblocking.
        let max_bps = kb.saturating_mul(1_500);
        // 500ms VBV buffer in bytes: (mean_bps / 8 bytes/sec) * 0.5s = mean_bps / 16,
        // clamped 256 KiB ..= 8 MiB, avoids CBR starving 4K IDR keyframes while keeping latency <5ms.
        let vbv_bytes = (mean_bps / 16).clamp(256 * 1024, 8 * 1024 * 1024);
        // Low MinQP allows static desktop frames to converge to near-lossless razor-sharp text (<80ms).
        let min_qp = if kb >= 25_000 {
            12
        } else if kb >= 12_000 {
            14
        } else {
            16
        };
        // Dynamic MaxQP (used ONLY when ICodecAPI::IsModifiable returns S_OK at runtime so weak-link
        // ABR can always relax MaxQP back up and NEVER overshoot CBR budget!).
        let dynamic_max_qp = if kb >= 25_000 {
            30
        } else if kb >= 12_000 {
            34
        } else if kb >= 6_000 {
            38
        } else {
            46
        };
        // Static MaxQP cap (used when MaxQP is init-only / not runtime-modifiable): safe universal ceiling
        // preventing pathological QP 48-51 mush while still letting ABR compress down to 800 kbps!
        let static_max_qp = 40;
        EncoderRateParams {
            mean_bps,
            max_bps,
            vbv_bytes,
            min_qp,
            static_max_qp,
            dynamic_max_qp,
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ColorConversionDirection {
        /// Host encoder path: BGRA8_UNORM (Full 0..255 sRGB/P709) -> NV12 (Studio 16..235 BT.709).
        BgraToNv12,
        /// Client renderer path: NV12 (Studio 16..235 BT.709) -> BGRA8_UNORM (Full 0..255 sRGB/P709).
        Nv12ToBgra,
    }

    /// Packs Win32 `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` bitfield per Microsoft `d3d11.h`.
    pub const fn pack_vp_color_space_bits(
        usage_video_processing: bool,
        rgb_limited_range: bool,
        bt709_matrix: bool,
        xvycc: bool,
        nominal_range: u32, // 0=UNDEFINED, 1=16_235, 2=0_255
    ) -> u32 {
        (usage_video_processing as u32)
            | ((rgb_limited_range as u32) << 1)
            | ((bt709_matrix as u32) << 2)
            | ((xvycc as u32) << 3)
            | ((nominal_range & 0x3) << 4)
    }

    /// Full-range 0..255 RGB (BGRA8_UNORM): RGB_Range=0 (Full), BT.709, Nominal_Range=2 (0..255) -> 0x24.
    pub const VP_COLOR_SPACE_RGB_FULL_BT709_BITS: u32 =
        pack_vp_color_space_bits(false, false, true, false, 2);

    /// Studio-range 16..235 YCbCr (NV12): RGB_Range=0, BT.709, Nominal_Range=1 (16..235) -> 0x14.
    pub const VP_COLOR_SPACE_YCBCR_STUDIO_BT709_BITS: u32 =
        pack_vp_color_space_bits(false, false, true, false, 1);

    /// Returns `(stream0_dxgi_cs, output_dxgi_cs, stream0_legacy_bits, output_legacy_bits)`.
    pub const fn color_space_pair_for_direction(
        dir: ColorConversionDirection,
    ) -> (DXGI_COLOR_SPACE_TYPE, DXGI_COLOR_SPACE_TYPE, u32, u32) {
        match dir {
            ColorConversionDirection::BgraToNv12 => (
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,      // Input Stream 0: BGRA Full 0..255
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,  // Output: NV12 BT.709 Studio 16..235
                VP_COLOR_SPACE_RGB_FULL_BT709_BITS,           // 0x24
                VP_COLOR_SPACE_YCBCR_STUDIO_BT709_BITS,       // 0x14
            ),
            ColorConversionDirection::Nv12ToBgra => (
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,  // Input Stream 0: NV12 BT.709 Studio 16..235
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,      // Output: BGRA Full 0..255
                VP_COLOR_SPACE_YCBCR_STUDIO_BT709_BITS,       // 0x14
                VP_COLOR_SPACE_RGB_FULL_BT709_BITS,           // 0x24
            ),
        }
    }

    unsafe fn apply_bt709_colorimetry(mt: &IMFMediaType) {
        let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_CHROMA_SITING, MFVideoChromaSubsampling_MPEG2.0 as u32);
    }

    unsafe fn apply_encoder_codec_api(
        api: &ICodecAPI,
        codec: VideoCodec,
        fps: u32,
        bitrate_kbps: u32,
        max_qp_modifiable: bool,
        post_type_refresh: bool,
    ) {
        let p = compute_encoder_rate_params(bitrate_kbps);
        let effective_max_qp = if max_qp_modifiable {
            p.dynamic_max_qp
        } else {
            p.static_max_qp
        };
        if !post_type_refresh {
            let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            let _ = api.SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
            );
            let gop_frames = fps.max(1).saturating_mul(10);
            let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(gop_frames));
            let _ = api.SetValue(&CODECAPI_VideoEncoderDisplayContentType, &VARIANT::from(0u32));
            let _ = api.SetValue(&CODECAPI_AVEncVideoMaxQP, &VARIANT::from(effective_max_qp));
        } else if max_qp_modifiable {
            let _ = api.SetValue(&CODECAPI_AVEncVideoMaxQP, &VARIANT::from(effective_max_qp));
        }
        let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(p.mean_bps));
        let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(p.max_bps));
        let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &VARIANT::from(p.vbv_bytes));
        let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
        let _ = api.SetValue(
            &CODECAPI_AVEncCommonQualityVsSpeed,
            &VARIANT::from(ENCODER_QUALITY_VS_SPEED),
        );
        let _ = api.SetValue(&CODECAPI_AVEncVideoMinQP, &VARIANT::from(p.min_qp));
        if codec == VideoCodec::H264 {
            let _ = api.SetValue(&CODECAPI_AVEncH264CABACEnable, &VARIANT::from(true));
        }
    }

    /// GPU color-space converter & hardware scaler (`BGRA8_UNORM <-> NV12`) powered by `ID3D11VideoProcessor`.
    /// Caches `OutputView` (and single-surface `InputView`) COM handles across frames and enforces explicit
    /// direction-aware BT.709 colorimetry (`BGRA Full 0..255 <-> NV12 Studio 16..235`) + `OPTIMAL_QUALITY` scaling.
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
            Self::new_with_direction(device, context, width, height, ColorConversionDirection::BgraToNv12)
        }

        pub fn new_with_direction(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            width: u32,
            height: u32,
            direction: ColorConversionDirection,
        ) -> Result<Self> {
            Self::new_scaled_with_direction(device, context, width, height, width, height, direction)
        }

        pub fn new_scaled(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            in_width: u32,
            in_height: u32,
            out_width: u32,
            out_height: u32,
        ) -> Result<Self> {
            Self::new_scaled_with_direction(
                device,
                context,
                in_width,
                in_height,
                out_width,
                out_height,
                ColorConversionDirection::BgraToNv12,
            )
        }

        pub fn new_scaled_with_direction(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            in_width: u32,
            in_height: u32,
            out_width: u32,
            out_height: u32,
            direction: ColorConversionDirection,
        ) -> Result<Self> {
            Self::new_scaled_with_fps(
                device, context, in_width, in_height, out_width, out_height, direction, 60,
            )
        }

        #[allow(clippy::too_many_arguments)]
        pub fn new_scaled_with_fps(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            in_width: u32,
            in_height: u32,
            out_width: u32,
            out_height: u32,
            direction: ColorConversionDirection,
            fps: u32,
        ) -> Result<Self> {
            let video_device: ID3D11VideoDevice = device
                .cast()
                .context("ID3D11Device does not expose ID3D11VideoDevice")?;
            let video_context: ID3D11VideoContext = context
                .cast()
                .context("ID3D11DeviceContext does not expose ID3D11VideoContext")?;
            let in_w = in_width.max(64);
            let in_h = in_height.max(64);
            let out_w = out_width.max(64);
            let out_h = out_height.max(64);
            let clamped_fps = fps.clamp(
                u32::from(sw_proto::MIN_TARGET_FPS),
                u32::from(sw_proto::MAX_TARGET_FPS),
            );
            unsafe {
                // Prefer OPTIMAL_QUALITY (multi-tap GPU scaling & high-precision chroma) with safe fallbacks.
                let usage_tiers = [
                    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
                    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                    D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                ];
                let mut created: Option<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> = None;
                let mut last_err: Option<anyhow::Error> = None;
                for usage in usage_tiers {
                    let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                        InputFrameRate: DXGI_RATIONAL {
                            Numerator: clamped_fps,
                            Denominator: 1,
                        },
                        InputWidth: in_w,
                        InputHeight: in_h,
                        OutputFrameRate: DXGI_RATIONAL {
                            Numerator: clamped_fps,
                            Denominator: 1,
                        },
                        OutputWidth: out_w,
                        OutputHeight: out_h,
                        Usage: usage,
                    };
                    match video_device
                        .CreateVideoProcessorEnumerator(&content_desc)
                        .context("CreateVideoProcessorEnumerator failed")
                        .and_then(|en| {
                            let proc = video_device
                                .CreateVideoProcessor(&en, 0)
                                .context("CreateVideoProcessor failed")?;
                            Ok((en, proc))
                        }) {
                        Ok(pair) => {
                            if usage != D3D11_VIDEO_USAGE_OPTIMAL_QUALITY {
                                tracing::debug!(
                                    ?usage,
                                    in_w,
                                    in_h,
                                    out_w,
                                    out_h,
                                    "ID3D11VideoProcessor fell back from OPTIMAL_QUALITY"
                                );
                            }
                            created = Some(pair);
                            break;
                        }
                        Err(e) => {
                            last_err = Some(e);
                        }
                    }
                }
                let (enumerator, processor) = created
                    .ok_or_else(|| last_err.unwrap_or_else(|| anyhow!("CreateVideoProcessor failed")))?;

                // Prefer D3D11.1 DXGI_COLOR_SPACE_TYPE APIs; fall back exclusively to D3D11.0 bitfields
                // (never call legacy ColorSpace after ColorSpace1 so drivers cannot overwrite the DXGI enum!).
                let (stream_dxgi_cs, output_dxgi_cs, stream_legacy_bits, output_legacy_bits) =
                    color_space_pair_for_direction(direction);
                if let Ok(vc1) = context.cast::<ID3D11VideoContext1>() {
                    vc1.VideoProcessorSetStreamColorSpace1(&processor, 0, stream_dxgi_cs);
                    vc1.VideoProcessorSetOutputColorSpace1(&processor, output_dxgi_cs);
                } else {
                    let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                        _bitfield: stream_legacy_bits,
                    };
                    let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                        _bitfield: output_legacy_bits,
                    };
                    video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
                    video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
                }

                // Disable hidden Intel/AMD driver auto-processing (denoise / ACE / deinterlace heuristics)
                // that smears crisp 1px desktop text strokes.
                video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

                match direction {
                    ColorConversionDirection::Nv12ToBgra => {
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
                    }
                    ColorConversionDirection::BgraToNv12 => {
                        let bg = D3D11_VIDEO_COLOR {
                            Anonymous: D3D11_VIDEO_COLOR_0 {
                                YCbCr: D3D11_VIDEO_COLOR_YCbCrA {
                                    Y: 16.0 / 255.0,
                                    Cb: 128.0 / 255.0,
                                    Cr: 128.0 / 255.0,
                                    A: 1.0,
                                },
                            },
                        };
                        video_context.VideoProcessorSetOutputBackgroundColor(&processor, true, &bg);
                    }
                }
                Ok(Self {
                    video_device,
                    video_context,
                    enumerator,
                    processor,
                    in_views: RefCell::new(HashMap::with_capacity(4)),
                    out_views: RefCell::new(HashMap::with_capacity(4)),
                    in_width: in_w,
                    in_height: in_h,
                    out_width: out_w,
                    out_height: out_h,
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
        max_qp_modifiable: bool,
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
            let fps = fps.clamp(
                u32::from(sw_proto::MIN_TARGET_FPS),
                u32::from(sw_proto::MAX_TARGET_FPS),
            );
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

            // Stage 1 ICodecAPI setup (pre-SetOutputType for init-only static properties):
            // low-latency 0-B-frame CBR with QualityVsSpeed=60, 1.5x peak headroom, 500ms VBV,
            // low MinQP, IsModifiable-guarded MaxQP, desktop content hint, and H.264 CABAC.
            let codec_api = mft.cast::<ICodecAPI>().ok();
            let max_qp_modifiable = codec_api
                .as_ref()
                .is_some_and(|api| unsafe { api.IsModifiable(&CODECAPI_AVEncVideoMaxQP) == S_OK });
            if let Some(api) = &codec_api {
                unsafe {
                    apply_encoder_codec_api(api, codec, fps, bitrate_kbps, max_qp_modifiable, false);
                }
            }

            let rate_params = compute_encoder_rate_params(bitrate_kbps);
            unsafe {
                let build_out_type = |with_color_and_profile: bool| -> Result<IMFMediaType> {
                    let out_type: IMFMediaType = MFCreateMediaType()?;
                    out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    out_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                    out_type.SetUINT32(&MF_MT_AVG_BITRATE, rate_params.mean_bps)?;
                    out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                    out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
                    out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps.max(1), 1))?;
                    out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
                    if with_color_and_profile {
                        apply_bt709_colorimetry(&out_type);
                        if codec == VideoCodec::H264 {
                            let _ = out_type.SetUINT32(
                                &MF_MT_MPEG2_PROFILE,
                                eAVEncH264VProfile_High.0 as u32,
                            );
                        }
                    }
                    Ok(out_type)
                };

                let out_type_rich = build_out_type(true)?;
                if let Err(err) = mft.SetOutputType(0, &out_type_rich, 0) {
                    tracing::warn!(
                        %err,
                        codec = codec.name(),
                        "MF encoder rejected BT.709/High output media type; falling back to plain output type"
                    );
                    let out_type_plain = build_out_type(false)?;
                    mft.SetOutputType(0, &out_type_plain, 0)
                        .context("MF encoder SetOutputType failed")?;
                }

                let build_in_type = |with_color: bool| -> Result<IMFMediaType> {
                    let in_type: IMFMediaType = MFCreateMediaType()?;
                    in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                    in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                    in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
                    in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps.max(1), 1))?;
                    in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
                    if with_color {
                        apply_bt709_colorimetry(&in_type);
                    }
                    Ok(in_type)
                };

                let in_type_rich = build_in_type(true)?;
                if let Err(err) = mft.SetInputType(0, &in_type_rich, 0) {
                    tracing::warn!(
                        %err,
                        codec = codec.name(),
                        "MF encoder rejected BT.709 NV12 input media type; falling back to plain NV12 input type"
                    );
                    let in_type_plain = build_in_type(false)?;
                    mft.SetInputType(0, &in_type_plain, 0)
                        .context("MF encoder SetInputType(NV12) failed")?;
                }

                // Stage 2 ICodecAPI refresh (post-SetInputType, pre-BEGIN_STREAMING): prevents Intel QSV
                // and AMD AMF drivers from silently resetting QualityVsSpeed=60 or QP/rate params on type negotiation!
                if let Some(api) = &codec_api {
                    apply_encoder_codec_api(api, codec, fps, bitrate_kbps, max_qp_modifiable, true);
                }

                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }

            let converter = GpuColorConverter::new_scaled_with_fps(
                &device,
                &context,
                src_width,
                src_height,
                width,
                height,
                ColorConversionDirection::BgraToNv12,
                fps,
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
                quality_vs_speed = ENCODER_QUALITY_VS_SPEED,
                max_qp_modifiable,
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
                max_qp_modifiable,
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

        pub fn target_fps(&self) -> u32 {
            self.fps
        }

        /// Dynamically updates target bitrate, 1.5x peak headroom, 500ms VBV, and (when runtime-modifiable)
        /// MinQP/MaxQP **mid-stream with zero restart / zero black screen**.
        pub fn set_bitrate_kbps(&self, bitrate_kbps: u32) -> bool {
            let Some(api) = &self.codec_api else {
                return false;
            };
            let p = compute_encoder_rate_params(bitrate_kbps);
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(p.max_bps));
                let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &VARIANT::from(p.vbv_bytes));
                if self.max_qp_modifiable {
                    let _ = api.SetValue(&CODECAPI_AVEncVideoMinQP, &VARIANT::from(p.min_qp));
                    let _ = api.SetValue(&CODECAPI_AVEncVideoMaxQP, &VARIANT::from(p.dynamic_max_qp));
                }
                api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(p.mean_bps))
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
                            // Refresh output type after stream-change notice, preserving BT.709 colorimetry.
                            if let Ok(mt) = self.mft.GetOutputAvailableType(0, 0).or_else(|_| self.mft.GetOutputCurrentType(0)) {
                                let p = compute_encoder_rate_params(self.bitrate_kbps);
                                let _ = mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(self.width, self.height));
                                let _ = mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(self.fps.max(1), 1));
                                let _ = mt.SetUINT32(&MF_MT_AVG_BITRATE, p.mean_bps);
                                apply_bt709_colorimetry(&mt);
                                if self.mft.SetOutputType(0, &mt, 0).is_err() {
                                    if let Ok(plain_mt) = self.mft.GetOutputAvailableType(0, 0).or_else(|_| self.mft.GetOutputCurrentType(0)) {
                                        let _ = plain_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(self.width, self.height));
                                        let _ = plain_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(self.fps.max(1), 1));
                                        let _ = plain_mt.SetUINT32(&MF_MT_AVG_BITRATE, p.mean_bps);
                                        let _ = self.mft.SetOutputType(0, &plain_mt, 0);
                                    }
                                }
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
    color_space_pair_for_direction, compute_encoder_rate_params, create_gpu_texture,
    create_hardware_d3d11_device, ensure_mf_initialized, pack_vp_color_space_bits,
    upload_nv12_to_texture, upload_nv12_to_texture_cached, ColorConversionDirection,
    DecodedNv12Frame, EncodedPacket, EncoderRateParams, GpuColorConverter, MfHardwareDecoder,
    MfHardwareEncoder, ENCODER_QUALITY_VS_SPEED, VP_COLOR_SPACE_RGB_FULL_BT709_BITS,
    VP_COLOR_SPACE_YCBCR_STUDIO_BT709_BITS,
};

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use sw_proto::VideoCodec;
    use windows::Win32::Graphics::{
        Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_STAGING,
        },
        Dxgi::Common::{
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
        },
    };

    #[test]
    fn vp_color_space_bitfield_and_direction_mapping_exact() {
        assert_eq!(VP_COLOR_SPACE_RGB_FULL_BT709_BITS, 0x24);
        assert_eq!(VP_COLOR_SPACE_YCBCR_STUDIO_BT709_BITS, 0x14);
        assert_eq!(pack_vp_color_space_bits(false, false, true, false, 2), 0x24);
        assert_eq!(pack_vp_color_space_bits(false, false, true, false, 1), 0x14);
        assert_eq!(pack_vp_color_space_bits(true, true, true, true, 3), 0x3F);

        let (enc_in_dxgi, enc_out_dxgi, enc_in_bits, enc_out_bits) =
            color_space_pair_for_direction(ColorConversionDirection::BgraToNv12);
        let (dec_in_dxgi, dec_out_dxgi, dec_in_bits, dec_out_bits) =
            color_space_pair_for_direction(ColorConversionDirection::Nv12ToBgra);

        assert_eq!(enc_in_dxgi, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
        assert_eq!(enc_out_dxgi, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
        assert_eq!(enc_in_bits, 0x24);
        assert_eq!(enc_out_bits, 0x14);

        // Decode direction MUST be the exact inverse of encode direction
        assert_eq!(dec_in_dxgi, enc_out_dxgi);
        assert_eq!(dec_out_dxgi, enc_in_dxgi);
        assert_eq!(dec_in_bits, enc_out_bits);
        assert_eq!(dec_out_bits, enc_in_bits);
    }

    #[test]
    fn encoder_rate_params_quality_vbv_and_qp_tiers() {
        assert_eq!(ENCODER_QUALITY_VS_SPEED, 60);

        let p35 = compute_encoder_rate_params(35_000);
        assert_eq!(p35.mean_bps, 35_000_000);
        assert_eq!(p35.max_bps, 52_500_000);
        assert_eq!(p35.vbv_bytes, 2_187_500);
        assert_eq!(p35.min_qp, 12);
        assert_eq!(p35.dynamic_max_qp, 30);
        assert_eq!(p35.static_max_qp, 40);

        let p20 = compute_encoder_rate_params(20_000);
        assert_eq!(p20.mean_bps, 20_000_000);
        assert_eq!(p20.max_bps, 30_000_000);
        assert_eq!(p20.vbv_bytes, 1_250_000);
        assert_eq!(p20.min_qp, 14);
        assert_eq!(p20.dynamic_max_qp, 34);
        assert_eq!(p20.static_max_qp, 40);

        let p1 = compute_encoder_rate_params(1_000);
        assert_eq!(p1.mean_bps, 1_000_000);
        assert_eq!(p1.max_bps, 1_500_000);
        assert_eq!(p1.vbv_bytes, 262_144);
        assert_eq!(p1.min_qp, 16);
        assert_eq!(p1.dynamic_max_qp, 46);
        assert_eq!(p1.static_max_qp, 40);

        // Extreme high bitrate clamps safely to 80 Mbps
        let p_max = compute_encoder_rate_params(200_000);
        assert_eq!(p_max.mean_bps, 80_000_000);
        assert_eq!(p_max.max_bps, 120_000_000);
        assert_eq!(p_max.vbv_bytes, 5_000_000);
    }

    #[test]
    fn gpu_color_converter_and_mf_encoder_run_cold_and_warm_without_refcell_panic() {
        let Ok(dev) = create_hardware_d3d11_device() else {
            // Headless CI runners without a D3D11 video adapter may skip gracefully.
            return;
        };
        let ctx = unsafe { dev.GetImmediateContext().expect("immediate context") };
        let Ok(conv) = GpuColorConverter::new_scaled_with_direction(
            &dev,
            &ctx,
            640,
            360,
            480,
            270,
            ColorConversionDirection::BgraToNv12,
        ) else {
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
        let Ok(rev) = GpuColorConverter::new_with_direction(
            &dev,
            &ctx,
            480,
            270,
            ColorConversionDirection::Nv12ToBgra,
        ) else {
            return;
        };
        let dst_bgra = create_gpu_texture(&dev, 480, 270, DXGI_FORMAT_B8G8R8A8_UNORM)
            .expect("dst bgra texture");
        rev.blit(&nv12, &dst_bgra)
            .expect("first GPU NV12->BGRA blit must not panic on RefCell borrow");
        rev.blit(&nv12, &dst_bgra)
            .expect("second cached GPU NV12->BGRA blit must succeed");
    }

    #[test]
    fn gpu_color_roundtrip_preserves_full_black_white_and_bt709_primaries() {
        let Ok(dev) = create_hardware_d3d11_device() else {
            return;
        };
        let ctx = unsafe { dev.GetImmediateContext().expect("immediate context") };
        let w = 128u32;
        let h = 128u32;
        let Ok(enc_conv) = GpuColorConverter::new_with_direction(
            &dev,
            &ctx,
            w,
            h,
            ColorConversionDirection::BgraToNv12,
        ) else {
            return;
        };
        let Ok(dec_conv) = GpuColorConverter::new_with_direction(
            &dev,
            &ctx,
            w,
            h,
            ColorConversionDirection::Nv12ToBgra,
        ) else {
            return;
        };

        let src_bgra = create_gpu_texture(&dev, w, h, DXGI_FORMAT_B8G8R8A8_UNORM).expect("src bgra");
        let nv12 = create_gpu_texture(&dev, w, h, DXGI_FORMAT_NV12).expect("nv12");
        let dst_bgra = create_gpu_texture(&dev, w, h, DXGI_FORMAT_B8G8R8A8_UNORM).expect("dst bgra");

        // Construct 6 uniform horizontal bands (each >=20px tall so interior samples avoid 4:2:0 boundary bleed):
        // 0: Pure black (0,0,0), 1: Dark UI gray (18,24,38), 2: Pure white (255,255,255),
        // 3: BT.709 Red (255,0,0), 4: BT.709 Green (0,255,0), 5: BT.709 Blue (0,0,255).
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            let (r, g, b) = match y {
                0..20 => (0u8, 0u8, 0u8),
                20..40 => (18u8, 24u8, 38u8),
                40..60 => (255u8, 255u8, 255u8),
                60..80 => (255u8, 0u8, 0u8),
                80..100 => (0u8, 255u8, 0u8),
                _ => (0u8, 0u8, 255u8),
            };
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                pixels[off] = b;
                pixels[off + 1] = g;
                pixels[off + 2] = r;
                pixels[off + 3] = 255;
            }
        }
        unsafe {
            ctx.UpdateSubresource(&src_bgra, 0, None, pixels.as_ptr().cast(), w * 4, 0);
        }

        enc_conv.blit(&src_bgra, &nv12).expect("BgraToNv12 blit");
        dec_conv.blit(&nv12, &dst_bgra).expect("Nv12ToBgra blit");

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        unsafe {
            dev.CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .expect("staging texture");
        }
        let staging = staging.expect("non-null staging");
        let sample_rgb = |data: *const u8, pitch: usize, x: u32, y: u32| -> (u8, u8, u8) {
            unsafe {
                let px = data.add((y as usize) * pitch + (x as usize) * 4);
                (*px.add(2), *px.add(1), *px)
            }
        };

        unsafe {
            ctx.CopyResource(&staging, &dst_bgra);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("map staging");
            let base = mapped.pData as *const u8;
            let pitch = mapped.RowPitch as usize;

            let (r_blk, g_blk, b_blk) = sample_rgb(base, pitch, 64, 10);
            let (r_gry, g_gry, b_gry) = sample_rgb(base, pitch, 64, 30);
            let (r_wht, g_wht, b_wht) = sample_rgb(base, pitch, 64, 50);
            let (r_red, g_red, b_red) = sample_rgb(base, pitch, 64, 70);
            let (r_grn, g_grn, b_grn) = sample_rgb(base, pitch, 64, 90);
            let (r_blu, g_blu, b_blu) = sample_rgb(base, pitch, 64, 114);
            ctx.Unmap(&staging, 0);

            assert!(
                r_blk <= 4 && g_blk <= 4 && b_blk <= 4,
                "pure black must stay <= 4 (not lifted to studio 16!), got ({r_blk},{g_blk},{b_blk})"
            );
            assert!(
                r_wht >= 251 && g_wht >= 251 && b_wht >= 251,
                "pure white must stay >= 251 (not crushed to studio 235!), got ({r_wht},{g_wht},{b_wht})"
            );
            assert!(
                (i32::from(r_gry) - 18).abs() <= 6
                    && (i32::from(g_gry) - 24).abs() <= 6
                    && (i32::from(b_gry) - 38).abs() <= 6,
                "dark UI gray (18,24,38) drift > 6: got ({r_gry},{g_gry},{b_gry})"
            );
            assert!(
                (i32::from(r_red) - 255).abs() <= 8 && g_red <= 8 && b_red <= 8,
                "BT.709 pure red drift > 8: got ({r_red},{g_red},{b_red})"
            );
            assert!(
                r_grn <= 8 && (i32::from(g_grn) - 255).abs() <= 8 && b_grn <= 8,
                "BT.709 pure green drift > 8: got ({r_grn},{g_grn},{b_grn})"
            );
            assert!(
                r_blu <= 8 && g_blu <= 8 && (i32::from(b_blu) - 255).abs() <= 8,
                "BT.709 pure blue drift > 8: got ({r_blu},{g_blu},{b_blu})"
            );
        }
    }

    #[test]
    fn mf_hardware_encoder_initializes_and_encodes_with_quality_60_and_bt709() {
        let Ok(dev) = create_hardware_d3d11_device() else {
            return;
        };
        let ctx = unsafe { dev.GetImmediateContext().expect("immediate context") };
        // Headless CI VMs (e.g. GitHub Actions windows-latest without a physical GPU video engine)
        // expose no D3D11 VideoProcessor; skip cleanly just like the sibling GPU round-trip tests.
        if GpuColorConverter::new_with_direction(
            &dev,
            &ctx,
            640,
            360,
            ColorConversionDirection::BgraToNv12,
        )
        .is_err()
        {
            return;
        }
        let Ok(bgra) = create_gpu_texture(&dev, 640, 360, DXGI_FORMAT_B8G8R8A8_UNORM) else {
            return;
        };
        let pattern = vec![0x44u8; 640 * 360 * 4];
        unsafe {
            ctx.UpdateSubresource(&bgra, 0, None, pattern.as_ptr().cast(), 640 * 4, 0);
        }

        let mut tested_any = false;
        for codec in [VideoCodec::Hevc, VideoCodec::H264] {
            let Ok(mut enc) = MfHardwareEncoder::new(
                dev.clone(),
                ctx.clone(),
                codec,
                640,
                360,
                60,
                35_000,
            ) else {
                continue;
            };
            tested_any = true;
            let mut got_packet = false;
            for i in 0..8 {
                let pkts = enc
                    .encode_bgra(&bgra, i == 0)
                    .expect("encode_bgra must succeed");
                if pkts.iter().any(|p| !p.bytes.is_empty()) {
                    got_packet = true;
                    break;
                }
            }
            assert!(got_packet, "encoder ({}) must emit encoded bitstream", codec.name());
            assert!(
                enc.set_bitrate_kbps(12_000),
                "dynamic set_bitrate_kbps must return true for {}",
                codec.name()
            );
            assert!(
                enc.set_bitrate_kbps(35_000),
                "dynamic set_bitrate_kbps(35M) must return true for {}",
                codec.name()
            );
        }
        if !tested_any && std::env::var_os("CI").is_some() {
            return;
        }
        assert!(tested_any, "at least one MF hardware encoder must initialize");
    }

    #[test]
    fn t_fps_02_mf_encoder_supports_120_and_144_hz_high_refresh() {
        let Ok(dev) = create_hardware_d3d11_device() else {
            return;
        };
        let ctx = unsafe { dev.GetImmediateContext().expect("immediate context") };
        if GpuColorConverter::new_scaled_with_fps(
            &dev,
            &ctx,
            640,
            360,
            640,
            360,
            ColorConversionDirection::BgraToNv12,
            144,
        )
        .is_err()
        {
            return;
        }
        let Ok(bgra) = create_gpu_texture(&dev, 640, 360, DXGI_FORMAT_B8G8R8A8_UNORM) else {
            return;
        };
        let pattern = vec![0x66u8; 640 * 360 * 4];
        unsafe {
            ctx.UpdateSubresource(&bgra, 0, None, pattern.as_ptr().cast(), 640 * 4, 0);
        }

        for target_fps in [120u32, 144u32] {
            let enc_res = MfHardwareEncoder::new(
                dev.clone(),
                ctx.clone(),
                VideoCodec::Hevc,
                640,
                360,
                target_fps,
                35_000,
            )
            .or_else(|_| {
                MfHardwareEncoder::new(
                    dev.clone(),
                    ctx.clone(),
                    VideoCodec::H264,
                    640,
                    360,
                    target_fps,
                    35_000,
                )
            });
            let Ok(mut enc) = enc_res else {
                if std::env::var_os("CI").is_some() {
                    return;
                }
                panic!("MF hardware encoder failed to initialize at {target_fps}fps");
            };
            assert_eq!(enc.target_fps(), target_fps);
            let mut got_packet = false;
            for i in 0..8 {
                let pkts = enc
                    .encode_bgra(&bgra, i == 0)
                    .expect("high-refresh encode_bgra must succeed");
                if pkts.iter().any(|p| !p.bytes.is_empty()) {
                    got_packet = true;
                    break;
                }
            }
            assert!(got_packet, "encoder must emit frames at {target_fps}fps");
        }
    }
}
