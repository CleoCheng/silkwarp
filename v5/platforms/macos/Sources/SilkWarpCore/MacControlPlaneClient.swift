import Foundation

public struct MacControlPlaneDevice: Identifiable, Sendable {
    public let id: String
    public let name: String
    public let os: String
    public let meshIp: String
    public let gpu: String
    public let online: Bool
}

public struct MacBootstrapSession: Sendable {
    public let apiUrl: String
    public let token: String
    public let displayName: String
    public let deviceId: String
    public let relayEndpoints: [String]
    public let networkSecret: String
}

/// Zero-dependency Swift URLSession client for SilkWarp Control Plane public-internet login & discovery.
public final class MacControlPlaneClient {
    public init() {}

    public func login(apiUrl: String, username: String, password: String) async throws -> MacBootstrapSession {
        let base = apiUrl.trimmingCharacters(in: .whitespacesAndNewlines).trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard let loginURL = URL(string: "\(base)/api/auth/login") else {
            throw NSError(domain: "SilkWarp", code: -1, userInfo: [NSLocalizedDescriptionKey: "无效的控制中心地址"])
        }

        let deviceId = UserDefaults.standard.string(forKey: "sw5_mac_device_id") ?? {
            let id = "sw5-mac-\(UUID().uuidString.lowercased())"
            UserDefaults.standard.set(id, forKey: "sw5_mac_device_id")
            return id
        }()

        var req = URLRequest(url: loginURL)
        req.httpMethod = "POST"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.httpBody = try JSONSerialization.data(withJSONObject: [
            "username": username,
            "password": password,
            "device_id": deviceId,
        ])

        let (data, resp) = try await URLSession.shared.data(for: req)
        let httpCode = (resp as? HTTPURLResponse)?.statusCode ?? 0
        let obj = (try? JSONSerialization.jsonObject(with: data) as? [String: Any]) ?? [:]
        guard httpCode >= 200 && httpCode < 300, let token = obj["token"] as? String else {
            let errMsg = obj["error"] as? String ?? "登录失败 (HTTP \(httpCode))"
            throw NSError(domain: "SilkWarp", code: httpCode, userInfo: [NSLocalizedDescriptionKey: errMsg])
        }

        let userObj = obj["user"] as? [String: Any] ?? [:]
        let displayName = (userObj["display_name"] as? String) ?? username

        // Fetch bootstrap to discover public sw-relay endpoints (:19851) and cluster secret
        let hostName = Host.current().localizedName ?? "Mac-SilkWarp"
        var comps = URLComponents(string: "\(base)/api/bootstrap/config")!
        comps.queryItems = [
            URLQueryItem(name: "device_id", value: deviceId),
            URLQueryItem(name: "name", value: hostName),
            URLQueryItem(name: "os", value: "macos"),
        ]
        var bsReq = URLRequest(url: comps.url!)
        bsReq.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        let (bsData, _) = try await URLSession.shared.data(for: bsReq)
        let bsObj = (try? JSONSerialization.jsonObject(with: bsData) as? [String: Any]) ?? [:]
        let easytier = bsObj["easytier"] as? [String: Any] ?? [:]
        let secret = (easytier["network_secret"] as? String) ?? ""
        let rawPeers = (easytier["peers"] as? [String]) ?? []

        var relays: [String] = []
        for p in rawPeers {
            if let u = URL(string: p), let h = u.host {
                let ep = "\(h):19851"
                if !relays.contains(ep) { relays.append(ep) }
            }
        }
        if let u = URL(string: base), let h = u.host {
            let ep = "\(h):19851"
            if !relays.contains(ep) { relays.append(ep) }
        }

        return MacBootstrapSession(
            apiUrl: base,
            token: token,
            displayName: displayName,
            deviceId: deviceId,
            relayEndpoints: relays,
            networkSecret: secret
        )
    }

    public func fetchDevices(session: MacBootstrapSession) async throws -> [MacControlPlaneDevice] {
        guard let url = URL(string: "\(session.apiUrl)/api/devices") else { return [] }
        var req = URLRequest(url: url)
        req.setValue("Bearer \(session.token)", forHTTPHeaderField: "Authorization")
        let (data, _) = try await URLSession.shared.data(for: req)
        let obj = (try? JSONSerialization.jsonObject(with: data) as? [String: Any]) ?? [:]
        let list = (obj["devices"] as? [[String: Any]]) ?? []
        return list.map { d in
            MacControlPlaneDevice(
                id: (d["id"] as? String) ?? "",
                name: (d["name"] as? String) ?? "Node",
                os: (d["os"] as? String) ?? "windows",
                meshIp: (d["mesh_ip"] as? String) ?? "",
                gpu: (d["gpu"] as? String) ?? "",
                online: (d["online"] as? Bool) ?? false
            )
        }.sorted { lhs, rhs in
            if lhs.online != rhs.online { return lhs.online && !rhs.online }
            return lhs.name < rhs.name
        }
    }
}
