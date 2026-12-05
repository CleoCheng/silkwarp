import Foundation
import SwiftUI
import Metal
import MetalKit
import CoreVideo
import AppKit

/// Zero-copy NV12 -> BGRA Metal shader presenting `CVPixelBuffer` frames
/// directly from `VideoToolboxDecoder` at native display refresh rate,
/// while capturing macOS mouse, wheel, and keyboard input for `SilkWarpSession`.
public struct MetalRendererView: NSViewRepresentable {
    @ObservedObject public var session: SilkWarpSession

    public init(session: SilkWarpSession) {
        self.session = session
    }

    public func makeNSView(context: Context) -> SilkWarpMetalView {
        let view = SilkWarpMetalView(session: session)
        session.decoder.onDecodedPixelBuffer = { [weak view] pb in
            view?.updatePixelBuffer(pb)
        }
        return view
    }

    public func updateNSView(_ nsView: SilkWarpMetalView, context: Context) {
        nsView.session = session
    }
}

public final class SilkWarpMetalView: MTKView, MTKViewDelegate {
    weak var session: SilkWarpSession?

    private var commandQueue: MTLCommandQueue?
    private var pipelineState: MTLRenderPipelineState?
    private var textureCache: CVMetalTextureCache?
    private let bufferLock = NSLock()
    private var latestPixelBuffer: CVPixelBuffer?

    private static let metalSource = """
    #include <metal_stdlib>
    using namespace metal;

    struct VertexOut {
        float4 position [[position]];
        float2 uv;
    };

    vertex VertexOut sw_quad_vertex(uint vid [[vertex_id]]) {
        const float2 pos[4] = {
            float2(-1.0, -1.0),
            float2( 1.0, -1.0),
            float2(-1.0,  1.0),
            float2( 1.0,  1.0)
        };
        const float2 uv[4] = {
            float2(0.0, 1.0),
            float2(1.0, 1.0),
            float2(0.0, 0.0),
            float2(1.0, 0.0)
        };
        VertexOut out;
        out.position = float4(pos[vid], 0.0, 1.0);
        out.uv = uv[vid];
        return out;
    }

    fragment float4 sw_nv12_fragment(
        VertexOut in [[stage_in]],
        texture2d<float> yTex [[texture(0)]],
        texture2d<float> uvTex [[texture(1)]]
    ) {
        constexpr sampler s(mag_filter::linear, min_filter::linear, address::clamp_to_edge);
        float y = yTex.sample(s, in.uv).r;
        float2 uv = uvTex.sample(s, in.uv).rg - float2(0.5, 0.5);
        // BT.709 video-range YUV -> RGB
        float yScaled = (y - 0.062745) * 1.164383;
        float r = yScaled + 1.792741 * uv.y;
        float g = yScaled - 0.213249 * uv.x - 0.532909 * uv.y;
        float b = yScaled + 2.112402 * uv.x;
        return float4(saturate(float3(r, g, b)), 1.0);
    }
    """

    public init(session: SilkWarpSession) {
        self.session = session
        let dev = MTLCreateSystemDefaultDevice()
        super.init(frame: .zero, device: dev)
        self.delegate = self
        self.framebufferOnly = true
        self.isPaused = false
        self.enableSetNeedsDisplay = false
        self.preferredFramesPerSecond = 120
        self.clearColor = MTLClearColor(red: 0.03, green: 0.05, blue: 0.09, alpha: 1.0)
        setupMetal(device: dev)
        setupTracking()
    }

    required init(coder: NSCoder) {
        fatalError("init(coder:) not supported")
    }

    private func setupMetal(device: MTLDevice?) {
        guard let device else { return }
        commandQueue = device.makeCommandQueue()
        CVMetalTextureCacheCreate(kCFAllocatorDefault, nil, device, nil, &textureCache)
        do {
            let library = try device.makeLibrary(source: Self.metalSource, options: nil)
            let desc = MTLRenderPipelineDescriptor()
            desc.vertexFunction = library.makeFunction(name: "sw_quad_vertex")
            desc.fragmentFunction = library.makeFunction(name: "sw_nv12_fragment")
            desc.colorAttachments[0].pixelFormat = colorPixelFormat
            pipelineState = try device.makeRenderPipelineState(descriptor: desc)
        } catch {
            pipelineState = nil
        }
    }

    private func setupTracking() {
        let area = NSTrackingArea(
            rect: .zero,
            options: [.activeInKeyWindow, .mouseMoved, .inVisibleRect],
            owner: self,
            userInfo: nil
        )
        addTrackingArea(area)
    }

    public override var acceptsFirstResponder: Bool { true }

    public func updatePixelBuffer(_ pb: CVPixelBuffer) {
        bufferLock.lock()
        latestPixelBuffer = pb
        bufferLock.unlock()
    }

    public func mtkView(_ view: MTKView, drawableSizeWillChange size: CGSize) {
        _ = size
    }

    public func draw(in view: MTKView) {
        bufferLock.lock()
        let pb = latestPixelBuffer
        bufferLock.unlock()

        guard let pb,
              let cache = textureCache,
              let pipelineState,
              let commandQueue,
              let drawable = currentDrawable,
              let rpd = currentRenderPassDescriptor,
              let cmdBuf = commandQueue.makeCommandBuffer(),
              let encoder = cmdBuf.makeRenderCommandEncoder(descriptor: rpd)
        else { return }

        let yW = CVPixelBufferGetWidthOfPlane(pb, 0)
        let yH = CVPixelBufferGetHeightOfPlane(pb, 0)
        let uvW = CVPixelBufferGetWidthOfPlane(pb, 1)
        let uvH = CVPixelBufferGetHeightOfPlane(pb, 1)

        var yCvTex: CVMetalTexture?
        var uvCvTex: CVMetalTexture?
        CVMetalTextureCacheCreateTextureFromImage(
            kCFAllocatorDefault, cache, pb, nil, .r8Unorm, yW, yH, 0, &yCvTex
        )
        CVMetalTextureCacheCreateTextureFromImage(
            kCFAllocatorDefault, cache, pb, nil, .rg8Unorm, uvW, uvH, 1, &uvCvTex
        )

        if let yCvTex, let uvCvTex,
           let yTex = CVMetalTextureGetTexture(yCvTex),
           let uvTex = CVMetalTextureGetTexture(uvCvTex) {
            encoder.setRenderPipelineState(pipelineState)
            encoder.setFragmentTexture(yTex, index: 0)
            encoder.setFragmentTexture(uvTex, index: 1)
            encoder.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)
        }
        encoder.endEncoding()
        cmdBuf.present(drawable)
        cmdBuf.commit()
    }

    private func sendNormalizedMouse(_ event: NSEvent) {
        guard bounds.width > 0, bounds.height > 0 else { return }
        let pt = convert(event.locationInWindow, from: nil)
        let nx = max(0.0, min(1.0, pt.x / bounds.width))
        let ny = max(0.0, min(1.0, 1.0 - (pt.y / bounds.height)))
        session?.sendMouseAbs(
            normX: UInt16(nx * 65535.0),
            normY: UInt16(ny * 65535.0)
        )
    }

    public override func mouseMoved(with event: NSEvent) { sendNormalizedMouse(event) }
    public override func mouseDragged(with event: NSEvent) { sendNormalizedMouse(event) }
    public override func rightMouseDragged(with event: NSEvent) { sendNormalizedMouse(event) }

    public override func mouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        sendNormalizedMouse(event)
        session?.sendMouseButton(0, down: true)
    }
    public override func mouseUp(with event: NSEvent) {
        sendNormalizedMouse(event)
        session?.sendMouseButton(0, down: false)
    }
    public override func rightMouseDown(with event: NSEvent) {
        sendNormalizedMouse(event)
        session?.sendMouseButton(1, down: true)
    }
    public override func rightMouseUp(with event: NSEvent) {
        sendNormalizedMouse(event)
        session?.sendMouseButton(1, down: false)
    }
    public override func otherMouseDown(with event: NSEvent) {
        sendNormalizedMouse(event)
        session?.sendMouseButton(2, down: true)
    }
    public override func otherMouseUp(with event: NSEvent) {
        sendNormalizedMouse(event)
        session?.sendMouseButton(2, down: false)
    }
    public override func scrollWheel(with event: NSEvent) {
        let dx = Int16(max(-32000, min(32000, event.scrollingDeltaX * 12)))
        let dy = Int16(max(-32000, min(32000, event.scrollingDeltaY * 12)))
        session?.sendMouseWheel(dx: dx, dy: dy)
    }
    public override func keyDown(with event: NSEvent) {
        session?.sendKey(scancode: MacKeyMap.toWindowsScanCode(event.keyCode), extended: false, down: true)
    }
    public override func keyUp(with event: NSEvent) {
        session?.sendKey(scancode: MacKeyMap.toWindowsScanCode(event.keyCode), extended: false, down: false)
    }
}

/// Maps macOS virtual keycodes (Carbon kVK_*) to IBM PC Set-1 scancodes expected by Windows hosts.
enum MacKeyMap {
    private static let table: [UInt16: UInt16] = [
        0x00: 0x1E, 0x01: 0x1F, 0x02: 0x20, 0x03: 0x21, 0x04: 0x23, 0x05: 0x22,
        0x06: 0x2C, 0x07: 0x2D, 0x08: 0x2E, 0x09: 0x2F, 0x0B: 0x30, 0x0C: 0x10,
        0x0D: 0x11, 0x0E: 0x12, 0x0F: 0x13, 0x10: 0x15, 0x11: 0x14, 0x12: 0x02,
        0x13: 0x03, 0x14: 0x04, 0x15: 0x05, 0x16: 0x07, 0x17: 0x06, 0x18: 0x0D,
        0x19: 0x0A, 0x1A: 0x08, 0x1B: 0x0C, 0x1C: 0x09, 0x1D: 0x0B, 0x1E: 0x1B,
        0x1F: 0x18, 0x20: 0x16, 0x21: 0x1A, 0x22: 0x17, 0x23: 0x19, 0x24: 0x1C,
        0x25: 0x26, 0x26: 0x24, 0x27: 0x28, 0x28: 0x25, 0x29: 0x27, 0x2A: 0x2B,
        0x2B: 0x33, 0x2C: 0x35, 0x2D: 0x31, 0x2E: 0x32, 0x2F: 0x34, 0x30: 0x0F,
        0x31: 0x39, 0x32: 0x29, 0x33: 0x0E, 0x35: 0x01, 0x38: 0x2A, 0x3B: 0x1D,
        0x3A: 0x38, 0x7B: 0x4B, 0x7C: 0x4D, 0x7D: 0x50, 0x7E: 0x48,
    ]

    static func toWindowsScanCode(_ keyCode: UInt16) -> UInt16 {
        table[keyCode] ?? keyCode
    }
}
