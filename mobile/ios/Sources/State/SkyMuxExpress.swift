import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// Express pages: the server loads a page on the ground and sends one small copy of it. The server
/// can read such a page, so one only ever opens because the person tapped.
public enum SkyMuxExpress {
    /// The engine's own page with an address box, served by its local HTTP proxy.
    public static let addressBoxURL = URL(string: "http://\(SkyMuxValidator.defaultHttpListen)/")!

    /// What "Open in Express" in Safari does with a page.
    enum Outcome: Equatable {
        case open(URL)
        case notAWebPage
        case boostIsOff

        /// What Action.js gets: the page to open, or what to tell the person.
        var scriptArguments: [String: String] {
            switch self {
            case .open(let page):
                return ["page": page.absoluteString]
            case .notAWebPage:
                return ["message": "Express opens web pages only."]
            case .boostIsOff:
                return ["message": "Turn on Boost in SkyMux first, then try again."]
            }
        }
    }

    /// Decide what to do with a page's address. Completes on the main queue.
    static func open(_ address: String, completion: @escaping (Outcome) -> Void) {
        guard let page = pageURL(for: address) else {
            completion(.notAWebPage)
            return
        }
        // Without this, Safari would swap the page for "cannot connect" while SkyMux is off.
        SkyMuxHTTP.send(URLRequest(url: addressBoxURL), timeout: 3) { status, _ in
            completion(status == 200 ? .open(page) : .boostIsOff)
        }
    }

    /// Where the engine serves the Express copy of a web page.
    static func pageURL(for address: String) -> URL? {
        // Escapes "&", "+" and "#" too, or the rest of the address would be lost.
        let unreserved = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~")
        guard let scheme = URL(string: address)?.scheme?.lowercased(), ["http", "https"].contains(scheme),
              let escaped = address.addingPercentEncoding(withAllowedCharacters: unreserved) else {
            return nil
        }
        return URL(string: "\(addressBoxURL.absoluteString)page?url=\(escaped)")
    }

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
