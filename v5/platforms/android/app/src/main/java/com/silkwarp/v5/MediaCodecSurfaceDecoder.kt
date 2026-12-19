package com.silkwarp.v5

import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.view.Surface

/**
 * Zero-copy Android hardware MediaCodec decoder rendering HEVC/H.264 directly onto a Surface.
 */
class MediaCodecSurfaceDecoder {
    private var codec: MediaCodec? = null
    private var activeMime: String = ""
    private var activeWidth: Int = 0
    private var activeHeight: Int = 0
    private var surface: Surface? = null
    private val lock = Any()

    fun attachSurface(target: Surface?) {
        synchronized(lock) {
            surface = target
            if (target == null) {
                releaseLocked()
            }
        }
    }

    fun decode(annexB: ByteArray, codecId: Int, width: Int, height: Int, ptsUs: Long, isKeyframe: Boolean) {
        val mime = when (codecId) {
            SilkWarpNative.CODEC_AV1 -> "video/av01"
            SilkWarpNative.CODEC_HEVC -> MediaFormat.MIMETYPE_VIDEO_HEVC
            else -> MediaFormat.MIMETYPE_VIDEO_AVC
        }
        synchronized(lock) {
            val targetSurface = surface ?: return
            if (codec == null || activeMime != mime || activeWidth != width || activeHeight != height) {
                if (!isKeyframe) return
                configureLocked(mime, width, height, targetSurface)
            }
            val mc = codec ?: return
            val inIdx = mc.dequeueInputBuffer(8_000)
            if (inIdx >= 0) {
                val inputBuf = mc.getInputBuffer(inIdx)
                if (inputBuf != null) {
                    inputBuf.clear()
                    inputBuf.put(annexB)
                    val flags = if (isKeyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
                    mc.queueInputBuffer(inIdx, 0, annexB.size, ptsUs, flags)
                }
            }
            val info = MediaCodec.BufferInfo()
            while (true) {
                val outIdx = mc.dequeueOutputBuffer(info, 0)
                if (outIdx >= 0) {
                    mc.releaseOutputBuffer(outIdx, true) // Direct GPU Surface render!
                } else {
                    break
                }
            }
        }
    }

    fun release() {
        synchronized(lock) {
            releaseLocked()
        }
    }

    private fun configureLocked(mime: String, width: Int, height: Int, targetSurface: Surface) {
        releaseLocked()
        val format = MediaFormat.createVideoFormat(mime, width.coerceAtLeast(320), height.coerceAtLeast(240)).apply {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
            setInteger(MediaFormat.KEY_PRIORITY, 0) // Real-time priority
        }
        val mc = MediaCodec.createDecoderByType(mime)
        mc.configure(format, targetSurface, null, 0)
        mc.start()
        codec = mc
        activeMime = mime
        activeWidth = width
        activeHeight = height
    }

    private fun releaseLocked() {
        codec?.runCatching {
            stop()
            release()
        }
        codec = null
        activeMime = ""
    }
}
