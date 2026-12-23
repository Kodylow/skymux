import Foundation

/// What a real request over the current Wi-Fi found.
public enum Internet: Equatable, Sendable {
    case online
    /// The Wi-Fi answered with its own page, as cabin Wi-Fi does until someone signs in.
    case signInNeeded
    case offline

    /// The page Apple devices use to spot sign-in pages. Plain HTTP on purpose: the Wi-Fi
    /// can only answer an unencrypted request with a page of its own.
    public static let checkURL = URL(string: "http://captive.apple.com/hotspot-detect.html")!

    /// Reads the answer to `checkURL`, fetched without following redirects.
    /// `status` is nil when nothing answered.
    public init(status: Int?, body: Data?) {
        guard let status else {
            self = .offline
            return
        }
        let text = body.map { String(decoding: $0, as: UTF8.self) } ?? ""
        self = status == 200 && text.contains("<BODY>Success</BODY>") ? .online : .signInNeeded
    }
}
