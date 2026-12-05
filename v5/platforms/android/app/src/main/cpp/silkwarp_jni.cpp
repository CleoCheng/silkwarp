#include <jni.h>
#include <cstdint>
#include <cstring>
#include <memory>
#include <mutex>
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
};

struct ScopedJniEnv {
    JavaVM* jvm = nullptr;
    JNIEnv* env = nullptr;
    bool attached = false;

    explicit ScopedJniEnv(JavaVM* vm) : jvm(vm) {
        if (!jvm) return;
        jint rc = jvm->GetEnv(reinterpret_cast<void**>(&env), JNI_VERSION_1_6);
        if (rc == JNI_EDETACHED) {
            if (jvm->AttachCurrentThread(&env, nullptr) == JNI_OK) {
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
    if (!arr) return;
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
    if (!arr) return;
    jni.env->SetShortArrayRegion(arr, 0, static_cast<jsize>(sample_count), reinterpret_cast<const jshort*>(pcm_interleaved));
    jni.env->CallVoidMethod(
        ctx->callback_obj,
        ctx->mid_audio,
        static_cast<jint>(sample_rate),
        static_cast<jint>(channels),
        static_cast<jint>(samples_per_channel),
        arr
    );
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
    if (!arr) return;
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
}

static void on_clipboard_cb(void* user_data, const uint8_t* utf8, size_t len) {
    auto* ctx = static_cast<AndroidBridgeCtx*>(user_data);
    if (!ctx || !ctx->callback_obj || !ctx->mid_clipboard || !utf8 || len == 0) return;

    ScopedJniEnv jni(ctx->jvm);
    if (!jni.env) return;

    jbyteArray arr = jni.env->NewByteArray(static_cast<jsize>(len));
    if (!arr) return;
    jni.env->SetByteArrayRegion(arr, 0, static_cast<jsize>(len), reinterpret_cast<const jbyte*>(utf8));
    jni.env->CallVoidMethod(ctx->callback_obj, ctx->mid_clipboard, arr);
    jni.env->DeleteLocalRef(arr);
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
    }

    auto ctx = std::make_unique<AndroidBridgeCtx>();
    env->GetJavaVM(&ctx->jvm);
    ctx->callback_obj = env->NewGlobalRef(callbackObj);
    jclass cls = env->GetObjectClass(callbackObj);
    ctx->mid_video = env->GetMethodID(cls, "onVideoFrame", "(IIIIIJ[B)V");
    ctx->mid_audio = env->GetMethodID(cls, "onAudioPcm", "(III[S)V");
    ctx->mid_cursor_shape = env->GetMethodID(cls, "onCursorShape", "(JIIII[B)V");
    ctx->mid_cursor_state = env->GetMethodID(cls, "onCursorState", "(JIIZ)V");
    ctx->mid_clipboard = env->GetMethodID(cls, "onClipboardUtf8", "([B)V");
    env->DeleteLocalRef(cls);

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
    }

    auto ctx = std::make_unique<AndroidBridgeCtx>();
    env->GetJavaVM(&ctx->jvm);
    ctx->callback_obj = env->NewGlobalRef(callbackObj);
    jclass cls = env->GetObjectClass(callbackObj);
    ctx->mid_video = env->GetMethodID(cls, "onVideoFrame", "(IIIIIJ[B)V");
    ctx->mid_audio = env->GetMethodID(cls, "onAudioPcm", "(III[S)V");
    ctx->mid_cursor_shape = env->GetMethodID(cls, "onCursorShape", "(JIIII[B)V");
    ctx->mid_cursor_state = env->GetMethodID(cls, "onCursorState", "(JIIZ)V");
    ctx->mid_clipboard = env->GetMethodID(cls, "onClipboardUtf8", "([B)V");
    env->DeleteLocalRef(cls);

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

} // extern "C"
