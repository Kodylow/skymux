// Read the text in simulator screenshots and fail if a state doesn't show its own words.
// Built and run by simulator-screenshots.sh, with either a folder to report on or one screenshot.
// Reading one takes three seconds, so the text is kept beside it, as <scene>-<look>.txt.
import Foundation
import Vision

let expected: [String: [String]] = [
    "off": ["Off", "Turn on for steadier", "Get Boost"],
    "permission": ["Allow SkyMux to connect", "sends us nothing about your browsing", "Privacy policy", "Continue", "Not now"],
    "declined": ["Allow SkyMux to connect", "needs your OK"],
    "connecting": ["Connecting", "This can take a few seconds"],
    "on": ["Working on this", "Details"],
    "slow": ["is slow", "Try Boost"],
    "sign-in": ["Sign in to the", "Open sign-in page"],
    "no-internet": ["No internet"],
    "boost": ["On with Boost", "Fix slow internet", "Open a page in Express", "Details"],
    "boost-away": ["On, without Boost", "It will come back by itself"],
    "reconnecting": ["Reconnecting"],
    "failed": ["Couldn't connect", "Turn off Boost"],
    "server": ["Connect your server", "Server address", "6-digit code", "Connect and turn on"],
    "server-error": ["Enter all 6 digits"],
    "settings": ["Settings", "Your own server", "Switch back to home.example.com", "Help make SkyMux faster"],
    "saved-pages": ["Saved pages", "Open without internet"],
    "packing": ["Pack before a flight", "Pack for me", "Stories your pages link to", "Use mobile data"],
    "share-question": ["On with Boost", "faster for everyone", "Never which sites you visit", "No thanks"],
    "fix": ["Fix slow internet", "Finds out what slows you down", "Find the cause", "Speed check"],
    "fixed": ["Fix slow internet", "Your router's queue", "sooner with SkyMux", "Turn on Boost", "Check again"],
    "last-trip": ["Last time on", "14 stuck connections replaced"],
]

func plain(_ text: String) -> String {
    text.replacingOccurrences(of: "\u{2019}", with: "'")
        .replacingOccurrences(of: "\u{2011}", with: "-")
        .lowercased()
}

func readText(in image: URL) throws -> String {
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    try VNImageRequestHandler(url: image).perform([request])
    return (request.results ?? []).compactMap { $0.topCandidates(1).first?.string }.joined(separator: " ")
}

/// The kept text if it is newer than the screenshot, otherwise what the screenshot says now.
func text(in image: URL) throws -> String {
    func changed(_ file: URL) -> Date? {
        try? FileManager.default.attributesOfItem(atPath: file.path)[.modificationDate] as? Date
    }
    let kept = image.deletingPathExtension().appendingPathExtension("txt")
    if let read = changed(kept), let taken = changed(image), read >= taken {
        return try String(contentsOf: kept, encoding: .utf8)
    }
    let text = try readText(in: image)
    try text.write(to: kept, atomically: true, encoding: .utf8)
    return text
}

/// The words that a screenshot named `<scene>-<look>.png` should show but doesn't.
func missingPhrases(scene: String, look: String, text: String) -> [String] {
    let phrases = expected[scene] ?? []
    // At the largest size the rest is a scroll away, so only the first words must be visible.
    return (look == "largest-text" ? Array(phrases.prefix(1)) : phrases)
        .filter { !plain(text).contains(plain($0)) }
}

let looks = ["light", "dark", "largest-text"]
/// Every state must have these. simulator-screenshots.sh takes only the first one with "once".
let required = ProcessInfo.processInfo.environment["SKYMUX_SCREENSHOTS"] == "once" ? ["light"] : ["light", "dark"]
let target = URL(fileURLWithPath: CommandLine.arguments[1])

if target.pathExtension == "png" {
    let name = target.deletingPathExtension().lastPathComponent
    let look = looks.first { name.hasSuffix("-\($0)") }!
    let scene = String(name.dropLast(look.count + 1))
    exit(missingPhrases(scene: scene, look: look, text: try text(in: target)).isEmpty ? 0 : 1)
}

var problems: [String] = []
for scene in expected.keys.sorted() {
    for look in looks {
        let image = target.appendingPathComponent("\(scene)-\(look).png")
        guard FileManager.default.fileExists(atPath: image.path) else {
            if required.contains(look) { problems.append("\(scene)-\(look): no screenshot") }
            continue
        }
        let said = try text(in: image)
        print("\(scene)-\(look): \(said)")
        for phrase in missingPhrases(scene: scene, look: look, text: said) {
            problems.append("\(scene)-\(look): missing \"\(phrase)\"")
        }
    }
}
problems.forEach { print("error: \($0)") }
exit(problems.isEmpty ? 0 : 1)
