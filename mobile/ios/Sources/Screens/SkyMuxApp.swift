import SwiftUI

@main
struct SkyMuxApp: App {
    @StateObject private var model = SkyMuxApp.makeModel()
    @Environment(\.scenePhase) private var scenePhase

    var body: some Scene {
        WindowGroup {
            SkyMuxHomeView(
                model: model,
                isShowingSettings: Self.starts(in: .settings),
                isShowingPacking: Self.starts(in: .packing),
                isShowingFix: Self.starts(in: .fix) || Self.starts(in: .fixed)
            )
                .onOpenURL { model.open($0) }
                .onChange(of: scenePhase) { phase in
                    // Not on `.inactive`: iOS passes through it for its own paste and VPN prompts.
                    if phase == .background {
                        model.clearSensitiveInput()
                    }
                }
        }
    }

    private enum Sheet: String {
        case settings, packing, fix, fixed
    }

    /// Only for screenshots.
    private static func starts(in sheet: Sheet) -> Bool {
        #if DEBUG
        return SkyMuxPreview.launchScene?.rawValue == sheet.rawValue
        #else
        return false
        #endif
    }

    private static func makeModel() -> SkyMuxCompanionViewModel {
        #if DEBUG
        if let preview = SkyMuxPreview.modelFromLaunchArguments() {
            return preview
        }
        #endif
        #if canImport(SkyMuxFFI)
        return .makeDefault(causeFinder: SkyMuxCauseFinder())
        #else
        return .makeDefault()
        #endif
    }
}
