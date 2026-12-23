import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// Express pages: the server loads a page on the ground and sends one small copy of it. The server
/// can read such a page, so one only ever opens because the person tapped.
public enum SkyMuxExpress {
    /// The engine's own page with an address box, served by its local HTTP proxy.
    public static let addressBoxURL = URL(string: "http://\(SkyMuxValidator.defaultHttpListen)/")!

    /// Ask the server whether its operator turned Express pages on. Completes on the main queue.
    public static func check(relay: String, completion: @escaping (Bool) -> Void) {
        guard let url = healthURL(relay: relay) else {
            completion(false)
            return
        }
        SkyMuxHTTP.send(URLRequest(url: url), timeout: 20) { status, body in
            completion(status == 200 && isOffered(health: body))
        }
    }

    /// Only WebSocket relays answer `/health`.
    static func healthURL(relay: String) -> URL? {
        guard var components = URLComponents(string: relay), components.scheme?.lowercased() == "wss" else {
            return nil
        }
        components.scheme = "https"
        components.user = nil
        components.password = nil
        components.path = "/health"
        components.query = nil
        components.fragment = nil
        return components.url
    }

    static func isOffered(health body: Data?) -> Bool {
        let object = body.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any]
        return object?["express_pages"] as? Bool ?? false
    }
}
