import SwiftUI
import SilkWarpCore
import CSilkWarp

@main
struct SilkWarpMacApp: App {
    var body: some Scene {
        WindowGroup("SilkWarp v5 · macOS 公网极速远控") {
            MacRemoteRootView()
                .frame(minWidth: 1080, minHeight: 700)
                .preferredColorScheme(.dark)
        }
        .windowStyle(.hiddenTitleBar)
    }
}

struct MacRemoteRootView: View {
    @StateObject private var session = SilkWarpSession()
    @State private var apiUrl = UserDefaults.standard.string(forKey: "sw5_mac_api_url") ?? ""
    @State private var username = UserDefaults.standard.string(forKey: "sw5_mac_user") ?? "admin"
    @State private var password = ""
    @State private var cpSession: MacBootstrapSession?
    @State private var devices: [MacControlPlaneDevice] = []
    @State private var authMessage = ""

    @State private var hostAddress = "127.0.0.1"
    @State private var hostPort = "19850"
    @State private var showToolbar = true

    private let cpClient = MacControlPlaneClient()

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
        VStack(spacing: 20) {
            HStack(spacing: 12) {
                RoundedRectangle(cornerRadius: 12)
                    .fill(LinearGradient(colors: [Color.cyan, Color.blue], startPoint: .topLeading, endPoint: .bottomTrailing))
                    .frame(width: 44, height: 44)
                    .overlay(Text("SW").font(.system(size: 18, weight: .bold)).foregroundColor(.white))
                VStack(alignment: .leading, spacing: 2) {
                    Text("SilkWarp v5 Native · macOS")
                        .font(.system(size: 22, weight: .semibold))
                    Text("公网 P2P 打洞 + 零知识高速中继 · VideoToolbox 硬解 · Metal 零拷贝 · 0ms NSCursor")
                        .font(.system(size: 12))
                        .foregroundColor(.secondary)
                }
                Spacer()
                if let cp = cpSession {
                    Text("\(cp.displayName) · \(cp.relayEndpoints.count) 中继就绪")
                        .font(.caption)
                        .foregroundColor(.green)
                    Button("退出") {
                        cpSession = nil
                        devices = []
                    }
                    .buttonStyle(.bordered)
                }
            }
            .padding(.horizontal, 28)
            .padding(.top, 24)

            if let cp = cpSession {
                VStack(alignment: .leading, spacing: 12) {
                    HStack {
                        Text("在线设备列表（点击即通过公网 P2P / 高速中继秒连）")
                            .font(.headline)
                        Spacer()
                        Button("刷新设备") {
                            Task {
                                devices = (try? await cpClient.fetchDevices(session: cp)) ?? []
                            }
                        }
                    }

                    ScrollView {
                        LazyVGrid(columns: [GridItem(.flexible()), GridItem(.flexible())], spacing: 12) {
                            ForEach(devices) { dev in
                                HStack {
                                    VStack(alignment: .leading, spacing: 4) {
                                        Text(dev.name).font(.headline)
                                        Text("\(dev.os) · \(dev.meshIp)")
                                            .font(.caption)
                                            .foregroundColor(.secondary)
                                    }
                                    Spacer()
                                    Button(dev.online ? "公网远控" : "离线") {
                                        session.connectPublic(
                                            directHost: dev.meshIp,
                                            directPort: 19850,
                                            relayCsv: cp.relayEndpoints.joined(separator: ","),
                                            hostId: dev.id,
                                            secret: cp.networkSecret
                                        )
                                    }
                                    .buttonStyle(.borderedProminent)
                                    .disabled(!dev.online)
                                }
                                .padding(14)
                                .background(Color.white.opacity(0.05), in: RoundedRectangle(cornerRadius: 12))
                            }
                        }
                    }
                }
                .padding(.horizontal, 28)
            } else {
                VStack(spacing: 12) {
                    Text("登录 SilkWarp 控制中心（公网免配置直连）")
                        .font(.headline)
                    TextField("控制中心地址 (https://your-server.example.com/silkwarp)", text: $apiUrl)
                        .textFieldStyle(.roundedBorder)
                    HStack(spacing: 10) {
                        TextField("账号", text: $username)
                            .textFieldStyle(.roundedBorder)
                        SecureField("密码", text: $password)
                            .textFieldStyle(.roundedBorder)
                        Button("登录") {
                            Task {
                                do {
                                    let s = try await cpClient.login(apiUrl: apiUrl, username: username, password: password)
                                    UserDefaults.standard.set(s.apiUrl, forKey: "sw5_mac_api_url")
                                    UserDefaults.standard.set(username, forKey: "sw5_mac_user")
                                    cpSession = s
                                    authMessage = ""
                                    devices = (try? await cpClient.fetchDevices(session: s)) ?? []
                                } catch {
                                    authMessage = error.localizedDescription
                                }
                            }
                        }
                        .buttonStyle(.borderedProminent)
                    }
                    if !authMessage.isEmpty {
                        Text(authMessage).font(.caption).foregroundColor(.red)
                    }
                }
                .padding(22)
                .frame(maxWidth: 640)
                .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 16))
            }

            HStack(spacing: 10) {
                Text("局域网 / IP 快速直连：").font(.caption).foregroundColor(.secondary)
                TextField("主机 IP", text: $hostAddress)
                    .textFieldStyle(.roundedBorder)
                    .frame(width: 200)
                TextField("端口", text: $hostPort)
                    .textFieldStyle(.roundedBorder)
                    .frame(width: 80)
                Button("直连") {
                    session.connect(host: hostAddress, port: UInt16(hostPort) ?? 19850)
                }
                .buttonStyle(.bordered)
                Text(session.statusText).font(.caption).foregroundColor(.cyan)
            }
            .padding(.bottom, 22)
        }
    }

    private var floatingHudBar: some View {
        HStack(spacing: 12) {
            Circle()
                .fill(session.metrics.rttMs < 35 ? Color.green : Color.orange)
                .frame(width: 8, height: 8)
            Text(String(format: "%@ · %.1f ms · %@ · %.1f Mbps · %dx%d",
                        session.metrics.routeMode,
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
