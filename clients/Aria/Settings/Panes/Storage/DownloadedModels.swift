import Foundation

struct DownloadedModels: Equatable {
    struct Model: Equatable, Identifiable {
        let id: String
        let name: String
        let bytes: UInt64
        /// Empty when no setting loads it, so it can be deleted.
        let usedBy: [Aria_Setup_V1_ModelUse]
    }

    private(set) var models: [Model] = []

    init() {}

    init(_ inspection: Aria_Setup_V1_Inspection) {
        models = inspection.models
            .filter(\.hasStoredBytes)
            .map { model in
                Model(
                    id: model.id,
                    name: model.label,
                    bytes: model.storedBytes,
                    usedBy: model.usedBy
                )
            }
            .sorted { $0.bytes > $1.bytes }
    }

    var total: UInt64 {
        models.reduce(0) { $0 + $1.bytes }
    }
}

extension DownloadedModels.Model {
    var detail: String {
        let size = bytes > 0 ? ModelSize.text(bytes) : "Partly downloaded"
        guard !usedBy.isEmpty else { return size }
        return "\(size) · Used by \(usedBy.flatMap(Self.features).formatted(.list(type: .and)))"
    }

    private static func features(_ use: Aria_Setup_V1_ModelUse) -> [String] {
        switch use {
        case .stt: ["Dictation", "Chat"]
        case .systemTranscription: ["Transcription"]
        case .tts: ["Spoken Content"]
        case .speaker: ["Voice"]
        case .unspecified, .UNRECOGNIZED: ["Aria"]
        }
    }
}
