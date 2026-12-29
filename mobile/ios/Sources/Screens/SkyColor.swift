#if canImport(SwiftUI)
// The colors of docs/design-system.md. A test keeps every app and page on the same ones.
import SwiftUI
#if canImport(UIKit)
import UIKit
#elseif canImport(AppKit)
import AppKit
#endif

enum SkyColor {
    /// Page and window background.
    static let bg = make(0xFAF6EB, 0x102742)
    /// Cards, rows and input fields.
    static let surface = make(0xFFFDF7, 0x183655)
    /// Quiet buttons and pressed rows.
    static let surface2 = make(0xF0E8D6, 0x24496F)
    /// Titles, text, icons and text buttons.
    static let ink = make(0x102742, 0xFAF6EB)
    /// Supporting text. Never the only place a fact appears.
    static let inkMuted = make(0x3D4E66, 0xC9D8E6)
    /// Decorative dividers only.
    static let line = make(0xE3D9C3, 0x2B4C6F)
    /// Edges that must be seen: inputs, a switch that isn't live.
    static let controlLine = make(0x647187, 0x8FA4BE)
    /// The one main button of a screen, and nothing else.
    static let action = make(0xEF5429, 0xEF5429)
    /// Text and icons on `action`.
    static let onAction = make(0x08192C, 0x08192C)
    /// SkyMux works: a live switch, a measured gain.
    static let live = make(0x0B7268, 0x2DD4BF)
    /// The thumb of a switch.
    static let onLive = make(0xFFFFFF, 0x102742)
    /// Slow, reconnecting, or something the passenger must do.
    static let caution = make(0x8A5200, 0xFBBF24)
    /// Background of a caution message.
    static let cautionSoft = make(0xFFF1D9, 0x4A3A16)
    /// A failure, or a destructive action's label.
    static let danger = make(0xB3261E, 0xFFB4AB)
    /// Background of a failure message.
    static let dangerSoft = make(0xFCE8E6, 0x4B262C)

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
