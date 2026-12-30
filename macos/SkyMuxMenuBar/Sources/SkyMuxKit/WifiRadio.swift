import Foundation

/// Rich Wi-Fi radio snapshot passed to `skymux fix --json --radio-json=...` and shown live on the Mac.
public struct RadioSnapshot: Equatable, Sendable, Encodable {
    public let signalDbm: Int?
    public let noiseDbm: Int?
    public let frequencyMhz: Int?
    public let txMbps: Int?
    public let channel: Int?
    public let channelWidthMhz: Int?
    public let wifiStandard: Int?
    public let bssidOui: String?
    public let powerSave: Bool?

    public init(
        signalDbm: Int? = nil,
        noiseDbm: Int? = nil,
        frequencyMhz: Int? = nil,
        txMbps: Int? = nil,
        channel: Int? = nil,
        channelWidthMhz: Int? = nil,
        wifiStandard: Int? = nil,
        bssidOui: String? = nil,
        powerSave: Bool? = nil
    ) {
        self.signalDbm = signalDbm
        self.noiseDbm = noiseDbm
        self.frequencyMhz = frequencyMhz
        self.txMbps = txMbps
        self.channel = channel
        self.channelWidthMhz = channelWidthMhz
        self.wifiStandard = wifiStandard
        self.bssidOui = bssidOui
        self.powerSave = powerSave
    }

    public var snrDb: Int? {
        guard let signal = signalDbm, let noise = noiseDbm else { return nil }
        return signal - noise
    }

    public var bandLabel: String? {
        guard let mhz = frequencyMhz else { return nil }
        if mhz < 2500 { return "2.4 GHz" }
        if mhz < 5925 { return "5 GHz" }
        return "6 GHz"
    }

    public var standardLabel: String? {
        switch wifiStandard {
        case 4: return "\(wifi) 4"
        case 5: return "\(wifi) 5"
        case 6: return "\(wifi) 6"
        case 7: return "\(wifi) 7"
        default: return nil
        }
    }

    public var summary: String? {
        var parts: [String] = []
        if let band = bandLabel { parts.append(band) }
        if let std = standardLabel { parts.append(std) }
        if let dbm = signalDbm {
            if let snr = snrDb {
                parts.append("\(dbm) dBm (SNR \(snr) dB)")
            } else {
                parts.append("\(dbm) dBm")
            }
        }
        if let tx = txMbps, tx > 0 { parts.append("\(tx) Mbps TX") }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    public var jsonString: String? {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        guard let data = try? encoder.encode(self) else { return nil }
        return String(decoding: data, as: UTF8.self)
    }

    /// First 3 octets (OUI) only, skipping placeholder MACs.
    public static func extractOui(from bssid: String?) -> String? {
        guard let raw = bssid?.trimmingCharacters(in: .whitespacesAndNewlines).uppercased(),
              raw != "00:00:00:00:00:00", raw != "02:00:00:00:00:00"
        else { return nil }
        let parts = raw.split(separator: ":")
        guard parts.count >= 3 else { return nil }
        let prefix = parts.prefix(3).joined(separator: ":")
        guard prefix.count == 8,
              prefix.allSatisfy({ $0 == ":" || ("0"..."9").contains($0) || ("A"..."F").contains($0) })
        else { return nil }
        return prefix
    }
}
