/**
 * SilkWarp v5 HarmonyOS NEXT (OpenHarmony API 12+) Native NAPI Module.
 *
 * Bridges:
 *  - Rust `sw-ffi` (`silkwarp_v5.h`) encrypted UDP / FEC / GCC-ABR transport
 *  - `XComponent` (`OH_NativeXComponent` -> `OHNativeWindow`) zero-copy display surface
 *  - `AVCodec` (`OH_VideoDecoder`) hardware AV1/HEVC/H.264 decoding directly to `OHNativeWindow`
 *  - `OHAudio` (`OH_AudioRenderer` `AUDIOSTREAM_LATENCY_MODE_FAST`) 48kHz stereo PCM playback
 */

#include <napi/native_api.h>
#include <ace/xcomponent/native_interface_xcomponent.h>
#include <multimedia/player_framework/native_avcodec_videodecoder.h>
#include <multimedia/player_framework/native_avcapability.h>
#include <multimedia/player_framework/native_avcodec_base.h>
#include <multimedia/player_framework/native_avformat.h>
#include <multimedia/player_framework/native_avbuffer.h>
#include <native_window/external_window.h>
#include <ohaudio/native_audiorenderer.h>
#include <ohaudio/native_audiostreambuilder.h>
#include <hilog/log.h>

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <cstring>
#include <deque>
#include <mutex>
#include <string>
#include <vector>

#include "silkwarp_v5.h"

#undef LOG_TAG
#define LOG_TAG "SilkWarpV5"

namespace {

struct PendingAnnexB {
    std::vector<uint8_t> bytes;
    int64_t pts_us = 0;
    bool is_keyframe = false;
};

struct OhosEngineState {
    // Dedicated mutex protecting `client` handle lifecycle and all `sw_client_*` FFI calls.
    // LOCK-ORDER INVARIANT:
    //  1. NEVER acquire `client_mu` inside any FFI / AVCodec / OHAudio / XComponent callback.
    //  2. NEVER hold `mu` or `audio_mu` while calling `sw_client_disconnect` / `sw_client_connect*` / `sw_client_destroy`.
    //  3. Never hold more than one mutex simultaneously (`client_mu`, `mu`, `audio_mu` are strictly disjoint).
    std::mutex client_mu;
    SwClientHandle* client = nullptr;

    // Protects XComponent `window`, `OH_VideoDecoder`, and frame/buffer queues.
    std::mutex mu;
    OHNativeWindow* window = nullptr;
    OH_AVCodec* vdec = nullptr;
    uint8_t active_codec = 0;
    uint16_t active_w = 0;
    uint16_t active_h = 0;

    std::deque<PendingAnnexB> pending_frames;
    std::deque<std::pair<uint32_t, OH_AVBuffer*>> free_in_buffers;

    // 48kHz stereo low-latency PCM ring buffer for OHAudio callback
    std::mutex audio_mu;
    std::deque<int16_t> pcm_ring;
    OH_AudioRenderer* audio_renderer = nullptr;
    OH_AudioStreamBuilder* audio_builder = nullptr;
};

static OhosEngineState g_state;

static bool read_named_string(napi_env env, napi_value obj, const char* key, std::string& out) {
    bool has_prop = false;
    if (napi_has_named_property(env, obj, key, &has_prop) != napi_ok || !has_prop) {
        return false;
    }
    napi_value val = nullptr;
    if (napi_get_named_property(env, obj, key, &val) != napi_ok || !val) {
        return false;
    }
    napi_valuetype vt = napi_undefined;
    if (napi_typeof(env, val, &vt) != napi_ok || vt != napi_string) {
        return false;
    }
    size_t len = 0;
    if (napi_get_value_string_utf8(env, val, nullptr, 0, &len) != napi_ok) {
        return false;
    }
    std::string buf(len + 1, '\0');
    size_t copied = 0;
    if (napi_get_value_string_utf8(env, val, buf.data(), buf.size(), &copied) != napi_ok) {
        return false;
    }
    buf.resize(copied);
    out = std::move(buf);
    return true;
}

static bool read_named_int32(napi_env env, napi_value obj, const char* key, int32_t& out) {
    bool has_prop = false;
    if (napi_has_named_property(env, obj, key, &has_prop) != napi_ok || !has_prop) {
        return false;
    }
    napi_value val = nullptr;
    if (napi_get_named_property(env, obj, key, &val) != napi_ok || !val) {
        return false;
    }
    napi_valuetype vt = napi_undefined;
    if (napi_typeof(env, val, &vt) != napi_ok || vt != napi_number) {
        return false;
    }
    return napi_get_value_int32(env, val, &out) == napi_ok;
}

static bool read_named_bool(napi_env env, napi_value obj, const char* key, bool& out) {
    bool has_prop = false;
    if (napi_has_named_property(env, obj, key, &has_prop) != napi_ok || !has_prop) {
        return false;
    }
    napi_value val = nullptr;
    if (napi_get_named_property(env, obj, key, &val) != napi_ok || !val) {
        return false;
    }
    napi_valuetype vt = napi_undefined;
    if (napi_typeof(env, val, &vt) != napi_ok || vt != napi_boolean) {
        return false;
    }
    return napi_get_value_bool(env, val, &out) == napi_ok;
}

static bool extract_byte_view(napi_env env, napi_value val, const uint8_t** data_out, size_t* len_out) {
    bool is_ab = false;
    if (napi_is_arraybuffer(env, val, &is_ab) == napi_ok && is_ab) {
        void* data = nullptr;
        size_t len = 0;
        if (napi_get_arraybuffer_info(env, val, &data, &len) == napi_ok && data && len > 0) {
            *data_out = static_cast<const uint8_t*>(data);
            *len_out = len;
            return true;
        }
        return false;
    }
    bool is_ta = false;
    if (napi_is_typedarray(env, val, &is_ta) == napi_ok && is_ta) {
        napi_typedarray_type type{};
        size_t length = 0;
        void* data = nullptr;
        napi_value ab = nullptr;
        size_t byte_offset = 0;
        if (napi_get_typedarray_info(env, val, &type, &length, &data, &ab, &byte_offset) == napi_ok && data && length > 0) {
            size_t elem_size = 1;
            if (type == napi_int16_array || type == napi_uint16_array) elem_size = 2;
            else if (type == napi_int32_array || type == napi_uint32_array || type == napi_float32_array) elem_size = 4;
            else if (type == napi_float64_array || type == napi_bigint64_array || type == napi_biguint64_array) elem_size = 8;
            *data_out = static_cast<const uint8_t*>(data);
            *len_out = length * elem_size;
            return true;
        }
    }
    return false;
}

static int32_t on_audio_write_data(
    OH_AudioRenderer*,
    void*,
    void* buffer,
    int32_t length
) {
    auto* dst = static_cast<int16_t*>(buffer);
    size_t want_samples = static_cast<size_t>(length) / sizeof(int16_t);
    std::lock_guard<std::mutex> lk(g_state.audio_mu);
    for (size_t i = 0; i < want_samples; ++i) {
        if (!g_state.pcm_ring.empty()) {
            dst[i] = g_state.pcm_ring.front();
            g_state.pcm_ring.pop_front();
        } else {
            dst[i] = 0;
        }
    }
    return 0;
}

static void start_ohaudio_locked() {
    if (g_state.audio_renderer) return;
    OH_AudioStreamBuilder_Create(&g_state.audio_builder, AUDIOSTREAM_TYPE_RENDERER);
    if (!g_state.audio_builder) return;

    OH_AudioStreamBuilder_SetSamplingRate(g_state.audio_builder, 48000);
    OH_AudioStreamBuilder_SetChannelCount(g_state.audio_builder, 2);
    OH_AudioStreamBuilder_SetSampleFormat(g_state.audio_builder, AUDIOSTREAM_SAMPLE_S16LE);
    OH_AudioStreamBuilder_SetLatencyMode(g_state.audio_builder, AUDIOSTREAM_LATENCY_MODE_FAST);
    OH_AudioStreamBuilder_SetRendererInfo(g_state.audio_builder, AUDIOSTREAM_USAGE_GAME);

    OH_AudioRenderer_Callbacks cbs{};
    cbs.OH_AudioRenderer_OnWriteData = &on_audio_write_data;
    OH_AudioStreamBuilder_SetRendererCallback(g_state.audio_builder, cbs, nullptr);

    if (OH_AudioStreamBuilder_GenerateRenderer(g_state.audio_builder, &g_state.audio_renderer) == AUDIOSTREAM_SUCCESS) {
        OH_AudioRenderer_Start(g_state.audio_renderer);
    }
}

static void stop_ohaudio() {
    OH_AudioRenderer* renderer = nullptr;
    OH_AudioStreamBuilder* builder = nullptr;
    {
        std::lock_guard<std::mutex> lk(g_state.audio_mu);
        renderer = g_state.audio_renderer;
        builder = g_state.audio_builder;
        g_state.audio_renderer = nullptr;
        g_state.audio_builder = nullptr;
    }
    if (renderer) {
        OH_AudioRenderer_Stop(renderer);
        OH_AudioRenderer_Release(renderer);
    }
    if (builder) {
        OH_AudioStreamBuilder_Destroy(builder);
    }
    {
        std::lock_guard<std::mutex> lk(g_state.audio_mu);
        g_state.pcm_ring.clear();
    }
}

static void pump_decoder_locked() {
    while (g_state.vdec && !g_state.free_in_buffers.empty() && !g_state.pending_frames.empty()) {
        auto [idx, avbuf] = g_state.free_in_buffers.front();
        g_state.free_in_buffers.pop_front();
        PendingAnnexB frame = std::move(g_state.pending_frames.front());
        g_state.pending_frames.pop_front();

        uint8_t* dst = OH_AVBuffer_GetAddr(avbuf);
        int32_t cap = OH_AVBuffer_GetCapacity(avbuf);
        if (dst && cap > 0) {
            size_t n = std::min(frame.bytes.size(), static_cast<size_t>(cap));
            std::memcpy(dst, frame.bytes.data(), n);
            OH_AVCodecBufferAttr attr{};
            attr.pts = frame.pts_us;
            attr.size = static_cast<int32_t>(n);
            attr.offset = 0;
            attr.flags = frame.is_keyframe ? AVCODEC_BUFFER_FLAGS_SYNC_FRAME : AVCODEC_BUFFER_FLAGS_NONE;
            OH_AVBuffer_SetBufferAttr(avbuf, &attr);
            OH_VideoDecoder_PushInputBuffer(g_state.vdec, idx);
        }
    }
}

static void on_vdec_error(OH_AVCodec*, int32_t errorCode, void*) {
    OH_LOG_ERROR(LOG_APP, "OH_VideoDecoder error: %{public}d", errorCode);
}

static void on_vdec_stream_changed(OH_AVCodec*, OH_AVFormat*, void*) {}

static void on_vdec_need_input(OH_AVCodec* codec, uint32_t index, OH_AVBuffer* buffer, void*) {
    std::lock_guard<std::mutex> lk(g_state.mu);
    if (!codec || codec != g_state.vdec) return;
    g_state.free_in_buffers.emplace_back(index, buffer);
    pump_decoder_locked();
}

static void on_vdec_new_output(OH_AVCodec* codec, uint32_t index, OH_AVBuffer*, void*) {
    // Zero-copy render straight to the attached XComponent OHNativeWindow!
    OH_VideoDecoder_RenderOutputBuffer(codec, index);
}

static OH_AVCodec* detach_vdec_locked() {
    OH_AVCodec* old_vdec = g_state.vdec;
    g_state.vdec = nullptr;
    g_state.free_in_buffers.clear();
    g_state.pending_frames.clear();
    g_state.active_codec = 0;
    return old_vdec;
}

static void release_vdec_unlocked(OH_AVCodec* vdec) {
    if (vdec) {
        OH_VideoDecoder_Stop(vdec);
        OH_VideoDecoder_Destroy(vdec);
    }
}

static void configure_vdec_locked(
    std::unique_lock<std::mutex>& lk,
    uint8_t codec_id,
    uint16_t width,
    uint16_t height
) {
    if (!g_state.window) return;
    if (OH_AVCodec* old_vdec = detach_vdec_locked()) {
        lk.unlock();
        release_vdec_unlocked(old_vdec);
        lk.lock();
        if (!g_state.window || g_state.vdec) return;
    }

    const char* mime = OH_AVCODEC_MIMETYPE_VIDEO_AVC;
    if (codec_id == SW_CODEC_HEVC) {
        mime = OH_AVCODEC_MIMETYPE_VIDEO_HEVC;
    } else if (codec_id == SW_CODEC_AV1) {
        mime = "video/av01";
    }
    OH_AVCodec* vdec = OH_VideoDecoder_CreateByMime(mime);
    if (!vdec) return;

    OH_AVFormat* fmt = OH_AVFormat_Create();
    OH_AVFormat_SetIntValue(fmt, OH_MD_KEY_WIDTH, static_cast<int32_t>(width));
    OH_AVFormat_SetIntValue(fmt, OH_MD_KEY_HEIGHT, static_cast<int32_t>(height));
    OH_AVFormat_SetIntValue(fmt, OH_MD_KEY_PIXEL_FORMAT, AV_PIXEL_FORMAT_NV12);
    OH_AVFormat_SetIntValue(fmt, OH_MD_KEY_VIDEO_ENABLE_LOW_LATENCY, 1);
    OH_VideoDecoder_Configure(vdec, fmt);
    OH_AVFormat_Destroy(fmt);

    OH_VideoDecoder_SetSurface(vdec, g_state.window);

    OH_AVCodecCallback cbs{};
    cbs.onError = &on_vdec_error;
    cbs.onStreamChanged = &on_vdec_stream_changed;
    cbs.onNeedInputBuffer = &on_vdec_need_input;
    cbs.onNewOutputBuffer = &on_vdec_new_output;
    OH_VideoDecoder_RegisterCallback(vdec, cbs, nullptr);

    if (OH_VideoDecoder_Prepare(vdec) == AV_ERR_OK && OH_VideoDecoder_Start(vdec) == AV_ERR_OK) {
        g_state.vdec = vdec;
        g_state.active_codec = codec_id;
        g_state.active_w = width;
        g_state.active_h = height;
    } else {
        OH_VideoDecoder_Destroy(vdec);
    }
}

static void on_sw_video(
    void*,
    uint32_t,
    uint8_t codec,
    uint16_t flags,
    uint16_t width,
    uint16_t height,
    uint64_t capture_ts_us,
    const uint8_t* data,
    size_t len
) {
    if (!data || len == 0) return;
    bool is_key = (flags & SW_FLAG_KEYFRAME) != 0;

    std::unique_lock<std::mutex> lk(g_state.mu);
    if (!g_state.window) return;
    if (!g_state.vdec || g_state.active_codec != codec || g_state.active_w != width || g_state.active_h != height) {
        if (!is_key) return;
        configure_vdec_locked(lk, codec, width, height);
    }
    if (!g_state.vdec) return;

    // Keep queue ultra-short (max 3 frames) for zero frame-queue bloat!
    while (g_state.pending_frames.size() >= 3) {
        g_state.pending_frames.pop_front();
    }
    PendingAnnexB f;
    f.bytes.assign(data, data + len);
    f.pts_us = static_cast<int64_t>(capture_ts_us);
    f.is_keyframe = is_key;
    g_state.pending_frames.push_back(std::move(f));
    pump_decoder_locked();
}

static void on_sw_audio(
    void*,
    uint32_t,
    uint8_t,
    uint16_t,
    const int16_t* pcm_interleaved,
    size_t sample_count
) {
    if (!pcm_interleaved || sample_count == 0) return;
    std::lock_guard<std::mutex> lk(g_state.audio_mu);
    constexpr size_t kMaxRingSamples = 48000 * 2 / 10; // Cap latency at 100ms
    while (g_state.pcm_ring.size() + sample_count > kMaxRingSamples && !g_state.pcm_ring.empty()) {
        g_state.pcm_ring.pop_front();
    }
    g_state.pcm_ring.insert(g_state.pcm_ring.end(), pcm_interleaved, pcm_interleaved + sample_count);
}

static void on_xcomponent_surface_created(OH_NativeXComponent*, void* window) {
    std::lock_guard<std::mutex> lk(g_state.mu);
    g_state.window = static_cast<OHNativeWindow*>(window);
    OH_LOG_INFO(LOG_APP, "XComponent OHNativeWindow attached for zero-copy AVCodec");
}

static void on_xcomponent_surface_changed(OH_NativeXComponent*, void* window) {
    std::lock_guard<std::mutex> lk(g_state.mu);
    g_state.window = static_cast<OHNativeWindow*>(window);
}

static void on_xcomponent_surface_destroyed(OH_NativeXComponent*, void*) {
    OH_AVCodec* old_vdec = nullptr;
    {
        std::lock_guard<std::mutex> lk(g_state.mu);
        g_state.window = nullptr;
        old_vdec = detach_vdec_locked();
    }
    release_vdec_unlocked(old_vdec);
}

static napi_value napi_connect(napi_env env, napi_callback_info info) {
    size_t argc = 5;
    napi_value args[5]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);

    char host[256]{};
    size_t host_len = 0;
    if (argc > 0) napi_get_value_string_utf8(env, args[0], host, sizeof(host) - 1, &host_len);

    int32_t port = 19850;
    int32_t codec = SW_CODEC_HEVC;
    int32_t fps = 60;
    int32_t bitrate_kbps = 16000;
    if (argc > 1) napi_get_value_int32(env, args[1], &port);
    if (argc > 2) napi_get_value_int32(env, args[2], &codec);
    if (argc > 3) napi_get_value_int32(env, args[3], &fps);
    if (argc > 4) napi_get_value_int32(env, args[4], &bitrate_kbps);

    {
        std::lock_guard<std::mutex> lk(g_state.audio_mu);
        start_ohaudio_locked();
    }

    int32_t rc = -1;
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (!g_state.client) {
            g_state.client = sw_client_create();
        }
        SwClientCallbacks cbs{};
        cbs.on_video_frame = &on_sw_video;
        cbs.on_audio_pcm = &on_sw_audio;
        if (g_state.client) {
            rc = sw_client_connect(
                g_state.client,
                host,
                static_cast<uint16_t>(port),
                static_cast<uint8_t>(codec),
                2560,
                1440,
                static_cast<uint16_t>(fps),
                static_cast<uint32_t>(bitrate_kbps),
                cbs,
                nullptr
            );
        }
    }

    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_connect_public(napi_env env, napi_callback_info info) {
    size_t argc = 9;
    napi_value args[9]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);

    char direct_host[256]{};
    char relay_csv[512]{};
    char host_id[128]{};
    char secret[256]{};
    size_t tmp_len = 0;

    if (argc > 0) napi_get_value_string_utf8(env, args[0], direct_host, sizeof(direct_host) - 1, &tmp_len);
    int32_t direct_port = 19850;
    if (argc > 1) napi_get_value_int32(env, args[1], &direct_port);
    if (argc > 2) napi_get_value_string_utf8(env, args[2], relay_csv, sizeof(relay_csv) - 1, &tmp_len);
    if (argc > 3) napi_get_value_string_utf8(env, args[3], host_id, sizeof(host_id) - 1, &tmp_len);
    if (argc > 4) napi_get_value_string_utf8(env, args[4], secret, sizeof(secret) - 1, &tmp_len);
    bool force_relay = false;
    int32_t codec = SW_CODEC_HEVC;
    int32_t fps = 60;
    int32_t bitrate_kbps = 16000;
    if (argc > 5) napi_get_value_bool(env, args[5], &force_relay);
    if (argc > 6) napi_get_value_int32(env, args[6], &codec);
    if (argc > 7) napi_get_value_int32(env, args[7], &fps);
    if (argc > 8) napi_get_value_int32(env, args[8], &bitrate_kbps);

    {
        std::lock_guard<std::mutex> lk(g_state.audio_mu);
        start_ohaudio_locked();
    }

    int32_t rc = -1;
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (!g_state.client) {
            g_state.client = sw_client_create();
        }
        SwClientCallbacks cbs{};
        cbs.on_video_frame = &on_sw_video;
        cbs.on_audio_pcm = &on_sw_audio;
        if (g_state.client) {
            rc = sw_client_connect_public(
                g_state.client,
                direct_host,
                static_cast<uint16_t>(direct_port),
                relay_csv,
                host_id,
                secret,
                force_relay,
                static_cast<uint8_t>(codec),
                2560,
                1440,
                static_cast<uint16_t>(fps),
                static_cast<uint32_t>(bitrate_kbps),
                cbs,
                nullptr
            );
        }
    }

    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_connect_ex(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value args[1]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);

    int32_t rc = SW_ERR_INVALID_ARG;
    if (argc < 1) {
        napi_value out;
        napi_create_int32(env, rc, &out);
        return out;
    }

    std::string direct_host;
    std::string relay_csv;
    std::string host_id;
    std::string secret;
    int32_t direct_port = 19850;
    int32_t max_width = 2560;
    int32_t max_height = 1440;
    int32_t target_fps = 60;
    int32_t target_bitrate_kbps = 16000;
    int32_t preferred_codec = SW_CODEC_HEVC;
    int32_t connect_timeout_ms = 6000;
    bool clarity_lock = false;
    bool prefer_yuv444 = false;
    bool enable_auto_reconnect = true;
    bool enable_relay_upgrade = true;
    bool force_relay_only = false;

    read_named_string(env, args[0], "directHost", direct_host);
    read_named_string(env, args[0], "relayCsv", relay_csv);
    read_named_string(env, args[0], "hostId", host_id);
    read_named_string(env, args[0], "secret", secret);
    read_named_int32(env, args[0], "directPort", direct_port);
    read_named_int32(env, args[0], "maxWidth", max_width);
    read_named_int32(env, args[0], "maxHeight", max_height);
    read_named_int32(env, args[0], "targetFps", target_fps);
    read_named_int32(env, args[0], "targetBitrateKbps", target_bitrate_kbps);
    read_named_int32(env, args[0], "preferredCodec", preferred_codec);
    read_named_int32(env, args[0], "connectTimeoutMs", connect_timeout_ms);
    read_named_bool(env, args[0], "clarityLock", clarity_lock);
    read_named_bool(env, args[0], "preferYuv444", prefer_yuv444);
    read_named_bool(env, args[0], "enableAutoReconnect", enable_auto_reconnect);
    read_named_bool(env, args[0], "enableRelayUpgrade", enable_relay_upgrade);
    read_named_bool(env, args[0], "forceRelayOnly", force_relay_only);

    {
        std::lock_guard<std::mutex> lk(g_state.audio_mu);
        start_ohaudio_locked();
    }

    SwConnectConfig cfg{};
    cfg.struct_size = static_cast<uint32_t>(sizeof(SwConnectConfig));
    cfg.direct_port = static_cast<uint16_t>(direct_port);
    cfg.max_width = static_cast<uint16_t>(max_width);
    cfg.max_height = static_cast<uint16_t>(max_height);
    cfg.target_fps = static_cast<uint16_t>(target_fps);
    cfg.target_bitrate_kbps = static_cast<uint32_t>(target_bitrate_kbps);
    cfg.preferred_codec = static_cast<uint8_t>(preferred_codec);
    cfg.clarity_lock = clarity_lock;
    cfg.prefer_yuv444 = prefer_yuv444;
    cfg.enable_auto_reconnect = enable_auto_reconnect;
    cfg.enable_relay_upgrade = enable_relay_upgrade;
    cfg.force_relay_only = force_relay_only;
    cfg.direct_host_utf8 = direct_host.empty() ? nullptr : direct_host.c_str();
    cfg.relay_csv_utf8 = relay_csv.empty() ? nullptr : relay_csv.c_str();
    cfg.host_id_utf8 = host_id.empty() ? nullptr : host_id.c_str();
    cfg.secret_utf8 = secret.empty() ? nullptr : secret.c_str();
    cfg.connect_timeout_ms = static_cast<uint32_t>(connect_timeout_ms > 0 ? connect_timeout_ms : 6000);

    SwClientCallbacksEx cbs{};
    cbs.struct_size = static_cast<uint32_t>(sizeof(SwClientCallbacksEx));
    cbs.on_video_frame = &on_sw_video;
    cbs.on_audio_pcm = &on_sw_audio;

    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (!g_state.client) {
            g_state.client = sw_client_create();
        }
        if (g_state.client) {
            rc = sw_client_connect_ex(g_state.client, &cfg, &cbs, nullptr);
        }
    }

    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_reconnect(napi_env env, napi_callback_info) {
    int32_t rc = SW_ERR_NOT_CONNECTED;
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (g_state.client) {
            rc = sw_client_reconnect(g_state.client);
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_disconnect(napi_env env, napi_callback_info) {
    // 1. Synchronously stop the Rust pump thread under `client_mu` ONLY (never holding `mu` or
    //    `audio_mu`), so in-flight `on_sw_video`/`on_sw_audio` callbacks can acquire `mu`/`audio_mu`
    //    and exit without AB-BA deadlock.
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        SwClientHandle* client = g_state.client;
        if (client) {
            sw_client_disconnect(client);
        }
    }
    // 2. Pump thread has completely exited; detach OH_VideoDecoder under `mu` and stop/destroy
    //    it outside `mu` so in-flight AVCodec `on_vdec_need_input` callbacks cannot AB-BA deadlock.
    OH_AVCodec* old_vdec = nullptr;
    {
        std::lock_guard<std::mutex> lk(g_state.mu);
        old_vdec = detach_vdec_locked();
    }
    release_vdec_unlocked(old_vdec);
    // 3. Detach OHAudio renderer under `audio_mu` and stop/release outside `audio_mu` so
    //    in-flight `on_audio_write_data` callbacks cannot AB-BA deadlock.
    stop_ohaudio();
    napi_value undef;
    napi_get_undefined(env, &undef);
    return undef;
}

static napi_value napi_send_touch(napi_env env, napi_callback_info info) {
    size_t argc = 5;
    napi_value args[5]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    int32_t pid = 0, phase = 1, nx = 0, ny = 0, pressure = 65535;
    if (argc >= 5) {
        napi_get_value_int32(env, args[0], &pid);
        napi_get_value_int32(env, args[1], &phase);
        napi_get_value_int32(env, args[2], &nx);
        napi_get_value_int32(env, args[3], &ny);
        napi_get_value_int32(env, args[4], &pressure);
    }
    int32_t rc = -1;
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (g_state.client) {
            rc = sw_client_send_touch(
                g_state.client,
                static_cast<uint8_t>(pid),
                static_cast<uint8_t>(phase),
                static_cast<uint16_t>(nx),
                static_cast<uint16_t>(ny),
                static_cast<uint16_t>(pressure)
            );
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_send_mouse_rel(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value args[2]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    int32_t dx = 0, dy = 0;
    if (argc >= 2) {
        napi_get_value_int32(env, args[0], &dx);
        napi_get_value_int32(env, args[1], &dy);
    }
    int32_t rc = -1;
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (g_state.client) {
            rc = sw_client_send_mouse_rel(g_state.client, static_cast<int16_t>(dx), static_cast<int16_t>(dy));
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_send_mouse_button(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value args[2]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    int32_t btn = 0;
    bool down = false;
    if (argc >= 2) {
        napi_get_value_int32(env, args[0], &btn);
        napi_get_value_bool(env, args[1], &down);
    }
    int32_t rc = -1;
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (g_state.client) {
            rc = sw_client_send_mouse_button(g_state.client, static_cast<uint8_t>(btn), down);
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_set_bitrate_live(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value args[2]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    int32_t kbps = 16000;
    bool force_kf = false;
    if (argc >= 1) napi_get_value_int32(env, args[0], &kbps);
    if (argc >= 2) napi_get_value_bool(env, args[1], &force_kf);
    int32_t rc = -1;
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (g_state.client) {
            rc = sw_client_set_bitrate_live(g_state.client, static_cast<uint32_t>(kbps), force_kf);
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_reconfig_stream(napi_env env, napi_callback_info info) {
    size_t argc = 7;
    napi_value args[7]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    int32_t width = 0, height = 0, target_fps = 0, bitrate_kbps = 0, chroma_mode = SW_CHROMA_UNCHANGED;
    bool clarity_lock = false;
    bool force_kf = false;
    if (argc > 0) napi_get_value_int32(env, args[0], &width);
    if (argc > 1) napi_get_value_int32(env, args[1], &height);
    if (argc > 2) napi_get_value_int32(env, args[2], &target_fps);
    if (argc > 3) napi_get_value_int32(env, args[3], &bitrate_kbps);
    if (argc > 4) napi_get_value_bool(env, args[4], &clarity_lock);
    if (argc > 5) napi_get_value_int32(env, args[5], &chroma_mode);
    if (argc > 6) napi_get_value_bool(env, args[6], &force_kf);

    int32_t rc = SW_ERR_NOT_CONNECTED;
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (g_state.client) {
            rc = sw_client_reconfig_stream(
                g_state.client,
                static_cast<uint16_t>(width),
                static_cast<uint16_t>(height),
                static_cast<uint16_t>(target_fps),
                static_cast<uint32_t>(bitrate_kbps),
                clarity_lock,
                static_cast<uint8_t>(chroma_mode),
                force_kf
            );
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_set_host_mute(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value args[1]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    bool muted = false;
    if (argc >= 1) napi_get_value_bool(env, args[0], &muted);
    int32_t rc = -1;
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (g_state.client) {
            rc = sw_client_set_host_mute(g_state.client, muted);
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_send_system_action(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value args[1]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    int32_t code = 0;
    if (argc >= 1) napi_get_value_int32(env, args[0], &code);
    int32_t rc = -1;
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (g_state.client) {
            rc = sw_client_send_system_action(g_state.client, static_cast<uint8_t>(code));
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_send_clipboard_image_png(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value args[1]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    int32_t rc = SW_ERR_INVALID_ARG;
    if (argc >= 1) {
        const uint8_t* ptr = nullptr;
        size_t len = 0;
        if (extract_byte_view(env, args[0], &ptr, &len)) {
            std::lock_guard<std::mutex> lk(g_state.client_mu);
            if (g_state.client) {
                rc = sw_client_send_clipboard_image_png(g_state.client, ptr, len);
            } else {
                rc = SW_ERR_NOT_CONNECTED;
            }
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_set_download_dir(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value args[1]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    int32_t rc = SW_ERR_INVALID_ARG;
    if (argc >= 1) {
        size_t len = 0;
        if (napi_get_value_string_utf8(env, args[0], nullptr, 0, &len) == napi_ok) {
            std::string dir(len + 1, '\0');
            size_t copied = 0;
            if (napi_get_value_string_utf8(env, args[0], dir.data(), dir.size(), &copied) == napi_ok) {
                dir.resize(copied);
                std::lock_guard<std::mutex> lk(g_state.client_mu);
                if (!g_state.client) {
                    g_state.client = sw_client_create();
                }
                if (g_state.client) {
                    rc = sw_client_set_download_dir(g_state.client, dir.c_str());
                }
            }
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_send_file(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value args[1]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    int32_t rc = SW_ERR_INVALID_ARG;
    if (argc >= 1) {
        size_t len = 0;
        if (napi_get_value_string_utf8(env, args[0], nullptr, 0, &len) == napi_ok) {
            std::string path(len + 1, '\0');
            size_t copied = 0;
            if (napi_get_value_string_utf8(env, args[0], path.data(), path.size(), &copied) == napi_ok) {
                path.resize(copied);
                std::lock_guard<std::mutex> lk(g_state.client_mu);
                if (g_state.client) {
                    rc = sw_client_send_file(g_state.client, path.c_str());
                } else {
                    rc = SW_ERR_NOT_CONNECTED;
                }
            }
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_pull_clipboard_files(napi_env env, napi_callback_info) {
    int32_t rc = SW_ERR_NOT_CONNECTED;
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (g_state.client) {
            rc = sw_client_pull_clipboard_files(g_state.client);
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_cancel_file_transfer(napi_env env, napi_callback_info) {
    int32_t rc = SW_ERR_NOT_CONNECTED;
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (g_state.client) {
            rc = sw_client_cancel_file_transfer(g_state.client);
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_send_mic_pcm(napi_env env, napi_callback_info info) {
    size_t argc = 3;
    napi_value args[3]{};
    napi_get_cb_info(env, info, &argc, args, nullptr, nullptr);
    int32_t rc = SW_ERR_INVALID_ARG;
    if (argc >= 3) {
        int32_t sample_rate = 48000;
        int32_t channels = 1;
        napi_get_value_int32(env, args[0], &sample_rate);
        napi_get_value_int32(env, args[1], &channels);
        const uint8_t* ptr = nullptr;
        size_t byte_len = 0;
        if (extract_byte_view(env, args[2], &ptr, &byte_len) && (byte_len % sizeof(int16_t) == 0)) {
            std::lock_guard<std::mutex> lk(g_state.client_mu);
            if (g_state.client) {
                rc = sw_client_send_mic_pcm(
                    g_state.client,
                    static_cast<uint32_t>(sample_rate),
                    static_cast<uint8_t>(channels),
                    reinterpret_cast<const int16_t*>(ptr),
                    byte_len / sizeof(int16_t)
                );
            } else {
                rc = SW_ERR_NOT_CONNECTED;
            }
        }
    }
    napi_value out;
    napi_create_int32(env, rc, &out);
    return out;
}

static napi_value napi_get_stats(napi_env env, napi_callback_info) {
    SwClientStats st{};
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (g_state.client) {
            sw_client_get_stats(g_state.client, &st);
        }
    }
    napi_value obj;
    napi_create_object(env, &obj);
    auto set_num = [&](const char* key, double v) {
        napi_value nv;
        napi_create_double(env, v, &nv);
        napi_set_named_property(env, obj, key, nv);
    };
    set_num("rttMs", static_cast<double>(st.rtt_us) / 1000.0);
    set_num("rxBitrateMbps", static_cast<double>(st.rx_bitrate_kbps) / 1000.0);
    set_num("videoFrames", static_cast<double>(st.video_frames));
    set_num("audioFrames", static_cast<double>(st.audio_frames));
    set_num("fecRecovered", static_cast<double>(st.fec_recovered_shards));
    set_num("droppedFrames", static_cast<double>(st.dropped_frames));
    set_num("width", static_cast<double>(st.width));
    set_num("height", static_cast<double>(st.height));
    set_num("codec", static_cast<double>(st.codec));
    set_num("routeMode", static_cast<double>(st.route_mode));
    napi_value conn;
    napi_get_boolean(env, st.connected != 0, &conn);
    napi_set_named_property(env, obj, "connected", conn);
    return obj;
}

static napi_value napi_get_diagnostics(napi_env env, napi_callback_info) {
    SwClientDiagnostics d{};
    d.struct_size = static_cast<uint32_t>(sizeof(SwClientDiagnostics));
    {
        std::lock_guard<std::mutex> lk(g_state.client_mu);
        if (g_state.client) {
            sw_client_get_diagnostics(g_state.client, &d);
        }
    }
    napi_value obj;
    napi_create_object(env, &obj);
    auto set_num = [&](const char* key, double v) {
        napi_value nv;
        napi_create_double(env, v, &nv);
        napi_set_named_property(env, obj, key, nv);
    };
    auto set_bool = [&](const char* key, bool v) {
        napi_value bv;
        napi_get_boolean(env, v, &bv);
        napi_set_named_property(env, obj, key, bv);
    };
    set_num("rttUs", static_cast<double>(d.rtt_us));
    set_num("rttMs", static_cast<double>(d.rtt_us) / 1000.0);
    set_num("rxBitrateKbps", static_cast<double>(d.rx_bitrate_kbps));
    set_num("rxBitrateMbps", static_cast<double>(d.rx_bitrate_kbps) / 1000.0);
    set_num("reconnectAttempts", static_cast<double>(d.reconnect_attempts));
    set_num("relayUpgradeCount", static_cast<double>(d.relay_upgrade_count));
    set_num("lossPermille", static_cast<double>(d.loss_permille));
    set_num("actualFpsX10", static_cast<double>(d.actual_fps_x10));
    set_num("actualFps", static_cast<double>(d.actual_fps_x10) / 10.0);
    set_num("videoFrames", static_cast<double>(d.video_frames));
    set_num("audioFrames", static_cast<double>(d.audio_frames));
    set_num("nackRecoveredFrames", static_cast<double>(d.nack_recovered_frames));
    set_num("fecRecoveredShards", static_cast<double>(d.fec_recovered_shards));
    set_num("droppedFrames", static_cast<double>(d.dropped_frames));
    set_num("width", static_cast<double>(d.width));
    set_num("height", static_cast<double>(d.height));
    set_num("codec", static_cast<double>(d.codec));
    set_bool("isYuv444", d.is_yuv444 != 0);
    set_bool("privacyCurtainActive", d.privacy_curtain_active != 0);
    set_num("captureBackend", static_cast<double>(d.capture_backend));
    set_num("connectionState", static_cast<double>(d.connection_state));
    set_num("routeMode", static_cast<double>(d.route_mode));
    return obj;
}

static napi_value init_module(napi_env env, napi_value exports) {
    napi_property_descriptor desc[] = {
        {"connect", nullptr, napi_connect, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"connectPublic", nullptr, napi_connect_public, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"connectEx", nullptr, napi_connect_ex, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"reconnect", nullptr, napi_reconnect, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"disconnect", nullptr, napi_disconnect, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"sendTouch", nullptr, napi_send_touch, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"sendMouseRel", nullptr, napi_send_mouse_rel, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"sendMouseButton", nullptr, napi_send_mouse_button, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"setBitrateLive", nullptr, napi_set_bitrate_live, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"reconfigStream", nullptr, napi_reconfig_stream, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"setHostMute", nullptr, napi_set_host_mute, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"sendSystemAction", nullptr, napi_send_system_action, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"sendClipboardImagePng", nullptr, napi_send_clipboard_image_png, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"setDownloadDir", nullptr, napi_set_download_dir, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"sendFile", nullptr, napi_send_file, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"pullClipboardFiles", nullptr, napi_pull_clipboard_files, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"cancelFileTransfer", nullptr, napi_cancel_file_transfer, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"sendMicPcm", nullptr, napi_send_mic_pcm, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"getStats", nullptr, napi_get_stats, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"getDiagnostics", nullptr, napi_get_diagnostics, nullptr, nullptr, nullptr, napi_default, nullptr},
    };
    napi_define_properties(env, exports, sizeof(desc) / sizeof(desc[0]), desc);

    // Attach OH_NativeXComponent callback when loaded by an XComponent libraryName
    napi_value export_instance = nullptr;
    if (napi_get_named_property(env, exports, OH_NATIVE_XCOMPONENT_OBJ, &export_instance) == napi_ok) {
        OH_NativeXComponent* xcomp = nullptr;
        if (napi_unwrap(env, export_instance, reinterpret_cast<void**>(&xcomp)) == napi_ok && xcomp) {
            static OH_NativeXComponent_Callback xc_cb{
                &on_xcomponent_surface_created,
                &on_xcomponent_surface_changed,
                &on_xcomponent_surface_destroyed,
                nullptr,
            };
            OH_NativeXComponent_RegisterCallback(xcomp, &xc_cb);
        }
    }
    return exports;
}

static napi_module g_silkwarp_module = {
    1,
    0,
    nullptr,
    init_module,
    "silkwarp_napi",
    nullptr,
    {0},
};

} // namespace

extern "C" __attribute__((constructor)) void register_silkwarp_napi_module(void) {
    napi_module_register(&g_silkwarp_module);
}
