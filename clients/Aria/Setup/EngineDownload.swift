/// A size to compare engines by, or why an engine has none.
enum EngineDownload: Equatable {
    case size(String)
    case status(String)

    /// What picking `engine` downloads, for comparing engines before one
    /// is chosen.
    init(of engine: Aria_Setup_V1_Choice, in inspection: Aria_Setup_V1_Inspection) {
        switch engine.modelSource {
        case .downloads: break
        case .fetchedOnFirstUse:
            self = .status("Fetched on first use")
            return
        case .builtIn:
            self = .status("Built in")
            return
        case .supplied:
            self = .status("Custom model")
            return
        case .unspecified, .UNRECOGNIZED:
            self = .status("Size unknown")
            return
        }
        let models = inspection.models.filter { $0.engineID == engine.id }
        if models.contains(where: { $0.files == .external }) {
            self = .status("Custom model")
            return
        }
        let missing = models.filter { $0.needsDownload && !$0.upgradeAvailable }
        self = missing.isEmpty ? .status("Downloaded") : .size(ModelSize.download(of: missing))
    }

    /// Short enough for a menu row.
    var brief: String {
        switch self {
        case .size(let text), .status(let text): text
        }
    }

    /// Under the picker, which already shows the brief form: only a bare
    /// size needs its label spelled out.
    var note: String? {
        switch self {
        case .size(let text): "Download size: \(text)"
        case .status: nil
        }
    }
}
