import SkyMuxKit
import SwiftUI

/// Said beside the switch and where a check offers it. The long one opens from the info button.
let fastNamesSummary = "Cloudflare can see which sites you open, and filters in your router may be skipped."
let fastNamesText = "Without Boost, SkyMux asks Cloudflare for website addresses instead of this \(wifi). Cloudflare can see which sites you open, and filters in your router or on this Mac may be skipped."

/// Names what slows the internet down, and offers to keep what helped.
struct FixPage: View {
    @ObservedObject var model: AppModel

    var body: some View {
        SubPage(title: "Fix slow internet", back: { model.page = .main }) {
            if let live = Helper.radio().summary {
                sentence(live).font(.callout).foregroundStyle(SkyColor.inkMuted)
            }
            switch model.checkup {
            case .idle:
                sentence("Finds the cause, then tries a fix. Takes about half a minute and up to 60 MB.")
                start("Find the cause")
            case .checking(let step):
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small).accessibilityHidden(true)
                    sentence(step)
                }
                Button("Stop", action: model.stopFindingCause).buttonStyle(QuietButtonStyle())
            case .failed:
                sentence("The check didn't finish. Try again.")
                start("Check again")
            case .done(let found, let before):
                result(found, before: before)
            }
        }
    }

    @ViewBuilder private func result(_ found: Checkup, before: Double?) -> some View {
        if let network = found.networkSummary {
            sentence(network).font(.callout).foregroundStyle(SkyColor.inkMuted)
        }
        if let summary = found.summary { sentence(summary) }
        ForEach(Array(found.findings.enumerated()), id: \.offset) { _, part in
            VStack(alignment: .leading, spacing: 4) {
                Text(part.title).font(.title3.weight(.semibold)).accessibilityAddTraits(.isHeader)
                sentence(part.explanation).foregroundStyle(SkyColor.inkMuted)
                sentence(part.you)
            }
        }
        if let verdict = found.verdict { pages(found, verdict, before: before) }
        DisclosureGroup("Numbers") {
            VStack(spacing: 8) {
                number("Delay to the router", found.wifiMs, "%.0f ms")
                number("Delay to the internet", found.internetMs, "%.0f ms")
                number("Delay when busy", found.busyMs, "%.0f ms")
                number("Download", found.downloadMbps, "%.1f Mbps")
                number("Upload", found.uploadMbps, "%.1f Mbps")
            }
            .padding(.top, 12)
        }
        VStack(alignment: .leading, spacing: 12) {
            if let fix = model.offeredFix {
                if fix == .fastNames { sentence(fastNamesSummary).font(.callout).foregroundStyle(SkyColor.inkMuted) }
                Button(Self.label(fix)) { model.keep(fix) }
                    .buttonStyle(MainButtonStyle())
                    .keyboardShortcut(.defaultAction)
                again.buttonStyle(QuietButtonStyle())
            } else if found.boostMayHelp, model.boostServer == nil {
                sentence("Boost may help with this. SkyMux couldn't try it here.")
                    .font(.callout).foregroundStyle(SkyColor.inkMuted)
                Button("Get Boost") { model.page = .getBoost }.buttonStyle(MainButtonStyle())
                again.buttonStyle(QuietButtonStyle())
            } else {
                again.buttonStyle(MainButtonStyle())
            }
        }
    }

    private func pages(_ found: Checkup, _ verdict: String, before: Double?) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(verdict).font(.title3.weight(.semibold)).fixedSize(horizontal: false, vertical: true)
            if let without = found.pageWithout, let with = found.pageWith {
                sentence("Without: \(Checkup.seconds(without)). With: \(Checkup.seconds(with)).")
                    .foregroundStyle(SkyColor.inkMuted)
            }
            if let before, let now = found.pageWithout {
                sentence("Last check: \(Checkup.seconds(before)) without SkyMux. Now: \(Checkup.seconds(now)).")
                    .font(.callout).foregroundStyle(SkyColor.inkMuted)
            }
        }
    }

    private static func label(_ fix: Checkup.Fix) -> String {
        switch fix {
        case .turnOnBoost: return "Turn on Boost"
        case .fastNames: return "Turn on faster lookup"
        case .turnOn: return "Turn on SkyMux"
        case .turnOffBoost: return "Turn off Boost"
        }
    }

    private var again: some View { Button("Check again", action: check) }

    private func start(_ title: String) -> some View {
        Button(title, action: check).buttonStyle(MainButtonStyle()).keyboardShortcut(.defaultAction)
    }

    private func check() { Task { await model.findCause() } }

    private func sentence(_ text: String) -> some View {
        Text(text).fixedSize(horizontal: false, vertical: true)
    }

    private func number(_ name: String, _ value: Double?, _ format: String) -> some View {
        HStack {
            Text(name)
            Spacer()
            Text(value.map { String(format: format, $0) } ?? "Not measured")
                .monospacedDigit().foregroundStyle(SkyColor.inkMuted)
        }
        .accessibilityElement(children: .combine)
    }
}
