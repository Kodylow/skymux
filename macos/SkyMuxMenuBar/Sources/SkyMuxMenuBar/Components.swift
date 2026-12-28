import AppKit
import SkyMuxKit
import SwiftUI

/// The SkyMux wing, from the same 24-point outline as the Android status icon.
enum WingMark {
    private static let points: [(CGFloat, CGFloat)] = [
        (12, 2.5), (20.5, 19.5), (13.8, 16.2), (12, 21), (10.2, 16.2), (3.5, 19.5),
    ]

    static func path(in rect: CGRect) -> Path {
        let scale = min(rect.width, rect.height) / 24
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
            let wing = path(in: rect).cgPath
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
                let dot = CGRect(x: 11.5, y: 0.5, width: 6, height: 6)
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
        case .quiet: return .secondary
        case .accent: return SkyColor.accent
        case .caution: return SkyColor.caution
        case .danger: return SkyColor.danger
        }
    }

    var background: Color {
        switch self {
        case .quiet, .accent: return SkyColor.accentSoft
        case .caution: return SkyColor.cautionSoft
        case .danger: return SkyColor.dangerSoft
        }
    }
}

/// The one large switch. VoiceOver sees an ordinary switch named "SkyMux".
struct MainSwitch: View {
    let isOn: Bool
    let isWaiting: Bool
    let action: () -> Void

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var isDim = false

    var body: some View {
        Button(action: action) {
            Capsule()
                .fill(isOn ? SkyColor.accent : SkyColor.controlLine)
                .opacity(isDim ? 0.55 : 1)
                .overlay(alignment: isOn ? .trailing : .leading) {
                    Circle().fill(isOn ? SkyColor.onAccent : .white).padding(6)
                }
                .frame(width: 120, height: 64)
                .contentShape(Capsule())
                .contentShape(.focusEffect, Capsule())
        }
        .buttonStyle(.plain)
        .animation(reduceMotion ? nil : .spring(response: 0.25, dampingFraction: 0.9), value: isOn)
        .task(id: isWaiting && !reduceMotion) {
            guard isWaiting, !reduceMotion else {
                withAnimation(.linear(duration: 0.1)) { isDim = false }
                return
            }
            withAnimation(.easeInOut(duration: 0.8).repeatForever(autoreverses: true)) { isDim = true }
        }
        .accessibilityRepresentation {
            Toggle("SkyMux", isOn: Binding(get: { isOn }, set: { _ in action() }))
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
            .foregroundStyle(SkyColor.onAccent)
            .frame(maxWidth: .infinity, minHeight: 36)
            .background(SkyColor.accent, in: RoundedRectangle(cornerRadius: 12))
            .opacity(configuration.isPressed ? 0.8 : 1)
            .modifier(Press(isPressed: configuration.isPressed))
            .contentShape(RoundedRectangle(cornerRadius: 12))
            .contentShape(.focusEffect, RoundedRectangle(cornerRadius: 12))
    }
}

struct QuietButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.body.weight(.medium))
            .frame(maxWidth: .infinity, minHeight: 36)
            .background(.primary.opacity(configuration.isPressed ? 0.14 : 0.07), in: RoundedRectangle(cornerRadius: 12))
            .modifier(Press(isPressed: configuration.isPressed))
            .contentShape(RoundedRectangle(cornerRadius: 12))
            .contentShape(.focusEffect, RoundedRectangle(cornerRadius: 12))
    }
}

struct TextButtonStyle: ButtonStyle {
    var color = SkyColor.accent

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .foregroundStyle(color)
            .opacity(configuration.isPressed ? 0.6 : 1)
            .frame(minHeight: 28)
            .contentShape(Rectangle())
    }
}

private struct RowButtonStyle: ButtonStyle {
    let isHovering: Bool

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .background(
                .primary.opacity(configuration.isPressed ? 0.12 : isHovering ? 0.06 : 0),
                in: RoundedRectangle(cornerRadius: 8)
            )
            .contentShape(Rectangle())
            .contentShape(.focusEffect, RoundedRectangle(cornerRadius: 8))
    }
}

/// A row that opens something. The whole width is clickable.
struct RowButton<Trailing: View>: View {
    let icon: String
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
    let icon: String
    let title: String
    var detail: String?

    var body: some View {
        HStack(spacing: 12) {
            Image(systemName: icon).frame(width: 20).accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                if let detail {
                    Text(detail).font(.callout).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
    }
}

struct Chevron: View {
    var body: some View {
        Image(systemName: "chevron.right").foregroundStyle(.secondary).accessibilityHidden(true)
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
                        .frame(width: 28, height: 28)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .padding(.vertical, -4)
                .accessibilityLabel("About “\(about)”")
                .accessibilityValue(isOpen ? "Open" : "Closed")
                .help(more)
            }
            if isOpen {
                Text(more).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
            }
        }
        .font(.callout)
        .foregroundStyle(.secondary)
    }
}

/// One sentence and at most two choices, on the soft colour of its tone.
struct MessageView<Actions: View>: View {
    let text: String
    let tone: Tone
    @ViewBuilder let actions: Actions

    private var icon: String {
        switch tone {
        case .quiet, .accent: return "info.circle"
        case .caution: return "exclamationmark.circle"
        case .danger: return "exclamationmark.triangle.fill"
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
                        .frame(width: 28, height: 28)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .keyboardShortcut(.cancelAction)
                .accessibilityLabel("Back")
                Text(title).font(.headline).accessibilityAddTraits(.isHeader)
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
        VStack(alignment: .leading, spacing: 4) {
            Text(label).font(.callout).accessibilityHidden(true)
            TextField(label, text: $text, prompt: Text(prompt))
                .textFieldStyle(.plain)
                .labelsHidden()
                .font(isCode ? .body.monospaced() : .body)
                .autocorrectionDisabled()
                .padding(.horizontal, 10)
                .frame(minHeight: 32)
                .background(.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(SkyColor.controlLine))
        }
    }
}
