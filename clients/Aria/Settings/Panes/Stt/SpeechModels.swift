import Foundation

struct SpeechModels: Equatable {
    struct Model: Equatable, Identifiable {
        let id: String
        let label: String
        /// Nil when the model is on your Mac or needs no download.
        let size: String?
    }

    private(set) var models: [Model] = []
    /// Nil before the first inspection.
    private(set) var current: String?
    private(set) var upgrade: ModelUpgrade?

    init() {}

    init(_ inspection: Aria_Setup_V1_Inspection) {
        current = inspection.defaults.sttEngineID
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
            return Model(id: choice.id, label: choice.label, size: size)
        }
    }

    var onMac: [Model] { models.filter { $0.size == nil } }
    var toDownload: [Model] { models.filter { $0.size != nil } }

    var currentDownload: Model? {
        guard let current, let model = model(current), model.size != nil else { return nil }
        return model
    }

    var currentLabel: String? { current.flatMap(model)?.label }

    /// A new choice shows at once, so a change reads as done.
    func shown(changingTo id: String?) -> Model? {
        id.flatMap(model) ?? current.flatMap(model)
    }

    func model(_ id: String) -> Model? {
        models.first { $0.id == id }
    }
}
