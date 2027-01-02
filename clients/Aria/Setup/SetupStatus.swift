import Foundation
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "SetupStatus")

enum RunsOn: Equatable {
    case local
    case server

    /// An unknown value reads as local, where the settings start.
    init(_ wire: Aria_Setup_V1_RunsOn) {
        self = wire == .server ? .server : .local
    }

    var wire: Aria_Setup_V1_RunsOn {
        switch self {
        case .local: .local
        case .server: .server
        }
    }
}

/// The last setup inspection, as Settings shows it.
@MainActor
final class SetupStatus: ObservableObject {
    @Published private(set) var items: [SetupItem] = []
    @Published private(set) var speakerModel = SpeakerModelState.unknown
    @Published private(set) var server: Aria_Setup_V1_PairedServer?
    @Published private(set) var sttRunsOn = RunsOn.local
    @Published private(set) var speechModels = SpeechModels()
    @Published private(set) var downloadedModels = DownloadedModels()

    private let inspect: @MainActor () async throws -> Aria_Setup_V1_Inspection
    /// The inspection says only that a permission is missing. The daemon
    /// says which.
    private var ariaKey = AriaKeyState.needsAccessibility
    /// Only the newest inspection may update the status. An older one could
    /// hide a change the person just made.
    private var inspectionID: UUID?
    private var newestRefresh: Task<Void, Never>?

    init(inspect: @escaping @MainActor () async throws -> Aria_Setup_V1_Inspection = SetupClient.inspect) {
        self.inspect = inspect
    }

    func show(_ inspection: Aria_Setup_V1_Inspection) {
        inspectionID = nil
        items = SetupItem.items(in: inspection, ariaKey: ariaKey)
        speakerModel = SpeakerModelState(inspection)
        server = inspection.hasServer ? inspection.server : nil
        sttRunsOn = RunsOn(inspection.sttRunsOn)
        speechModels = SpeechModels(inspection)
        downloadedModels = DownloadedModels(inspection)
    }

    /// Returns once the newest inspection has landed, even one started after this.
    func refresh() async {
        var refresh = Task { await inspectNow() }
        newestRefresh = refresh
        await refresh.value
        while let newestRefresh, newestRefresh != refresh {
            refresh = newestRefresh
            await refresh.value
        }
    }

    func refreshSpeechModels() async -> SpeechModels? {
        await refresh()
        // A failed inspection leaves the last good models on screen, not proof of a write.
        return inspectionID == nil ? speechModels : nil
    }

    private func inspectNow() async {
        let inspectionID = UUID()
        self.inspectionID = inspectionID
        do {
            let inspection = try await inspect()
            let ariaKey = await HotkeyClient.state()
            guard self.inspectionID == inspectionID else { return }
            self.ariaKey = ariaKey
            show(inspection)
        } catch {
            log.error("Setup inspection failed: \(String(describing: error), privacy: .private)")
        }
    }

    nonisolated static func isMissingSttModel(in inspection: Aria_Setup_V1_Inspection) -> Bool {
        SetupItem.items(in: inspection, ariaKey: .needsAccessibility).contains {
            if case .speechModel = $0 { return true }
            return false
        }
    }

    nonisolated static func isServerUnpaired(in inspection: Aria_Setup_V1_Inspection) -> Bool {
        SetupItem.items(in: inspection, ariaKey: .needsAccessibility).contains(.server)
    }

    /// Setup's name for the embedding model an enrollment needs.
    nonisolated static let speakerModelID = "speaker"
}

enum SpeakerModelState: Equatable {
    /// Not inspected yet. Voice setup stays open, since enrolling reports a
    /// missing model itself.
    case unknown
    /// Missing or partly downloaded.
    case absent(size: String)
    case onDisk
    /// `speaker.model` names a file outside Aria's models folder, so a
    /// download can't supply it.
    case external

    /// A model the inspection doesn't list, or a state this build doesn't
    /// know, reads as on disk: nothing here could download it.
    init(_ inspection: Aria_Setup_V1_Inspection) {
        guard let model = inspection.models.first(where: { $0.id == SetupStatus.speakerModelID }) else {
            self = .onDisk
            return
        }
        switch model.files {
        case .absent, .partial: self = .absent(size: ModelSize.download(of: [model]))
        case .external: self = .external
        case .complete, .unspecified, .UNRECOGNIZED: self = .onDisk
        }
    }
}
