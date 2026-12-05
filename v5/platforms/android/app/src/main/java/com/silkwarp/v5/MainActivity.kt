package com.silkwarp.v5

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import java.nio.charset.StandardCharsets
import java.util.UUID
import java.util.concurrent.Executors

/**
 * SilkWarp v5 Android Native Client — Public-Internet Control Plane Login +
 * Zero-VPN P2P/Relay Streaming via Rust `sw-ffi` + `MediaCodec` Surface + `AudioTrack`.
 */
class MainActivity : AppCompatActivity(), SilkWarpCallbacks {
    private val nativeClient = SilkWarpNative()
    private val decoder = MediaCodecSurfaceDecoder()
    private val audioPlayer = AudioTrackPlayer()
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private val mainHandler = Handler(Looper.getMainLooper())

    private lateinit var surfaceView: RemoteTouchSurfaceView
    private lateinit var connectPanel: ScrollView
    private lateinit var deviceListContainer: LinearLayout
    private lateinit var hudBar: LinearLayout
    private lateinit var statusLabel: TextView
    private lateinit var hudMetrics: TextView
    private lateinit var modeBtn: Button
    private lateinit var muteBtn: Button

    private var cpSession: AndroidControlPlaneSession? = null
    private var hostMuted = false
    private var connected = false

    private val statsPoller = object : Runnable {
        override fun run() {
            if (!connected) return
            val st = nativeClient.getStats()
            if (st != null) {
                val codec = if (st.codec == SilkWarpNative.CODEC_HEVC) "HEVC" else "H.264"
                val route = when (st.routeMode) {
                    2 -> "公网中继"
                    1 -> "公网P2P"
                    else -> "直连"
                }
                hudMetrics.text = String.format(
                    "%s · %.1f ms · %s · %.1f Mbps · %dx%d",
                    route,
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
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT,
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

    private fun buildConnectPanel(): ScrollView {
        val prefs = getSharedPreferences("sw5_android", Context.MODE_PRIVATE)
        val deviceId = prefs.getString("device_id", null) ?: "sw5-android-${UUID.randomUUID()}".also {
            prefs.edit().putString("device_id", it).apply()
        }

        val cardBg = GradientDrawable().apply {
            setColor(Color.parseColor("#E6111827"))
            cornerRadius = 28f
            setStroke(2, Color.parseColor("#334155"))
        }

        val apiInput = EditText(this).apply {
            hint = "公网控制中心地址 (https://your-server.example.com/silkwarp)"
            setText(prefs.getString("api_url", ""))
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#94A3B8"))
        }
        val userInput = EditText(this).apply {
            hint = "账号"
            setText(prefs.getString("username", "admin"))
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#94A3B8"))
        }
        val passInput = EditText(this).apply {
            hint = "密码"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#94A3B8"))
        }

        statusLabel = TextView(this).apply {
            text = "登录后自动发现公网设备，4G/5G 免 VPN 权限秒连"
            setTextColor(Color.parseColor("#38BDF8"))
            textSize = 12.5f
        }

        deviceListContainer = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, 16, 0, 16)
        }

        val loginBtn = Button(this).apply {
            text = "登录控制中心并拉取设备"
            setBackgroundColor(Color.parseColor("#2563EB"))
            setTextColor(Color.WHITE)
            setOnClickListener {
                val url = apiInput.text.toString().trim()
                val user = userInput.text.toString().trim()
                val pass = passInput.text.toString()
                prefs.edit().putString("api_url", url).putString("username", user).apply()
                statusLabel.text = "正在登录控制中心并同步公网中继..."
                ioExecutor.execute {
                    try {
                        val s = ControlPlaneApi.login(url, user, pass, deviceId)
                        val devs = ControlPlaneApi.fetchDevices(s)
                        cpSession = s
                        mainHandler.post {
                            statusLabel.text = "已登录 ${s.displayName} · 发现 ${devs.size} 台设备"
                            renderDeviceList(devs)
                        }
                    } catch (e: Exception) {
                        mainHandler.post { statusLabel.text = "登录失败：${e.message}" }
                    }
                }
            }
        }

        val ipInput = EditText(this).apply {
            hint = "或输入局域网 IP 快速直连 (如 192.168.1.100)"
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#64748B"))
        }
        val directBtn = Button(this).apply {
            text = "局域网 IP 直连 (:19850)"
            setBackgroundColor(Color.parseColor("#1E293B"))
            setTextColor(Color.WHITE)
            setOnClickListener {
                val ip = ipInput.text.toString().trim()
                if (ip.isNotEmpty()) startDirectSession(ip, 19850)
            }
        }

        val inner = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = cardBg
            setPadding(44, 36, 44, 36)
            addView(TextView(context).apply {
                text = "SilkWarp v5 · Android 公网极速远控"
                setTextColor(Color.WHITE)
                textSize = 20f
            })
            addView(statusLabel)
            addView(apiInput)
            addView(userInput)
            addView(passInput)
            addView(loginBtn)
            addView(deviceListContainer)
            addView(ipInput)
            addView(directBtn)
        }

        val outer = FrameLayout(this).apply {
            setPadding(36, 36, 36, 36)
            addView(inner)
        }
        return ScrollView(this).apply { addView(outer) }
    }

    private fun renderDeviceList(devices: List<AndroidDeviceItem>) {
        deviceListContainer.removeAllViews()
        for (dev in devices) {
            val btn = Button(this).apply {
                text = if (dev.online) "🟢 ${dev.name} (${dev.os}) — 点击公网极速远控" else "⚫ ${dev.name} (${dev.os}) — 离线"
                isEnabled = dev.online
                setBackgroundColor(if (dev.online) Color.parseColor("#0F766E") else Color.parseColor("#1E293B"))
                setTextColor(Color.WHITE)
                setOnClickListener { startPublicSession(dev) }
            }
            deviceListContainer.addView(btn)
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

    private fun startPublicSession(dev: AndroidDeviceItem) {
        val s = cpSession ?: return
        statusLabel.text = "正在通过公网 P2P 打洞 / 高速中继连接 ${dev.name}..."
        ioExecutor.execute {
            val rc = nativeClient.connectPublic(
                directHost = dev.meshIp,
                directPort = 19850,
                relayCsv = s.relayCsv,
                hostId = dev.id,
                secret = s.networkSecret,
                forceRelay = false,
                codec = SilkWarpNative.CODEC_HEVC,
                maxWidth = 2560,
                maxHeight = 1440,
                targetFps = 60,
                bitrateKbps = 14_000,
                callbacks = this,
            )
            onConnectDone(rc)
        }
    }

    private fun startDirectSession(hostIp: String, port: Int) {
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
            onConnectDone(rc)
        }
    }

    private fun onConnectDone(rc: Int) {
        mainHandler.post {
            if (rc == 0) {
                connected = true
                connectPanel.visibility = View.GONE
                hudBar.visibility = View.VISIBLE
                mainHandler.post(statsPoller)
            } else {
                statusLabel.text = "连接失败 (错误码 $rc)：请确认目标主机已开启 v5 受控服务"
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
        statusLabel.text = "已断开远程会话"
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

    override fun onCursorShape(shapeId: Long, width: Int, height: Int, hotspotX: Int, hotspotY: Int, bgra: ByteArray) {}
    override fun onCursorState(shapeId: Long, x: Int, y: Int, visible: Boolean) {}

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
