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

    /// The name to show for it.
    var name: String { kind == .pass ? "your SkyMux pass" : host }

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
        var request = URLRequest(url: server.claimURL)
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONEncoder().encode(["code": SixDigitCode.digits(in: code)])

        guard let (data, response) = try? await session.data(for: request) else {
            throw SetupError(message: "Couldn't reach \(server.host). Check the address and the \(wifi).")
        }
        switch PairingAnswer(status: (response as? HTTPURLResponse)?.statusCode ?? 0, body: data) {
        case .paired(let key, let path):
            let url = server.connectionURL(path: path)
            return (BoostServer(kind: .own, host: server.host, url: url), key)
        case .refused(let problem):
            throw SetupError(message: problem.message(host: server.host))
        }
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
}

/// Cabin Wi-Fi answers with a redirect to its sign-in page. Following it would hide that.
final class RedirectRefuser: NSObject, URLSessionTaskDelegate {
    func urlSession(
        _ session: URLSession, task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
        completionHandler: @escaping (URLRequest?) -> Void
    ) {
        completionHandler(nil)
    }
}
