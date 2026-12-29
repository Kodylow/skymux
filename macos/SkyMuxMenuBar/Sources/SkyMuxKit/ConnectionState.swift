import Foundation

/// "Wi-Fi" with a non-breaking hyphen, so it never splits across two lines.
public let wifi = "Wi\u{2011}Fi"

/// The states every SkyMux app shares. Words and order come from the design system.
public enum ConnectionState: Equatable, Sendable {
    case off
    case signIn
    case noInternet
    case failed(Failure)
    case connecting
    case reconnecting
    case slow
    case on
    case boost
    /// Boost is chosen but its server doesn't answer, so the Mac is back on plain Wi-Fi meanwhile.
    case boostAway

    public var title: String {
        switch self {
        case .off: return "Off"
        case .signIn: return "Sign in to the \(wifi) first"
        case .noInternet: return "No internet"
        case .failed: return "Couldn't connect"
        case .connecting: return "Connecting…"
        case .reconnecting: return "Reconnecting…"
        case .slow: return "On, but \(wifi) is slow"
        case .on: return "On"
        case .boost: return "On with Boost"
        case .boostAway: return "On, without Boost"
        }
    }

    /// Nothing where the title says it all.
    public var sentence: String? {
        switch self {
        case .off, .connecting, .on, .boost: return nil
        case .signIn: return "Open the airline's page, then come back."
        case .noInternet: return "SkyMux will continue when \(wifi) is back."
        case .failed(let failure): return failure.sentence
        case .reconnecting: return "The connection dropped. No need to do anything."
        case .slow: return "Boost may help."
        case .boostAway: return "Boost can't be reached. It will come back by itself."
        }
    }

    /// Whether the main switch shows as on. It follows what the person asked for.
    public var isSwitchOn: Bool {
        switch self {
        case .off, .failed: return false
        default: return true
        }
    }

    public var isWaiting: Bool { self == .connecting || self == .reconnecting }

    /// SkyMux carries the Mac's traffic right now. The switch has its colour only then.
    public var isLive: Bool {
        switch self {
        case .on, .boost, .slow, .boostAway: return true
        case .off, .signIn, .noInternet, .failed, .connecting, .reconnecting: return false
        }
    }

    public var tone: Tone {
        switch self {
        case .off, .connecting, .on, .boost: return .quiet
        case .signIn, .noInternet, .reconnecting, .slow, .boostAway: return .caution
        case .failed: return .danger
        }
    }

    public var menuBarMark: MenuBarMark {
        switch self {
        case .off: return .outline
        case .connecting, .reconnecting: return .faded
        case .on, .boost, .slow, .boostAway: return .filled
        case .signIn, .noInternet, .failed: return .attention
        }
    }

    /// Read by VoiceOver on the menu bar icon and announced when the state changes.
    public var spoken: String { "SkyMux: " + [title, sentence].compactMap { $0 }.joined(separator: ". ") }
}

public enum Tone: Sendable { case quiet, caution, danger }

/// The menu bar draws one mark in four shapes, because macOS removes its colour.
public enum MenuBarMark: CaseIterable, Sendable { case outline, faded, filled, attention }

public enum Failure: Equatable, Sendable {
    case noConnection
    case helperMissing
    case networkSettingsLocked
    case networkSettingsFailed

    public var sentence: String {
        switch self {
        case .noConnection:
            return "Check the \(wifi), then try again."
        case .helperMissing:
            return "Part of SkyMux is missing. Download the app again."
        case .networkSettingsLocked:
            return "Your Mac needs an administrator to change network settings."
        case .networkSettingsFailed:
            return "SkyMux couldn't change your Mac's network settings. Try again."
        }
    }

    /// Classifies what `skymux macos-proxy on` printed.
    public static func fromProxyError(_ text: String) -> Failure {
        let text = text.lowercased()
        let needsAdmin = ["admin privileges", "administrator", "run as root", "not permitted"]
        return needsAdmin.contains(where: text.contains)
            ? .networkSettingsLocked : .networkSettingsFailed
    }
}
