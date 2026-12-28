#if canImport(SwiftUI)
import SwiftUI

struct SkyMuxButtonStyle: ButtonStyle {
    let isMain: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.body.weight(.semibold))
            .multilineTextAlignment(.center)
            .padding(.horizontal, 16)
            .padding(.vertical, 14)
            .frame(maxWidth: .infinity, minHeight: 52)
            .foregroundColor(isMain ? SkyColor.onAccent : SkyColor.ink)
            .background(isMain ? SkyColor.accent : SkyColor.surface2)
            .clipShape(RoundedRectangle(cornerRadius: 12))
            .opacity(configuration.isPressed ? 0.8 : 1)
            .scaleEffect(configuration.isPressed && !reduceMotion ? 0.97 : 1)
            .animation(.easeOut(duration: 0.15), value: configuration.isPressed)
    }
}

extension View {
    /// Makes a small button react to touches on at least 44 by 44 points. It has to go on the button's
    /// label: around the button it only adds space that doesn't react.
    func skyMuxTapTarget() -> some View {
        frame(minWidth: 44, minHeight: 44).contentShape(Rectangle())
    }
}

struct SkyMuxCard: ViewModifier {
    func body(content: Content) -> some View {
        content
            .padding(16)
            .frame(maxWidth: .infinity, minHeight: 56, alignment: .leading)
            .background(SkyColor.surface)
            .clipShape(RoundedRectangle(cornerRadius: 20))
    }
}

struct SkyMuxRowLabel: View {
    let icon: String
    let title: String
    var subtitle: String?

    var body: some View {
        HStack(spacing: 12) {
            Image(systemName: icon)
                .foregroundColor(SkyColor.accent)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 4) {
                Text(title).font(.body)
                if let subtitle = subtitle {
                    Text(subtitle)
                        .font(.subheadline)
                        .foregroundColor(SkyColor.inkMuted)
                }
            }
            .fixedSize(horizontal: false, vertical: true)
        }
    }
}

struct SkyMuxRow<Trailing: View>: View {
    let icon: String
    let title: String
    var subtitle: String?
    @ViewBuilder let trailing: () -> Trailing

    var body: some View {
        HStack {
            SkyMuxRowLabel(icon: icon, title: title, subtitle: subtitle)
            Spacer()
            trailing()
        }
        .contentShape(Rectangle())
        .modifier(SkyMuxCard())
    }
}

/// What a person decides on, and a button that shows the rest, because a phone has no tooltips.
struct SkyMuxNote: View {
    let text: String
    /// The name of the setting, for VoiceOver.
    let about: String
    let more: String
    @State private var isOpen = false

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .center, spacing: 8) {
                Text(text)
                Spacer(minLength: 0)
                Button {
                    isOpen.toggle()
                } label: {
                    Image(systemName: "info.circle").font(.body).skyMuxTapTarget()
                }
                .buttonStyle(.plain)
                .accessibilityLabel("About “\(about)”")
                .accessibilityValue(isOpen ? "Open" : "Closed")
            }
            if isOpen {
                Text(more)
            }
        }
        .font(.subheadline)
        .foregroundColor(SkyColor.inkMuted)
        .fixedSize(horizontal: false, vertical: true)
    }
}

/// A label and its value, side by side until the text is too large for that.
struct SkyMuxValueLine: View {
    let title: String
    let value: String
    @Environment(\.dynamicTypeSize) private var typeSize

    var body: some View {
        Group {
            if typeSize.isAccessibilitySize {
                VStack(alignment: .leading, spacing: 4) { content }
            } else {
                HStack(alignment: .firstTextBaseline) { content }
            }
        }
        .font(.subheadline)
        .accessibilityElement(children: .combine)
    }

    @ViewBuilder
    private var content: some View {
        Text(title).foregroundColor(SkyColor.inkMuted)
        if !typeSize.isAccessibilitySize {
            Spacer(minLength: 12)
        }
        Text(value).monospacedDigit()
    }
}

enum SkyMuxFeedback {
    /// Tell VoiceOver once, and give one light tap when SkyMux turns on or fails.
    static func stateChanged(to state: SkyMuxHomeState) {
        #if canImport(UIKit)
        UIAccessibility.post(notification: .announcement, argument: "\(state.title). \(state.sentence)")
        switch state {
        case .on, .boost, .failed:
            UIImpactFeedbackGenerator(style: .light).impactOccurred()
        case .needsPermission, .off, .signIn, .noInternet, .connecting, .reconnecting, .slow, .boostAway:
            break
        }
        #endif
    }

    static func checkupChanged(to state: SkyMuxCheckupModel.State) {
        #if canImport(UIKit)
        let text: String
        switch state {
        case .idle, .left: return
        case .checking(let step): text = step
        case .failed: text = "The check didn't finish."
        case .done(let found, _, _): text = found.findings.first?.title ?? found.summary ?? "The check is done."
        }
        UIAccessibility.post(notification: .announcement, argument: text)
        #endif
    }
}
#endif
