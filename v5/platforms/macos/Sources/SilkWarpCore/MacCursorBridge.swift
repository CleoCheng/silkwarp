import Foundation
import AppKit
import CoreGraphics

/// Zero-latency native macOS cursor engine (`NSCursor`).
/// Renders remote host cursor shapes directly through macOS Quartz WindowServer,
/// eliminating double-cursor ghosting and frame-pipeline cursor lag.
public final class MacCursorBridge {
    private let lock = NSLock()
    private var cache: [UInt64: NSCursor] = [:]
    private var order: [UInt64] = []
    private let capacity = 64

    public init() {}

    public func registerCursor(
        shapeId: UInt64,
        width: Int,
        height: Int,
        hotspotX: Int,
        hotspotY: Int,
        bgra: Data
    ) {
        guard width > 0, height > 0, bgra.count >= width * height * 4 else { return }

        // Convert BGRA to RGBA for CGImage.
        var rgba = [UInt8](repeating: 0, count: width * height * 4)
        bgra.withUnsafeBytes { src in
            let p = src.bindMemory(to: UInt8.self)
            for idx in stride(from: 0, to: width * height * 4, by: 4) {
                rgba[idx] = p[idx + 2]
                rgba[idx + 1] = p[idx + 1]
                rgba[idx + 2] = p[idx]
                rgba[idx + 3] = p[idx + 3]
            }
        }

        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue)
        guard let provider = CGDataProvider(data: Data(rgba) as CFData),
              let cgImg = CGImage(
                width: width,
                height: height,
                bitsPerComponent: 8,
                bitsPerPixel: 32,
                bytesPerRow: width * 4,
                space: colorSpace,
                bitmapInfo: bitmapInfo,
                provider: provider,
                decode: nil,
                shouldInterpolate: false,
                intent: .defaultIntent
              )
        else { return }

        let nsImg = NSImage(cgImage: cgImg, size: NSSize(width: width, height: height))
        let cursor = NSCursor(image: nsImg, hotSpot: NSPoint(x: hotspotX, y: hotspotY))

        lock.lock()
        if cache[shapeId] == nil {
            order.append(shapeId)
            if order.count > capacity {
                let evicted = order.removeFirst()
                cache.removeValue(forKey: evicted)
            }
        }
        cache[shapeId] = cursor
        lock.unlock()
    }

    public func applyCursorState(shapeId: UInt64, visible: Bool) {
        lock.lock()
        let cursor = cache[shapeId]
        lock.unlock()

        DispatchQueue.main.async {
            if !visible {
                NSCursor.hide()
            } else {
                NSCursor.unhide()
                cursor?.set()
            }
        }
    }

    public func restoreDefault() {
        DispatchQueue.main.async {
            NSCursor.unhide()
            NSCursor.arrow.set()
        }
    }
}
