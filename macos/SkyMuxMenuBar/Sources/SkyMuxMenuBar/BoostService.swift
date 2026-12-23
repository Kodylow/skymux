import Foundation
import SkyMuxKit

/// Where Boost sends traffic: SkyMux's server with a pass, or the person's own server.
struct BoostServer: Codable, Equatable {
    enum Kind: String, Codable { case pass, own }
    var kind: Kind
    var host: String
    var url: String

    static let skymuxHost = "skymux.replit.app"
    static let skymux = BoostServer(kind: .pass, host: skymuxHost, url: "wss://\(skymuxHost)/mux")

    var secret: Secret { kind == .pass ? .pass : .ownServer }
}

struct SetupError: Error, Equatable { let message: String }

/// The web requests behind Boost.
struct BoostService {
    enum PassCheck: Equatable { case active(Pass), inactive, unreachable }

    var session: URLSession = {
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = 15
        return URLSession(configuration: config)
    }()

    func check(pass code: String) async -> PassCheck {
        struct Answer: Decodable {
            let ok: Bool
            let active: Bool
            let active_until_unix: Double?
        }
        var request = URLRequest(url: URL(string: "https://\(BoostServer.skymuxHost)/api/billing/status")!)
        request.setValue(code, forHTTPHeaderField: "X-SkyMux-Account")
        guard let (data, _) = try? await session.data(for: request),
              let answer = try? JSONDecoder().decode(Answer.self, from: data), answer.ok
        else { return .unreachable }
        guard answer.active else { return .inactive }
        return .active(Pass(expires: answer.active_until_unix.map(Date.init(timeIntervalSince1970:))))
    }

    /// Exchanges a 6-digit code for the server's key.
    func connect(to server: ServerAddress, code: String) async throws -> (BoostServer, key: String) {
        struct Answer: Decodable {
            let ok: Bool
            let ws_path: String?
            let auth_token: String?
        }
        var request = URLRequest(url: server.claimURL)
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONEncoder().encode(["code": SixDigitCode.digits(in: code)])

        guard let (data, _) = try? await session.data(for: request) else {
            throw SetupError(message: "Couldn't reach \(server.host). Check the address and the \(wifi).")
        }
        guard let answer = try? JSONDecoder().decode(Answer.self, from: data) else {
            throw SetupError(message: "\(server.host) isn't a SkyMux server. Check the address.")
        }
        guard answer.ok, let key = answer.auth_token, !key.isEmpty else {
            throw SetupError(message: "That code is wrong or has expired. Run skymux pair-code for a new one.")
        }
        let url = server.connectionURL(path: answer.ws_path)
        return (BoostServer(kind: .own, host: server.host, url: url), key)
    }

    /// Whether the server opens Express pages. Nil when it couldn't be asked.
    func offersExpress(server: String) async -> Bool? {
        guard let url = Express.healthURL(server: server),
              let (data, _) = try? await session.data(from: url) else { return nil }
        return Express.isOffered(health: data)
    }

    /// The code travels after "#", so it never reaches the server's logs.
    static func checkoutURL(code: String) -> URL {
        URL(string: "https://\(BoostServer.skymuxHost)/pricing#code=\(code)")!
    }

    /// Asks over the Wi-Fi itself, whatever proxy the Mac is using.
    static func checkInternet() async -> Internet {
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = 10
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        config.connectionProxyDictionary = [:]
        let session = URLSession(configuration: config, delegate: RedirectRefuser(), delegateQueue: nil)
        defer { session.finishTasksAndInvalidate() }
        let answer = try? await session.data(from: Internet.checkURL)
        let result = Internet(status: (answer?.1 as? HTTPURLResponse)?.statusCode, body: answer?.0)
        guard result == .offline else { return result }
        // Some networks block Apple's page, so ask someone else before saying "No internet".
        let second = try? await session.data(from: URL(string: "https://www.cloudflare.com/cdn-cgi/trace")!)
        return (second?.1 as? HTTPURLResponse)?.statusCode == 200 ? .online : .offline
    }

    /// Three requests each way, alternating so a passing slowdown hits both. Each uses a
    /// new connection, because starting one is what satellite Wi-Fi makes slow.
    static func speedCheck(httpPort: UInt16) async -> SpeedCheck? {
        var without: [Double?] = [], with: [Double?] = []
        for round in 0..<3 {
            for useSkyMux in round.isMultiple(of: 2) ? [false, true] : [true, false] {
                let time = await timeOnePage(httpPort: useSkyMux ? httpPort : nil)
                if useSkyMux { with.append(time) } else { without.append(time) }
            }
        }
        return SpeedCheck(without: without, with: with)
    }

    private static func timeOnePage(httpPort: UInt16?) async -> Double? {
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = 10
        // An empty dictionary means "no proxy". Leaving it out would use the Mac's
        // settings, which point at SkyMux while it is on.
        config.connectionProxyDictionary = [:]
        if let httpPort {
            config.connectionProxyDictionary = [
                kCFNetworkProxiesHTTPSEnable as String: 1,
                kCFNetworkProxiesHTTPSProxy as String: "127.0.0.1",
                kCFNetworkProxiesHTTPSPort as String: Int(httpPort),
            ]
        }
        let session = URLSession(configuration: config)
        defer { session.invalidateAndCancel() }
        let start = ContinuousClock.now
        let url = URL(string: "https://www.cloudflare.com/cdn-cgi/trace")!
        // A closed or empty answer is a failure, however quickly it came.
        guard let (data, response) = try? await session.data(from: url),
              (response as? HTTPURLResponse)?.statusCode == 200, !data.isEmpty
        else { return nil }
        let elapsed = (ContinuousClock.now - start).components
        return Double(elapsed.seconds) * 1000 + Double(elapsed.attoseconds) / 1e15
    }
}

/// Cabin Wi-Fi answers with a redirect to its sign-in page. Following it would hide that.
private final class RedirectRefuser: NSObject, URLSessionTaskDelegate {
    func urlSession(
        _ session: URLSession, task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
        completionHandler: @escaping (URLRequest?) -> Void
    ) {
        completionHandler(nil)
    }
}
