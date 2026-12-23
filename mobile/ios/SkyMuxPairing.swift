import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// Something a person can paste or open to connect their own server.
public enum SkyMuxPairingInput: Equatable {
    /// `skymux://pair?relay=<host>&code=<digits>`, as printed by `skymux pair-code`.
    case link(host: String, code: String)
    /// The JSON printed by `skymux pair`.
    case bundle(String)
    /// Six digits on their own.
    case code(String)

    public static func parse(_ raw: String) -> SkyMuxPairingInput? {
        let text = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if text.hasPrefix("{") {
            return .bundle(text)
        }
        if let url = URL(string: text), let link = parse(url: url) {
            return link
        }
        let digits = text.filter { $0 != "-" && $0 != " " }
        return digits.count == codeLength && normalizeCode(digits) == digits ? .code(digits) : nil
    }

    public static func parse(url: URL) -> SkyMuxPairingInput? {
        guard url.scheme?.lowercased() == "skymux", url.host?.lowercased() == "pair",
              let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems,
              let relay = items.first(where: { $0.name == "relay" })?.value,
              let host = try? SkyMuxPairingClient.normalizeHost(relay) else {
            return nil
        }
        let code = normalizeCode(items.first(where: { $0.name == "code" })?.value ?? "")
        return .link(host: host, code: code)
    }

    public static let codeLength = 6

    /// Keep the digits of a typed code, at most six.
    public static func normalizeCode(_ raw: String) -> String {
        String(raw.filter { $0.isASCII && $0.isNumber }.prefix(codeLength))
    }
}

/// Why a 6-digit code could not be exchanged. The text is shown to the person as is.
public enum SkyMuxPairingError: Error, LocalizedError, Equatable {
    case invalidHost
    case incompleteCode
    case codeRejected
    case wifiSignInNeeded
    case unreachable(host: String)
    case notASkyMuxServer(host: String)

    public var errorDescription: String? {
        switch self {
        case .invalidHost:
            return "Enter the server's address, such as relay.example.com."
        case .incompleteCode:
            return "Enter all 6 digits of the code."
        case .codeRejected:
            return "That code didn't work. Codes work once and last 5 minutes. Get a new one from your server."
        case .wifiSignInNeeded:
            return "This Wi\u{2011}Fi wants you to sign in first. Open the airline's page, then try again."
        case .unreachable(let host):
            return "Couldn't reach \(host). Check the address and the Wi\u{2011}Fi, then try again."
        case .notASkyMuxServer(let host):
            return "\(host) answered, but not as a SkyMux server. Check the address."
        }
    }
}

public struct SkyMuxPairingGrant: Equatable {
    public let relay: String
    public let serverName: String
    public let authToken: String
}

public protocol SkyMuxPairingClaiming {
    /// Exchange a one-time code for this server's credentials. Completes on the main queue.
    func claim(host: String, code: String, completion: @escaping (Result<SkyMuxPairingGrant, Error>) -> Void)
}

/// Exchanges a 6-digit code at `https://<host>/pair/claim`.
public final class SkyMuxPairingClient: NSObject, SkyMuxPairingClaiming, URLSessionTaskDelegate {
    public func claim(
        host: String,
        code: String,
        completion: @escaping (Result<SkyMuxPairingGrant, Error>) -> Void
    ) {
        let request: URLRequest
        do {
            request = try Self.makeRequest(host: host, code: code)
        } catch {
            completion(.failure(error))
            return
        }
        let configuration = URLSessionConfiguration.ephemeral
        // Satellite links are slow to answer, but a person is watching this wait.
        configuration.timeoutIntervalForRequest = 20
        let session = URLSession(configuration: configuration, delegate: self, delegateQueue: .main)
        session.dataTask(with: request) { data, response, _ in
            completion(Result {
                try Self.interpret(host: host, status: (response as? HTTPURLResponse)?.statusCode, body: data)
            })
        }.resume()
        session.finishTasksAndInvalidate()
    }

    /// Never follow a redirect: it would hand the one-time code to another host. Cabin Wi-Fi also
    /// redirects until the passenger signs in, which `interpret` reports as such.
    public func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest,
        completionHandler: @escaping (URLRequest?) -> Void
    ) {
        completionHandler(nil)
    }

    /// Reduce what a person types (`https://host/path`, `wss://host`, `host:8443`) to `host[:port]`.
    static func normalizeHost(_ raw: String) throws -> String {
        let text = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        let url = text.contains("://") ? text : "https://\(text)"
        guard let components = URLComponents(string: url),
              ["https", "wss"].contains(components.scheme?.lowercased() ?? ""),
              components.user == nil, components.password == nil,
              let host = components.host, !host.isEmpty else {
            throw SkyMuxPairingError.invalidHost
        }
        let authority = components.port.map { "\(host):\($0)" } ?? host
        guard (try? SkyMuxValidator.validateRelay("wss://\(authority)")) != nil else {
            throw SkyMuxPairingError.invalidHost
        }
        return authority.lowercased()
    }

    static func makeRequest(host: String, code: String) throws -> URLRequest {
        let host = try normalizeHost(host)
        let digits = SkyMuxPairingInput.normalizeCode(code)
        guard digits.count == SkyMuxPairingInput.codeLength else {
            throw SkyMuxPairingError.incompleteCode
        }
        guard let url = URL(string: "https://\(host)/pair/claim") else {
            throw SkyMuxPairingError.invalidHost
        }
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONSerialization.data(withJSONObject: ["code": digits])
        return request
    }

    static func interpret(host: String, status: Int?, body: Data?) throws -> SkyMuxPairingGrant {
        let host = try normalizeHost(host)
        guard let status = status else {
            throw SkyMuxPairingError.unreachable(host: host)
        }
        if (300..<400).contains(status) || status == 511 {
            throw SkyMuxPairingError.wifiSignInNeeded
        }
        let object = body.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any]
        guard let object = object, object["ok"] is Bool else {
            throw SkyMuxPairingError.notASkyMuxServer(host: host)
        }
        guard status == 200, let token = object["auth_token"] as? String else {
            throw status == 401 ? SkyMuxPairingError.codeRejected : SkyMuxPairingError.notASkyMuxServer(host: host)
        }
        let path = (object["ws_path"] as? String).flatMap { $0.hasPrefix("/") ? $0 : nil } ?? "/mux"
        let relay = try SkyMuxValidator.validateRelay("wss://\(host)\(path)")
        return SkyMuxPairingGrant(
            relay: relay,
            serverName: URLComponents(string: relay)?.host ?? host,
            authToken: try SkyMuxValidator.validateAuthToken(token)
        )
    }
}
