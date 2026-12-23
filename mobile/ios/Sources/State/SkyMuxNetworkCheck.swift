import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// What a real request over the current Wi-Fi found.
public enum SkyMuxNetworkCondition: Equatable {
    case online
    /// The Wi-Fi answered with its own page, as cabin Wi-Fi does until the passenger signs in.
    case signInNeeded
    case offline
}

public protocol SkyMuxNetworkChecking {
    /// What the Wi-Fi does without SkyMux. Completes on the main queue.
    func check(completion: @escaping (SkyMuxNetworkCondition) -> Void)
    /// Whether a page loads the way other apps load theirs while SkyMux is on. Completes on the
    /// main queue.
    func loadPageThroughSkyMux(completion: @escaping (Bool) -> Void)
}

/// Loads the page iOS itself uses to spot sign-in pages. It skips the tunnel (see
/// `SkyMuxTunnelSettings.bypassHosts`), so it tests the Wi-Fi and not the accelerator.
public final class SkyMuxNetworkCheck: SkyMuxNetworkChecking {
    // Plain HTTP on purpose: a sign-in page can only answer an unencrypted request.
    public static let pageURL = URL(string: "http://captive.apple.com/hotspot-detect.html")!

    public init() {}

    public func check(completion: @escaping (SkyMuxNetworkCondition) -> Void) {
        let request = URLRequest(url: Self.pageURL, cachePolicy: .reloadIgnoringLocalCacheData)
        SkyMuxHTTP.send(request, timeout: 10) { status, body in
            completion(Self.interpret(status: status, body: body))
        }
    }

    // Not one of `SkyMuxTunnelSettings.bypassHosts`, so it goes through the tunnel's proxy.
    static let securePageURL = URL(string: "https://www.apple.com/library/test/success.html")!

    public func loadPageThroughSkyMux(completion: @escaping (Bool) -> Void) {
        let request = URLRequest(url: Self.securePageURL, cachePolicy: .reloadIgnoringLocalCacheData)
        SkyMuxHTTP.send(request, timeout: 10) { status, _ in
            // Only Apple can answer over HTTPS, so any answer proves that pages load.
            completion(status != nil)
        }
    }

    static func interpret(status: Int?, body: Data?) -> SkyMuxNetworkCondition {
        guard let status = status else { return .offline }
        let text = body.flatMap { String(data: $0, encoding: .utf8) } ?? ""
        return status == 200 && text.contains("<BODY>Success</BODY>") ? .online : .signInNeeded
    }
}

/// One-off requests that never follow redirects. A redirect could hand a pairing code to another
/// host, and it is also how cabin Wi-Fi sends people to its sign-in page.
enum SkyMuxHTTP {
    /// Completes on the main queue. The status is `nil` when nothing answered.
    static func send(_ request: URLRequest, timeout: TimeInterval, completion: @escaping (Int?, Data?) -> Void) {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.timeoutIntervalForRequest = timeout
        let session = URLSession(configuration: configuration, delegate: RedirectRefuser(), delegateQueue: .main)
        session.dataTask(with: request) { data, response, _ in
            completion((response as? HTTPURLResponse)?.statusCode, data)
        }.resume()
        session.finishTasksAndInvalidate()
    }

    private final class RedirectRefuser: NSObject, URLSessionTaskDelegate {
        func urlSession(
            _ session: URLSession,
            task: URLSessionTask,
            willPerformHTTPRedirection response: HTTPURLResponse,
            newRequest request: URLRequest,
            completionHandler: @escaping (URLRequest?) -> Void
        ) {
            completionHandler(nil)
        }
    }
}
