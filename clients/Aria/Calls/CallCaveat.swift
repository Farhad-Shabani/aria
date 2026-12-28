import SwiftUI

/// Something that works differently in this session but costs no words.
struct CallCaveat: Equatable, Identifiable {
    let words: String
    let symbol: String
    let message: String

    var id: String { symbol }

    static func all(flow: SessionFlow?, compromises: SessionCompromises) -> [CallCaveat] {
        var caveats: [CallCaveat] = []
        if flow?.areAppsUnreadable == true {
            caveats.append(
                CallCaveat(
                    words: "can’t see calls", symbol: "questionmark.app",
                    message: "Aria can’t see which apps are in a call, so it leaves out your microphone unless you "
                        + "include it."))
        }
        if let code = compromises.unsupportedLanguage {
            let language = Locale.current.localizedString(forLanguageCode: code) ?? code
            caveats.append(
                CallCaveat(
                    words: "detects the language", symbol: "globe",
                    message: "The speech model doesn’t know \(language), so Aria detects the language."))
        }
        return caveats
    }
}

struct CallCaveatLabel: View {
    let caveat: CallCaveat

    var body: some View {
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 4) {
                Image(systemName: caveat.symbol)
                Text(caveat.words).lineLimit(1)
            }
            Image(systemName: caveat.symbol)
        }
        .help(caveat.message)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(caveat.message)
    }
}
