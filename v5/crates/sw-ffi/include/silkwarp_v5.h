#ifndef SILKWARP_V5_H
#define SILKWARP_V5_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Video codecs matching sw_proto::VideoCodec */
#define SW_CODEC_H264 1
#define SW_CODEC_HEVC 2
#define SW_CODEC_AV1  3

/* Frame flags matching sw_proto::frame_flags */
#define SW_FLAG_KEYFRAME               (1u << 0)
#define SW_FLAG_YUV444                 (1u << 1)
#define SW_FLAG_CURSOR_SEPARATED       (1u << 2)
#define SW_FLAG_ARS_SCALED             (1u << 4)
#define SW_FLAG_CAPTURE_GDI_FALLBACK   (1u << 5)
#define SW_FLAG_MANUAL_GPU_SCALED      (1u << 6)
#define SW_FLAG_PRIVACY_CURTAIN_ACTIVE (1u << 7)
#define SW_FLAG_CAPTURE_WGC_GPU        (1u << 8)

/* Touch phases for Android & HarmonyOS touchscreens */
#define SW_TOUCH_DOWN   1
#define SW_TOUCH_MOVE   2
#define SW_TOUCH_UP     3
#define SW_TOUCH_CANCEL 4

/* System actions matching sw_proto::RemoteSystemAction */
#define SW_ACTION_LOCK_SCREEN             1
#define SW_ACTION_SHOW_DESKTOP            2
#define SW_ACTION_TASK_MANAGER            3
#define SW_ACTION_CTRL_ALT_DEL            4
#define SW_ACTION_TOGGLE_MUTE             5
#define SW_ACTION_NEXT_MONITOR            6
#define SW_ACTION_ALT_TAB                 7
#define SW_ACTION_OPEN_EXPLORER           8
#define SW_ACTION_PULL_CLIPBOARD_FILES    9
#define SW_ACTION_TOGGLE_PRIVACY_CURTAIN  10
#define SW_ACTION_ENABLE_PRIVACY_CURTAIN  11
#define SW_ACTION_DISABLE_PRIVACY_CURTAIN 12

/* Route modes returned by SwClientStats.route_mode */
#define SW_ROUTE_DIRECT_LAN   0
#define SW_ROUTE_PUBLIC_P2P   1
#define SW_ROUTE_PUBLIC_RELAY 2

typedef struct SwClientHandle SwClientHandle;

typedef struct SwClientStats {
    uint32_t rtt_us;
    uint32_t rx_bitrate_kbps;
    uint64_t video_frames;
    uint64_t audio_frames;
    uint64_t fec_recovered_shards;
    uint64_t dropped_frames;
    uint16_t width;
    uint16_t height;
    uint8_t codec;
    uint8_t connected;
    uint8_t route_mode;
} SwClientStats;

typedef void (*SwOnVideoFrameFn)(
    void* user_data,
    uint32_t frame_id,
    uint8_t codec,
    uint16_t flags,
    uint16_t width,
    uint16_t height,
    uint64_t capture_ts_us,
    const uint8_t* data,
    size_t len
);

typedef void (*SwOnAudioPcmFn)(
    void* user_data,
    uint32_t sample_rate,
    uint8_t channels,
    uint16_t samples_per_channel,
    const int16_t* pcm_interleaved,
    size_t sample_count
);

typedef void (*SwOnCursorShapeFn)(
    void* user_data,
    uint64_t shape_id,
    uint16_t width,
    uint16_t height,
    uint16_t hotspot_x,
    uint16_t hotspot_y,
    const uint8_t* bgra,
    size_t bgra_len
);

typedef void (*SwOnCursorStateFn)(
    void* user_data,
    uint64_t shape_id,
    int16_t x,
    int16_t y,
    bool visible
);

typedef void (*SwOnClipboardFn)(
    void* user_data,
    const uint8_t* utf8,
    size_t len
);

typedef struct SwClientCallbacks {
    SwOnVideoFrameFn on_video_frame;
    SwOnAudioPcmFn on_audio_pcm;
    SwOnCursorShapeFn on_cursor_shape;
    SwOnCursorStateFn on_cursor_state;
    SwOnClipboardFn on_clipboard;
} SwClientCallbacks;

SwClientHandle* sw_client_create(void);
void sw_client_destroy(SwClientHandle* handle);

/**
 * Connects directly to a SilkWarp v5 host via 1-RTT X25519 + ChaCha20-Poly1305 AEAD UDP.
 * Returns 0 on success, negative error code on failure.
 */
int32_t sw_client_connect(
    SwClientHandle* handle,
    const char* host_ip_utf8,
    uint16_t port,
    uint8_t preferred_codec,
    uint16_t max_width,
    uint16_t max_height,
    uint16_t target_fps,
    uint32_t target_bitrate_kbps,
    SwClientCallbacks callbacks,
    void* user_data
);

/**
 * Smart public-internet 3-path connector for Windows, macOS, Android & HarmonyOS NEXT:
 *  1. Direct LAN/Mesh hint (`direct_host_utf8:direct_port`, optional/NULL)
 *  2. Public-Internet UDP NAT hole-punching via `relay_csv_utf8` (e.g. "relay.example.com:19851")
 *  3. Zero-knowledge encrypted relay fallback through `sw-relay` (works behind 4G/5G & symmetric NAT!)
 * Returns 0 on success, negative error code on failure.
 */
int32_t sw_client_connect_public(
    SwClientHandle* handle,
    const char* direct_host_utf8,
    uint16_t direct_port,
    const char* relay_csv_utf8,
    const char* host_id_utf8,
    const char* secret_utf8,
    bool force_relay_only,
    uint8_t preferred_codec,
    uint16_t max_width,
    uint16_t max_height,
    uint16_t target_fps,
    uint32_t target_bitrate_kbps,
    SwClientCallbacks callbacks,
    void* user_data
);

void sw_client_disconnect(SwClientHandle* handle);

int32_t sw_client_send_mouse_abs(SwClientHandle* handle, uint16_t norm_x, uint16_t norm_y);
int32_t sw_client_send_mouse_rel(SwClientHandle* handle, int16_t dx, int16_t dy);
int32_t sw_client_send_mouse_button(SwClientHandle* handle, uint8_t button, bool down);
int32_t sw_client_send_mouse_wheel(SwClientHandle* handle, int16_t dx, int16_t dy);
int32_t sw_client_send_key(SwClientHandle* handle, uint16_t scancode, bool extended, bool down);
int32_t sw_client_send_touch(
    SwClientHandle* handle,
    uint8_t pointer_id,
    uint8_t phase,
    uint16_t norm_x,
    uint16_t norm_y,
    uint16_t pressure
);

/** Live zero-restart bitrate reconfiguration. */
int32_t sw_client_set_bitrate_live(SwClientHandle* handle, uint32_t bitrate_kbps, bool force_keyframe);
int32_t sw_client_switch_monitor(SwClientHandle* handle, uint8_t monitor_index);
int32_t sw_client_set_host_mute(SwClientHandle* handle, bool muted);
int32_t sw_client_send_system_action(SwClientHandle* handle, uint8_t action_code);
int32_t sw_client_send_clipboard(SwClientHandle* handle, const uint8_t* utf8, size_t len);
int32_t sw_client_get_stats(SwClientHandle* handle, SwClientStats* out_stats);

/* ========================================================================== */
/* Extended Cross-Platform Parity API (v5.0.0-beta.26+)                       */
/* All new structs carry `uint32_t struct_size` as their first field.         */
/* ========================================================================== */

/* Standard return codes */
#define SW_OK                  0
#define SW_ERR_INVALID_ARG     (-1)
#define SW_ERR_NOT_CONNECTED   (-2)
#define SW_ERR_CHANNEL_CLOSED  (-3)
#define SW_ERR_CONNECT_FAILED  (-4)
#define SW_ERR_TOO_LARGE       (-5)
#define SW_ERR_INVALID_FORMAT  (-6)
#define SW_ERR_PATH_REJECTED   (-7)
#define SW_ERR_IO              (-8)
#define SW_ERR_INTERNAL_PANIC  (-99)

/* Connection lifecycle states (SwClientDiagnostics.connection_state & on_connection_state) */
#define SW_CONN_DISCONNECTED 0
#define SW_CONN_CONNECTING   1
#define SW_CONN_CONNECTED    2
#define SW_CONN_RECONNECTING 3

/* Connection state transition reasons (on_connection_state.reason_code) */
#define SW_CONN_REASON_NORMAL           0
#define SW_CONN_REASON_STALL_TIMEOUT    1
#define SW_CONN_REASON_RELAY_UPGRADED   2
#define SW_CONN_REASON_MANUAL_RECONNECT 3
#define SW_CONN_REASON_HANDSHAKE_FAILED (-4)

/* Remote capture backend (SwClientDiagnostics.capture_backend) */
#define SW_CAPTURE_BACKEND_DXGI 0
#define SW_CAPTURE_BACKEND_WGC  1
#define SW_CAPTURE_BACKEND_GDI  2

/* Chroma subsampling request matching sw_proto::ChromaModeRequest */
#define SW_CHROMA_UNCHANGED 0
#define SW_CHROMA_YUV420    1
#define SW_CHROMA_YUV444    2

/* File transfer directions (on_file_transfer_progress.direction) */
#define SW_FT_DIR_UPLOAD   0 /* Client -> Host */
#define SW_FT_DIR_DOWNLOAD 1 /* Host -> Client */

/* File transfer states (on_file_transfer_progress.state) */
#define SW_FT_STATE_PREPARING 0
#define SW_FT_STATE_OFFERING  1
#define SW_FT_STATE_ACTIVE    2
#define SW_FT_STATE_COMPLETED 3
#define SW_FT_STATE_CANCELLED 4
#define SW_FT_STATE_FAILED    5
#define SW_FT_STATE_NO_FILES  6

/* Protocol limits exposed for C/C++/Swift/JNI/NAPI callers */
#define SW_CLIPBOARD_IMAGE_MAX_BYTES (4u * 1024u * 1024u)
#define SW_MIC_SAMPLE_RATE_HZ        48000u

typedef void (*SwOnClipboardImagePngFn)(
    void* user_data,
    const uint8_t* png_data,
    size_t png_len
);

typedef void (*SwOnFileTransferProgressFn)(
    void* user_data,
    uint32_t transfer_id,
    uint8_t direction,
    uint8_t state,
    uint64_t bytes_done,
    uint64_t bytes_total,
    uint64_t speed_bps,
    const char* filename_utf8
);

typedef void (*SwOnConnectionStateFn)(
    void* user_data,
    uint8_t state,
    uint8_t route_mode,
    int32_t reason_code
);

/**
 * Extended connection configuration (caller MUST set `struct_size = sizeof(SwConnectConfig)`).
 * Layout has explicit alignment padding so 64-bit size is exactly 64 bytes with 0 implicit padding.
 */
typedef struct SwConnectConfig {
    uint32_t struct_size;
    uint16_t direct_port;
    uint16_t max_width;
    uint16_t max_height;
    uint16_t target_fps;
    uint32_t target_bitrate_kbps;
    uint8_t preferred_codec;
    bool clarity_lock;
    bool prefer_yuv444;
    bool enable_auto_reconnect;
    bool enable_relay_upgrade;
    bool force_relay_only;
    uint8_t _reserved[2];
    const char* direct_host_utf8;
    const char* relay_csv_utf8;
    const char* host_id_utf8;
    const char* secret_utf8;
    uint32_t connect_timeout_ms;
    uint32_t _reserved2;
} SwConnectConfig;

/**
 * Extended callback table (caller MUST set `struct_size = sizeof(SwClientCallbacksEx)`).
 * Every callback pointer is optional (NULL = disabled).
 */
typedef struct SwClientCallbacksEx {
    uint32_t struct_size;
    uint32_t _reserved;
    SwOnVideoFrameFn on_video_frame;
    SwOnAudioPcmFn on_audio_pcm;
    SwOnCursorShapeFn on_cursor_shape;
    SwOnCursorStateFn on_cursor_state;
    SwOnClipboardFn on_clipboard;
    SwOnClipboardImagePngFn on_clipboard_image_png;
    SwOnFileTransferProgressFn on_file_transfer_progress;
    SwOnConnectionStateFn on_connection_state;
} SwClientCallbacksEx;

/**
 * Extended real-time diagnostics aligned with Windows HUD metrics.
 * Caller MUST initialize `out_diag->struct_size = sizeof(SwClientDiagnostics)` before calling
 * `sw_client_get_diagnostics`. Total size is 80 bytes with 0 implicit padding on 32/64-bit targets.
 */
typedef struct SwClientDiagnostics {
    uint32_t struct_size;
    uint32_t rtt_us;
    uint32_t rx_bitrate_kbps;
    uint32_t reconnect_attempts;
    uint32_t relay_upgrade_count;
    uint16_t loss_permille;
    uint16_t actual_fps_x10;
    uint64_t video_frames;
    uint64_t audio_frames;
    uint64_t nack_recovered_frames;
    uint64_t fec_recovered_shards;
    uint64_t dropped_frames;
    uint16_t width;
    uint16_t height;
    uint8_t codec;
    uint8_t is_yuv444;
    uint8_t privacy_curtain_active;
    uint8_t capture_backend;
    uint8_t connection_state;
    uint8_t route_mode;
    uint8_t _reserved[6];
} SwClientDiagnostics;

/**
 * Full-featured connector supporting dual-stack IPv6 direct, IPv4-only relay filtering,
 * mutual PSK HMAC-SHA256 auth, AV1/HEVC/H.264, 60/120/144Hz, clarity lock, YUV 4:4:4,
 * automatic reconnect, and background SW5U Relay -> Direct seamless upgrade.
 */
int32_t sw_client_connect_ex(
    SwClientHandle* handle,
    const SwConnectConfig* config,
    const SwClientCallbacksEx* callbacks_ex,
    void* user_data
);

/** Immediately triggers a session reconnect reusing the last saved SwConnectConfig. */
int32_t sw_client_reconnect(SwClientHandle* handle);

/** Populates extended real-time diagnostics. Caller MUST set `out_diag->struct_size`. */
int32_t sw_client_get_diagnostics(SwClientHandle* handle, SwClientDiagnostics* out_diag);

/**
 * Sends a complete 16-byte ControlReconfig packet (`width`/`height`/`target_fps`/`bitrate_kbps` == 0
 * means unchanged; `width == 0xFFFF && height == 0xFFFF` restores remote native resolution).
 * `chroma_mode`: SW_CHROMA_UNCHANGED (0), SW_CHROMA_YUV420 (1), SW_CHROMA_YUV444 (2).
 */
int32_t sw_client_reconfig_stream(
    SwClientHandle* handle,
    uint16_t width,
    uint16_t height,
    uint16_t target_fps,
    uint32_t bitrate_kbps,
    bool clarity_lock,
    uint8_t chroma_mode,
    bool force_keyframe
);

/** Sends a validated PNG clipboard image (<= 4 MiB, PNG magic checked) via paced token bucket. */
int32_t sw_client_send_clipboard_image_png(
    SwClientHandle* handle,
    const uint8_t* png_data,
    size_t len
);

/** Sets and validates the local download directory for incoming Host -> Client file transfers. */
int32_t sw_client_set_download_dir(SwClientHandle* handle, const char* dir_utf8);

/** Enqueues a local regular file or directory for encrypted chunked upload to the remote host. */
int32_t sw_client_send_file(SwClientHandle* handle, const char* local_path_utf8);

/** Requests the remote host to push any files currently on its clipboard (PullClipboardFiles). */
int32_t sw_client_pull_clipboard_files(SwClientHandle* handle);

/** Cancels all active upload/download transfers, immediately closes file handles & deletes .swpart. */
int32_t sw_client_cancel_file_transfer(SwClientHandle* handle);

/**
 * Feeds 48 kHz mono/stereo signed 16-bit interleaved PCM microphone samples.
 * Internally downmixes stereo->mono, buffers 10ms (480-sample) frames, applies MicDtxGate
 * silence suppression + IMA-ADPCM encoding, and sends PacketKind::MicAudioFrame with a
 * session-wide monotonic sequence number preserved across reconnects.
 */
int32_t sw_client_send_mic_pcm(
    SwClientHandle* handle,
    uint32_t sample_rate,
    uint8_t channels,
    const int16_t* pcm_i16,
    size_t sample_count
);

#ifdef __cplusplus
}
#endif

#endif /* SILKWARP_V5_H */
