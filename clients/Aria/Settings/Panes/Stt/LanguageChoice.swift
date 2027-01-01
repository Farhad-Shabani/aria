/// A language a person chose, until it's saved. One the current model doesn't
/// understand saves together with a model that does.
struct LanguageChoice: Equatable {
    enum Step: Equatable {
        case save
        case change(to: SpeechModels.Model)
        case offer(SpeechModels.Model)

        static func resolve(_ language: String, saved: String, in models: SpeechModels) -> Step {
            guard language != saved, let model = models.bestModel(for: language), model.id != models.current else {
                return .save
            }
            return model.size == nil ? .change(to: model) : .offer(model)
        }
    }

    /// Set until the daemon reads the pair that holds it.
    var waiting: String?
    private var switched: SpeechModels.Switch?
    private var offeredFrom: String?

    init(waiting: String? = nil) { self.waiting = waiting }

    mutating func consume(_ request: inout String?, saved: String, in models: SpeechModels) -> String? {
        guard let language = request, models.current != nil else { return nil }
        request = nil
        self = LanguageChoice()
        guard language != models.language, case .offer(let model) = Step.resolve(language, saved: saved, in: models),
            models.languageChoices(including: saved).contains(language)
        else { return nil }
        waiting = language
        offeredFrom = saved
        return models.note(offering: model, for: language)
    }

    /// Nil when `language` is saved already.
    mutating func choose(_ language: String, saved: String, in models: SpeechModels) -> Step? {
        // The daemon reads a change up to a second late.
        let committed = if let waiting, waiting == models.language { waiting } else { saved }
        self = LanguageChoice()
        guard language != committed else { return nil }
        let step = Step.resolve(language, saved: committed, in: models)
        switch step {
        case .save: break
        case .offer:
            waiting = language
            offeredFrom = committed
        case .change(let model):
            waiting = language
            switched = SpeechModels.Switch(engine: model.id, language: language)
        }
        return step
    }

    mutating func savedChanged(to language: String, in models: SpeechModels) {
        if language == models.language, offer(in: models) != nil {
            offeredFrom = language
        } else {
            waiting = nil
            offeredFrom = nil
        }
    }

    mutating func follow(_ models: SpeechModels, from previous: SpeechModels, isChanging: Bool) {
        if previous.current == models.current,
            previous.language == models.language || (offeredFrom != nil && models.language == offeredFrom)
        {
            if !isChanging, offer(in: previous) != nil, offer(in: models) == nil { self = LanguageChoice() }
            return
        }
        offeredFrom = nil
        if models.language != waiting { waiting = nil }
        if models.current != switched?.engine { switched = nil }
    }

    /// A failed download stays offered, so the person can try it again.
    mutating func changeEnded(failed: Bool, in models: SpeechModels) {
        guard let waiting, waiting != models.language else { return }
        if failed, offer(in: models) != nil { return }
        self = LanguageChoice()
    }

    /// The model to download for the waiting language.
    func offer(in models: SpeechModels) -> SpeechModels.Model? {
        guard let waiting, case .offer(let model) = Step.resolve(waiting, saved: models.language ?? "", in: models)
        else { return nil }
        return model
    }

    func note(in models: SpeechModels) -> String? {
        if let waiting, let offer = offer(in: models) { return models.note(offering: offer, for: waiting) }
        return models.note(about: switched) ?? models.savedProblem
    }
}
