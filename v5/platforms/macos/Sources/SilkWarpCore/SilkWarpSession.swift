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

/// Safe Swift controller bridging Rust `sw-ffi` encrypted UDP/FEC/ABR engine
/// to macOS VideoToolbox hardware decoding, Metal zero-copy presentation,
/// 0ms native `NSCursor`, and 48kHz CoreAudio playback.
public final class SilkWarpSession: ObservableObject {
    @Published public private(set) var isConnected: Bool = false
    @Published public private(set) var statusText: String = "等待连接"
    @Published public private(set) var metrics = SessionMetrics()
    @Published public var selectedPreset: QualityPreset = .high
    @Published public var hostMuted: Bool = false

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
            self.metrics.connected = false
            self.statusText = "已断开"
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
                    codecName: st.codec == UInt8(SW_CODEC_HEVC) ? "HEVC" : "H.264",
                    connected: st.connected != 0,
                    routeMode: st.route_mode == UInt8(SW_ROUTE_PUBLIC_RELAY) ? "公网中继" : (st.route_mode == UInt8(SW_ROUTE_PUBLIC_P2P) ? "公网P2P" : "局域网直连")
                )
            }
        }
    }
}
