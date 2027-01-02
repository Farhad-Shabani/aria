import Foundation

enum SpokenLanguages {
    static func choices(
        of models: [Aria_Setup_V1_SpeechLanguages], including saved: String,
        preferred: [String] = Locale.preferredLanguages
    ) -> [String] {
        let known = Set(models.flatMap(\.codes))
        guard !known.isEmpty else { return DictationEdits.languageChoices(including: saved) }
        var own: [String] = []
        for language in preferred {
            guard let code = known.first(where: { primary($0) == primary(language) }), !own.contains(code)
            else { continue }
            own.append(code)
        }
        let rest = known.subtracting(own).sorted {
            DictationEdits.languageTitle($0).localizedStandardCompare(DictationEdits.languageTitle($1))
                == .orderedAscending
        }
        let choices = [DictationEdits.automaticLanguage] + own + rest
        return saved.isEmpty || choices.contains(saved) ? choices : choices + [saved]
    }

    /// The language without its region, by the code in use now: `nb` of `no`.
    fileprivate static func primary(_ code: String) -> Substring {
        Locale.canonicalLanguageIdentifier(from: code).prefix { $0 != "-" }
    }
}

extension Aria_Setup_V1_SpeechLanguages {
    /// Automatic needs a model that works out the language.
    func understands(_ language: String) -> Bool {
        guard language != DictationEdits.automaticLanguage else { return detects }
        return Self.holds(language, in: codes)
    }

    func prefers(_ language: String) -> Bool { Self.holds(language, in: preferred) }

    private static func holds(_ language: String, in codes: [String]) -> Bool {
        if codes.contains(language) { return true }
        let primary = SpokenLanguages.primary(language)
        return codes.contains { SpokenLanguages.primary($0) == primary }
    }
}
