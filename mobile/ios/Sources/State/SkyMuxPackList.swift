import Foundation

/// What SkyMux may pack for a flight by itself. Everything is off until the person turns it on.
public struct SkyMuxPackChoices: Codable, Equatable {
    public var isOn = false
    /// Also the stories that saved pages link to.
    public var links = false
    /// Also the front pages of sites opened often.
    public var sites = false
    public var mobileData = false

    public init() {}
}

/// A page to load once there is a connection. `problem` says why SkyMux stopped trying.
public struct SkyMuxLaterPage: Decodable, Equatable, Identifiable {
    public let url: String
    public let problem: String?

    public var id: String { url }
}

/// What `skymux_pack_json` in skymux.h reports.
public struct SkyMuxPackList: Decodable, Equatable {
    public let choices: SkyMuxPackChoices
    public let later: [SkyMuxLaterPage]
    /// `nil` before the first packing, or when a change asks for another.
    public let packedAt: Date?
    public let problem: String?
    public let bytes: Int64

    private enum CodingKeys: CodingKey {
        case later, packedAt, problem, bytes
    }

    public init(from decoder: Decoder) throws {
        // The choices are not in an object of their own.
        choices = try SkyMuxPackChoices(from: decoder)
        let list = try decoder.container(keyedBy: CodingKeys.self)
        later = try list.decode([SkyMuxLaterPage].self, forKey: .later)
        let seconds = try list.decode(Double.self, forKey: .packedAt)
        packedAt = seconds > 0 ? Date(timeIntervalSince1970: seconds) : nil
        problem = try list.decodeIfPresent(String.self, forKey: .problem)
        bytes = try list.decode(Int64.self, forKey: .bytes)
    }

    /// `nil` when the answer isn't a packing list.
    public static func decode(_ data: Data) -> SkyMuxPackList? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try? decoder.decode(SkyMuxPackList.self, from: data)
    }
}

/// One thing to change in the list.
public enum SkyMuxPackChange: Encodable {
    case choices(SkyMuxPackChoices)
    case forgetLater(String)
    case removePacked

    private enum CodingKeys: CodingKey {
        case choices, forgetLater
    }

    public func encode(to encoder: Encoder) throws {
        if case .removePacked = self {
            var name = encoder.singleValueContainer()
            try name.encode("remove_packed")
            return
        }
        var change = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .choices(let choices): try change.encode(choices, forKey: .choices)
        case .forgetLater(let url): try change.encode(url, forKey: .forgetLater)
        case .removePacked: break
        }
    }

    /// What the tunnel extension expects.
    public var message: SkyMuxProviderMessage? {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        encoder.outputFormatting = .sortedKeys
        return (try? encoder.encode(self)).map { .changePackList(String(decoding: $0, as: UTF8.self)) }
    }
}
