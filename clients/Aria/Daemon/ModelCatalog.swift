import Foundation
import GRPCCore
import GRPCProtobuf

enum ModelLabels {
    static let assistantDefault = "Assistant Default"

    static func distinguish<Row>(
        in rows: inout [Row], from start: Int = 0, name: WritableKeyPath<Row, String>, id: (Row) -> String?
    ) {
        let indices = start..<rows.count
        let hasDisplayNames = rows[indices].contains { row in
            guard let modelID = id(row) else { return false }
            return row[keyPath: name] != modelID
        }
        guard hasDisplayNames else { return }

        var counts = [String: Int]()
        for row in rows[indices] { counts[row[keyPath: name], default: 0] += 1 }
        for index in indices {
            let title = rows[index][keyPath: name]
            guard counts[title, default: 0] > 1 || title == assistantDefault, let modelID = id(rows[index]) else {
                continue
            }
            rows[index][keyPath: name] = "\(title) (\(modelID))"
        }
    }
}

struct ModelChoice: Identifiable, Equatable, Sendable {
    enum Target: Hashable, Sendable {
        case commandLine(Aria_Daemon_V1_AssistantId, model: String?)
        case local(endpoint: String, model: String)
    }

    let id: Target
    fileprivate(set) var name: String
    let source: String
    fileprivate(set) var isChosen = false
    fileprivate var savedSpelling: String?

    var endpoint: String? {
        if case .local(let endpoint, _) = id { endpoint } else { nil }
    }

    fileprivate var assistantID: Aria_Daemon_V1_AssistantId {
        switch id {
        case .commandLine(let assistant, _): assistant
        case .local: .localModel
        }
    }

    fileprivate var modelID: String? {
        switch id {
        case .commandLine(_, let model): model
        case .local(_, let model): model
        }
    }

    var rowID: String {
        switch id {
        case .commandLine(let assistant, let model): "cli-\(assistant.rawValue)-\(model ?? "")"
        case .local(let endpoint, let model): "server-\(endpoint)-\(model)"
        }
    }

    fileprivate func matches(_ term: String) -> Bool {
        name.localizedStandardContains(term) || source.localizedStandardContains(term)
            || modelID?.localizedStandardContains(term) == true
    }

    var patch: Aria_Daemon_V1_SettingsPatch {
        var patch = Aria_Daemon_V1_SettingsPatch()
        patch.assistantID = assistantID
        if let endpoint { patch.providerEndpoint = endpoint }
        AssistantEdits.setModelID(savedSpelling ?? modelID ?? "", for: patch.assistantID, in: &patch)
        return patch
    }
}

struct ModelCatalog: Equatable {
    struct Selection: Equatable {
        let assistant: Aria_Daemon_V1_AssistantId?
        let models: [Aria_Daemon_V1_AssistantId: String]
        let endpoint: String

        init(_ settings: Aria_Daemon_V1_Settings) {
            assistant = settings.hasAssistantID ? settings.assistantID : nil
            models = Dictionary(settings.assistantModels.map { ($0.assistantID, $0.modelID) }) { _, last in last }
            endpoint = settings.providerEndpoint
        }
    }

    struct Group: Sendable, Equatable {
        struct Source: Sendable, Equatable {
            let endpoint: String?
            let models: [Aria_Daemon_V1_AssistantModel]
            let aliases: [String: String]
            let hasFailure: Bool
        }

        let assistant: Assistant
        let isFallbackAssistant: Bool
        let sources: [Source]

        init(_ message: Aria_Daemon_V1_ListModelCatalogResponse) throws {
            let assistant = try Assistant(message.assistant)
            var seen = Set<String>()
            sources = try message.sources.map { source in
                guard seen.insert(source.endpoint).inserted,
                    source.hasEndpoint == (assistant.id == .localModel),
                    !source.hasEndpoint || ProviderEndpoint.port(of: source.endpoint) != nil,
                    !source.hasFailure || source.models.isEmpty,
                    source.models.allSatisfy({ model in
                        !model.id.isEmpty && AssistantEdits.isValidModelID(model.id) && !model.name.isEmpty
                            && model.name.utf8.count <= 200
                            && !model.name.unicodeScalars.contains { $0.properties.generalCategory == .control }
                    })
                else { throw DaemonFailure.invalidResponse }
                var aliases = source.otherAliases
                if source.hasSavedAlias {
                    guard aliases.updateValue(source.savedAlias.listedID, forKey: source.savedAlias.savedID) == nil
                    else { throw DaemonFailure.invalidResponse }
                }
                if !aliases.isEmpty {
                    let ids = Set(source.models.map(\.id))
                    guard source.hasEndpoint,
                        aliases.allSatisfy({ alias, listed in
                            !alias.isEmpty && AssistantEdits.isValidModelID(alias)
                                && !ids.contains(alias) && ids.contains(listed)
                        })
                    else { throw DaemonFailure.invalidResponse }
                }
                return Source(
                    endpoint: source.hasEndpoint ? source.endpoint : nil, models: source.models,
                    aliases: aliases, hasFailure: source.hasFailure)
            }
            self.assistant = assistant
            isFallbackAssistant = message.isFallbackAssistant
        }
    }

    struct Notice: Equatable {
        let assistantID: Aria_Daemon_V1_AssistantId
        let source: String
        let status: String
    }

    private var groups: [Group] = []
    private var selection: Selection?
    private var rows: [ModelChoice] = []
    private(set) var notices: [Notice] = []
    var isEmpty: Bool { rows.isEmpty && notices.isEmpty }

    init(selection: Selection?) { self.selection = selection }

    mutating func receive(_ group: Group) {
        if let index = groups.firstIndex(where: { $0.assistant.id == group.assistant.id }) {
            groups[index] = group
            rebuild()
        } else {
            groups.append(group)
            append(group)
        }
    }

    mutating func update(_ selection: Selection) {
        guard selection != self.selection else { return }
        self.selection = selection
        rebuild()
    }

    private mutating func rebuild() {
        rows.removeAll(keepingCapacity: true)
        notices.removeAll(keepingCapacity: true)
        for group in groups { append(group) }
    }

    func assistantName(for id: Aria_Daemon_V1_AssistantId) -> String? {
        groups.first { $0.assistant.id == id }?.assistant.name
    }

    func choices(matching query: String, assistant: Aria_Daemon_V1_AssistantId? = nil) -> [ModelChoice] {
        let terms = query.split(whereSeparator: \.isWhitespace).map(String.init)
        guard assistant != nil || !terms.isEmpty else { return rows }
        return rows.filter { choice in
            (assistant == nil || choice.assistantID == assistant) && terms.allSatisfy(choice.matches)
        }
    }

    private mutating func append(_ group: Group) {
        let assistant = group.assistant
        let isActive =
            selection?.assistant.map { $0 == assistant.id } ?? (selection != nil && group.isFallbackAssistant)
        let saved = selection?.models[assistant.id] ?? ""
        if let status = assistant.status.modelNotice, assistant.id != .localModel || group.sources.isEmpty {
            notices.append(Notice(assistantID: assistant.id, source: assistant.name, status: status))
        }
        for source in group.sources {
            let server = source.endpoint
            let label =
                server.map { endpoint in
                    let address = ProviderEndpoint.address(of: endpoint)
                    return "\(assistant.name) · \(address)"
                } ?? assistant.name
            let isConfigured = server == nil || server == selection?.endpoint
            let listed = isConfigured ? (source.aliases[saved] ?? saved) : ""
            if source.hasFailure {
                notices.append(Notice(assistantID: assistant.id, source: label, status: "Couldn’t load models"))
                if server != nil { continue }
            }
            if server != nil, source.models.isEmpty {
                notices.append(Notice(assistantID: assistant.id, source: label, status: "No models"))
            }
            let start = rows.count
            if server == nil, !assistant.needsModel {
                rows.append(
                    ModelChoice(
                        id: .commandLine(assistant.id, model: nil), name: ModelLabels.assistantDefault, source: label,
                        isChosen: isActive && listed.isEmpty))
            }
            var seen = Set<String>()
            for model in source.models where seen.insert(model.id).inserted {
                let target: ModelChoice.Target =
                    server.map { .local(endpoint: $0, model: model.id) }
                    ?? .commandLine(assistant.id, model: model.id)
                rows.append(
                    ModelChoice(
                        id: target, name: model.name, source: label,
                        isChosen: isActive && listed == model.id,
                        savedSpelling: listed == model.id && saved != listed ? saved : nil))
            }
            if !listed.isEmpty, !seen.contains(listed) {
                let target: ModelChoice.Target =
                    server.map { .local(endpoint: $0, model: listed) }
                    ?? .commandLine(assistant.id, model: listed)
                rows.append(
                    ModelChoice(
                        id: target, name: listed, source: server == nil ? label : "\(label) · Not listed",
                        isChosen: isActive))
            }
            ModelLabels.distinguish(in: &rows, from: start, name: \.name, id: \.modelID)
        }
    }
}

extension Assistant.Status {
    fileprivate var modelNotice: String? {
        switch self {
        case .ready, .modelUnset: nil
        case .notInstalled: "Not installed"
        case .signedOut: "Signed out"
        case .notConfigured: "Not set up"
        case .unreachable: "Not responding"
        case .modelMissing: "Model unavailable"
        case .unchecked: "Status unknown"
        }
    }
}

extension ChatClient {
    static let listModelCatalogRequest = Aria_Daemon_V1_ListModelCatalogRequest.with {
        $0.supportedIds = Aria_Daemon_V1_AssistantId.supported
    }

    static func listModelCatalog(_ receive: @escaping @MainActor @Sendable (ModelCatalog.Group) -> Void) async throws {
        try await DaemonTransport.call(timeout: .seconds(40)) { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .listModelCatalog(request: ClientRequest(message: listModelCatalogRequest), options: options) {
                    try await readModelCatalog($0.messages, receive: receive)
                }
        }
    }

    static func readModelCatalog<Messages: AsyncSequence>(
        _ messages: Messages, receive: @MainActor (ModelCatalog.Group) -> Void
    ) async throws where Messages.Element == Aria_Daemon_V1_ListModelCatalogResponse {
        var seen = Set<Aria_Daemon_V1_AssistantId>()
        var hasInvalidGroup = false
        for try await message in messages {
            try Task.checkCancellation()
            do {
                let group = try ModelCatalog.Group(message)
                guard seen.insert(group.assistant.id).inserted else { throw DaemonFailure.invalidResponse }
                await receive(group)
            } catch DaemonFailure.invalidResponse {
                hasInvalidGroup = true
            }
        }
        try Task.checkCancellation()
        guard !seen.isEmpty, !hasInvalidGroup else { throw DaemonFailure.invalidResponse }
    }
}

extension DaemonSettings {
    func setDefaultModel(_ choice: ModelChoice, changeServer: Bool = false) async -> Bool {
        let patch = choice.patch
        let answer = await submit { base in
            changeServer || !patch.changesModelServer(of: base) ? patch : nil
        }
        guard let answer, answer.assistantID == patch.assistantID,
            AssistantEdits.modelID(in: answer) == patch.assistantModels.first?.modelID
        else { return false }
        return !patch.hasProviderEndpoint || answer.providerEndpoint == patch.providerEndpoint
    }
}
