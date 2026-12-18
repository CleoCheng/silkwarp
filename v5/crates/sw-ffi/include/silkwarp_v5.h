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

#ifdef __cplusplus
}
#endif

#endif /* SILKWARP_V5_H */
