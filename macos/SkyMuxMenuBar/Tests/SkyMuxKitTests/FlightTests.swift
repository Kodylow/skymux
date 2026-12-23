import Foundation
import SkyMuxKit
import XCTest

final class FlightTests: XCTestCase {
    private func ask(_ host: String, _ json: String) -> Flight? {
        FlightPage.all.first { $0.url.host == host }?.flight(in: Data(json.utf8))
    }

    func testReadsEachAirline() {
        XCTAssertEqual(ask("getconnected.southwestwifi.com", #"{"flightNumber":"WN1234"}"#),
                       Flight(airline: "Southwest", number: "WN1234"))
        XCTAssertEqual(ask("wifi.delta.com", #"{"flightNumber":42}"#), Flight(airline: "Delta", number: "42"))
        XCTAssertEqual(ask("www.unitedwifi.com", #"{"flifo":{"altitudeFt":"35,000"}}"#),
                       Flight(airline: "United", number: nil))
        XCTAssertEqual(ask("www.aainflight.com", #"{"origin":"DFW","destination":"LAX"}"#),
                       Flight(airline: "American", number: nil))
        XCTAssertEqual(
            ask("wifi.inflightinternet.com", #"{"Response":{"flightInfo":{"airlineCode":"as","flightNumberInfo":"7"}}}"#),
            Flight(airline: "Alaska", number: "7")
        )
    }

    /// Some of these pages answer from the ground too.
    func testAnAnswerWithoutAFlightIsNotAFlight() {
        for json in ["{}", "[]", "<html>", #"{"flightNumber":null,"altitude":0}"#, #"{"origin":"DFW"}"#] {
            for page in FlightPage.all { XCTAssertNil(page.flight(in: Data(json.utf8)), "\(page.url) \(json)") }
        }
    }

    func testOneOfferCoversOneFlight() {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let offer = FlightOffer(flight: Flight(airline: "Delta", number: "42"), made: now)
        XCTAssertTrue(offer.covers(Flight(airline: "Delta", number: "42"), now: now.addingTimeInterval(3600)))
        XCTAssertTrue(offer.covers(Flight(airline: "Delta", number: nil), now: now.addingTimeInterval(3600)))
        XCTAssertFalse(offer.covers(Flight(airline: "Delta", number: "43"), now: now.addingTimeInterval(3600)))
        XCTAssertFalse(offer.covers(Flight(airline: "United", number: "42"), now: now))
        XCTAssertFalse(offer.covers(Flight(airline: "Delta", number: "42"), now: now.addingTimeInterval(23 * 3600)))
    }
}
