import Foundation
#if canImport(Glibc)
import Glibc
#else
import Darwin
#endif

/// The local ports the helper listens on.
public struct HelperPorts: Equatable, Sendable {
    public var socks: UInt16 = 1080
    public var http: UInt16 = 8080
    public var control: UInt16 = 19840

    public init() {}

    /// Port 8080 is a favourite of development servers, so step aside when one is taken.
    public static func firstFree(isFree: (UInt16) -> Bool = Self.isFree) -> HelperPorts {
        func pick(_ preferred: UInt16, _ alternatives: ClosedRange<UInt16>) -> UInt16 {
            isFree(preferred) ? preferred : alternatives.first(where: isFree) ?? preferred
        }
        var ports = HelperPorts()
        ports.socks = pick(1080, 11080...11089)
        ports.http = pick(8080, 18080...18089)
        ports.control = pick(19840, 19841...19849)
        return ports
    }

    public static func isFree(_ port: UInt16) -> Bool {
        #if canImport(Glibc)
        let fd = socket(AF_INET, Int32(SOCK_STREAM.rawValue), 0)
        #else
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        #endif
        guard fd >= 0 else { return false }
        defer { close(fd) }
        var reuse: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &reuse, socklen_t(MemoryLayout<Int32>.size))
        var address = sockaddr_in()
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = port.bigEndian
        address.sin_addr.s_addr = inet_addr("127.0.0.1")
        return withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) == 0
            }
        }
    }

    public var statusURL: URL { url("/status") }
    public var reportURL: URL { url("/diagnostics/bundle") }
    public var pacURL: URL { url("/proxy.pac") }

    private func url(_ path: String) -> URL { URL(string: "http://127.0.0.1:\(control)\(path)")! }
}

public enum HelperLaunch {
    static let boostConnections = 8

    /// `server` is nil without Boost. The secret goes in the environment, never here,
    /// because other apps can read a process's arguments.
    public static func arguments(
        server: String?, ports: HelperPorts, fastNames: Bool = false, alwaysRelay: Bool = false
    ) -> [String] {
        var mode = ["connect"]
        if let server {
            mode += ["--relay", server, "--carriers", "\(boostConnections)"]
            // Without this, an open page hangs while the server is away. Whoever wants sites to see only
            // the server's address turned that down.
            mode.append(alwaysRelay ? "--always-relay" : "--direct-when-down")
        } else {
            mode.append(fastNames ? "--fast-names" : "--direct")
        }
        return mode + [
            "--socks-listen", "127.0.0.1:\(ports.socks)",
            "--http-listen", "127.0.0.1:\(ports.http)",
            "--control-listen", "127.0.0.1:\(ports.control)",
        ]
    }

    /// The signal in dBm, frequency, or rich radio JSON tell a weak signal from crowded Wi-Fi.
    public static func fixArguments(
        server: String?,
        signal: Int? = nil,
        megahertz: Int? = nil,
        radioJson: String? = nil
    ) -> [String] {
        var arguments = ["fix", "--json"]
        if let radioJson {
            arguments.append("--radio-json=\(radioJson)")
        } else {
            if let signal { arguments.append("--signal-dbm=\(signal)") }
            if let megahertz { arguments.append("--frequency-mhz=\(megahertz)") }
        }
        return arguments + (server.map { ["--relay", $0] } ?? [])
    }

    /// The last step that `skymux fix` announced in `output`, such as "Downloading…".
    public static func step(in output: String) -> String? {
        output.split(whereSeparator: \.isNewline)
            .last { $0.hasPrefix("  ") && $0.hasSuffix("…") }
            .map { $0.trimmingCharacters(in: .whitespaces).replacingOccurrences(of: "Wi-Fi", with: wifi) }
    }

    /// What `skymux share` says about sharing, or nil if it says neither.
    public static func sharing(in output: String) -> Bool? {
        if output.hasPrefix("Sharing is on.") { return true }
        if output.hasPrefix("Sharing is off.") { return false }
        return nil
    }
}
