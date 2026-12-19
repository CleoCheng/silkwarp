#include <jni.h>
#include <cstdint>
#include <cstring>
#include <limits>
#include <memory>
#include <mutex>
#include <vector>
#include "silkwarp_v5.h"

namespace {

struct AndroidBridgeCtx {
    JavaVM* jvm = nullptr;
    jobject callback_obj = nullptr;
    jmethodID mid_video = nullptr;
    jmethodID mid_audio = nullptr;
    jmethodID mid_cursor_shape = nullptr;
    jmethodID mid_cursor_state = nullptr;
    jmethodID mid_clipboard = nullptr;
    jmethodID mid_clipboard_image_png = nullptr;
    jmethodID mid_file_transfer_progress = nullptr;
    jmethodID mid_connection_state = nullptr;
};

struct ScopedJniEnv {
    JavaVM* jvm = nullptr;
    JNIEnv* env = nullptr;
    bool attached = false;

    explicit ScopedJniEnv(JavaVM* vm) : jvm(vm) {
        if (!jvm) return;
        jint rc = jvm->GetEnv(reinterpret_cast<void**>(&env), JNI_VERSION_1_6);
        if (rc == JNI_EDETACHED) {
#ifdef __ANDROID__
            if (jvm->AttachCurrentThread(&env, nullptr) == JNI_OK) {
#else
            if (jvm->AttachCurrentThread(reinterpret_cast<void**>(&env), nullptr) == JNI_OK) {
#endif
                attached = true;
            }
        }
    }

    ~ScopedJniEnv() {
        if (attached && jvm) {
            jvm->DetachCurrentThread();
        }
    }
};

struct NativeSessionBox {
    SwClientHandle* handle = nullptr;
    std::unique_ptr<AndroidBridgeCtx> bridge;
};

static jmethodID lookup_optional_method(JNIEnv* env, jclass cls, const char* name, const char* sig) {
    jmethodID mid = env->GetMethodID(cls, name, sig);
    if (env->ExceptionCheck()) {
        env->ExceptionClear();
        return nullptr;
    }
    return mid;
}

static void clear_jni_exception(JNIEnv* env) {
    if (env->ExceptionCheck()) {
        env->ExceptionClear();
    }
}

/// Safely decodes standard RFC 3629 UTF-8 (including 4-byte supplementary plane / Emoji codepoints)
/// into UTF-16 code units and constructs a Java `String` via `env->NewString(...)`.
/// Avoids Android ART CheckJNI aborts triggered when 4-byte UTF-8 is passed to `NewStringUTF`
/// (which expects Java Modified UTF-8 / CESU-8 surrogate pairs).
static jstring new_jstring_from_utf8(JNIEnv* env, const char* utf8) {
    static const jchar kEmpty = 0;
    if (!utf8 || utf8[0] == '\0') {
        return env->NewString(&kEmpty, 0);
    }

    const auto* bytes = reinterpret_cast<const uint8_t*>(utf8);
    const size_t len = std::strlen(utf8);
    std::vector<jchar> utf16;
    utf16.reserve(len);

    constexpr size_t kMaxUnits = static_cast<size_t>(std::numeric_limits<jsize>::max());
    size_t i = 0;
    while (i < len) {
        const uint8_t b0 = bytes[i];
        uint32_t cp = 0xFFFDu;
        size_t advance = 1;

        if (b0 <= 0x7Fu) {
            cp = b0;
            advance = 1;
        } else if (b0 >= 0xC2u && b0 <= 0xDFu) {
            if (i + 1 < len) {
                const uint8_t b1 = bytes[i + 1];
                if ((b1 & 0xC0u) == 0x80u) {
                    cp = (static_cast<uint32_t>(b0 & 0x1Fu) << 6) |
                         static_cast<uint32_t>(b1 & 0x3Fu);
                    advance = 2;
                }
            }
        } else if (b0 >= 0xE0u && b0 <= 0xEFu) {
            if (i + 2 < len) {
                const uint8_t b1 = bytes[i + 1];
                const uint8_t b2 = bytes[i + 2];
                const bool b1_ok = (b0 == 0xE0u) ? (b1 >= 0xA0u && b1 <= 0xBFu)
                                 : (b0 == 0xEDu) ? (b1 >= 0x80u && b1 <= 0x9Fu)
                                                 : ((b1 & 0xC0u) == 0x80u);
                if (b1_ok && (b2 & 0xC0u) == 0x80u) {
                    cp = (static_cast<uint32_t>(b0 & 0x0Fu) << 12) |
                         (static_cast<uint32_t>(b1 & 0x3Fu) << 6) |
                         static_cast<uint32_t>(b2 & 0x3Fu);
                    advance = 3;
                }
            }
        } else if (b0 >= 0xF0u && b0 <= 0xF4u) {
            if (i + 3 < len) {
                const uint8_t b1 = bytes[i + 1];
                const uint8_t b2 = bytes[i + 2];
                const uint8_t b3 = bytes[i + 3];
                const bool b1_ok = (b0 == 0xF0u) ? (b1 >= 0x90u && b1 <= 0xBFu)
                                 : (b0 == 0xF4u) ? (b1 >= 0x80u && b1 <= 0x8Fu)
                                                 : ((b1 & 0xC0u) == 0x80u);
                if (b1_ok && (b2 & 0xC0u) == 0x80u && (b3 & 0xC0u) == 0x80u) {
                    cp = (static_cast<uint32_t>(b0 & 0x07u) << 18) |
                         (static_cast<uint32_t>(b1 & 0x3Fu) << 12) |
                         (static_cast<uint32_t>(b2 & 0x3Fu) << 6) |
                         static_cast<uint32_t>(b3 & 0x3Fu);
                    advance = 4;
                }
            }
        }

        if (cp <= 0xFFFFu) {
            if (utf16.size() + 1 > kMaxUnits) break;
            utf16.push_back(static_cast<jchar>(cp));
        } else {
            if (utf16.size() + 2 > kMaxUnits) break;
            const uint32_t u = cp - 0x10000u;
            utf16.push_back(static_cast<jchar>(0xD800u + (u >> 10)));
            utf16.push_back(static_cast<jchar>(0xDC00u + (u & 0x3FFu)));
        }
        i += advance;
    }

    return env->NewString(
        utf16.empty() ? &kEmpty : utf16.data(),
        static_cast<jsize>(utf16.size())
    );
}

static std::unique_ptr<AndroidBridgeCtx> build_bridge_ctx(JNIEnv* env, jobject callbackObj) {
    auto ctx = std::make_unique<AndroidBridgeCtx>();
    env->GetJavaVM(&ctx->jvm);
    ctx->callback_obj = env->NewGlobalRef(callbackObj);
    jclass cls = env->GetObjectClass(callbackObj);
    ctx->mid_video = lookup_optional_method(env, cls, "onVideoFrame", "(IIIIIJ[B)V");
    ctx->mid_audio = lookup_optional_method(env, cls, "onAudioPcm", "(III[S)V");
    ctx->mid_cursor_shape = lookup_optional_method(env, cls, "onCursorShape", "(JIIII[B)V");
    ctx->mid_cursor_state = lookup_optional_method(env, cls, "onCursorState", "(JIIZ)V");
    ctx->mid_clipboard = lookup_optional_method(env, cls, "onClipboardUtf8", "([B)V");
    ctx->mid_clipboard_image_png = lookup_optional_method(env, cls, "onClipboardImagePng", "([B)V");
    ctx->mid_file_transfer_progress = lookup_optional_method(
        env, cls, "onFileTransferProgress", "(IIIJJJLjava/lang/String;)V"
    );
    ctx->mid_connection_state = lookup_optional_method(env, cls, "onConnectionState", "(III)V");
    env->DeleteLocalRef(cls);
    return ctx;
}

static void on_video_cb(
    void* user_data,
    uint32_t frame_id,
    uint8_t codec,
    uint16_t flags,
    uint16_t width,
    uint16_t height,
    uint64_t capture_ts_us,
    const uint8_t* data,
    size_t len
) {
    auto* ctx = static_cast<AndroidBridgeCtx*>(user_data);
    if (!ctx || !ctx->callback_obj || !ctx->mid_video || !data || len == 0) return;

    ScopedJniEnv jni(ctx->jvm);
    if (!jni.env) return;

    jbyteArray arr = jni.env->NewByteArray(static_cast<jsize>(len));
    if (!arr) {
        clear_jni_exception(jni.env);
        return;
    }
    jni.env->SetByteArrayRegion(arr, 0, static_cast<jsize>(len), reinterpret_cast<const jbyte*>(data));
    jni.env->CallVoidMethod(
        ctx->callback_obj,
        ctx->mid_video,
        static_cast<jint>(frame_id),
        static_cast<jint>(codec),
        static_cast<jint>(flags),
        static_cast<jint>(width),
        static_cast<jint>(height),
        static_cast<jlong>(capture_ts_us),
        arr
    );
    clear_jni_exception(jni.env);
    jni.env->DeleteLocalRef(arr);
}

static void on_audio_cb(
    void* user_data,
    uint32_t sample_rate,
    uint8_t channels,
    uint16_t samples_per_channel,
    const int16_t* pcm_interleaved,
    size_t sample_count
) {
    auto* ctx = static_cast<AndroidBridgeCtx*>(user_data);
    if (!ctx || !ctx->callback_obj || !ctx->mid_audio || !pcm_interleaved || sample_count == 0) return;

    ScopedJniEnv jni(ctx->jvm);
    if (!jni.env) return;

    jshortArray arr = jni.env->NewShortArray(static_cast<jsize>(sample_count));
    if (!arr) {
        clear_jni_exception(jni.env);
        return;
    }
    jni.env->SetShortArrayRegion(arr, 0, static_cast<jsize>(sample_count), reinterpret_cast<const jshort*>(pcm_interleaved));
    jni.env->CallVoidMethod(
        ctx->callback_obj,
        ctx->mid_audio,
        static_cast<jint>(sample_rate),
        static_cast<jint>(channels),
        static_cast<jint>(samples_per_channel),
        arr
    );
    clear_jni_exception(jni.env);
    jni.env->DeleteLocalRef(arr);
}

static void on_cursor_shape_cb(
    void* user_data,
    uint64_t shape_id,
    uint16_t width,
    uint16_t height,
    uint16_t hotspot_x,
    uint16_t hotspot_y,
    const uint8_t* bgra,
    size_t bgra_len
) {
    auto* ctx = static_cast<AndroidBridgeCtx*>(user_data);
    if (!ctx || !ctx->callback_obj || !ctx->mid_cursor_shape || !bgra || bgra_len == 0) return;

    ScopedJniEnv jni(ctx->jvm);
    if (!jni.env) return;

    jbyteArray arr = jni.env->NewByteArray(static_cast<jsize>(bgra_len));
    if (!arr) {
        clear_jni_exception(jni.env);
        return;
    }
    jni.env->SetByteArrayRegion(arr, 0, static_cast<jsize>(bgra_len), reinterpret_cast<const jbyte*>(bgra));
    jni.env->CallVoidMethod(
        ctx->callback_obj,
        ctx->mid_cursor_shape,
        static_cast<jlong>(shape_id),
        static_cast<jint>(width),
        static_cast<jint>(height),
        static_cast<jint>(hotspot_x),
        static_cast<jint>(hotspot_y),
        arr
    );
    clear_jni_exception(jni.env);
    jni.env->DeleteLocalRef(arr);
}

static void on_cursor_state_cb(
    void* user_data,
    uint64_t shape_id,
    int16_t x,
    int16_t y,
    bool visible
) {
    auto* ctx = static_cast<AndroidBridgeCtx*>(user_data);
    if (!ctx || !ctx->callback_obj || !ctx->mid_cursor_state) return;

    ScopedJniEnv jni(ctx->jvm);
    if (!jni.env) return;

    jni.env->CallVoidMethod(
        ctx->callback_obj,
        ctx->mid_cursor_state,
        static_cast<jlong>(shape_id),
        static_cast<jint>(x),
        static_cast<jint>(y),
        static_cast<jboolean>(visible ? JNI_TRUE : JNI_FALSE)
    );
    clear_jni_exception(jni.env);
}

static void on_clipboard_cb(void* user_data, const uint8_t* utf8, size_t len) {
    auto* ctx = static_cast<AndroidBridgeCtx*>(user_data);
    if (!ctx || !ctx->callback_obj || !ctx->mid_clipboard || !utf8 || len == 0) return;

    ScopedJniEnv jni(ctx->jvm);
    if (!jni.env) return;

    jbyteArray arr = jni.env->NewByteArray(static_cast<jsize>(len));
    if (!arr) {
        clear_jni_exception(jni.env);
        return;
    }
    jni.env->SetByteArrayRegion(arr, 0, static_cast<jsize>(len), reinterpret_cast<const jbyte*>(utf8));
    jni.env->CallVoidMethod(ctx->callback_obj, ctx->mid_clipboard, arr);
    clear_jni_exception(jni.env);
    jni.env->DeleteLocalRef(arr);
}

static void on_clipboard_image_png_cb(void* user_data, const uint8_t* png_data, size_t png_len) {
    auto* ctx = static_cast<AndroidBridgeCtx*>(user_data);
    if (!ctx || !ctx->callback_obj || !ctx->mid_clipboard_image_png || !png_data || png_len == 0) return;

    ScopedJniEnv jni(ctx->jvm);
    if (!jni.env) return;

    jbyteArray arr = jni.env->NewByteArray(static_cast<jsize>(png_len));
    if (!arr) {
        clear_jni_exception(jni.env);
        return;
    }
    jni.env->SetByteArrayRegion(arr, 0, static_cast<jsize>(png_len), reinterpret_cast<const jbyte*>(png_data));
    jni.env->CallVoidMethod(ctx->callback_obj, ctx->mid_clipboard_image_png, arr);
    clear_jni_exception(jni.env);
    jni.env->DeleteLocalRef(arr);
}

static void on_file_transfer_progress_cb(
    void* user_data,
    uint32_t transfer_id,
    uint8_t direction,
    uint8_t state,
    uint64_t bytes_done,
    uint64_t bytes_total,
    uint64_t speed_bps,
    const char* filename_utf8
) {
    auto* ctx = static_cast<AndroidBridgeCtx*>(user_data);
    if (!ctx || !ctx->callback_obj || !ctx->mid_file_transfer_progress) return;

    ScopedJniEnv jni(ctx->jvm);
    if (!jni.env) return;

    jstring jname = new_jstring_from_utf8(jni.env, filename_utf8);
    if (!jname) {
        clear_jni_exception(jni.env);
        return;
    }
    jni.env->CallVoidMethod(
        ctx->callback_obj,
        ctx->mid_file_transfer_progress,
        static_cast<jint>(transfer_id),
        static_cast<jint>(direction),
        static_cast<jint>(state),
        static_cast<jlong>(bytes_done),
        static_cast<jlong>(bytes_total),
        static_cast<jlong>(speed_bps),
        jname
    );
    clear_jni_exception(jni.env);
    jni.env->DeleteLocalRef(jname);
}

static void on_connection_state_cb(
    void* user_data,
    uint8_t state,
    uint8_t route_mode,
    int32_t reason_code
) {
    auto* ctx = static_cast<AndroidBridgeCtx*>(user_data);
    if (!ctx || !ctx->callback_obj || !ctx->mid_connection_state) return;

    ScopedJniEnv jni(ctx->jvm);
    if (!jni.env) return;

    jni.env->CallVoidMethod(
        ctx->callback_obj,
        ctx->mid_connection_state,
        static_cast<jint>(state),
        static_cast<jint>(route_mode),
        static_cast<jint>(reason_code)
    );
    clear_jni_exception(jni.env);
}

static NativeSessionBox* to_box(jlong ptr) {
    return reinterpret_cast<NativeSessionBox*>(ptr);
}

} // namespace

extern "C" {

JNIEXPORT jlong JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeCreate(JNIEnv*, jobject) {
    auto* box = new NativeSessionBox();
    box->handle = sw_client_create();
    if (!box->handle) {
        delete box;
        return 0;
    }
    return reinterpret_cast<jlong>(box);
}

JNIEXPORT void JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeDestroy(JNIEnv* env, jobject, jlong ptr) {
    auto* box = to_box(ptr);
    if (!box) return;
    if (box->handle) {
        sw_client_destroy(box->handle);
        box->handle = nullptr;
    }
    if (box->bridge && box->bridge->callback_obj) {
        env->DeleteGlobalRef(box->bridge->callback_obj);
        box->bridge->callback_obj = nullptr;
    }
    delete box;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeConnect(
    JNIEnv* env,
    jobject,
    jlong ptr,
    jstring hostIp,
    jint port,
    jint preferredCodec,
    jint maxWidth,
    jint maxHeight,
    jint targetFps,
    jint targetBitrateKbps,
    jobject callbackObj
) {
    auto* box = to_box(ptr);
    if (!box || !box->handle || !hostIp || !callbackObj) return -1;

    if (box->bridge && box->bridge->callback_obj) {
        sw_client_disconnect(box->handle);
        env->DeleteGlobalRef(box->bridge->callback_obj);
        box->bridge->callback_obj = nullptr;
    }

    auto ctx = build_bridge_ctx(env, callbackObj);

    SwClientCallbacks cbs{};
    cbs.on_video_frame = &on_video_cb;
    cbs.on_audio_pcm = &on_audio_cb;
    cbs.on_cursor_shape = &on_cursor_shape_cb;
    cbs.on_cursor_state = &on_cursor_state_cb;
    cbs.on_clipboard = &on_clipboard_cb;

    const char* c_host = env->GetStringUTFChars(hostIp, nullptr);
    int32_t rc = sw_client_connect(
        box->handle,
        c_host,
        static_cast<uint16_t>(port),
        static_cast<uint8_t>(preferredCodec),
        static_cast<uint16_t>(maxWidth),
        static_cast<uint16_t>(maxHeight),
        static_cast<uint16_t>(targetFps),
        static_cast<uint32_t>(targetBitrateKbps),
        cbs,
        ctx.get()
    );
    env->ReleaseStringUTFChars(hostIp, c_host);

    if (rc == 0) {
        box->bridge = std::move(ctx);
    } else if (ctx->callback_obj) {
        env->DeleteGlobalRef(ctx->callback_obj);
    }
    return rc;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeConnectPublic(
    JNIEnv* env,
    jobject,
    jlong ptr,
    jstring directHost,
    jint directPort,
    jstring relayCsv,
    jstring hostId,
    jstring secret,
    jboolean forceRelay,
    jint preferredCodec,
    jint maxWidth,
    jint maxHeight,
    jint targetFps,
    jint targetBitrateKbps,
    jobject callbackObj
) {
    auto* box = to_box(ptr);
    if (!box || !box->handle || !callbackObj) return -1;

    if (box->bridge && box->bridge->callback_obj) {
        sw_client_disconnect(box->handle);
        env->DeleteGlobalRef(box->bridge->callback_obj);
        box->bridge->callback_obj = nullptr;
    }

    auto ctx = build_bridge_ctx(env, callbackObj);

    SwClientCallbacks cbs{};
    cbs.on_video_frame = &on_video_cb;
    cbs.on_audio_pcm = &on_audio_cb;
    cbs.on_cursor_shape = &on_cursor_shape_cb;
    cbs.on_cursor_state = &on_cursor_state_cb;
    cbs.on_clipboard = &on_clipboard_cb;

    const char* c_direct = directHost ? env->GetStringUTFChars(directHost, nullptr) : "";
    const char* c_relays = relayCsv ? env->GetStringUTFChars(relayCsv, nullptr) : "";
    const char* c_host_id = hostId ? env->GetStringUTFChars(hostId, nullptr) : "";
    const char* c_secret = secret ? env->GetStringUTFChars(secret, nullptr) : "";

    int32_t rc = sw_client_connect_public(
        box->handle,
        c_direct,
        static_cast<uint16_t>(directPort),
        c_relays,
        c_host_id,
        c_secret,
        forceRelay == JNI_TRUE,
        static_cast<uint8_t>(preferredCodec),
        static_cast<uint16_t>(maxWidth),
        static_cast<uint16_t>(maxHeight),
        static_cast<uint16_t>(targetFps),
        static_cast<uint32_t>(targetBitrateKbps),
        cbs,
        ctx.get()
    );

    if (directHost) env->ReleaseStringUTFChars(directHost, c_direct);
    if (relayCsv) env->ReleaseStringUTFChars(relayCsv, c_relays);
    if (hostId) env->ReleaseStringUTFChars(hostId, c_host_id);
    if (secret) env->ReleaseStringUTFChars(secret, c_secret);

    if (rc == 0) {
        box->bridge = std::move(ctx);
    } else if (ctx->callback_obj) {
        env->DeleteGlobalRef(ctx->callback_obj);
    }
    return rc;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeConnectEx(
    JNIEnv* env,
    jobject,
    jlong ptr,
    jstring directHost,
    jint directPort,
    jstring relayCsv,
    jstring hostId,
    jstring secret,
    jboolean forceRelayOnly,
    jint preferredCodec,
    jint maxWidth,
    jint maxHeight,
    jint targetFps,
    jint targetBitrateKbps,
    jboolean clarityLock,
    jboolean preferYuv444,
    jboolean enableAutoReconnect,
    jboolean enableRelayUpgrade,
    jint connectTimeoutMs,
    jobject callbackObj
) {
    auto* box = to_box(ptr);
    if (!box || !box->handle || !callbackObj) return SW_ERR_INVALID_ARG;

    if (box->bridge && box->bridge->callback_obj) {
        sw_client_disconnect(box->handle);
        env->DeleteGlobalRef(box->bridge->callback_obj);
        box->bridge->callback_obj = nullptr;
    }

    auto ctx = build_bridge_ctx(env, callbackObj);

    const char* c_direct = directHost ? env->GetStringUTFChars(directHost, nullptr) : nullptr;
    const char* c_relays = relayCsv ? env->GetStringUTFChars(relayCsv, nullptr) : nullptr;
    const char* c_host_id = hostId ? env->GetStringUTFChars(hostId, nullptr) : nullptr;
    const char* c_secret = secret ? env->GetStringUTFChars(secret, nullptr) : nullptr;

    SwConnectConfig cfg{};
    cfg.struct_size = static_cast<uint32_t>(sizeof(SwConnectConfig));
    cfg.direct_port = static_cast<uint16_t>(directPort);
    cfg.max_width = static_cast<uint16_t>(maxWidth);
    cfg.max_height = static_cast<uint16_t>(maxHeight);
    cfg.target_fps = static_cast<uint16_t>(targetFps);
    cfg.target_bitrate_kbps = static_cast<uint32_t>(targetBitrateKbps);
    cfg.preferred_codec = static_cast<uint8_t>(preferredCodec);
    cfg.clarity_lock = (clarityLock == JNI_TRUE);
    cfg.prefer_yuv444 = (preferYuv444 == JNI_TRUE);
    cfg.enable_auto_reconnect = (enableAutoReconnect == JNI_TRUE);
    cfg.enable_relay_upgrade = (enableRelayUpgrade == JNI_TRUE);
    cfg.force_relay_only = (forceRelayOnly == JNI_TRUE);
    cfg.direct_host_utf8 = c_direct;
    cfg.relay_csv_utf8 = c_relays;
    cfg.host_id_utf8 = c_host_id;
    cfg.secret_utf8 = c_secret;
    cfg.connect_timeout_ms = static_cast<uint32_t>(connectTimeoutMs > 0 ? connectTimeoutMs : 6000);

    SwClientCallbacksEx cbs{};
    cbs.struct_size = static_cast<uint32_t>(sizeof(SwClientCallbacksEx));
    cbs.on_video_frame = &on_video_cb;
    cbs.on_audio_pcm = &on_audio_cb;
    cbs.on_cursor_shape = &on_cursor_shape_cb;
    cbs.on_cursor_state = &on_cursor_state_cb;
    cbs.on_clipboard = &on_clipboard_cb;
    cbs.on_clipboard_image_png = &on_clipboard_image_png_cb;
    cbs.on_file_transfer_progress = &on_file_transfer_progress_cb;
    cbs.on_connection_state = &on_connection_state_cb;

    int32_t rc = sw_client_connect_ex(box->handle, &cfg, &cbs, ctx.get());

    if (directHost && c_direct) env->ReleaseStringUTFChars(directHost, c_direct);
    if (relayCsv && c_relays) env->ReleaseStringUTFChars(relayCsv, c_relays);
    if (hostId && c_host_id) env->ReleaseStringUTFChars(hostId, c_host_id);
    if (secret && c_secret) env->ReleaseStringUTFChars(secret, c_secret);

    if (rc == SW_OK) {
        box->bridge = std::move(ctx);
    } else if (ctx->callback_obj) {
        env->DeleteGlobalRef(ctx->callback_obj);
    }
    return rc;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeReconnect(JNIEnv*, jobject, jlong ptr) {
    auto* box = to_box(ptr);
    return (box && box->handle) ? sw_client_reconnect(box->handle) : SW_ERR_INVALID_ARG;
}

JNIEXPORT void JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeDisconnect(JNIEnv*, jobject, jlong ptr) {
    auto* box = to_box(ptr);
    if (box && box->handle) {
        sw_client_disconnect(box->handle);
    }
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSendMouseAbs(JNIEnv*, jobject, jlong ptr, jint nx, jint ny) {
    auto* box = to_box(ptr);
    return (box && box->handle) ? sw_client_send_mouse_abs(box->handle, static_cast<uint16_t>(nx), static_cast<uint16_t>(ny)) : -1;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSendMouseRel(JNIEnv*, jobject, jlong ptr, jint dx, jint dy) {
    auto* box = to_box(ptr);
    return (box && box->handle) ? sw_client_send_mouse_rel(box->handle, static_cast<int16_t>(dx), static_cast<int16_t>(dy)) : -1;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSendMouseButton(JNIEnv*, jobject, jlong ptr, jint button, jboolean down) {
    auto* box = to_box(ptr);
    return (box && box->handle) ? sw_client_send_mouse_button(box->handle, static_cast<uint8_t>(button), down == JNI_TRUE) : -1;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSendMouseWheel(JNIEnv*, jobject, jlong ptr, jint dx, jint dy) {
    auto* box = to_box(ptr);
    return (box && box->handle) ? sw_client_send_mouse_wheel(box->handle, static_cast<int16_t>(dx), static_cast<int16_t>(dy)) : -1;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSendKey(JNIEnv*, jobject, jlong ptr, jint scancode, jboolean extended, jboolean down) {
    auto* box = to_box(ptr);
    return (box && box->handle) ? sw_client_send_key(box->handle, static_cast<uint16_t>(scancode), extended == JNI_TRUE, down == JNI_TRUE) : -1;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSendTouch(JNIEnv*, jobject, jlong ptr, jint pointerId, jint phase, jint nx, jint ny, jint pressure) {
    auto* box = to_box(ptr);
    return (box && box->handle)
        ? sw_client_send_touch(
              box->handle,
              static_cast<uint8_t>(pointerId),
              static_cast<uint8_t>(phase),
              static_cast<uint16_t>(nx),
              static_cast<uint16_t>(ny),
              static_cast<uint16_t>(pressure)
          )
        : -1;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSetBitrateLive(JNIEnv*, jobject, jlong ptr, jint bitrateKbps, jboolean forceKeyframe) {
    auto* box = to_box(ptr);
    return (box && box->handle) ? sw_client_set_bitrate_live(box->handle, static_cast<uint32_t>(bitrateKbps), forceKeyframe == JNI_TRUE) : -1;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeReconfigStream(
    JNIEnv*,
    jobject,
    jlong ptr,
    jint width,
    jint height,
    jint targetFps,
    jint bitrateKbps,
    jboolean clarityLock,
    jint chromaMode,
    jboolean forceKeyframe
) {
    auto* box = to_box(ptr);
    return (box && box->handle)
        ? sw_client_reconfig_stream(
              box->handle,
              static_cast<uint16_t>(width),
              static_cast<uint16_t>(height),
              static_cast<uint16_t>(targetFps),
              static_cast<uint32_t>(bitrateKbps),
              clarityLock == JNI_TRUE,
              static_cast<uint8_t>(chromaMode),
              forceKeyframe == JNI_TRUE
          )
        : SW_ERR_INVALID_ARG;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSwitchMonitor(JNIEnv*, jobject, jlong ptr, jint monitorIndex) {
    auto* box = to_box(ptr);
    return (box && box->handle) ? sw_client_switch_monitor(box->handle, static_cast<uint8_t>(monitorIndex)) : -1;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSetHostMute(JNIEnv*, jobject, jlong ptr, jboolean muted) {
    auto* box = to_box(ptr);
    return (box && box->handle) ? sw_client_set_host_mute(box->handle, muted == JNI_TRUE) : -1;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSendSystemAction(JNIEnv*, jobject, jlong ptr, jint actionCode) {
    auto* box = to_box(ptr);
    return (box && box->handle) ? sw_client_send_system_action(box->handle, static_cast<uint8_t>(actionCode)) : -1;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSendClipboardImagePng(JNIEnv* env, jobject, jlong ptr, jbyteArray pngData) {
    auto* box = to_box(ptr);
    if (!box || !box->handle || !pngData) return SW_ERR_INVALID_ARG;
    jsize len = env->GetArrayLength(pngData);
    if (len <= 0) return SW_ERR_INVALID_ARG;
    jbyte* elems = env->GetByteArrayElements(pngData, nullptr);
    if (!elems) return SW_ERR_IO;
    int32_t rc = sw_client_send_clipboard_image_png(
        box->handle,
        reinterpret_cast<const uint8_t*>(elems),
        static_cast<size_t>(len)
    );
    env->ReleaseByteArrayElements(pngData, elems, JNI_ABORT);
    return rc;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSetDownloadDir(JNIEnv* env, jobject, jlong ptr, jstring dirUtf8) {
    auto* box = to_box(ptr);
    if (!box || !box->handle || !dirUtf8) return SW_ERR_INVALID_ARG;
    const char* c_dir = env->GetStringUTFChars(dirUtf8, nullptr);
    if (!c_dir) return SW_ERR_INVALID_ARG;
    int32_t rc = sw_client_set_download_dir(box->handle, c_dir);
    env->ReleaseStringUTFChars(dirUtf8, c_dir);
    return rc;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSendFile(JNIEnv* env, jobject, jlong ptr, jstring localPathUtf8) {
    auto* box = to_box(ptr);
    if (!box || !box->handle || !localPathUtf8) return SW_ERR_INVALID_ARG;
    const char* c_path = env->GetStringUTFChars(localPathUtf8, nullptr);
    if (!c_path) return SW_ERR_INVALID_ARG;
    int32_t rc = sw_client_send_file(box->handle, c_path);
    env->ReleaseStringUTFChars(localPathUtf8, c_path);
    return rc;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativePullClipboardFiles(JNIEnv*, jobject, jlong ptr) {
    auto* box = to_box(ptr);
    return (box && box->handle) ? sw_client_pull_clipboard_files(box->handle) : SW_ERR_INVALID_ARG;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeCancelFileTransfer(JNIEnv*, jobject, jlong ptr) {
    auto* box = to_box(ptr);
    return (box && box->handle) ? sw_client_cancel_file_transfer(box->handle) : SW_ERR_INVALID_ARG;
}

JNIEXPORT jint JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeSendMicPcm(
    JNIEnv* env,
    jobject,
    jlong ptr,
    jint sampleRate,
    jint channels,
    jshortArray pcmData
) {
    auto* box = to_box(ptr);
    if (!box || !box->handle || !pcmData) return SW_ERR_INVALID_ARG;
    jsize count = env->GetArrayLength(pcmData);
    if (count <= 0) return SW_ERR_INVALID_ARG;
    jshort* elems = env->GetShortArrayElements(pcmData, nullptr);
    if (!elems) return SW_ERR_IO;
    int32_t rc = sw_client_send_mic_pcm(
        box->handle,
        static_cast<uint32_t>(sampleRate),
        static_cast<uint8_t>(channels),
        reinterpret_cast<const int16_t*>(elems),
        static_cast<size_t>(count)
    );
    env->ReleaseShortArrayElements(pcmData, elems, JNI_ABORT);
    return rc;
}

JNIEXPORT jlongArray JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeGetStats(JNIEnv* env, jobject, jlong ptr) {
    auto* box = to_box(ptr);
    SwClientStats st{};
    if (!box || !box->handle || sw_client_get_stats(box->handle, &st) != 0) {
        return nullptr;
    }
    jlong values[11] = {
        static_cast<jlong>(st.rtt_us),
        static_cast<jlong>(st.rx_bitrate_kbps),
        static_cast<jlong>(st.video_frames),
        static_cast<jlong>(st.audio_frames),
        static_cast<jlong>(st.fec_recovered_shards),
        static_cast<jlong>(st.dropped_frames),
        static_cast<jlong>(st.width),
        static_cast<jlong>(st.height),
        static_cast<jlong>(st.codec),
        static_cast<jlong>(st.connected),
        static_cast<jlong>(st.route_mode),
    };
    jlongArray out = env->NewLongArray(11);
    if (out) {
        env->SetLongArrayRegion(out, 0, 11, values);
    }
    return out;
}

JNIEXPORT jlongArray JNICALL
Java_com_silkwarp_v5_SilkWarpNative_nativeGetDiagnostics(JNIEnv* env, jobject, jlong ptr) {
    auto* box = to_box(ptr);
    SwClientDiagnostics d{};
    d.struct_size = static_cast<uint32_t>(sizeof(SwClientDiagnostics));
    if (!box || !box->handle || sw_client_get_diagnostics(box->handle, &d) != SW_OK) {
        return nullptr;
    }
    jlong values[19] = {
        static_cast<jlong>(d.rtt_us),
        static_cast<jlong>(d.rx_bitrate_kbps),
        static_cast<jlong>(d.reconnect_attempts),
        static_cast<jlong>(d.relay_upgrade_count),
        static_cast<jlong>(d.loss_permille),
        static_cast<jlong>(d.actual_fps_x10),
        static_cast<jlong>(d.video_frames),
        static_cast<jlong>(d.audio_frames),
        static_cast<jlong>(d.nack_recovered_frames),
        static_cast<jlong>(d.fec_recovered_shards),
        static_cast<jlong>(d.dropped_frames),
        static_cast<jlong>(d.width),
        static_cast<jlong>(d.height),
        static_cast<jlong>(d.codec),
        static_cast<jlong>(d.is_yuv444),
        static_cast<jlong>(d.privacy_curtain_active),
        static_cast<jlong>(d.capture_backend),
        static_cast<jlong>(d.connection_state),
        static_cast<jlong>(d.route_mode),
    };
    jlongArray out = env->NewLongArray(19);
    if (out) {
        env->SetLongArrayRegion(out, 0, 19, values);
    }
    return out;
}

} // extern "C"
