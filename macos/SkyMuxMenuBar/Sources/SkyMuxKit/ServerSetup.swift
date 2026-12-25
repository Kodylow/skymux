import Foundation

/// A server address as people type or paste it, reduced to what is safe to connect to.
public struct ServerAddress: Equatable, Sendable {
    public let host: String

    /// Accepts "relay.example.com", "https://relay.example.com/" and "relay.example.com:8443".
    public init?(_ text: String) {
        var text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if let scheme = text.range(of: "://") {
            guard ["https", "wss"].contains(text[..<scheme.lowerBound].lowercased()) else { return nil }
            text = String(text[scheme.upperBound...])
        }
        guard !text.contains("@"),
              let parts = URLComponents(string: "https://" + text),
              let name = parts.host?.lowercased(), name.contains("."),
              name.unicodeScalars.allSatisfy({ Self.allowed.contains($0) })
        else { return nil }
        host = parts.port.map { "\(name):\($0)" } ?? name
    }

    private static let allowed = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyz0123456789.-")

    public var claimURL: URL { URL(string: "https://\(host)/pair/claim")! }

    public func connectionURL(path: String?) -> String {
        let path = path.flatMap { $0.hasPrefix("/") ? $0 : nil } ?? "/mux"
        return "wss://\(host)\(path)"
    }
}

/// The 6-digit code from `skymux pair`.
public enum SixDigitCode {
    /// "482917" and "482 917" both become "482-917" while typing.
    public static func format(_ text: String) -> String {
        let digits = String(digits(in: text).prefix(6))
        return digits.count > 3 ? "\(digits.prefix(3))-\(digits.dropFirst(3))" : digits
    }

    public static func digits(in text: String) -> String {
        text.filter { $0.isASCII && $0.isNumber }
    }

    public static func isComplete(_ text: String) -> Bool { digits(in: text).count == 6 }
}

public enum PassCode {
    public static func normalize(_ text: String) -> String? {
        // No code has an O, so that is a 0.
        let code = text.filter { !$0.isWhitespace && $0 != "-" }.uppercased()
            .replacingOccurrences(of: "O", with: "0")
        let digits = Array(code.dropFirst("SKYMUX".count))
        guard code.hasPrefix("SKYMUX"), digits.count == 32,
              digits.allSatisfy("0123456789ABCDEF".contains)
        else { return nil }
        let groups = stride(from: 0, to: digits.count, by: 4).map { String(digits[$0..<$0 + 4]) }
        return "SKYMUX-" + groups.joined(separator: "-")
    }
}

/// `skymux://` links. They only ever fill in a form: a web page must not be able to
/// send someone's traffic to a server they did not confirm.
public enum SetupLink: Equatable, Sendable {
    case server(host: String, code: String)
    case pass(code: String)

    public init?(_ text: String) {
        guard let parts = URLComponents(string: text.trimmingCharacters(in: .whitespacesAndNewlines)),
              parts.scheme?.lowercased() == "skymux"
        else { return nil }
        func value(_ name: String) -> String? {
            parts.queryItems?.first { $0.name == name }?.value
        }
        switch parts.host {
        case "pair":
            guard let server = value("relay").flatMap(ServerAddress.init),
                  let code = value("code"), SixDigitCode.isComplete(code)
            else { return nil }
            self = .server(host: server.host, code: SixDigitCode.format(code))
        case "activate":
            guard let code = value("code").flatMap(PassCode.normalize) else { return nil }
            self = .pass(code: code)
        default:
            return nil
        }
    }
}

public struct Pass: Codable, Equatable, Sendable {
    public var expires: Date?

    public init(expires: Date?) { self.expires = expires }

    public func hasEnded(now: Date) -> Bool { expires.map { $0 <= now } ?? false }

    public func timeLeft(now: Date) -> String {
        guard let expires else { return "Active" }
        let minutes = Int(expires.timeIntervalSince(now) / 60)
        func count(_ n: Int, _ unit: String) -> String { "\(n) \(unit)\(n == 1 ? "" : "s") left" }
        switch minutes {
        case ...0: return "Ended"
        case ..<60: return "\(minutes) min left"
        case ..<(48 * 60): return count(minutes / 60, "hour")
        default: return count(minutes / (24 * 60), "day")
        }
    }
}
