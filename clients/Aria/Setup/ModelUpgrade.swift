struct ModelUpgrade: Equatable {
    let id: String
    let label: String
    let savings: String?
    let title: String
    let detail: String

    init(_ model: Aria_Setup_V1_Model) {
        id = model.id
        label = model.label
        let size = ModelSize.download(of: [model])
        if model.legacyBytes > model.sizeBytes {
            title = "A smaller version is available"
            let savings = ModelSize.text(model.legacyBytes - model.sizeBytes)
            self.savings = savings
            detail = "Download \(size) to free about \(savings)."
        } else {
            savings = nil
            title = "A model upgrade is available"
            detail = "Download \(size) for the latest version."
        }
    }
}
