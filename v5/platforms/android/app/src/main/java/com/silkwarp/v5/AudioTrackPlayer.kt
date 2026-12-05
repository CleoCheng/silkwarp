package com.silkwarp.v5

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack

/**
 * Low-latency 48kHz stereo Android AudioTrack player (`PERFORMANCE_MODE_LOW_LATENCY`).
 */
class AudioTrackPlayer {
    private var track: AudioTrack? = null
    private var sampleRate = 48_000
    private var channels = 2
    private val lock = Any()

    fun start(sr: Int = 48_000, ch: Int = 2) {
        synchronized(lock) {
            if (track != null && sampleRate == sr && channels == ch) return
            stopLocked()
            sampleRate = sr
            channels = ch
            val channelMask = if (ch == 1) AudioFormat.CHANNEL_OUT_MONO else AudioFormat.CHANNEL_OUT_STEREO
            val minBuf = AudioTrack.getMinBufferSize(sr, channelMask, AudioFormat.ENCODING_PCM_16BIT)
                .coerceAtLeast(3840)

            val audioTrack = AudioTrack.Builder()
                .setAudioAttributes(
                    AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_MEDIA)
                        .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                        .build()
                )
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(sr)
                        .setChannelMask(channelMask)
                        .build()
                )
                .setBufferSizeInBytes(minBuf)
                .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                .setTransferMode(AudioTrack.MODE_STREAM)
                .build()

            audioTrack.play()
            track = audioTrack
        }
    }

    fun writePcm(pcm: ShortArray, sr: Int, ch: Int) {
        synchronized(lock) {
            if (track == null || sampleRate != sr || channels != ch) {
                start(sr, ch)
            }
            track?.write(pcm, 0, pcm.size, AudioTrack.WRITE_NON_BLOCKING)
        }
    }

    fun stop() {
        synchronized(lock) {
            stopLocked()
        }
    }

    private fun stopLocked() {
        track?.runCatching {
            pause()
            flush()
            release()
        }
        track = null
    }
}
