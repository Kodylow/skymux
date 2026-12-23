import Foundation
import UniformTypeIdentifiers

/// "Open in Express" in Safari's share sheet. Action.js reads the page's address, this checks that
/// SkyMux is there to answer, and Action.js then opens the Express page in the same tab.
final class ActionHandler: NSObject, NSExtensionRequestHandling {
    func beginRequest(with context: NSExtensionContext) {
        let items = context.inputItems.compactMap { $0 as? NSExtensionItem }
        let type = UTType.propertyList.identifier
        guard let provider = items.flatMap({ $0.attachments ?? [] })
            .first(where: { $0.hasItemConformingToTypeIdentifier(type) }) else {
            return finish(context, with: .notAWebPage)
        }
        provider.loadItem(forTypeIdentifier: type, options: nil) { item, _ in
            let results = (item as? [String: Any])?[NSExtensionJavaScriptPreprocessingResultsKey]
            let address = (results as? [String: Any])?["url"] as? String ?? ""
            DispatchQueue.main.async {
                SkyMuxExpress.open(address) { self.finish(context, with: $0) }
            }
        }
    }

    private func finish(_ context: NSExtensionContext, with outcome: SkyMuxExpress.Outcome) {
        let reply = NSExtensionItem()
        let answer = [NSExtensionJavaScriptFinalizeArgumentKey: outcome.scriptArguments] as NSDictionary
        reply.attachments = [NSItemProvider(item: answer, typeIdentifier: UTType.propertyList.identifier)]
        context.completeRequest(returningItems: [reply], completionHandler: nil)
    }
}
