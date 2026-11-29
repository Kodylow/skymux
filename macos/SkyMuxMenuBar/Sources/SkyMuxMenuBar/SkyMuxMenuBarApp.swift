import SwiftUI
import Foundation

struct PoolStatus: Decodable {
    let live_carriers: Int
    let target_carriers: Int
    let avg_rtt_ms: Double
    let total_streams_opened: Int
    let blackhole_evictions: Int
    let hedged_failovers: Int
}

@MainActor
final class SkyMuxController: ObservableObject {
    @Published var running = false
    @Published var proxyEnabled = false
    @Published var status: PoolStatus?
    @Published var lastError: String?

    @AppStorage("relayAddr") var relayAddr = "relay.example.com:443"
    @AppStorage("serverName") var serverName = "relay.example.com"
    @AppStorage("pkiDir") var pkiDir = NSHomeDirectory() + "/.config/skymux/pki"
    @AppStorage("skymuxBin") var skymuxBin = "/usr/local/bin/skymux"

    private var daemon: Process?
    private var timer: Timer?

    init() {
        timer = Timer.scheduledTimer(withTimeInterval: 1.5, repeats: true) { [weak self] _ in
            Task { @MainActor in
                await self?.pollStatus()
            }
        }
    }

    func toggleAccelerator() {
        if running {
            stop()
        } else {
            start()
        }
    }

    func start() {
        lastError = nil
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: skymuxBin)
        proc.arguments = [
            "client",
            "--relay", relayAddr,
            "--server-name", serverName,
            "--ca-cert", pkiDir + "/ca.crt",
            "--cert", pkiDir + "/client.crt",
            "--key", pkiDir + "/client.key",
            "--carriers", "12",
            "--socks-listen", "127.0.0.1:1080",
            "--http-listen", "127.0.0.1:8080",
            "--control-listen", "127.0.0.1:19840",
        ]
        do {
            try proc.run()
            daemon = proc
            running = true
            runProxyCommand("on")
            proxyEnabled = true
        } catch {
            lastError = "Failed to start skymux: \(error.localizedDescription)"
        }
    }

    func stop() {
        runProxyCommand("off")
        proxyEnabled = false
        daemon?.terminate()
        daemon = nil
        running = false
        status = nil
    }

    /// Transactional repair: restores the pre-SkyMux macOS proxy snapshot even after a crash or Wi-Fi switch.
    func repairProxy() {
        runProxyCommand("off")
        proxyEnabled = false
    }

    private func runProxyCommand(_ mode: String) {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: skymuxBin)
        p.arguments = ["macos-proxy", mode]
        do {
            try p.run()
            p.waitUntilExit()
            if p.terminationStatus != 0 {
                lastError = "macos-proxy \(mode) exited with \(p.terminationStatus)"
            }
        } catch {
            lastError = "macos-proxy \(mode) failed: \(error.localizedDescription)"
        }
    }

    private func pollStatus() async {
        guard running, let url = URL(string: "http://127.0.0.1:19840/status") else { return }
        do {
            let (data, _) = try await URLSession.shared.data(from: url)
            status = try JSONDecoder().decode(PoolStatus.self, from: data)
        } catch {
            // Daemon may still be warming up
        }
    }
}

@main
struct SkyMuxMenuBarApp: App {
    @StateObject private var ctrl = SkyMuxController()

    var body: some Scene {
        MenuBarExtra {
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Circle()
                        .fill(ctrl.running ? Color.green : Color.secondary)
                        .frame(width: 8, height: 8)
                    Text(ctrl.running ? "SkyMux Active" : "SkyMux Idle")
                        .font(.headline)
                }

                if let s = ctrl.status {
                    Divider()
                    LabeledContent("Carriers", value: "\(s.live_carriers) / \(s.target_carriers)")
                    LabeledContent("Carrier RTT", value: String(format: "%.0f ms", s.avg_rtt_ms))
                    LabeledContent("Streams", value: "\(s.total_streams_opened)")
                    LabeledContent("Blackholes Evicted", value: "\(s.blackhole_evictions)")
                    LabeledContent("Hedged Failovers", value: "\(s.hedged_failovers)")
                }

                if let err = ctrl.lastError {
                    Text(err)
                        .font(.caption)
                        .foregroundStyle(.red)
                }

                Divider()
                Button(ctrl.running ? "Stop & Restore Proxy" : "Connect SkyMux") {
                    ctrl.toggleAccelerator()
                }
                .keyboardShortcut("s")

                Button("Repair macOS Proxy Snapshot") {
                    ctrl.repairProxy()
                }

                Divider()
                Button("Quit SkyMux") {
                    ctrl.stop()
                    NSApplication.shared.terminate(nil)
                }
                .keyboardShortcut("q")
            }
            .padding(12)
            .frame(width: 260)
        } label: {
            Label("SkyMux", systemImage: ctrl.running ? "airplane.circle.fill" : "airplane")
        }
        .menuBarExtraStyle(.window)
    }
}
