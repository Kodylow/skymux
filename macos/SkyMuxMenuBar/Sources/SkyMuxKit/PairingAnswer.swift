import Foundation

/// What a server said to a 6-digit code.
public enum PairingAnswer: Equatable, Sendable {
    case paired(key: String, path: String?)
    case refused(PairingProblem)

    public init(status: Int, body: Data) {
        struct Answer: Decodable {
            let ok: Bool
            let ws_path: String?
            let auth_token: String?
            let reason: String?
        }
        if status == 429 {
            self = .refused(.tooManyTries)
            return
        }
        guard let answer = try? JSONDecoder().decode(Answer.self, from: body) else {
            self = .refused(.notSkyMux)
            return
        }
        if answer.ok, let key = answer.auth_token, !key.isEmpty {
            self = .paired(key: key, path: answer.ws_path)
            return
        }
        switch answer.reason {
        case "unknown": self = .refused(.unknownCode)
        case "expired": self = .refused(.expired)
        case "used": self = .refused(.used)
        case "cancelled": self = .refused(.cancelled)
        default: self = .refused(.serverProblem)
        }
    }
}

public enum PairingProblem: Equatable, Sendable {
    case unknownCode, expired, used, cancelled, tooManyTries, notSkyMux, serverProblem

    /// Names the server, because a right code sent to the wrong server is also unknown.
    public func message(host: String) -> String {
        let newCode = "Run skymux pair on your server for a new one."
        switch self {
        case .unknownCode: return "\(host) doesn't know that code. Check the digits and the address."
        case .expired: return "That code has expired. \(newCode)"
        case .used: return "That code was already used. \(newCode)"
        case .cancelled: return "That code was cancelled. \(newCode)"
        case .tooManyTries: return "Too many tries. Wait a minute, then try again."
        case .notSkyMux: return "\(host) isn't a SkyMux server. Check the address."
        case .serverProblem: return "\(host) couldn't connect this Mac. Try again."
        }
    }
}
