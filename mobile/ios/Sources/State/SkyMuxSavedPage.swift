import Foundation

/// A page kept on this iPhone, so it opens without internet. The tunnel extension holds the pages.
public struct SkyMuxSavedPage: Decodable, Equatable, Identifiable {
    public let url: String
    public let title: String
    public let savedAt: Date
    public let bytes: Int64
    /// Why the page is here, as in skymux.h.
    public let kind: String
    /// The copy came from another device, and the server hasn't confirmed what is in it.
    public let isUnchecked: Bool

    public var id: String { url }

    /// Whether SkyMux packed this by itself.
    public var isPacked: Bool { ["visited", "linked"].contains(kind) }

    /// `example.com`, for telling apart pages with the same title.
    public var site: String {
        let host = URLComponents(string: url)?.host ?? url
        return host.hasPrefix("www.") ? String(host.dropFirst(4)) : host
    }

    /// `nil` when the answer isn't a list of pages.
    public static func decodeList(_ data: Data) -> [SkyMuxSavedPage]? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        decoder.dateDecodingStrategy = .secondsSince1970
        return try? decoder.decode([SkyMuxSavedPage].self, from: data)
    }
}
