import Foundation
import ScreenCaptureKit
import VideoToolbox
import CoreMedia
import CoreVideo

/// macOS 13+ Native Controlled Host Pipeline:
/// Captures desktop frames directly on GPU via `ScreenCaptureKit` (`SCStream`)
/// and encodes them in real-time low-latency HEVC/H.264 via `VTCompressionSession`
/// with zero-restart live bitrate reconfiguration (`reconfigureBitrateLive`).
@available(macOS 13.0, *)
public final class ScreenCaptureKitHost: NSObject, SCStreamOutput {
    public var onEncodedAnnexBFrame: ((Data, Bool, UInt64) -> Void)?

    private var stream: SCStream?
    private var compressionSession: VTCompressionSession?
    private let sampleQueue = DispatchQueue(label: "com.silkwarp.v5.sck.capture", qos: .userInteractive)
    private var forceNextKeyframe = false
    private var useHevc = true

    public override init() {
        super.init()
    }

    public func start(width: Int = 2560, height: Int = 1440, fps: Int = 60, bitrateKbps: Int = 20_000, hevc: Bool = true) async throws {
        useHevc = hevc
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        guard let display = content.displays.first else {
            throw NSError(domain: "SilkWarp", code: -1, userInfo: [NSLocalizedDescriptionKey: "No active macOS display found"])
        }

        try setupEncoder(width: Int32(width), height: Int32(height), fps: fps, bitrateBps: bitrateKbps * 1000, hevc: hevc)

        let filter = SCContentFilter(display: display, excludingWindows: [])
        let config = SCStreamConfiguration()
        config.width = width
        config.height = height
        config.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(fps))
        config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        config.showsCursor = false // Cursor is transmitted on the 0ms independent cursor channel!
        config.queueDepth = 3

        let scStream = SCStream(filter: filter, configuration: config, delegate: nil)
        try scStream.addStreamOutput(self, type: .screen, sampleHandlerQueue: sampleQueue)
        try await scStream.startCapture()
        self.stream = scStream
    }

    /// Zero-restart live bitrate reconfiguration matching Windows `sw-codec-win` ABR contract.
    public func reconfigureBitrateLive(bitrateKbps: Int, forceKeyframe: Bool) {
        guard let session = compressionSession else { return }
        let bps = NSNumber(value: max(2_500_000, min(80_000_000, bitrateKbps * 1000)))
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: bps)
        if forceKeyframe {
            forceNextKeyframe = true
        }
    }

    public func stop() async {
        if let scStream = stream {
            try? await scStream.stopCapture()
            stream = nil
        }
        if let enc = compressionSession {
            VTCompressionSessionInvalidate(enc)
            compressionSession = nil
        }
    }

    private func setupEncoder(width: Int32, height: Int32, fps: Int, bitrateBps: Int, hevc: Bool) throws {
        let codecType: CMVideoCodecType = hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264
        var sessionOut: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            width: width,
            height: height,
            codecType: codecType,
            encoderSpecification: [kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: true] as CFDictionary,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: { refCon, _, status, _, sampleBuffer in
                guard status == noErr, let refCon, let sampleBuffer else { return }
                let host = Unmanaged<ScreenCaptureKitHost>.fromOpaque(refCon).takeUnretainedValue()
                host.emitEncodedSample(sampleBuffer)
            },
            refcon: Unmanaged.passUnretained(self).toOpaque(),
            compressionSessionOut: &sessionOut
        )
        guard status == noErr, let enc = sessionOut else {
            throw NSError(domain: "SilkWarp", code: Int(status), userInfo: [NSLocalizedDescriptionKey: "VTCompressionSessionCreate failed"])
        }
        VTSessionSetProperty(enc, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        VTSessionSetProperty(enc, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        VTSessionSetProperty(enc, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: NSNumber(value: fps))
        VTSessionSetProperty(enc, key: kVTCompressionPropertyKey_AverageBitRate, value: NSNumber(value: bitrateBps))
        VTSessionSetProperty(enc, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: NSNumber(value: fps * 2))
        VTCompressionSessionPrepareToEncodeFrames(enc)
        compressionSession = enc
    }

    public func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen,
              let enc = compressionSession,
              let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer)
        else { return }

        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        var frameProps: CFDictionary?
        if forceNextKeyframe {
            forceNextKeyframe = false
            frameProps = [kVTEncodeFrameOptionKey_ForceKeyFrame: kCFBooleanTrue] as CFDictionary
        }
        VTCompressionSessionEncodeFrame(
            enc,
            imageBuffer: pixelBuffer,
            presentationTimeStamp: pts,
            duration: .invalid,
            frameProperties: frameProps,
            sourceFrameRefcon: nil,
            infoFlagsOut: nil
        )
    }

    private func emitEncodedSample(_ sampleBuffer: CMSampleBuffer) {
        guard let dataBuf = CMSampleBufferGetDataBuffer(sampleBuffer) else { return }
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false) as? [[CFString: Any]]
        let isKeyframe = !(attachments?.first?[kCMSampleAttachmentKey_NotSync] as? Bool ?? false)

        var annexB = Data()
        let startCode: [UInt8] = [0, 0, 0, 1]

        if isKeyframe, let fmt = CMSampleBufferGetFormatDescription(sampleBuffer) {
            let paramCount = useHevc ? 3 : 2
            for idx in 0..<paramCount {
                var ptr: UnsafePointer<UInt8>?
                var size = 0
                let rc: OSStatus = useHevc
                    ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, parameterSetIndex: idx, parameterSetPointerOut: &ptr, parameterSetSizeOut: &size, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil)
                    : CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, parameterSetIndex: idx, parameterSetPointerOut: &ptr, parameterSetSizeOut: &size, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil)
                if rc == noErr, let ptr, size > 0 {
                    annexB.append(contentsOf: startCode)
                    annexB.append(ptr, count: size)
                }
            }
        }

        var totalLen = 0
        var rawPtr: UnsafeMutablePointer<Int8>?
        if CMBlockBufferGetDataPointer(dataBuf, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: &totalLen, dataPointerOut: &rawPtr) == noErr,
           let rawPtr {
            var offset = 0
            while offset + 4 <= totalLen {
                var naluLenBE: UInt32 = 0
                memcpy(&naluLenBE, rawPtr.advanced(by: offset), 4)
                let naluLen = Int(UInt32(bigEndian: naluLenBE))
                offset += 4
                if naluLen <= 0 || offset + naluLen > totalLen { break }
                annexB.append(contentsOf: startCode)
                rawPtr.advanced(by: offset).withMemoryRebound(to: UInt8.self, capacity: naluLen) { u8Ptr in
                    annexB.append(u8Ptr, count: naluLen)
                }
                offset += naluLen
            }
        }

        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        let ptsUs = UInt64(max(0, CMTimeGetSeconds(pts) * 1_000_000.0))
        if !annexB.isEmpty {
            onEncodedAnnexBFrame?(annexB, isKeyframe, ptsUs)
        }
    }
}
