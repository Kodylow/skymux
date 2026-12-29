import AppKit
import SkyMuxKit
import SwiftUI

/// The SkyMux wing, from the same 32-point outline as every other SkyMux icon.
enum WingMark {
    private static let points: [(CGFloat, CGFloat)] = [
        (1, 5), (31, 3), (17, 30), (15, 17), (5, 19), (11, 14),
    ]

    static func path(in rect: CGRect) -> Path {
        let scale = min(rect.width, rect.height) / 32
        var path = Path()
        path.addLines(points.map {
            CGPoint(x: rect.minX + $0.0 * scale, y: rect.minY + $0.1 * scale)
        })
        path.closeSubpath()
        return path
    }

    /// A template image: macOS picks the colour to suit the menu bar.
    static func menuBarImage(_ mark: MenuBarMark) -> NSImage {
        let image = NSImage(size: NSSize(width: 18, height: 18), flipped: true) { rect in
            guard let context = NSGraphicsContext.current?.cgContext else { return false }
            // Room for the outline, which is drawn on both sides of the path.
            let wing = path(in: rect.insetBy(dx: 1, dy: 1)).cgPath
            context.setLineJoin(.round)
            context.addPath(wing)
            switch mark {
            case .outline:
                context.setLineWidth(1.4)
                context.strokePath()
            case .faded:
                context.setAlpha(0.45)
                context.fillPath()
            case .filled:
                context.fillPath()
            case .attention:
                context.setLineWidth(1.4)
                context.strokePath()
                // Clear a ring so the dot stands apart from the wing.
                let dot = CGRect(x: 11.5, y: 11.5, width: 6, height: 6)
                context.setBlendMode(.clear)
                context.fillEllipse(in: dot.insetBy(dx: -1.2, dy: -1.2))
                context.setBlendMode(.normal)
                context.fillEllipse(in: dot)
            }
            return true
        }
        image.isTemplate = true
        return image
    }
}

struct WingShape: Shape {
    func path(in rect: CGRect) -> Path { WingMark.path(in: rect) }
}

extension Tone {
    var color: Color {
        switch self {
        case .quiet: return SkyColor.ink
        case .caution: return SkyColor.caution
        case .danger: return SkyColor.danger
        }
    }

    var background: Color {
        switch self {
        case .quiet: return SkyColor.surface2
        case .caution: return SkyColor.cautionSoft
        case .danger: return SkyColor.dangerSoft
        }
    }
}

extension ConnectionState {
    /// Drawn on the switch's thumb, so that nothing below it moves.
    var symbol: String? {
        switch self {
        case .off, .connecting, .on: return nil
        case .boost: return "bolt"
        case .noInternet: return "wifi.slash"
        case .signIn, .reconnecting, .slow, .boostAway: return "wifi.exclamationmark"
        case .failed: return "exclamationmark.triangle"
        }
    }
}

/// The one large switch. The thumb is where the person put it. The track has its colour only while
/// SkyMux works. VoiceOver sees an ordinary switch named "SkyMux".
struct MainSwitch: View {
    let state: ConnectionState
    let action: () -> Void

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var isOn: Bool { state.isSwitchOn }

    var body: some View {
        Button(action: action) {
            Capsule()
                .fill(state.isLive ? SkyColor.live : SkyColor.controlLine)
                .overlay(alignment: isOn ? .trailing : .leading) { thumb.padding(8) }
                .frame(width: 128, height: 64)
                .contentShape(Capsule())
                .contentShape(.focusEffect, Capsule())
        }
        .buttonStyle(.plain)
        .animation(reduceMotion ? nil : .spring(response: 0.25, dampingFraction: 0.9), value: isOn)
        .animation(reduceMotion ? nil : .easeOut(duration: 0.2), value: state.isLive)
        .accessibilityRepresentation {
            Toggle("SkyMux", isOn: Binding(get: { isOn }, set: { _ in action() }))
        }
    }

    private var thumb: some View {
        Circle()
            .fill(SkyColor.onLive)
            .frame(width: 48, height: 48)
            .overlay {
                if let symbol = state.symbol {
                    Image(systemName: symbol)
                        .font(.system(size: 20, weight: .semibold))
                        .foregroundStyle(state == .boost ? SkyColor.live : state.tone.color)
                }
            }
    }
}

/// A button gives a little under the pointer, unless the person asked for less motion.
private struct Press: ViewModifier {
    let isPressed: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func body(content: Content) -> some View {
        content
            .scaleEffect(isPressed && !reduceMotion ? 0.97 : 1)
            .animation(.easeOut(duration: 0.15), value: isPressed)
    }
}

struct MainButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.body.weight(.semibold))
            .foregroundStyle(SkyColor.onAction)
            .frame(maxWidth: .infinity, minHeight: 32)
            .background(SkyColor.action, in: RoundedRectangle(cornerRadius: 8))
            .opacity(configuration.isPressed ? 0.8 : 1)
            .modifier(Press(isPressed: configuration.isPressed))
            .contentShape(RoundedRectangle(cornerRadius: 8))
            .contentShape(.focusEffect, RoundedRectangle(cornerRadius: 8))
    }
}

struct QuietButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.body.weight(.semibold))
            .frame(maxWidth: .infinity, minHeight: 32)
            .background(SkyColor.surface2, in: RoundedRectangle(cornerRadius: 8))
            .opacity(configuration.isPressed ? 0.8 : 1)
            .modifier(Press(isPressed: configuration.isPressed))
            .contentShape(RoundedRectangle(cornerRadius: 8))
            .contentShape(.focusEffect, RoundedRectangle(cornerRadius: 8))
    }
}

struct TextButtonStyle: ButtonStyle {
    var color = SkyColor.ink

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.body.weight(.semibold))
            .foregroundStyle(color)
            .opacity(configuration.isPressed ? 0.6 : 1)
            .frame(minHeight: 32)
            .contentShape(Rectangle())
    }
}

private struct RowButtonStyle: ButtonStyle {
    let isHovering: Bool

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .background(configuration.isPressed || isHovering ? SkyColor.surface2 : SkyColor.surface)
            .contentShape(Rectangle())
            .contentShape(.focusEffect, RoundedRectangle(cornerRadius: 8))
    }
}

/// Rows that belong together, on one card with a line between them.
struct Rows<Content: View>: View {
    @ViewBuilder let content: Content

    var body: some View {
        VStack(spacing: 1) { content }
            .background(SkyColor.line)
            .clipShape(RoundedRectangle(cornerRadius: 12))
    }
}

/// A row that opens something. The whole width is clickable.
struct RowButton<Trailing: View>: View {
    var icon: String?
    let title: String
    var detail: String?
    let action: () -> Void
    @ViewBuilder let trailing: Trailing
    @State private var isHovering = false

    var body: some View {
        Button(action: action) {
            HStack(spacing: 12) {
                RowLabel(icon: icon, title: title, detail: detail)
                Spacer(minLength: 8)
                trailing
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .frame(minHeight: 40)
        }
        .buttonStyle(RowButtonStyle(isHovering: isHovering))
        .onHover { isHovering = $0 }
        .accessibilityElement(children: .combine)
    }
}

struct RowLabel: View {
    var icon: String?
    let title: String
    var detail: String?

    var body: some View {
        HStack(spacing: 12) {
            if let icon {
                Image(systemName: icon).frame(width: 24).accessibilityHidden(true)
            }
            VStack(alignment: .leading, spacing: 4) {
                Text(title)
                if let detail {
                    Text(detail).font(.callout).foregroundStyle(SkyColor.inkMuted)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
    }
}

/// Says that a row opens another page, or another app.
struct Arrow: View {
    var leavesApp = false

    var body: some View {
        Image(systemName: leavesApp ? "arrow.up.right" : "chevron.right").foregroundStyle(SkyColor.inkMuted).accessibilityHidden(true)
    }
}

/// What a person decides on, and a button that shows the rest. Pointing at the button says it too.
struct Note: View {
    let text: String
    /// The name of the setting, for VoiceOver.
    let about: String
    let more: String
    @State private var isOpen = false

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .top, spacing: 8) {
                Text(text).fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 0)
                Button { isOpen.toggle() } label: {
                    Image(systemName: "info.circle")
                        .frame(width: 32, height: 32)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .padding(.vertical, -8)
                .accessibilityLabel("About “\(about)”")
                .accessibilityValue(isOpen ? "Open" : "Closed")
                .help(more)
            }
            if isOpen {
                Text(more).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
            }
        }
        .font(.callout)
        .foregroundStyle(SkyColor.inkMuted)
    }
}

/// One sentence and at most two choices, on the soft colour of its tone.
struct MessageView<Actions: View>: View {
    let text: String
    let tone: Tone
    @ViewBuilder let actions: Actions

    private var icon: String {
        switch tone {
        case .quiet: return "info.circle"
        case .caution: return "exclamationmark.circle"
        case .danger: return "exclamationmark.triangle"
        }
    }

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: icon).foregroundStyle(tone.color).accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 4) {
                Text(text).foregroundStyle(SkyColor.ink).fixedSize(horizontal: false, vertical: true)
                HStack(spacing: 16) { actions }
            }
            Spacer(minLength: 0)
        }
        .font(.callout)
        .padding(12)
        .background(tone.background, in: RoundedRectangle(cornerRadius: 12))
    }
}

/// A page below the main one. Escape goes back.
struct SubPage<Content: View>: View {
    let title: String
    let back: () -> Void
    @ViewBuilder let content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack(spacing: 4) {
                Button(action: back) {
                    Image(systemName: "chevron.left")
                        .frame(width: 32, height: 32)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .keyboardShortcut(.cancelAction)
                .accessibilityLabel("Back")
                Text(title).font(.title3.weight(.semibold)).accessibilityAddTraits(.isHeader)
            }
            .padding(.leading, -8)
            content
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

struct LabeledField: View {
    let label: String
    let prompt: String
    @Binding var text: String
    var isCode = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(label).font(.callout).accessibilityHidden(true)
            TextField(label, text: $text, prompt: Text(prompt))
                .textFieldStyle(.plain)
                .labelsHidden()
                .font(isCode ? .body.monospaced() : .body)
                .autocorrectionDisabled()
                .padding(.horizontal, 12)
                .frame(minHeight: 32)
                .background(SkyColor.surface, in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(SkyColor.controlLine))
        }
    }
}
