import Foundation

struct SpeechModels: Equatable {
    struct Model: Equatable, Identifiable {
        let id: String
        let label: String
        /// Nil when the model is on your Mac or needs no download.
        let size: String?
        /// Nil when nobody knows.
        let languages: Aria_Setup_V1_SpeechLanguages?

        func understands(_ language: String) -> Bool { languages?.understands(language) ?? true }

        func isBest(for language: String) -> Bool { languages?.prefers(language) ?? false }
    }

    /// A model Aria changed to because of the language chosen with it.
    struct Switch: Equatable {
        let engine: String
        let language: String
    }

    private(set) var models: [Model] = []
    /// Nil before the first inspection.
    private(set) var current: String?
    /// The saved language, read together with `current`. Nil from an older setup.
    private(set) var language: String?
    private(set) var upgrade: ModelUpgrade?

    init() {}

    init(_ inspection: Aria_Setup_V1_Inspection) {
        current = inspection.defaults.sttEngineID
        language = inspection.hasSttLanguage ? inspection.sttLanguage : nil
        if inspection.sttRunsOn != .server,
            let model = inspection.models.first(where: { $0.engineID == current && $0.upgradeAvailable })
        {
            upgrade = ModelUpgrade(model)
        }
        models = inspection.sttChoices.compactMap { choice in
            guard choice.settable || choice.id == current else {
                return nil
            }
            let size: String? =
                switch EngineDownload(of: choice, in: inspection) {
                case .size(let size): size
                case .status: nil
                }
            return Model(
                id: choice.id, label: choice.label, size: size, languages: inspection.languages(of: choice))
        }
    }

    var onMac: [Model] { models.filter { $0.size == nil } }
    var toDownload: [Model] { models.filter { $0.size != nil } }

    var currentModel: Model? { current.flatMap(model) }

    var currentDownload: Model? { currentModel.flatMap { $0.size == nil ? nil : $0 } }

    var currentLabel: String? { currentModel?.label }

    var knowsLanguages: Bool { models.contains { $0.languages != nil } }

    func languageChoices(including saved: String) -> [String] {
        SpokenLanguages.choices(of: models.compactMap(\.languages), including: saved)
    }

    /// The current model stays only for the saved language, which it runs with.
    func offering(_ language: String) -> SpeechModels {
        var offered = self
        offered.models = models.filter {
            $0.understands(language) || ($0.id == current && language == self.language)
        }
        return offered
    }

    /// Whether the current model understands `language`, as far as anyone knows.
    func understands(_ language: String) -> Bool { currentModel?.understands(language) ?? true }

    func bestModel(for language: String) -> Model? {
        guard let currentModel, currentModel.languages != nil else { return currentModel }
        var preferredDownload: Model?
        for model in models where model.isBest(for: language) {
            if model.size == nil { return model }
            if preferredDownload == nil { preferredDownload = model }
        }
        if currentModel.understands(language), currentModel.size == nil || preferredDownload == nil {
            return currentModel
        }
        var download = preferredDownload
        for model in models where model.languages?.understands(language) == true {
            if model.size == nil { return model }
            if download == nil { download = model }
        }
        return download
    }

    func note(offering model: Model, for language: String) -> String {
        if understands(language) { return "Download \(model.label) for \(DictationEdits.languageTitle(language))." }
        let current = currentLabel ?? ""
        return language == DictationEdits.automaticLanguage
            ? "\(current) can’t detect languages. \(model.label) can."
            : "\(current) doesn’t understand \(DictationEdits.languageTitle(language)). \(model.label) does."
    }

    /// Nil once the model or the language has changed since.
    func note(about change: Switch?) -> String? {
        guard let change, change.engine == current, change.language == language, let currentModel else { return nil }
        return change.language == DictationEdits.automaticLanguage
            ? "Switched to \(currentModel.label), which detects the language you speak."
            : "Switched to \(currentModel.label) for \(DictationEdits.languageTitle(change.language))."
    }

    /// An English-only model takes Automatic and hears English, so that pair works.
    var savedProblem: String? {
        guard let language, language != DictationEdits.automaticLanguage, let currentModel, !understands(language)
        else { return nil }
        let hasOther = models.contains { $0.id != current && $0.understands(language) }
        return """
            \(currentModel.label) doesn’t understand \(DictationEdits.languageTitle(language)). \
            Choose another \(hasOther ? "model" : "language").
            """
    }

    /// A new choice shows at once, so a change reads as done.
    func shown(changingTo id: String?) -> Model? {
        id.flatMap(model) ?? currentModel
    }

    func model(_ id: String) -> Model? {
        models.first { $0.id == id }
    }
}

extension Aria_Setup_V1_Inspection {
    /// Nil when nobody knows: for a model Aria doesn't ship, while a server
    /// recognizes speech, or from an older setup.
    func languages(of engine: Aria_Setup_V1_Choice) -> Aria_Setup_V1_SpeechLanguages? {
        engine.hasLanguages && sttRunsOn != .server ? engine.languages : nil
    }
}
