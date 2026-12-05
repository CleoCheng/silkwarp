package com.silkwarp.v5

data class SessionStats(
    val rttMs: Double,
    val rxBitrateMbps: Double,
    val videoFrames: Long,
    val audioFrames: Long,
    val fecRecovered: Long,
    val droppedFrames: Long,
    val width: Int,
    val height: Int,
    val codec: Int,
    val connected: Boolean,
    val routeMode: Int = 0,
)

interface SilkWarpCallbacks {
    fun onVideoFrame(frameId: Int, codec: Int, flags: Int, width: Int, height: Int, captureTsUs: Long, data: ByteArray)
    fun onAudioPcm(sampleRate: Int, channels: Int, samplesPerChannel: Int, pcm: ShortArray)
    fun onCursorShape(shapeId: Long, width: Int, height: Int, hotspotX: Int, hotspotY: Int, bgra: ByteArray)
    fun onCursorState(shapeId: Long, x: Int, y: Int, visible: Boolean)
    fun onClipboardUtf8(utf8: ByteArray)
}

/**
 * JNI bridge to SilkWarp v5 Rust `sw-ffi` encrypted UDP/FEC/ABR engine.
 */
class SilkWarpNative {
    companion object {
        const val CODEC_H264 = 1
        const val CODEC_HEVC = 2

        const val FLAG_KEYFRAME = 1

        const val TOUCH_DOWN = 1
        const val TOUCH_MOVE = 2
        const val TOUCH_UP = 3
        const val TOUCH_CANCEL = 4

        const val ACTION_LOCK_SCREEN = 1
        const val ACTION_SHOW_DESKTOP = 2
        const val ACTION_TASK_MANAGER = 3
        const val ACTION_TOGGLE_MUTE = 5
        const val ACTION_NEXT_MONITOR = 6

        init {
            System.loadLibrary("sw_ffi")
            System.loadLibrary("silkwarp_jni")
        }
    }

    private var handle: Long = nativeCreate()

    fun connect(
        hostIp: String,
        port: Int = 19850,
        codec: Int = CODEC_HEVC,
        maxWidth: Int = 2560,
        maxHeight: Int = 1440,
        targetFps: Int = 60,
        bitrateKbps: Int = 16_000,
        callbacks: SilkWarpCallbacks,
    ): Int {
        if (handle == 0L) handle = nativeCreate()
        return nativeConnect(handle, hostIp, port, codec, maxWidth, maxHeight, targetFps, bitrateKbps, callbacks)
    }

    fun connectPublic(
        directHost: String = "",
        directPort: Int = 19850,
        relayCsv: String,
        hostId: String,
        secret: String,
        forceRelay: Boolean = false,
        codec: Int = CODEC_HEVC,
        maxWidth: Int = 2560,
        maxHeight: Int = 1440,
        targetFps: Int = 60,
        bitrateKbps: Int = 16_000,
        callbacks: SilkWarpCallbacks,
    ): Int {
        if (handle == 0L) handle = nativeCreate()
        return nativeConnectPublic(
            handle,
            directHost,
            directPort,
            relayCsv,
            hostId,
            secret,
            forceRelay,
            codec,
            maxWidth,
            maxHeight,
            targetFps,
            bitrateKbps,
            callbacks,
        )
    }

    fun disconnect() {
        if (handle != 0L) nativeDisconnect(handle)
    }

    fun release() {
        if (handle != 0L) {
            nativeDestroy(handle)
            handle = 0L
        }
    }

    fun sendMouseAbs(normX: Int, normY: Int) = nativeSendMouseAbs(handle, normX, normY)
    fun sendMouseRel(dx: Int, dy: Int) = nativeSendMouseRel(handle, dx, dy)
    fun sendMouseButton(button: Int, down: Boolean) = nativeSendMouseButton(handle, button, down)
    fun sendMouseWheel(dx: Int, dy: Int) = nativeSendMouseWheel(handle, dx, dy)
    fun sendKey(scancode: Int, extended: Boolean, down: Boolean) = nativeSendKey(handle, scancode, extended, down)
    fun sendTouch(pointerId: Int, phase: Int, normX: Int, normY: Int, pressure: Int) =
        nativeSendTouch(handle, pointerId, phase, normX, normY, pressure)

    fun setBitrateLive(bitrateKbps: Int, forceKeyframe: Boolean = false) =
        nativeSetBitrateLive(handle, bitrateKbps, forceKeyframe)

    fun switchMonitor(index: Int) = nativeSwitchMonitor(handle, index)
    fun setHostMute(muted: Boolean) = nativeSetHostMute(handle, muted)
    fun sendSystemAction(actionCode: Int) = nativeSendSystemAction(handle, actionCode)

    fun getStats(): SessionStats? {
        if (handle == 0L) return null
        val raw = nativeGetStats(handle) ?: return null
        if (raw.size < 10) return null
        return SessionStats(
            rttMs = raw[0] / 1000.0,
            rxBitrateMbps = raw[1] / 1000.0,
            videoFrames = raw[2],
            audioFrames = raw[3],
            fecRecovered = raw[4],
            droppedFrames = raw[5],
            width = raw[6].toInt(),
            height = raw[7].toInt(),
            codec = raw[8].toInt(),
            connected = raw[9] != 0L,
            routeMode = if (raw.size > 10) raw[10].toInt() else 0,
        )
    }

    private external fun nativeCreate(): Long
    private external fun nativeDestroy(ptr: Long)
    private external fun nativeConnect(
        ptr: Long,
        hostIp: String,
        port: Int,
        preferredCodec: Int,
        maxWidth: Int,
        maxHeight: Int,
        targetFps: Int,
        targetBitrateKbps: Int,
        callbackObj: SilkWarpCallbacks,
    ): Int
    private external fun nativeConnectPublic(
        ptr: Long,
        directHost: String,
        directPort: Int,
        relayCsv: String,
        hostId: String,
        secret: String,
        forceRelay: Boolean,
        preferredCodec: Int,
        maxWidth: Int,
        maxHeight: Int,
        targetFps: Int,
        targetBitrateKbps: Int,
        callbackObj: SilkWarpCallbacks,
    ): Int
    private external fun nativeDisconnect(ptr: Long)
    private external fun nativeSendMouseAbs(ptr: Long, nx: Int, ny: Int): Int
    private external fun nativeSendMouseRel(ptr: Long, dx: Int, dy: Int): Int
    private external fun nativeSendMouseButton(ptr: Long, button: Int, down: Boolean): Int
    private external fun nativeSendMouseWheel(ptr: Long, dx: Int, dy: Int): Int
    private external fun nativeSendKey(ptr: Long, scancode: Int, extended: Boolean, down: Boolean): Int
    private external fun nativeSendTouch(ptr: Long, pointerId: Int, phase: Int, nx: Int, ny: Int, pressure: Int): Int
    private external fun nativeSetBitrateLive(ptr: Long, bitrateKbps: Int, forceKeyframe: Boolean): Int
    private external fun nativeSwitchMonitor(ptr: Long, monitorIndex: Int): Int
    private external fun nativeSetHostMute(ptr: Long, muted: Boolean): Int
    private external fun nativeSendSystemAction(ptr: Long, actionCode: Int): Int
    private external fun nativeGetStats(ptr: Long): LongArray?
}
