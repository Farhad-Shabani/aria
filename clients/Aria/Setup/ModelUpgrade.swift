struct ModelUpgrade: Equatable {
    let id: String
    let label: String
    let benefit: String
    let title: String
    let detail: String

    init(_ model: Aria_Setup_V1_Model) {
        id = model.id
        label = model.label
        // Someone with every file already has the accurate model. Their
        // upgrade replaces one file, which only makes it load faster.
        benefit = model.files == .complete ? "even faster loading" : "even more accurate dictation"
        title = "A new version of \(label) is available"
        detail = "Download \(ModelSize.download(of: [model])) for \(benefit)."
    }
}
