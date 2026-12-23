import Foundation
import SkyMuxKit
import UserNotifications

/// Asks airline Wi-Fi which flight this is, and tells the person that SkyMux can help.
enum FlightFinder {
    /// Nil on every other network, within a few seconds.
    static func find() async -> Flight? {
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = 4
        config.timeoutIntervalForResource = 4
        config.connectionProxyDictionary = [:]
        let session = URLSession(configuration: config, delegate: RedirectRefuser(), delegateQueue: nil)
        defer { session.invalidateAndCancel() }
        return await withTaskGroup(of: Flight?.self) { group in
            for page in FlightPage.all {
                group.addTask {
                    guard let (body, response) = try? await session.data(from: page.url),
                          (response as? HTTPURLResponse)?.statusCode == 200 else { return nil }
                    return page.flight(in: body)
                }
            }
            for await case let flight? in group {
                group.cancelAll()
                return flight
            }
            return nil
        }
    }

    /// Notifications only exist inside an app, and tests run outside one.
    private static var center: UNUserNotificationCenter? {
        Bundle.main.bundleURL.pathExtension == "app" ? .current() : nil
    }

    static func answerClicks(with delegate: UNUserNotificationCenterDelegate) { center?.delegate = delegate }

    /// macOS asks the person once and remembers the answer.
    static func askToNotify() { center?.requestAuthorization(options: [.alert]) { _, _ in } }

    static func notify(title: String) {
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = "Click to turn SkyMux on."
        center?.add(UNNotificationRequest(identifier: "flight", content: content, trigger: nil))
    }

    static func clearNotification() { center?.removeDeliveredNotifications(withIdentifiers: ["flight"]) }
}
