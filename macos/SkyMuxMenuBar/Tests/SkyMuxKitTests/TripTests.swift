import Foundation
import SkyMuxKit
import XCTest

final class TripTests: XCTestCase {
    private let start = Date(timeIntervalSince1970: 1_800_000_000)
    private func after(_ minutes: Double) -> Date { start.addingTimeInterval(minutes * 60) }
    private func status(replaced: Int) -> HelperStatus { HelperStatus(live: 1, target: 1, replaced: replaced) }

    func testAddsUpEveryHelperOfOneTrip() {
        var meter = TripMeter()
        meter.helperReported(status(replaced: 3), isWorking: true, now: start)
        meter.helperReported(status(replaced: 9), isWorking: true, now: after(60))
        // Switching Boost starts another helper, which counts from zero.
        meter.helperReported(status(replaced: 0), isWorking: false, now: after(61))
        meter.helperReported(status(replaced: 5), isWorking: true, now: after(120))
        let trip = meter.finish(now: after(130))
        XCTAssertEqual(trip, Trip(minutes: 130, stuckReplaced: 14, ended: after(130)))
        XCTAssertNil(meter.finish(now: after(131)))
    }

    func testAShortTryOrATripThatNeverWorkedSaysNothing() {
        var meter = TripMeter()
        meter.helperReported(status(replaced: 0), isWorking: true, now: start)
        XCTAssertNil(meter.finish(now: after(9)))
        meter.helperReported(status(replaced: 0), isWorking: false, now: start)
        XCTAssertNil(meter.finish(now: after(60)))
    }

    func testSummaryLeavesOutWhatIsZeroAndGoesAwayAfterADay() {
        func line(_ minutes: Int, _ replaced: Int, hoursLater: Double = 1) -> String? {
            Trip(minutes: minutes, stuckReplaced: replaced, ended: start).summary(now: after(hoursLater * 60))
        }
        XCTAssertEqual(line(130, 14), "Last time on: 2 hr 10 min · 14 stuck connections replaced")
        XCTAssertEqual(line(120, 1), "Last time on: 2 hr · 1 stuck connection replaced")
        XCTAssertEqual(line(12, 0), "Last time on: 12 min")
        XCTAssertNil(line(12, 0, hoursLater: 25))
    }
}
