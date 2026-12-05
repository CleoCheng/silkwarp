import Foundation
import AVFoundation

/// Low-latency 48kHz stereo CoreAudio playback engine for SilkWarp v5 streams.
public final class CoreAudioEngine {
    private let engine = AVAudioEngine()
    private let player = AVAudioPlayerNode()
    private var format: AVAudioFormat?
    private var started = false
    private let queue = DispatchQueue(label: "com.silkwarp.v5.audio", qos: .userInteractive)

    public init() {}

    public func start(sampleRate: Double = 48_000, channels: AVAudioChannelCount = 2) {
        queue.async { [weak self] in
            guard let self, !self.started else { return }
            guard let fmt = AVAudioFormat(standardFormatWithSampleRate: sampleRate, channels: channels) else { return }
            self.format = fmt
            self.engine.attach(self.player)
            self.engine.connect(self.player, to: self.engine.mainMixerNode, format: fmt)
            do {
                try self.engine.start()
                self.player.play()
                self.started = true
            } catch {
                self.started = false
            }
        }
    }

    public func enqueueInterleavedPCM(
        samples: UnsafePointer<Int16>,
        sampleCount: Int,
        sampleRate: Double,
        channels: Int
    ) {
        guard channels > 0, sampleCount >= channels else { return }
        let frameCount = sampleCount / channels
        let copy = Array(UnsafeBufferPointer(start: samples, count: sampleCount))

        queue.async { [weak self] in
            guard let self, self.started, let fmt = self.format else { return }
            _ = sampleRate
            guard let pcmBuf = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: AVAudioFrameCount(frameCount)) else { return }
            pcmBuf.frameLength = AVAudioFrameCount(frameCount)
            guard let channelData = pcmBuf.floatChannelData else { return }

            let scale: Float = 1.0 / 32768.0
            for ch in 0..<min(channels, Int(fmt.channelCount)) {
                let dst = channelData[ch]
                for i in 0..<frameCount {
                    dst[i] = Float(copy[i * channels + ch]) * scale
                }
            }
            self.player.scheduleBuffer(pcmBuf, completionHandler: nil)
        }
    }

    public func stop() {
        queue.async { [weak self] in
            guard let self, self.started else { return }
            self.player.stop()
            self.engine.stop()
            self.started = false
        }
    }
}
