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

data class SessionDiagnostics(
    val rttUs: Long,
    val rttMs: Double,
    val rxBitrateKbps: Long,
    val rxBitrateMbps: Double,
    val reconnectAttempts: Long,
    val relayUpgradeCount: Long,
    val lossPermille: Int,
    val actualFpsX10: Int,
    val actualFps: Double,
    val videoFrames: Long,
    val audioFrames: Long,
    val nackRecoveredFrames: Long,
    val fecRecoveredShards: Long,
    val droppedFrames: Long,
    val width: Int,
    val height: Int,
    val codec: Int,
    val isYuv444: Boolean,
    val privacyCurtainActive: Boolean,
    val captureBackend: Int,
    val connectionState: Int,
    val routeMode: Int,
)

interface SilkWarpCallbacks {
    fun onVideoFrame(frameId: Int, codec: Int, flags: Int, width: Int, height: Int, captureTsUs: Long, data: ByteArray)
    fun onAudioPcm(sampleRate: Int, channels: Int, samplesPerChannel: Int, pcm: ShortArray)
    fun onCursorShape(shapeId: Long, width: Int, height: Int, hotspotX: Int, hotspotY: Int, bgra: ByteArray)
    fun onCursorState(shapeId: Long, x: Int, y: Int, visible: Boolean)
    fun onClipboardUtf8(utf8: ByteArray)

    fun onClipboardImagePng(pngData: ByteArray) {}
    fun onFileTransferProgress(
        transferId: Int,
        direction: Int,
        state: Int,
        bytesDone: Long,
        bytesTotal: Long,
        speedBps: Long,
        filename: String,
    ) {}
    fun onConnectionState(state: Int, routeMode: Int, reasonCode: Int) {}
}

/**
 * JNI bridge to SilkWarp v5 Rust `sw-ffi` encrypted UDP/FEC/ABR engine.
 */
class SilkWarpNative {
    companion object {
        const val CODEC_H264 = 1
        const val CODEC_HEVC = 2
        const val CODEC_AV1 = 3

        const val FLAG_KEYFRAME = 1
        const val FLAG_YUV444 = 1 shl 1
        const val FLAG_CURSOR_SEPARATED = 1 shl 2
        const val FLAG_ARS_SCALED = 1 shl 4
        const val FLAG_CAPTURE_GDI_FALLBACK = 1 shl 5
        const val FLAG_MANUAL_GPU_SCALED = 1 shl 6
        const val FLAG_PRIVACY_CURTAIN_ACTIVE = 1 shl 7
        const val FLAG_CAPTURE_WGC_GPU = 1 shl 8

        const val TOUCH_DOWN = 1
        const val TOUCH_MOVE = 2
        const val TOUCH_UP = 3
        const val TOUCH_CANCEL = 4

        const val ACTION_LOCK_SCREEN = 1
        const val ACTION_SHOW_DESKTOP = 2
        const val ACTION_TASK_MANAGER = 3
        const val ACTION_CTRL_ALT_DEL = 4
        const val ACTION_TOGGLE_MUTE = 5
        const val ACTION_NEXT_MONITOR = 6
        const val ACTION_ALT_TAB = 7
        const val ACTION_OPEN_EXPLORER = 8
        const val ACTION_PULL_CLIPBOARD_FILES = 9
        const val ACTION_TOGGLE_PRIVACY_CURTAIN = 10
        const val ACTION_ENABLE_PRIVACY_CURTAIN = 11
        const val ACTION_DISABLE_PRIVACY_CURTAIN = 12

        const val CONN_DISCONNECTED = 0
        const val CONN_CONNECTING = 1
        const val CONN_CONNECTED = 2
        const val CONN_RECONNECTING = 3

        const val CONN_REASON_NORMAL = 0
        const val CONN_REASON_STALL_TIMEOUT = 1
        const val CONN_REASON_RELAY_UPGRADED = 2
        const val CONN_REASON_MANUAL_RECONNECT = 3
        const val CONN_REASON_HANDSHAKE_FAILED = -4

        const val CAPTURE_BACKEND_DXGI = 0
        const val CAPTURE_BACKEND_WGC = 1
        const val CAPTURE_BACKEND_GDI = 2

        const val CHROMA_UNCHANGED = 0
        const val CHROMA_YUV420 = 1
        const val CHROMA_YUV444 = 2

        const val FT_DIR_UPLOAD = 0
        const val FT_DIR_DOWNLOAD = 1

        const val FT_STATE_PREPARING = 0
        const val FT_STATE_OFFERING = 1
        const val FT_STATE_ACTIVE = 2
        const val FT_STATE_COMPLETED = 3
        const val FT_STATE_CANCELLED = 4
        const val FT_STATE_FAILED = 5
        const val FT_STATE_NO_FILES = 6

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

    fun connectEx(
        directHost: String = "",
        directPort: Int = 19850,
        relayCsv: String = "",
        hostId: String = "",
        secret: String = "",
        forceRelayOnly: Boolean = false,
        codec: Int = CODEC_HEVC,
        maxWidth: Int = 2560,
        maxHeight: Int = 1440,
        targetFps: Int = 60,
        bitrateKbps: Int = 16_000,
        clarityLock: Boolean = false,
        preferYuv444: Boolean = false,
        enableAutoReconnect: Boolean = true,
        enableRelayUpgrade: Boolean = true,
        connectTimeoutMs: Int = 6000,
        callbacks: SilkWarpCallbacks,
    ): Int {
        if (handle == 0L) handle = nativeCreate()
        return nativeConnectEx(
            handle,
            directHost,
            directPort,
            relayCsv,
            hostId,
            secret,
            forceRelayOnly,
            codec,
            maxWidth,
            maxHeight,
            targetFps,
            bitrateKbps,
            clarityLock,
            preferYuv444,
            enableAutoReconnect,
            enableRelayUpgrade,
            connectTimeoutMs,
            callbacks,
        )
    }

    fun reconnect(): Int = if (handle != 0L) nativeReconnect(handle) else -2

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

    fun reconfigStream(
        width: Int = 0,
        height: Int = 0,
        targetFps: Int = 0,
        bitrateKbps: Int = 0,
        clarityLock: Boolean = false,
        chromaMode: Int = CHROMA_UNCHANGED,
        forceKeyframe: Boolean = false,
    ): Int = nativeReconfigStream(
        handle,
        width,
        height,
        targetFps,
        bitrateKbps,
        clarityLock,
        chromaMode,
        forceKeyframe,
    )

    fun switchMonitor(index: Int) = nativeSwitchMonitor(handle, index)
    fun setHostMute(muted: Boolean) = nativeSetHostMute(handle, muted)
    fun sendSystemAction(actionCode: Int) = nativeSendSystemAction(handle, actionCode)
    fun sendClipboardImagePng(pngData: ByteArray) = nativeSendClipboardImagePng(handle, pngData)
    fun setDownloadDir(dirUtf8: String) = nativeSetDownloadDir(handle, dirUtf8)
    fun sendFile(localPathUtf8: String) = nativeSendFile(handle, localPathUtf8)
    fun pullClipboardFiles() = nativePullClipboardFiles(handle)
    fun cancelFileTransfer() = nativeCancelFileTransfer(handle)
    fun sendMicPcm(sampleRate: Int = 48_000, channels: Int = 1, pcmData: ShortArray) =
        nativeSendMicPcm(handle, sampleRate, channels, pcmData)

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

    fun getDiagnostics(): SessionDiagnostics? {
        if (handle == 0L) return null
        val raw = nativeGetDiagnostics(handle) ?: return null
        if (raw.size < 19) return null
        return SessionDiagnostics(
            rttUs = raw[0],
            rttMs = raw[0] / 1000.0,
            rxBitrateKbps = raw[1],
            rxBitrateMbps = raw[1] / 1000.0,
            reconnectAttempts = raw[2],
            relayUpgradeCount = raw[3],
            lossPermille = raw[4].toInt(),
            actualFpsX10 = raw[5].toInt(),
            actualFps = raw[5] / 10.0,
            videoFrames = raw[6],
            audioFrames = raw[7],
            nackRecoveredFrames = raw[8],
            fecRecoveredShards = raw[9],
            droppedFrames = raw[10],
            width = raw[11].toInt(),
            height = raw[12].toInt(),
            codec = raw[13].toInt(),
            isYuv444 = raw[14] != 0L,
            privacyCurtainActive = raw[15] != 0L,
            captureBackend = raw[16].toInt(),
            connectionState = raw[17].toInt(),
            routeMode = raw[18].toInt(),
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
    private external fun nativeConnectEx(
        ptr: Long,
        directHost: String,
        directPort: Int,
        relayCsv: String,
        hostId: String,
        secret: String,
        forceRelayOnly: Boolean,
        preferredCodec: Int,
        maxWidth: Int,
        maxHeight: Int,
        targetFps: Int,
        targetBitrateKbps: Int,
        clarityLock: Boolean,
        preferYuv444: Boolean,
        enableAutoReconnect: Boolean,
        enableRelayUpgrade: Boolean,
        connectTimeoutMs: Int,
        callbackObj: SilkWarpCallbacks,
    ): Int
    private external fun nativeReconnect(ptr: Long): Int
    private external fun nativeDisconnect(ptr: Long)
    private external fun nativeSendMouseAbs(ptr: Long, nx: Int, ny: Int): Int
    private external fun nativeSendMouseRel(ptr: Long, dx: Int, dy: Int): Int
    private external fun nativeSendMouseButton(ptr: Long, button: Int, down: Boolean): Int
    private external fun nativeSendMouseWheel(ptr: Long, dx: Int, dy: Int): Int
    private external fun nativeSendKey(ptr: Long, scancode: Int, extended: Boolean, down: Boolean): Int
    private external fun nativeSendTouch(ptr: Long, pointerId: Int, phase: Int, nx: Int, ny: Int, pressure: Int): Int
    private external fun nativeSetBitrateLive(ptr: Long, bitrateKbps: Int, forceKeyframe: Boolean): Int
    private external fun nativeReconfigStream(
        ptr: Long,
        width: Int,
        height: Int,
        targetFps: Int,
        bitrateKbps: Int,
        clarityLock: Boolean,
        chromaMode: Int,
        forceKeyframe: Boolean,
    ): Int
    private external fun nativeSwitchMonitor(ptr: Long, monitorIndex: Int): Int
    private external fun nativeSetHostMute(ptr: Long, muted: Boolean): Int
    private external fun nativeSendSystemAction(ptr: Long, actionCode: Int): Int
    private external fun nativeSendClipboardImagePng(ptr: Long, pngData: ByteArray): Int
    private external fun nativeSetDownloadDir(ptr: Long, dirUtf8: String): Int
    private external fun nativeSendFile(ptr: Long, localPathUtf8: String): Int
    private external fun nativePullClipboardFiles(ptr: Long): Int
    private external fun nativeCancelFileTransfer(ptr: Long): Int
    private external fun nativeSendMicPcm(ptr: Long, sampleRate: Int, channels: Int, pcmData: ShortArray): Int
    private external fun nativeGetStats(ptr: Long): LongArray?
    private external fun nativeGetDiagnostics(ptr: Long): LongArray?
}
