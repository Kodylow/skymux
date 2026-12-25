import Foundation

/// Express pages: the Boost server loads one page and sends it as a single small copy.
/// The server can read that page and the stories it links to, so one opens only when the person asks.
public enum Express {
    /// The page with an address box, served by the helper on this Mac.
    public static func addressBox(httpPort: UInt16) -> URL {
        URL(string: "http://127.0.0.1:\(httpPort)/")!
    }

    public static func page(for link: URL, httpPort: UInt16) -> URL {
        // Escapes "&", "+" and "#" too, or the rest of the link would be lost.
        let link = link.absoluteString.addingPercentEncoding(withAllowedCharacters: unreserved) ?? ""
        return URL(string: "http://127.0.0.1:\(httpPort)/page?url=\(link)")!
    }

    private static let unreserved = CharacterSet(
        charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~"
    )

    /// The web address in a link or selected text, such as "Read https://example.com/a today".
    public static func link(in text: String) -> URL? {
        for word in text.split(whereSeparator: \.isWhitespace) {
            let word = word.trimmingCharacters(in: CharacterSet(charactersIn: "<>()[]\"'“”‘’,;."))
            guard !word.contains("@") || word.contains("://") else { continue }
            let address = word.contains("://") ? word : "https://" + word
            if let url = URL(string: address), ["http", "https"].contains(url.scheme?.lowercased()),
               let host = url.host, host.contains(".") { return url }
        }
        return nil
    }

    /// Whether the helper has pages it can open without a connection.
    public static func hasSavedPages(home: URL = FileManager.default.homeDirectoryForCurrentUser) -> Bool {
        let folder = home.appendingPathComponent(".config/skymux/pages").path
        let files = (try? FileManager.default.contentsOfDirectory(atPath: folder)) ?? []
        return files.contains { $0.hasSuffix(".page") }
    }

    /// Where a server says what it offers, from the address the helper connects to.
    public static func healthURL(server: String) -> URL? {
        guard var parts = URLComponents(string: server), parts.host != nil else { return nil }
        parts.scheme = "https"
        parts.path = "/health"
        parts.query = nil
        return parts.url
    }

    /// Nil when the answer isn't from a SkyMux server.
    public static func isOffered(health: Data) -> Bool? {
        struct Health: Decodable {
            let ok: Bool
            let express_pages: Bool?
        }
        return (try? JSONDecoder().decode(Health.self, from: health)).map { $0.express_pages ?? false }
    }
}
