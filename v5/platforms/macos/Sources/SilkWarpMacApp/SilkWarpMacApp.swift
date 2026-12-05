import SwiftUI
import SilkWarpCore
import CSilkWarp

@main
struct SilkWarpMacApp: App {
    var body: some Scene {
        WindowGroup("SilkWarp v5 · macOS 原生极速远控") {
            MacRemoteRootView()
                .frame(minWidth: 1080, minHeight: 700)
                .preferredColorScheme(.dark)
        }
        .windowStyle(.hiddenTitleBar)
    }
}

struct MacRemoteRootView: View {
    @StateObject private var session = SilkWarpSession()
    @State private var hostAddress = "127.0.0.1"
    @State private var hostPort = "48700"
    @State private var showToolbar = true

    var body: some View {
        ZStack(alignment: .top) {
            Color(red: 0.04, green: 0.06, blue: 0.10).ignoresSafeArea()

            if session.isConnected {
                MetalRendererView(session: session)
                    .ignoresSafeArea()

                floatingHudBar
                    .padding(.top, 14)
            } else {
                connectLandingView
            }
        }
    }

    private var connectLandingView: some View {
        VStack(spacing: 22) {
            Spacer()
            HStack(spacing: 12) {
                RoundedRectangle(cornerRadius: 12)
                    .fill(LinearGradient(colors: [Color.cyan, Color.blue], startPoint: .topLeading, endPoint: .bottomTrailing))
                    .frame(width: 44, height: 44)
                    .overlay(Text("SW").font(.system(size: 18, weight: .bold)).foregroundColor(.white))
                VStack(alignment: .leading, spacing: 2) {
                    Text("SilkWarp v5 Native")
                        .font(.system(size: 24, weight: .semibold))
                    Text("macOS 原生引擎 · VideoToolbox 硬件解码 · Metal 零拷贝 · 0ms NSCursor")
                        .font(.system(size: 12))
                        .foregroundColor(.secondary)
                }
            }

            VStack(spacing: 14) {
                HStack(spacing: 10) {
                    TextField("被控端 IP 地址（局域网 / Mesh）", text: $hostAddress)
                        .textFieldStyle(.roundedBorder)
                        .frame(width: 280)
                    TextField("端口", text: $hostPort)
                        .textFieldStyle(.roundedBorder)
                        .frame(width: 84)
                    Button("极速直连") {
                        let port = UInt16(hostPort) ?? 48700
                        session.connect(host: hostAddress, port: port)
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(.blue)
                }

                HStack(spacing: 16) {
                    Label("1-RTT X25519 加密", systemImage: "lock.shield")
                    Label("无重启实时调码率", systemImage: "speedometer")
                    Label("48kHz CoreAudio", systemImage: "speaker.wave.2")
                }
                .font(.caption)
                .foregroundColor(.secondary)

                Text(session.statusText)
                    .font(.caption)
                    .foregroundColor(.cyan)
            }
            .padding(24)
            .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 16))
            .overlay(RoundedRectangle(cornerRadius: 16).stroke(Color.white.opacity(0.08), lineWidth: 1))

            Spacer()
        }
        .padding()
    }

    private var floatingHudBar: some View {
        HStack(spacing: 12) {
            Circle()
                .fill(session.metrics.rttMs < 25 ? Color.green : Color.orange)
                .frame(width: 8, height: 8)
            Text(String(format: "%.1f ms · %@ · %.1f Mbps · %dx%d",
                        session.metrics.rttMs,
                        session.metrics.codecName,
                        session.metrics.rxBitrateMbps,
                        session.metrics.width,
                        session.metrics.height))
                .font(.system(size: 12, weight: .medium, design: .monospaced))

            Divider().frame(height: 16)

            if showToolbar {
                ForEach(QualityPreset.allCases) { preset in
                    Button(preset.rawValue) {
                        session.applyQualityPreset(preset)
                    }
                    .buttonStyle(.plain)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(session.selectedPreset == preset ? Color.blue.opacity(0.85) : Color.white.opacity(0.08), in: Capsule())
                    .font(.system(size: 11, weight: .medium))
                }

                Divider().frame(height: 16)

                Button(action: { session.switchNextMonitor() }) {
                    Label("切屏", systemImage: "display.2")
                }
                .buttonStyle(.plain)
                .font(.system(size: 12))

                Button(action: { session.toggleHostMute() }) {
                    Label(session.hostMuted ? "取消静音" : "防打扰静音", systemImage: session.hostMuted ? "speaker.slash.fill" : "speaker.wave.2")
                }
                .buttonStyle(.plain)
                .font(.system(size: 12))

                Button(action: { session.sendSystemAction(UInt8(SW_ACTION_SHOW_DESKTOP)) }) {
                    Label("桌面", systemImage: "menubar.dock.rectangle")
                }
                .buttonStyle(.plain)
                .font(.system(size: 12))

                Button("断开") {
                    session.disconnect()
                }
                .buttonStyle(.borderedProminent)
                .tint(.red)
                .controlSize(.small)
            }

            Button(action: { withAnimation(.easeInOut(duration: 0.2)) { showToolbar.toggle() } }) {
                Image(systemName: showToolbar ? "chevron.up" : "chevron.down")
            }
            .buttonStyle(.plain)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .background(.ultraThinMaterial, in: Capsule())
        .overlay(Capsule().stroke(Color.white.opacity(0.14), lineWidth: 1))
        .shadow(color: .black.opacity(0.45), radius: 14, y: 6)
    }
}
