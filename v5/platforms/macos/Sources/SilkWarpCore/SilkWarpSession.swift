import Foundation
import AppKit
import CSilkWarp
import CoreVideo

public struct SessionMetrics: Sendable {
    public var rttMs: Double = 0
    public var rxBitrateMbps: Double = 0
    public var videoFrames: UInt64 = 0
    public var audioFrames: UInt64 = 0
    public var fecRecovered: UInt64 = 0
    public var droppedFrames: UInt64 = 0
    public var width: Int = 0
    public var height: Int = 0
    public var codecName: String = "HEVC"
    public var connected: Bool = false
    public var routeMode: String = "直连"
}

public struct SessionDiagnostics: Sendable {
    public var rttUs: UInt32 = 0
    public var rttMs: Double = 0
    public var rxBitrateKbps: UInt32 = 0
    public var rxBitrateMbps: Double = 0
    public var reconnectAttempts: UInt32 = 0
    public var relayUpgradeCount: UInt32 = 0
    public var lossPermille: UInt16 = 0
    public var actualFpsX10: UInt16 = 0
    public var actualFps: Double = 0
    public var videoFrames: UInt64 = 0
    public var audioFrames: UInt64 = 0
    public var nackRecoveredFrames: UInt64 = 0
    public var fecRecoveredShards: UInt64 = 0
    public var droppedFrames: UInt64 = 0
    public var width: Int = 0
    public var height: Int = 0
    public var codec: UInt8 = UInt8(SW_CODEC_HEVC)
    public var codecName: String = "HEVC"
    public var isYuv444: Bool = false
    public var privacyCurtainActive: Bool = false
    public var captureBackend: UInt8 = UInt8(SW_CAPTURE_BACKEND_DXGI)
    public var connectionState: UInt8 = UInt8(SW_CONN_DISCONNECTED)
    public var routeMode: UInt8 = UInt8(SW_ROUTE_DIRECT_LAN)
    public var routeModeName: String = "局域网直连"

    public init() {}
}

public enum QualityPreset: String, CaseIterable, Identifiable {
    case ultra = "超清 35M"
    case high = "高清 20M"
    case smooth = "流畅 10M"
    case saver = "省流 5M"

    public var id: String { rawValue }

    public var bitrateKbps: UInt32 {
        switch self {
        case .ultra: return 35_000
        case .high: return 20_000
        case .smooth: return 10_000
        case .saver: return 5_000
        }
    }
}

private func codecDisplayName(_ codec: UInt8) -> String {
    switch codec {
    case UInt8(SW_CODEC_AV1): return "AV1"
    case UInt8(SW_CODEC_HEVC): return "HEVC"
    default: return "H.264"
    }
}

private func routeDisplayName(_ routeMode: UInt8) -> String {
    switch routeMode {
    case UInt8(SW_ROUTE_PUBLIC_RELAY): return "公网中继"
    case UInt8(SW_ROUTE_PUBLIC_P2P): return "公网P2P"
    default: return "局域网直连"
    }
}

/// Safe Swift controller bridging Rust `sw-ffi` encrypted UDP/FEC/ABR engine
/// to macOS VideoToolbox hardware decoding, Metal zero-copy presentation,
/// 0ms native `NSCursor`, and 48kHz CoreAudio playback.
public final class SilkWarpSession: ObservableObject {
    @Published public private(set) var isConnected: Bool = false
    @Published public private(set) var statusText: String = "等待连接"
    @Published public private(set) var metrics = SessionMetrics()
    @Published public private(set) var diagnostics = SessionDiagnostics()
    @Published public private(set) var connectionState: UInt8 = UInt8(SW_CONN_DISCONNECTED)
    @Published public var selectedPreset: QualityPreset = .high
    @Published public var hostMuted: Bool = false

    public var onClipboardImagePng: ((Data) -> Void)?
    public var onFileTransferProgress: ((UInt32, UInt8, UInt8, UInt64, UInt64, UInt64, String) -> Void)?
    public var onConnectionStateChange: ((UInt8, UInt8, Int32) -> Void)?

    private var handle: OpaquePointer?
    public let decoder = VideoToolboxDecoder()
    public let audioEngine = CoreAudioEngine()
    public let cursorBridge = MacCursorBridge()

    private var statsTimer: Timer?
    private var retainedSelfPtr: UnsafeMutableRawPointer?

    public init() {}

    deinit {
        disconnect()
    }

    public func connectPublic(
        directHost: String,
        directPort: UInt16 = 19850,
        relayCsv: String,
        hostId: String,
        secret: String,
        forceRelay: Bool = false,
        codec: UInt8 = UInt8(SW_CODEC_HEVC),
        width: UInt16 = 2560,
        height: UInt16 = 1440,
        fps: UInt16 = 60,
        bitrateKbps: UInt32 = 20_000
    ) {
        disconnect()
        guard let h = sw_client_create() else {
            DispatchQueue.main.async { self.statusText = "初始化内核失败" }
            return
        }
        handle = h
        audioEngine.start()

        let ctxPtr = Unmanaged.passRetained(self).toOpaque()
        retainedSelfPtr = ctxPtr
        let cbs = buildCallbacks()

        let rc = directHost.withCString { cDirect in
            relayCsv.withCString { cRelays in
                hostId.withCString { cHostId in
                    secret.withCString { cSecret in
                        sw_client_connect_public(
                            h,
                            cDirect,
                            directPort,
                            cRelays,
                            cHostId,
                            cSecret,
                            forceRelay,
                            codec,
                            width,
                            height,
                            fps,
                            bitrateKbps,
                            cbs,
                            ctxPtr
                        )
                    }
                }
            }
        }

        if rc == 0 {
            DispatchQueue.main.async {
                self.isConnected = true
                self.connectionState = UInt8(SW_CONN_CONNECTED)
                self.statusText = "已通过公网智能路由连接"
                self.startStatsPolling()
            }
        } else {
            DispatchQueue.main.async {
                self.statusText = "公网连接失败 (错误码 \(rc))"
            }
            disconnect()
        }
    }

    @discardableResult
    public func connectEx(
        directHost: String = "",
        directPort: UInt16 = 19850,
        relayCsv: String = "",
        hostId: String = "",
        secret: String = "",
        forceRelayOnly: Bool = false,
        codec: UInt8 = UInt8(SW_CODEC_HEVC),
        width: UInt16 = 2560,
        height: UInt16 = 1440,
        fps: UInt16 = 60,
        bitrateKbps: UInt32 = 20_000,
        clarityLock: Bool = false,
        preferYuv444: Bool = false,
        enableAutoReconnect: Bool = true,
        enableRelayUpgrade: Bool = true,
        connectTimeoutMs: UInt32 = 6000
    ) -> Int32 {
        disconnect()
        guard let h = sw_client_create() else {
            DispatchQueue.main.async { self.statusText = "初始化内核失败" }
            return SW_ERR_INVALID_ARG
        }
        handle = h
        audioEngine.start()

        let ctxPtr = Unmanaged.passRetained(self).toOpaque()
        retainedSelfPtr = ctxPtr
        var cbsEx = buildCallbacksEx()

        let rc = directHost.withCString { cDirect in
            relayCsv.withCString { cRelays in
                hostId.withCString { cHostId in
                    secret.withCString { cSecret in
                        var cfg = SwConnectConfig()
                        cfg.struct_size = UInt32(MemoryLayout<SwConnectConfig>.size)
                        cfg.direct_port = directPort
                        cfg.max_width = width
                        cfg.max_height = height
                        cfg.target_fps = fps
                        cfg.target_bitrate_kbps = bitrateKbps
                        cfg.preferred_codec = codec
                        cfg.clarity_lock = clarityLock
                        cfg.prefer_yuv444 = preferYuv444
                        cfg.enable_auto_reconnect = enableAutoReconnect
                        cfg.enable_relay_upgrade = enableRelayUpgrade
                        cfg.force_relay_only = forceRelayOnly
                        cfg.direct_host_utf8 = cDirect
                        cfg.relay_csv_utf8 = cRelays
                        cfg.host_id_utf8 = cHostId
                        cfg.secret_utf8 = cSecret
                        cfg.connect_timeout_ms = connectTimeoutMs
                        return sw_client_connect_ex(h, &cfg, &cbsEx, ctxPtr)
                    }
                }
            }
        }

        if rc == SW_OK {
            DispatchQueue.main.async {
                self.isConnected = true
                self.connectionState = UInt8(SW_CONN_CONNECTED)
                self.statusText = "已通过扩展引擎连接"
                self.startStatsPolling()
            }
        } else {
            DispatchQueue.main.async {
                self.statusText = "扩展连接失败 (错误码 \(rc))"
            }
            disconnect()
        }
        return rc
    }

    private func buildCallbacks() -> SwClientCallbacks {
        SwClientCallbacks(
            on_video_frame: { userData, frameId, codec, flags, w, h, tsUs, dataPtr, len in
                guard let userData, let dataPtr, len > 0 else { return }
                let session = Unmanaged<SilkWarpSession>.fromOpaque(userData).takeUnretainedValue()
                let buffer = Data(bytes: dataPtr, count: len)
                let isKey = (flags & UInt16(SW_FLAG_KEYFRAME)) != 0
                session.decoder.decodeAnnexB(
                    data: buffer,
                    codec: codec,
                    width: Int(w),
                    height: Int(h),
                    ptsUs: tsUs,
                    isKeyframe: isKey
                )
                _ = frameId
            },
            on_audio_pcm: { userData, sampleRate, channels, _, pcmPtr, sampleCount in
                guard let userData, let pcmPtr, sampleCount > 0 else { return }
                let session = Unmanaged<SilkWarpSession>.fromOpaque(userData).takeUnretainedValue()
                session.audioEngine.enqueueInterleavedPCM(
                    samples: pcmPtr,
                    sampleCount: sampleCount,
                    sampleRate: Double(sampleRate),
                    channels: Int(channels)
                )
            },
            on_cursor_shape: { userData, shapeId, w, h, hx, hy, bgraPtr, bgraLen in
                guard let userData, let bgraPtr, bgraLen > 0 else { return }
                let session = Unmanaged<SilkWarpSession>.fromOpaque(userData).takeUnretainedValue()
                let bgra = Data(bytes: bgraPtr, count: bgraLen)
                session.cursorBridge.registerCursor(
                    shapeId: shapeId,
                    width: Int(w),
                    height: Int(h),
                    hotspotX: Int(hx),
                    hotspotY: Int(hy),
                    bgra: bgra
                )
            },
            on_cursor_state: { userData, shapeId, _, _, visible in
                guard let userData else { return }
                let session = Unmanaged<SilkWarpSession>.fromOpaque(userData).takeUnretainedValue()
                session.cursorBridge.applyCursorState(shapeId: shapeId, visible: visible)
            },
            on_clipboard: { _, utf8Ptr, len in
                guard let utf8Ptr, len > 0 else { return }
                let data = Data(bytes: utf8Ptr, count: len)
                if let text = String(data: data, encoding: .utf8) {
                    DispatchQueue.main.async {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(text, forType: .string)
                    }
                }
            }
        )
    }

    private func buildCallbacksEx() -> SwClientCallbacksEx {
        let base = buildCallbacks()
        var cbs = SwClientCallbacksEx()
        cbs.struct_size = UInt32(MemoryLayout<SwClientCallbacksEx>.size)
        cbs.on_video_frame = base.on_video_frame
        cbs.on_audio_pcm = base.on_audio_pcm
        cbs.on_cursor_shape = base.on_cursor_shape
        cbs.on_cursor_state = base.on_cursor_state
        cbs.on_clipboard = base.on_clipboard
        cbs.on_clipboard_image_png = { userData, pngPtr, pngLen in
            guard let pngPtr, pngLen > 0 else { return }
            let data = Data(bytes: pngPtr, count: pngLen)
            let session = userData.map { Unmanaged<SilkWarpSession>.fromOpaque($0).takeUnretainedValue() }
            DispatchQueue.main.async {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setData(data, forType: .png)
                session?.onClipboardImagePng?(data)
            }
        }
        cbs.on_file_transfer_progress = { userData, transferId, direction, state, bytesDone, bytesTotal, speedBps, filenamePtr in
            guard let userData else { return }
            let session = Unmanaged<SilkWarpSession>.fromOpaque(userData).takeUnretainedValue()
            let filename = filenamePtr.map { String(cString: $0) } ?? ""
            DispatchQueue.main.async {
                session.onFileTransferProgress?(
                    transferId,
                    direction,
                    state,
                    bytesDone,
                    bytesTotal,
                    speedBps,
                    filename
                )
            }
        }
        cbs.on_connection_state = { userData, state, routeMode, reasonCode in
            guard let userData else { return }
            let session = Unmanaged<SilkWarpSession>.fromOpaque(userData).takeUnretainedValue()
            DispatchQueue.main.async {
                session.connectionState = state
                session.isConnected = (state == UInt8(SW_CONN_CONNECTED))
                if state == UInt8(SW_CONN_RECONNECTING) {
                    session.statusText = "正在自动重连..."
                } else if state == UInt8(SW_CONN_CONNECTED) {
                    if reasonCode == SW_CONN_REASON_RELAY_UPGRADED {
                        session.statusText = "已无感升级为\(routeDisplayName(routeMode))"
                    } else {
                        session.statusText = "已连接 (\(routeDisplayName(routeMode)))"
                    }
                } else if state == UInt8(SW_CONN_DISCONNECTED) {
                    session.statusText = "已断开"
                }
                session.onConnectionStateChange?(state, routeMode, reasonCode)
            }
        }
        return cbs
    }

    public func connect(
        host: String,
        port: UInt16 = 19850,
        codec: UInt8 = UInt8(SW_CODEC_HEVC),
        width: UInt16 = 2560,
        height: UInt16 = 1440,
        fps: UInt16 = 60,
        bitrateKbps: UInt32 = 20_000
    ) {
        disconnect()

        guard let h = sw_client_create() else {
            DispatchQueue.main.async { self.statusText = "初始化内核失败" }
            return
        }
        handle = h
        audioEngine.start()

        let ctxPtr = Unmanaged.passRetained(self).toOpaque()
        retainedSelfPtr = ctxPtr
        let cbs = buildCallbacks()

        let rc = host.withCString { cHost in
            sw_client_connect(h, cHost, port, codec, width, height, fps, bitrateKbps, cbs, ctxPtr)
        }

        if rc == 0 {
            DispatchQueue.main.async {
                self.isConnected = true
                self.connectionState = UInt8(SW_CONN_CONNECTED)
                self.statusText = "已极速直连 \(host):\(port)"
                self.startStatsPolling()
            }
        } else {
            DispatchQueue.main.async {
                self.statusText = "连接失败 (错误码 \(rc))"
            }
            disconnect()
        }
    }

    public func disconnect() {
        statsTimer?.invalidate()
        statsTimer = nil
        if let h = handle {
            sw_client_disconnect(h)
            sw_client_destroy(h)
            handle = nil
        }
        if let ptr = retainedSelfPtr {
            Unmanaged<SilkWarpSession>.fromOpaque(ptr).release()
            retainedSelfPtr = nil
        }
        decoder.reset()
        audioEngine.stop()
        cursorBridge.restoreDefault()
        DispatchQueue.main.async {
            self.isConnected = false
            self.connectionState = UInt8(SW_CONN_DISCONNECTED)
            self.metrics.connected = false
            self.diagnostics.connectionState = UInt8(SW_CONN_DISCONNECTED)
            self.statusText = "已断开"
        }
    }

    @discardableResult
    public func reconnect() -> Int32 {
        guard let h = handle else { return SW_ERR_NOT_CONNECTED }
        return sw_client_reconnect(h)
    }

    @discardableResult
    public func reconfigStream(
        width: UInt16 = 0,
        height: UInt16 = 0,
        targetFps: UInt16 = 0,
        bitrateKbps: UInt32 = 0,
        clarityLock: Bool = false,
        chromaMode: UInt8 = UInt8(SW_CHROMA_UNCHANGED),
        forceKeyframe: Bool = false
    ) -> Int32 {
        guard let h = handle else { return SW_ERR_NOT_CONNECTED }
        return sw_client_reconfig_stream(
            h,
            width,
            height,
            targetFps,
            bitrateKbps,
            clarityLock,
            chromaMode,
            forceKeyframe
        )
    }

    public func getDiagnostics() -> SessionDiagnostics? {
        guard let h = handle else { return nil }
        var d = SwClientDiagnostics()
        d.struct_size = UInt32(MemoryLayout<SwClientDiagnostics>.size)
        guard sw_client_get_diagnostics(h, &d) == SW_OK else { return nil }
        var out = SessionDiagnostics()
        out.rttUs = d.rtt_us
        out.rttMs = Double(d.rtt_us) / 1000.0
        out.rxBitrateKbps = d.rx_bitrate_kbps
        out.rxBitrateMbps = Double(d.rx_bitrate_kbps) / 1000.0
        out.reconnectAttempts = d.reconnect_attempts
        out.relayUpgradeCount = d.relay_upgrade_count
        out.lossPermille = d.loss_permille
        out.actualFpsX10 = d.actual_fps_x10
        out.actualFps = Double(d.actual_fps_x10) / 10.0
        out.videoFrames = d.video_frames
        out.audioFrames = d.audio_frames
        out.nackRecoveredFrames = d.nack_recovered_frames
        out.fecRecoveredShards = d.fec_recovered_shards
        out.droppedFrames = d.dropped_frames
        out.width = Int(d.width)
        out.height = Int(d.height)
        out.codec = d.codec
        out.codecName = codecDisplayName(d.codec)
        out.isYuv444 = d.is_yuv444 != 0
        out.privacyCurtainActive = d.privacy_curtain_active != 0
        out.captureBackend = d.capture_backend
        out.connectionState = d.connection_state
        out.routeMode = d.route_mode
        out.routeModeName = routeDisplayName(d.route_mode)
        return out
    }

    @discardableResult
    public func sendClipboardImagePng(_ pngData: Data) -> Int32 {
        guard let h = handle else { return SW_ERR_NOT_CONNECTED }
        return pngData.withUnsafeBytes { rawBuf in
            guard let ptr = rawBuf.bindMemory(to: UInt8.self).baseAddress else {
                return SW_ERR_INVALID_ARG
            }
            return sw_client_send_clipboard_image_png(h, ptr, pngData.count)
        }
    }

    @discardableResult
    public func setDownloadDir(_ path: String) -> Int32 {
        guard let h = handle else { return SW_ERR_NOT_CONNECTED }
        return path.withCString { cPath in
            sw_client_set_download_dir(h, cPath)
        }
    }

    @discardableResult
    public func sendFile(_ localPath: String) -> Int32 {
        guard let h = handle else { return SW_ERR_NOT_CONNECTED }
        return localPath.withCString { cPath in
            sw_client_send_file(h, cPath)
        }
    }

    @discardableResult
    public func pullClipboardFiles() -> Int32 {
        guard let h = handle else { return SW_ERR_NOT_CONNECTED }
        return sw_client_pull_clipboard_files(h)
    }

    @discardableResult
    public func cancelFileTransfer() -> Int32 {
        guard let h = handle else { return SW_ERR_NOT_CONNECTED }
        return sw_client_cancel_file_transfer(h)
    }

    @discardableResult
    public func sendMicPcm(
        sampleRate: UInt32 = 48_000,
        channels: UInt8 = 1,
        samples: [Int16]
    ) -> Int32 {
        guard let h = handle else { return SW_ERR_NOT_CONNECTED }
        return samples.withUnsafeBufferPointer { buf in
            guard let ptr = buf.baseAddress else { return SW_ERR_INVALID_ARG }
            return sw_client_send_mic_pcm(h, sampleRate, channels, ptr, samples.count)
        }
    }

    public func applyQualityPreset(_ preset: QualityPreset) {
        selectedPreset = preset
        guard let h = handle else { return }
        _ = sw_client_set_bitrate_live(h, preset.bitrateKbps, false)
    }

    public func toggleHostMute() {
        hostMuted.toggle()
        guard let h = handle else { return }
        _ = sw_client_set_host_mute(h, hostMuted)
    }

    public func switchNextMonitor() {
        guard let h = handle else { return }
        _ = sw_client_send_system_action(h, UInt8(SW_ACTION_NEXT_MONITOR))
    }

    public func sendSystemAction(_ code: UInt8) {
        guard let h = handle else { return }
        _ = sw_client_send_system_action(h, code)
    }

    public func sendMouseAbs(normX: UInt16, normY: UInt16) {
        guard let h = handle else { return }
        _ = sw_client_send_mouse_abs(h, normX, normY)
    }

    public func sendMouseButton(_ button: UInt8, down: Bool) {
        guard let h = handle else { return }
        _ = sw_client_send_mouse_button(h, button, down)
    }

    public func sendMouseWheel(dx: Int16, dy: Int16) {
        guard let h = handle else { return }
        _ = sw_client_send_mouse_wheel(h, dx, dy)
    }

    public func sendKey(scancode: UInt16, extended: Bool, down: Bool) {
        guard let h = handle else { return }
        _ = sw_client_send_key(h, scancode, extended, down)
    }

    private func startStatsPolling() {
        statsTimer?.invalidate()
        statsTimer = Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { [weak self] _ in
            guard let self, let h = self.handle else { return }
            if let diag = self.getDiagnostics() {
                self.diagnostics = diag
                self.connectionState = diag.connectionState
                self.metrics = SessionMetrics(
                    rttMs: diag.rttMs,
                    rxBitrateMbps: diag.rxBitrateMbps,
                    videoFrames: diag.videoFrames,
                    audioFrames: diag.audioFrames,
                    fecRecovered: diag.fecRecoveredShards,
                    droppedFrames: diag.droppedFrames,
                    width: diag.width,
                    height: diag.height,
                    codecName: diag.codecName,
                    connected: diag.connectionState == UInt8(SW_CONN_CONNECTED),
                    routeMode: diag.routeModeName
                )
                return
            }
            var st = SwClientStats()
            if sw_client_get_stats(h, &st) == 0 {
                self.metrics = SessionMetrics(
                    rttMs: Double(st.rtt_us) / 1000.0,
                    rxBitrateMbps: Double(st.rx_bitrate_kbps) / 1000.0,
                    videoFrames: st.video_frames,
                    audioFrames: st.audio_frames,
                    fecRecovered: st.fec_recovered_shards,
                    droppedFrames: st.dropped_frames,
                    width: Int(st.width),
                    height: Int(st.height),
                    codecName: codecDisplayName(st.codec),
                    connected: st.connected != 0,
                    routeMode: routeDisplayName(st.route_mode)
                )
            }
        }
    }
}
