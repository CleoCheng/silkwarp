import Foundation
import VideoToolbox
import CoreMedia
import CoreVideo
import CSilkWarp

/// Zero-copy macOS VideoToolbox hardware decoder for Annex-B HEVC & H.264 streams.
/// Outputs `CVPixelBuffer` (NV12 Metal-compatible) directly into `MetalRendererView`.
public final class VideoToolboxDecoder {
    public var onDecodedPixelBuffer: ((CVPixelBuffer) -> Void)?

    private let lock = NSLock()
    private var formatDesc: CMVideoFormatDescription?
    private var session: VTDecompressionSession?
    private var activeCodec: UInt8 = 0

    private var cachedVps: Data?
    private var cachedSps: Data?
    private var cachedPps: Data?

    public init() {}

    deinit {
        reset()
    }

    public func reset() {
        lock.lock()
        defer { lock.unlock() }
        if let s = session {
            VTDecompressionSessionInvalidate(s)
            session = nil
        }
        formatDesc = nil
        cachedVps = nil
        cachedSps = nil
        cachedPps = nil
        activeCodec = 0
    }

    public func decodeAnnexB(
        data: Data,
        codec: UInt8,
        width: Int,
        height: Int,
        ptsUs: UInt64,
        isKeyframe: Bool
    ) {
        _ = width
        _ = height
        _ = isKeyframe
        let nalus = splitAnnexBNalus(data)
        if nalus.isEmpty { return }

        lock.lock()
        defer { lock.unlock() }

        if activeCodec != codec {
            if let s = session {
                VTDecompressionSessionInvalidate(s)
                session = nil
            }
            formatDesc = nil
            cachedVps = nil
            cachedSps = nil
            cachedPps = nil
            activeCodec = codec
        }

        var vclNalus: [Data] = []
        var paramsUpdated = false

        for nalu in nalus {
            guard let first = nalu.first else { continue }
            if codec == UInt8(SW_CODEC_HEVC) {
                let nalType = (first >> 1) & 0x3F
                switch nalType {
                case 32: cachedVps = nalu; paramsUpdated = true
                case 33: cachedSps = nalu; paramsUpdated = true
                case 34: cachedPps = nalu; paramsUpdated = true
                default: vclNalus.append(nalu)
                }
            } else {
                let nalType = first & 0x1F
                switch nalType {
                case 7: cachedSps = nalu; paramsUpdated = true
                case 8: cachedPps = nalu; paramsUpdated = true
                default: vclNalus.append(nalu)
                }
            }
        }

        if paramsUpdated || session == nil {
            recreateSessionIfReady(codec: codec)
        }
        guard let session, let formatDesc, !vclNalus.isEmpty else { return }

        // Convert VCL NALUs to 4-byte length-prefixed AVCC/HVCC sample buffer.
        var avcc = Data()
        for nalu in vclNalus {
            var bigLen = UInt32(nalu.count).bigEndian
            withUnsafeBytes(of: &bigLen) { avcc.append(contentsOf: $0) }
            avcc.append(nalu)
        }

        var blockBuffer: CMBlockBuffer?
        let count = avcc.count
        let status = avcc.withUnsafeBytes { rawBuf -> OSStatus in
            guard let base = rawBuf.baseAddress else { return -1 }
            var blk: CMBlockBuffer?
            let s1 = CMBlockBufferCreateWithMemoryBlock(
                allocator: kCFAllocatorDefault,
                memoryBlock: nil,
                blockLength: count,
                blockAllocator: kCFAllocatorDefault,
                customBlockSource: nil,
                offsetToData: 0,
                dataLength: count,
                flags: 0,
                blockBufferOut: &blk
            )
            guard s1 == kCMBlockBufferNoErr, let blk else { return s1 }
            let s2 = CMBlockBufferReplaceDataBytes(
                with: base,
                blockBuffer: blk,
                offsetIntoDestination: 0,
                dataLength: count
            )
            blockBuffer = blk
            return s2
        }
        guard status == noErr, let blockBuffer else { return }

        var sampleBuffer: CMSampleBuffer?
        var timing = CMSampleTimingInfo(
            duration: .invalid,
            presentationTimeStamp: CMTime(value: CMTimeValue(ptsUs), timescale: 1_000_000),
            decodeTimeStamp: .invalid
        )
        var sampleSize = count
        let sbStatus = CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault,
            dataBuffer: blockBuffer,
            formatDescription: formatDesc,
            sampleCount: 1,
            sampleTimingEntryCount: 1,
            sampleTimingArray: &timing,
            sampleSizeEntryCount: 1,
            sampleSizeArray: &sampleSize,
            sampleBufferOut: &sampleBuffer
        )
        guard sbStatus == noErr, let sampleBuffer else { return }

        let decodeFlags: VTDecodeFrameFlags = [._EnableAsynchronousDecompression, ._EnableTemporalProcessing]
        var infoFlags = VTDecodeInfoFlags()
        VTDecompressionSessionDecodeFrame(
            session,
            sampleBuffer: sampleBuffer,
            flags: decodeFlags,
            frameRefcon: nil,
            infoFlagsOut: &infoFlags
        )
    }

    private func recreateSessionIfReady(codec: UInt8) {
        var desc: CMVideoFormatDescription?
        let status: OSStatus
        if codec == UInt8(SW_CODEC_HEVC) {
            guard let vps = cachedVps, let sps = cachedSps, let pps = cachedPps else { return }
            status = vps.withUnsafeBytes { vPtr in
                sps.withUnsafeBytes { sPtr in
                    pps.withUnsafeBytes { pPtr in
                        let ptrs: [UnsafePointer<UInt8>] = [
                            vPtr.bindMemory(to: UInt8.self).baseAddress!,
                            sPtr.bindMemory(to: UInt8.self).baseAddress!,
                            pPtr.bindMemory(to: UInt8.self).baseAddress!,
                        ]
                        let sizes = [vps.count, sps.count, pps.count]
                        return CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                            allocator: kCFAllocatorDefault,
                            parameterSetCount: 3,
                            parameterSetPointers: ptrs,
                            parameterSetSizes: sizes,
                            nalUnitHeaderLength: 4,
                            extensions: nil,
                            formatDescriptionOut: &desc
                        )
                    }
                }
            }
        } else {
            guard let sps = cachedSps, let pps = cachedPps else { return }
            status = sps.withUnsafeBytes { sPtr in
                pps.withUnsafeBytes { pPtr in
                    let ptrs: [UnsafePointer<UInt8>] = [
                        sPtr.bindMemory(to: UInt8.self).baseAddress!,
                        pPtr.bindMemory(to: UInt8.self).baseAddress!,
                    ]
                    let sizes = [sps.count, pps.count]
                    return CMVideoFormatDescriptionCreateFromH264ParameterSets(
                        allocator: kCFAllocatorDefault,
                        parameterSetCount: 2,
                        parameterSetPointers: ptrs,
                        parameterSetSizes: sizes,
                        nalUnitHeaderLength: 4,
                        formatDescriptionOut: &desc
                    )
                }
            }
        }
        guard status == noErr, let desc else { return }

        if let old = session {
            VTDecompressionSessionInvalidate(old)
            session = nil
        }

        let attrs: [CFString: Any] = [
            kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            kCVPixelBufferMetalCompatibilityKey: true,
        ]
        var callback = VTDecompressionOutputCallbackRecord(
            decompressionOutputCallback: { refCon, _, status, _, imageBuffer, _, _ in
                guard status == noErr, let refCon, let imageBuffer else { return }
                let decoder = Unmanaged<VideoToolboxDecoder>.fromOpaque(refCon).takeUnretainedValue()
                decoder.onDecodedPixelBuffer?(imageBuffer)
            },
            decompressionOutputRefCon: Unmanaged.passUnretained(self).toOpaque()
        )
        var newSession: VTDecompressionSession?
        let createStatus = VTDecompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            formatDescription: desc,
            decoderSpecification: [kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: true] as CFDictionary,
            imageBufferAttributes: attrs as CFDictionary,
            outputCallback: &callback,
            decompressionSessionOut: &newSession
        )
        if createStatus == noErr, let newSession {
            VTSessionSetProperty(newSession, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
            formatDesc = desc
            session = newSession
        }
    }

    private func splitAnnexBNalus(_ data: Data) -> [Data] {
        var result: [Data] = []
        let bytes = [UInt8](data)
        let n = bytes.count
        var i = 0
        var start = -1

        while i + 2 < n {
            let is4 = i + 3 < n && bytes[i] == 0 && bytes[i + 1] == 0 && bytes[i + 2] == 0 && bytes[i + 3] == 1
            let is3 = bytes[i] == 0 && bytes[i + 1] == 0 && bytes[i + 2] == 1
            if is4 || is3 {
                if start >= 0 && i > start {
                    result.append(Data(bytes[start..<i]))
                }
                i += is4 ? 4 : 3
                start = i
            } else {
                i += 1
            }
        }
        if start >= 0 && start < n {
            result.append(Data(bytes[start..<n]))
        }
        return result
    }
}
