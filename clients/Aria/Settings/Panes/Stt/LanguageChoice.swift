/// A language a person chose, until it's saved. One the current model doesn't
/// understand saves together with a model that does.
struct LanguageChoice: Equatable {
    enum Step: Equatable {
        case save
        case change(to: SpeechModels.Model)
        case offer(SpeechModels.Model)
    }

    /// Set until the daemon reads the pair that holds it.
    var waiting: String?
    private var switched: SpeechModels.Switch?

    init(waiting: String? = nil) { self.waiting = waiting }

    /// Nil when `language` is saved already.
    mutating func choose(_ language: String, saved: String, in models: SpeechModels) -> Step? {
        // The daemon reads a change up to a second late.
        let committed = if let waiting, waiting == models.language { waiting } else { saved }
        self = LanguageChoice()
        guard language != committed else { return nil }
        guard let model = models.bestModel(for: language), model.id != models.current else { return .save }
        waiting = language
        guard model.size == nil else { return .offer(model) }
        switched = SpeechModels.Switch(engine: model.id, language: language)
        return .change(to: model)
    }

    /// The saved pair changed, here or in another client.
    mutating func follow(_ models: SpeechModels) {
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
        guard let waiting, let model = models.bestModel(for: waiting), model.id != models.current, model.size != nil
        else { return nil }
        return model
    }

    func note(in models: SpeechModels) -> String? {
        if let waiting, let offer = offer(in: models) { return models.note(offering: offer, for: waiting) }
        return models.note(about: switched) ?? models.savedProblem
    }
}
