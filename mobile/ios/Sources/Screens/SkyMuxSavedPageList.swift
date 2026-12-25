#if canImport(SwiftUI)
import SwiftUI

/// Saved pages that open with a tap, and ask before they are removed.
struct SkyMuxSavedPageList: View {
    @ObservedObject var model: SkyMuxCompanionViewModel
    let pages: [SkyMuxSavedPage]
    @State private var pageToRemove: SkyMuxSavedPage?

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(pages) { page in
                SkyMuxSavedPageLine(page: page) { pageToRemove = page }
            }
        }
        .confirmationDialog(
            "Remove this page?",
            isPresented: Binding(get: { pageToRemove != nil }, set: { if !$0 { pageToRemove = nil } }),
            titleVisibility: .visible,
            presenting: pageToRemove
        ) { page in
            Button("Remove", role: .destructive) { model.removeSavedPage(page) }
        } message: { _ in
            Text("To get it back, you'll need a connection.")
        }
    }
}

private struct SkyMuxSavedPageLine: View {
    let page: SkyMuxSavedPage
    let onRemove: () -> Void
    @Environment(\.openURL) private var openURL

    var body: some View {
        HStack {
            Button {
                if let url = SkyMuxExpress.pageURL(for: page.url) { openURL(url) }
            } label: {
                VStack(alignment: .leading, spacing: 4) {
                    Text(page.title).font(.body).lineLimit(2)
                    Text("\(page.site) · \(page.savedAt, style: .relative) ago")
                        .font(.subheadline)
                        .foregroundColor(SkyColor.inkMuted)
                }
                .multilineTextAlignment(.leading)
                .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
                .contentShape(Rectangle())
            }
            .accessibilityHint("Opens in your browser")
            SkyMuxRemoveButton(name: page.title, onRemove: onRemove)
        }
        .buttonStyle(.plain)
    }
}

struct SkyMuxRemoveButton: View {
    let name: String
    let onRemove: () -> Void

    var body: some View {
        Button(action: onRemove) {
            Image(systemName: "trash").frame(minWidth: 44, minHeight: 44)
        }
        .buttonStyle(.plain)
        .foregroundColor(SkyColor.inkMuted)
        .accessibilityLabel("Remove \(name)")
    }
}
#endif
