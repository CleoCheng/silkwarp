package com.silkwarp.v5

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import java.nio.charset.StandardCharsets
import java.util.concurrent.Executors

/**
 * SilkWarp v5 Android Native Client — UU-Remote style dark floating touch UI
 * backed by Rust `sw-ffi` + `MediaCodec` Surface + low-latency `AudioTrack`.
 */
class MainActivity : AppCompatActivity(), SilkWarpCallbacks {
    private val nativeClient = SilkWarpNative()
    private val decoder = MediaCodecSurfaceDecoder()
    private val audioPlayer = AudioTrackPlayer()
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private val mainHandler = Handler(Looper.getMainLooper())

    private lateinit var surfaceView: RemoteTouchSurfaceView
    private lateinit var connectPanel: LinearLayout
    private lateinit var hudBar: LinearLayout
    private lateinit var statusLabel: TextView
    private lateinit var hudMetrics: TextView
    private lateinit var modeBtn: Button
    private lateinit var muteBtn: Button

    private var hostMuted = false
    private var connected = false

    private val statsPoller = object : Runnable {
        override fun run() {
            if (!connected) return
            val st = nativeClient.getStats()
            if (st != null) {
                val codec = if (st.codec == SilkWarpNative.CODEC_HEVC) "HEVC" else "H.264"
                hudMetrics.text = String.format(
                    "%.1f ms · %s · %.1f Mbps · %dx%d",
                    st.rttMs,
                    codec,
                    st.rxBitrateMbps,
                    st.width,
                    st.height,
                )
            }
            mainHandler.postDelayed(this, 500L)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val root = FrameLayout(this).apply {
            setBackgroundColor(Color.parseColor("#0A0F1A"))
        }

        surfaceView = RemoteTouchSurfaceView(this, nativeClient, decoder)
        root.addView(
            surfaceView,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT,
            )
        )

        connectPanel = buildConnectPanel()
        root.addView(
            connectPanel,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.WRAP_CONTENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.CENTER,
            )
        )

        hudBar = buildFloatingHudBar().apply { visibility = View.GONE }
        root.addView(
            hudBar,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.WRAP_CONTENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.TOP or Gravity.CENTER_HORIZONTAL,
            ).apply { topMargin = 24 }
        )

        setContentView(root)
    }

    private fun buildConnectPanel(): LinearLayout {
        val cardBg = GradientDrawable().apply {
            setColor(Color.parseColor("#E6111827"))
            cornerRadius = 32f
            setStroke(2, Color.parseColor("#334155"))
        }
        val ipInput = EditText(this).apply {
            hint = "被控主机 IP (局域网 / Mesh)"
            setText("192.168.1.100")
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#94A3B8"))
        }
        val portInput = EditText(this).apply {
            hint = "端口"
            setText("19850")
            setTextColor(Color.WHITE)
        }
        statusLabel = TextView(this).apply {
            text = "Android 原生引擎 · MediaCodec 零拷贝 · 48kHz AudioTrack"
            setTextColor(Color.parseColor("#38BDF8"))
            textSize = 12f
        }
        val connectBtn = Button(this).apply {
            text = "极速直连"
            setBackgroundColor(Color.parseColor("#2563EB"))
            setTextColor(Color.WHITE)
            setOnClickListener {
                val ip = ipInput.text.toString().trim()
                val port = portInput.text.toString().trim().toIntOrNull() ?: 19850
                startSession(ip, port)
            }
        }
        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = cardBg
            setPadding(48, 40, 48, 40)
            addView(TextView(context).apply {
                text = "SilkWarp v5 · Android 极速远控"
                setTextColor(Color.WHITE)
                textSize = 20f
            })
            addView(statusLabel)
            addView(ipInput)
            addView(portInput)
            addView(connectBtn)
        }
    }

    private fun buildFloatingHudBar(): LinearLayout {
        val pillBg = GradientDrawable().apply {
            setColor(Color.parseColor("#D90F172A"))
            cornerRadius = 60f
            setStroke(2, Color.parseColor("#334155"))
        }
        hudMetrics = TextView(this).apply {
            text = "已连接 · HEVC"
            setTextColor(Color.parseColor("#E2E8F0"))
            textSize = 12f
            setPadding(16, 0, 16, 0)
        }
        modeBtn = pillButton("触控板") {
            surfaceView.inputMode =
                if (surfaceView.inputMode == RemoteTouchSurfaceView.InputMode.VIRTUAL_TRACKPAD) {
                    modeBtn.text = "直触模式"
                    RemoteTouchSurfaceView.InputMode.DIRECT_TOUCH
                } else {
                    modeBtn.text = "触控板"
                    RemoteTouchSurfaceView.InputMode.VIRTUAL_TRACKPAD
                }
        }
        val hdBtn = pillButton("高清 20M") { nativeClient.setBitrateLive(20_000, false) }
        val smoothBtn = pillButton("流畅 10M") { nativeClient.setBitrateLive(10_000, false) }
        val monitorBtn = pillButton("切屏") { nativeClient.sendSystemAction(SilkWarpNative.ACTION_NEXT_MONITOR) }
        muteBtn = pillButton("静音主机") {
            hostMuted = !hostMuted
            nativeClient.setHostMute(hostMuted)
            muteBtn.text = if (hostMuted) "取消静音" else "静音主机"
        }
        val disconnectBtn = pillButton("断开") { stopSession() }.apply {
            setTextColor(Color.parseColor("#FCA5A5"))
        }

        return LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            background = pillBg
            setPadding(20, 10, 20, 10)
            addView(hudMetrics)
            addView(modeBtn)
            addView(hdBtn)
            addView(smoothBtn)
            addView(monitorBtn)
            addView(muteBtn)
            addView(disconnectBtn)
        }
    }

    private fun pillButton(label: String, onClick: () -> Unit): Button {
        return Button(this).apply {
            text = label
            textSize = 11f
            setTextColor(Color.WHITE)
            setBackgroundColor(Color.TRANSPARENT)
            setOnClickListener { onClick() }
        }
    }

    private fun startSession(hostIp: String, port: Int) {
        statusLabel.text = "正在 1-RTT 加密握手..."
        ioExecutor.execute {
            val rc = nativeClient.connect(
                hostIp = hostIp,
                port = port,
                codec = SilkWarpNative.CODEC_HEVC,
                maxWidth = 2560,
                maxHeight = 1440,
                targetFps = 60,
                bitrateKbps = 16_000,
                callbacks = this,
            )
            mainHandler.post {
                if (rc == 0) {
                    connected = true
                    connectPanel.visibility = View.GONE
                    hudBar.visibility = View.VISIBLE
                    mainHandler.post(statsPoller)
                } else {
                    statusLabel.text = "连接失败 (错误码 $rc)"
                }
            }
        }
    }

    private fun stopSession() {
        connected = false
        mainHandler.removeCallbacks(statsPoller)
        nativeClient.disconnect()
        decoder.release()
        audioPlayer.stop()
        hudBar.visibility = View.GONE
        connectPanel.visibility = View.VISIBLE
        statusLabel.text = "已断开连接"
    }

    override fun onVideoFrame(
        frameId: Int,
        codec: Int,
        flags: Int,
        width: Int,
        height: Int,
        captureTsUs: Long,
        data: ByteArray,
    ) {
        val isKey = (flags and SilkWarpNative.FLAG_KEYFRAME) != 0
        decoder.decode(data, codec, width, height, captureTsUs, isKey)
    }

    override fun onAudioPcm(sampleRate: Int, channels: Int, samplesPerChannel: Int, pcm: ShortArray) {
        audioPlayer.writePcm(pcm, sampleRate, channels)
    }

    override fun onCursorShape(shapeId: Long, width: Int, height: Int, hotspotX: Int, hotspotY: Int, bgra: ByteArray) {
        // Optional pointer icon cache for Bluetooth/USB mice attached to Android tablets
    }

    override fun onCursorState(shapeId: Long, x: Int, y: Int, visible: Boolean) {
        // Tracked for tablet hardware pointer overlay
    }

    override fun onClipboardUtf8(utf8: ByteArray) {
        val text = String(utf8, StandardCharsets.UTF_8)
        mainHandler.post {
            val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
            cm.setPrimaryClip(ClipData.newPlainText("SilkWarp", text))
        }
    }

    override fun onDestroy() {
        stopSession()
        nativeClient.release()
        ioExecutor.shutdownNow()
        super.onDestroy()
    }
}
