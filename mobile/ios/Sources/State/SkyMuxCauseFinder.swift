// Only the app itself links the engine for this. Tests and simulator screenshots go without.
#if canImport(SkyMuxFFI) && canImport(UIKit)
import Network
import SkyMuxFFI
import SkyMuxNameServers
import UIKit

/// Runs `skymux_fix` in the app. It looks at the real network even while SkyMux is on, because the
/// tunnel only sets a proxy, which the engine's own connections don't use.
final class SkyMuxCauseFinder: SkyMuxCauseFinding {
    /// One check at a time: a stopped one ends before the next begins.
    private let queue = DispatchQueue(label: "dev.skymux.checkup", qos: .userInitiated)
    private var current: Run?

    func find(
        config: [String: Any]?,
        onStep: @escaping (Int) -> Void,
        completion: @escaping (SkyMuxCheckupAnswer) -> Void
    ) {
        current?.isStopped = true
        let run = Run()
        current = run
        UIApplication.shared.isIdleTimerDisabled = true
        let finish = { [weak self] (answer: SkyMuxCheckupAnswer) in
            if self?.current === run {
                self?.current = nil
                UIApplication.shared.isIdleTimerDisabled = false
            }
            completion(answer)
        }
        SkyMuxNetworkFacts.read { [queue] facts in
            SkyMuxRouterAccess.ask(for: facts.router, isStopped: { run.isStopped }) { isAllowed in
                let isHidden = facts.router != nil && !isAllowed
                var options: [String: Any] = ["name_servers": facts.nameServers]
                if isAllowed, let router = facts.router { options["router"] = router }
                if let config = config { options["config"] = config }
                guard !run.isStopped, let data = try? JSONSerialization.data(withJSONObject: options) else {
                    return finish(SkyMuxCheckupAnswer(json: nil))
                }
                queue.async {
                    let json = Self.check(String(decoding: data, as: UTF8.self), run, facts.interface, onStep)
                    DispatchQueue.main.async {
                        finish(SkyMuxCheckupAnswer(json: json, isRouterHidden: isHidden))
                    }
                }
            }
        }
    }

    func stop() {
        current?.isStopped = true
    }

    private static func check(
        _ options: String, _ run: Run, _ interface: String?, _ onStep: @escaping (Int) -> Void
    ) -> Data? {
        var traffic = SkyMuxTraffic(interface: interface)
        let timer = DispatchSource.makeTimerSource(queue: .main)
        timer.schedule(deadline: .now(), repeating: .milliseconds(200))
        timer.setEventHandler {
            if run.isStopped { skymux_fix_stop() }
            if let total = traffic.read() { skymux_fix_traffic(total.received, total.sent) }
            let step = Int(skymux_fix_step())
            if step > 0 { onStep(step) }
        }
        timer.resume()
        defer { timer.cancel() }
        guard let answer = skymux_fix(options) else { return nil }
        defer { skymux_free_string(answer) }
        return Data(String(cString: answer).utf8)
    }

    /// Used on the main queue only.
    private final class Run {
        var isStopped = false
    }
}

/// What iOS tells about the network in use.
private struct SkyMuxNetworkFacts {
    /// IPv4, and only on Wi‑Fi: a mobile network has no router to talk to.
    var router: String?
    var interface: String?
    var nameServers: [String]

    /// Completes on the main queue.
    static func read(completion: @escaping (SkyMuxNetworkFacts) -> Void) {
        let monitor = NWPathMonitor()
        var isDone = false
        monitor.pathUpdateHandler = { path in
            guard !isDone else { return }
            isDone = true
            monitor.cancel()
            let routers = path.gateways.compactMap { gateway -> String? in
                guard case .hostPort(.ipv4(let address), _) = gateway else { return nil }
                return address.rawValue.map(String.init).joined(separator: ".")
            }
            completion(SkyMuxNetworkFacts(
                router: path.usesInterfaceType(.wifi) ? routers.first : nil,
                interface: path.availableInterfaces.first { $0.type != .other }?.name,
                nameServers: nameServers()
            ))
        }
        monitor.start(queue: .main)
    }

    private static func nameServers() -> [String] {
        (Int32(0)..<3).compactMap { index -> String? in
            var text = [CChar](repeating: 0, count: Int(NI_MAXHOST))
            guard skymux_name_server(index, &text, socklen_t(NI_MAXHOST)) != 0 else { return nil }
            let address = String(cString: text)
            // The engine can't use an address that holds only on one interface, such as fe80::1%en0.
            return address.contains("%") ? nil : address
        }
    }
}

/// iOS asks the person before an app may talk to the router. Ask before measuring, or the question
/// would end up in the measurement.
private enum SkyMuxRouterAccess {
    /// Completes on the main queue, with false when there is no router or no permission.
    static func ask(for router: String?, isStopped: @escaping () -> Bool, completion: @escaping (Bool) -> Void) {
        guard let router = router else { return completion(false) }
        // Connecting is enough for the question. Port 9 discards whatever arrives, and nothing is sent.
        let connection = NWConnection(host: NWEndpoint.Host(router), port: 9, using: .udp)
        connection.start(queue: .main)
        wait(for: connection, quietSeconds: 0, isStopped: isStopped) { isAllowed in
            connection.cancel()
            completion(isAllowed)
        }
    }

    /// The app is inactive while the question shows, so only the time without it counts.
    private static func wait(
        for connection: NWConnection, quietSeconds: Double, isStopped: @escaping () -> Bool,
        completion: @escaping (Bool) -> Void
    ) {
        if case .ready = connection.state { return completion(true) }
        if isStopped() || quietSeconds > 2 { return completion(false) }
        let interval = 0.1
        DispatchQueue.main.asyncAfter(deadline: .now() + interval) {
            let isActive = UIApplication.shared.applicationState == .active
            wait(
                for: connection, quietSeconds: isActive ? quietSeconds + interval : 0,
                isStopped: isStopped, completion: completion
            )
        }
    }
}

/// Counts the bytes that this iPhone moved over one interface. iOS keeps 32 bits, which wrap.
private struct SkyMuxTraffic {
    let interface: String?
    private var last: (received: UInt32, sent: UInt32)?
    private var total: (received: UInt64, sent: UInt64) = (0, 0)

    init(interface: String?) {
        self.interface = interface
    }

    mutating func read() -> (received: UInt64, sent: UInt64)? {
        guard let now = counters() else { return nil }
        if let last = last {
            total.received += UInt64(now.received &- last.received)
            total.sent += UInt64(now.sent &- last.sent)
        }
        last = now
        return total
    }

    private func counters() -> (received: UInt32, sent: UInt32)? {
        var list: UnsafeMutablePointer<ifaddrs>?
        guard let interface = interface, getifaddrs(&list) == 0 else { return nil }
        defer { freeifaddrs(list) }
        var next = list
        while let entry = next?.pointee {
            next = entry.ifa_next
            guard entry.ifa_addr?.pointee.sa_family == UInt8(AF_LINK),
                  String(cString: entry.ifa_name) == interface,
                  let data = entry.ifa_data?.assumingMemoryBound(to: if_data.self).pointee else { continue }
            return (data.ifi_ibytes, data.ifi_obytes)
        }
        return nil
    }
}
#endif
