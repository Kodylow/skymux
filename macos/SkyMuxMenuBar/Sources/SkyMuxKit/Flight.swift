import Foundation

/// A flight, as the airline's own Wi-Fi page describes it.
public struct Flight: Codable, Equatable, Sendable {
    public let airline: String
    public let number: String?

    public init(airline: String, number: String?) {
        self.airline = airline
        self.number = number
    }
}

/// A page that airline Wi-Fi answers with flight data. Some of these also answer from the ground,
/// so only a flight number, a route or an altitude counts. FlightDetector.kt asks the same pages.
public struct FlightPage: Sendable {
    public let url: URL
    let parse: @Sendable ([String: Any]) -> Flight?

    public static let all = [
        FlightPage("https://getconnected.southwestwifi.com/current.json") {
            flight("Southwest", $0, number: ["flightNumber", "flight_number", "fltNum"],
                   from: ["orig", "origin"], to: ["dest", "destination"], altitude: ["altVal", "altitude"])
        },
        FlightPage("https://wifi.delta.com/api/flight-data") { flight("Delta", $0) },
        FlightPage("https://www.unitedwifi.com/portal/r/getAllSessionData") {
            flight("United", $0["flifo"] as? [String: Any] ?? $0,
                   from: ["originAirportCode"], to: ["destinationAirportCode"], altitude: ["altitudeFt", "altitude"])
        },
        FlightPage("https://www.aainflight.com/api/v1/connectivity/viasat/flight") { flight("American", $0) },
        FlightPage("https://wifi.inflightinternet.com/abp/v2/statusTray") {
            guard let info = ($0["Response"] as? [String: Any] ?? $0)["flightInfo"] as? [String: Any] else { return nil }
            let airlines = ["AS": "Alaska", "DL": "Delta", "AA": "American", "AC": "Air Canada"]
            let airline = text(info, ["airlineCode"]).map { airlines[$0.uppercased()] ?? $0 }
            return flight(airline ?? "plane", info, number: ["flightNumberInfo"],
                          from: ["departureAirportCode"], to: ["destinationAirportCode"])
        },
    ]

    private init(_ url: String, parse: @escaping @Sendable ([String: Any]) -> Flight?) {
        self.url = URL(string: url)!
        self.parse = parse
    }

    public func flight(in body: Data) -> Flight? {
        (try? JSONSerialization.jsonObject(with: body) as? [String: Any]).flatMap(parse)
    }

    private static func flight(
        _ airline: String, _ json: [String: Any], number: [String] = ["flightNumber"],
        from: [String] = ["origin"], to: [String] = ["destination"], altitude: [String] = ["altitude"]
    ) -> Flight? {
        let number = text(json, number)
        let hasRoute = text(json, from) != nil && text(json, to) != nil
        let height = text(json, altitude).flatMap { Double($0.replacingOccurrences(of: ",", with: "")) } ?? 0
        guard number != nil || hasRoute || height > 0 else { return nil }
        return Flight(airline: airline, number: number)
    }

    /// The first of `keys` that holds a word or a number.
    private static func text(_ json: [String: Any], _ keys: [String]) -> String? {
        keys.lazy.compactMap { key -> String? in
            guard let value = json[key], !(value is NSNull) else { return nil }
            let text = "\(value)".trimmingCharacters(in: .whitespaces)
            return text.isEmpty ? nil : text
        }.first
    }
}

/// The last time SkyMux offered to turn on, so one flight gets one offer.
public struct FlightOffer: Codable, Equatable, Sendable {
    /// Longer than any flight, and shorter than the wait for the same flight number tomorrow.
    static let sameFlightFor: TimeInterval = 19 * 3600

    public let flight: Flight
    public let made: Date

    public init(flight: Flight, made: Date) {
        self.flight = flight
        self.made = made
    }

    /// An unknown number counts as the same flight, so a gap in the data never repeats the offer.
    public func covers(_ other: Flight, now: Date) -> Bool {
        guard now.timeIntervalSince(made) < Self.sameFlightFor, flight.airline == other.airline else { return false }
        return flight.number == nil || other.number == nil || flight.number == other.number
    }
}
