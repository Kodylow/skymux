#if canImport(SwiftUI)
// Generated from the SkyMux design tokens.
import SwiftUI
#if canImport(UIKit)
import UIKit
#elseif canImport(AppKit)
import AppKit
#endif

enum SkyColor {
    /// Page and window background.
    static let bg = make(0xF4F7FA, 0x090D16)
    /// Cards, sheets and rows.
    static let surface = make(0xFFFFFF, 0x111A2E)
    /// Quiet buttons, input fields, pressed rows.
    static let surface2 = make(0xE9EEF4, 0x1B2740)
    /// Titles and body text.
    static let ink = make(0x0F1B2D, 0xF8FAFC)
    /// Supporting text. Never the only place a fact appears.
    static let inkMuted = make(0x4B5B70, 0xA3B1C6)
    /// Decorative dividers and card edges only.
    static let line = make(0xD5DDE6, 0x24324B)
    /// Edges that must be seen: inputs, the off switch.
    static let controlLine = make(0x6F7F93, 0x7285A0)
    /// The one main action, links, and the switch when on.
    static let accent = make(0x0B7268, 0x2DD4BF)
    /// Text and icons on accent.
    static let onAccent = make(0xFFFFFF, 0x06231F)
    /// Background behind an accent icon or a selected choice.
    static let accentSoft = make(0xDDF3EF, 0x10312F)
    /// Slow, reconnecting, or something the passenger must do.
    static let caution = make(0x8A5200, 0xFBBF24)
    /// Background of a caution message.
    static let cautionSoft = make(0xFFF1D9, 0x33270F)
    /// A failure, or a destructive action's label.
    static let danger = make(0xB3261E, 0xFCA5A5)
    /// Background of a failure message.
    static let dangerSoft = make(0xFCE8E6, 0x3A1A1E)

    private static func make(_ light: UInt32, _ dark: UInt32) -> Color {
        #if canImport(UIKit)
        return Color(UIColor { $0.userInterfaceStyle == .dark ? UIColor(rgb: dark) : UIColor(rgb: light) })
        #else
        return Color(NSColor(name: nil) {
            $0.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua ? NSColor(rgb: dark) : NSColor(rgb: light)
        })
        #endif
    }
}

#if canImport(UIKit)
private typealias PlatformColor = UIColor
#else
private typealias PlatformColor = NSColor
#endif

private extension PlatformColor {
    convenience init(rgb: UInt32) {
        self.init(
            red: CGFloat((rgb >> 16) & 0xFF) / 255,
            green: CGFloat((rgb >> 8) & 0xFF) / 255,
            blue: CGFloat(rgb & 0xFF) / 255,
            alpha: 1
        )
    }
}
#endif
