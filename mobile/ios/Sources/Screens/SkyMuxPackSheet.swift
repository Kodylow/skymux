#if canImport(SwiftUI)
import SwiftUI

/// The pages on this iPhone, and what SkyMux packs for a flight by itself.
struct SkyMuxPackSheet: View {
    @ObservedObject var model: SkyMuxCompanionViewModel
    let onClose: () -> Void
    @State private var isConfirmingRemoval = false
    @State private var isChoosing = false

    private var list: SkyMuxPackList? { model.packList }

    private var packed: [SkyMuxSavedPage] { model.savedPages.filter(\.isPacked) }

    private var picked: [SkyMuxSavedPage] { model.savedPages.filter { !$0.isPacked } }

    var body: some View {
        SkyMuxSheet(title: "Saved pages", onClose: onClose) {
            if !picked.isEmpty {
                SkyMuxSavedPageList(model: model, pages: picked)
                    .modifier(SkyMuxCard())
            }
            if let list = list {
                choices(list)
                if !list.later.isEmpty {
                    later(list.later)
                }
                if !packed.isEmpty {
                    packedPages
                }
            } else if picked.isEmpty {
                SkyMuxMessage(text: "Turn SkyMux on to see what is packed.")
            }
        }
        .task {
            while !Task.isCancelled {
                model.loadPackList()
                model.loadSavedPages()
                try? await Task.sleep(nanoseconds: 3_000_000_000)
            }
        }
    }

    private func choices(_ list: SkyMuxPackList) -> some View {
        VStack(alignment: .leading, spacing: 16) {
            toggle(
                "Pack before a flight",
                "Keeps saved pages current while Boost is on. Your server can read them.",
                \.isOn
            )
            if list.choices.isOn {
                DisclosureGroup("Choose what to pack", isExpanded: $isChoosing) {
                    VStack(alignment: .leading, spacing: 16) {
                        toggle("Stories your pages link to", "Up to 12 from each page", \.links)
                        toggle(
                            "Sites you open often",
                            "SkyMux counts your Express visits, only on this iPhone.",
                            \.sites
                        )
                        toggle("Use mobile data", nil, \.mobileData)
                    }
                    .padding(.top, 12)
                }
                .foregroundColor(SkyColor.ink)
                state(list)
                    .font(.subheadline)
                    .foregroundColor(SkyColor.inkMuted)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .modifier(SkyMuxCard())
    }

    private func toggle(
        _ title: String, _ text: String?, _ choice: WritableKeyPath<SkyMuxPackChoices, Bool>
    ) -> some View {
        let isOn = Binding(
            get: { list?.choices[keyPath: choice] ?? false },
            set: { isOn in
                guard var choices = list?.choices else { return }
                choices[keyPath: choice] = isOn
                model.changePackList(.choices(choices))
            }
        )
        return Toggle(isOn: isOn) {
            VStack(alignment: .leading, spacing: 4) {
                Text(title)
                if let text = text {
                    Text(text)
                        .font(.subheadline)
                        .foregroundColor(SkyColor.inkMuted)
                }
            }
            .fixedSize(horizontal: false, vertical: true)
        }
    }

    private func state(_ list: SkyMuxPackList) -> Text {
        if let problem = list.problem {
            return Text("The last packing stopped: \(problem)")
        }
        guard let packedAt = list.packedAt else {
            return Text("SkyMux packs the next time you have good Wi‑Fi.")
        }
        return Text("Last packed \(packedAt, style: .relative) ago. Saved pages take \(size(list.bytes)).")
    }

    private func later(_ pages: [SkyMuxLaterPage]) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("To load later").accessibilityAddTraits(.isHeader)
            ForEach(pages) { page in
                HStack {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(page.url).lineLimit(2)
                        Text(page.problem ?? "Loads when there's a connection")
                            .font(.subheadline)
                            .foregroundColor(SkyColor.inkMuted)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    SkyMuxRemoveButton(name: page.url) { model.changePackList(.forgetLater(page.url)) }
                }
            }
        }
        .modifier(SkyMuxCard())
    }

    private var packedPages: some View {
        VStack(alignment: .leading, spacing: 12) {
            VStack(alignment: .leading, spacing: 4) {
                Text("Packed for you").accessibilityAddTraits(.isHeader)
                Text("\(packed.count == 1 ? "1 page" : "\(packed.count) pages"), \(size(packed.map(\.bytes).reduce(0, +)))")
                    .font(.subheadline)
                    .foregroundColor(SkyColor.inkMuted)
            }
            SkyMuxSavedPageList(model: model, pages: packed)
            Button {
                isConfirmingRemoval = true
            } label: {
                Text("Remove packed pages").frame(maxWidth: .infinity).skyMuxTapTarget()
            }
            .foregroundColor(SkyColor.danger)
        }
        .modifier(SkyMuxCard())
        .confirmationDialog(
            "Remove packed pages?", isPresented: $isConfirmingRemoval, titleVisibility: .visible
        ) {
            Button("Remove", role: .destructive) { model.changePackList(.removePacked) }
        } message: {
            Text("Pages you saved yourself stay. SkyMux packs again on good Wi‑Fi unless you turn that off.")
        }
    }

    private func size(_ bytes: Int64) -> String {
        ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file)
    }
}
#endif
