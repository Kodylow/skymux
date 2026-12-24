import Foundation

/// Files with saved pages on their way to or from another device. The app shares them and the tunnel
/// extension reads and writes them, so they pass through the folder that both can open.
public enum SkyMuxSentPages {
    public static let fileExtension = "skymuxpages"

    /// What the extension wrote for another device. AirDrop shows this name.
    public static func outgoing(in folder: URL) -> URL {
        folder.appendingPathComponent("Saved pages").appendingPathExtension(fileExtension)
    }

    /// What another device sent, until the extension has added it.
    public static func incoming(in folder: URL) -> URL {
        folder.appendingPathComponent("received").appendingPathExtension(fileExtension)
    }

    /// `nil` when the app was built without its app group.
    public static func folder(appGroup: String) -> URL? {
        FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: appGroup)
    }
}

/// What became of the pages that another device sent.
public struct SkyMuxReceivedPages: Decodable, Equatable {
    public let added: Int
    public let had: Int
    public let leftOut: Int

    /// `nil` when the file held no pages.
    static func decode(_ data: Data) -> SkyMuxReceivedPages? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try? decoder.decode(SkyMuxReceivedPages.self, from: data)
    }

    var summary: String {
        var parts = [added == 1 ? "1 page added." : "\(added) pages added."]
        if had > 0 { parts.append("You had \(had) already.") }
        if leftOut > 0 { parts.append("\(leftOut) didn't fit or \(leftOut == 1 ? "was" : "were") damaged.") }
        return parts.joined(separator: " ")
    }
}
