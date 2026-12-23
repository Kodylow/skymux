// Read the text in each simulator screenshot and fail if a state doesn't show its own words.
// Run by simulator-screenshots.sh: swift check-screenshots.swift <folder>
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
    "boost": ["On with Boost", "Open a page in Express", "Speed check", "Details"],
    "reconnecting": ["Reconnecting"],
    "failed": ["Couldn't connect", "Turn off Boost"],
    "server": ["Connect your server", "Server address", "6-digit code", "Connect and turn on"],
    "server-error": ["Enter all 6 digits"],
    "settings": ["Settings", "Your own server", "Report a problem"],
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

let folder = URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true)
var problems: [String] = []
for scene in expected.keys.sorted() {
    for look in ["light", "dark", "largest-text"] {
        let image = folder.appendingPathComponent("\(scene)-\(look).png")
        guard FileManager.default.fileExists(atPath: image.path) else {
            if look != "largest-text" { problems.append("\(scene)-\(look): no screenshot") }
            continue
        }
        let text = try readText(in: image)
        print("\(scene)-\(look): \(text)")
        // At the largest size the rest is a scroll away, so only the first words must be visible. They
        // are looked for one by one, because a title wraps around the Close button beside it.
        let phrases = look == "largest-text"
            ? expected[scene]![0].components(separatedBy: " ") : expected[scene]!
        for phrase in phrases where !plain(text).contains(plain(phrase)) {
            problems.append("\(scene)-\(look): missing \"\(phrase)\"")
        }
    }
}
problems.forEach { print("error: \($0)") }
exit(problems.isEmpty ? 0 : 1)
