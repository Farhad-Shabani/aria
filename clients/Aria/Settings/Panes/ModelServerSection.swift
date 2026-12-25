import SwiftUI
import os

@MainActor
final class ModelServerSearch: ObservableObject {
    enum State: Equatable {
        case idle, searching
        case finished([FoundModelServer])
        case failed
    }

    private static let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "ModelServerSearch")

    @Published private(set) var state: State = .idle

    private let find: @MainActor () async throws -> [FoundModelServer]
    private var searchID: UUID?

    init(find: @escaping @MainActor () async throws -> [FoundModelServer] = ChatClient.modelServers) {
        self.find = find
    }

    var found: [FoundModelServer] {
        guard case .finished(let servers) = state else { return [] }
        return servers
    }

    func search() async -> [FoundModelServer]? {
        let searchID = UUID()
        self.searchID = searchID
        state = .searching
        do {
            let servers = try await find()
            guard !Task.isCancelled, self.searchID == searchID else { return nil }
            state = .finished(servers)
            return servers
        } catch {
            guard !Task.isCancelled, self.searchID == searchID else { return nil }
            Self.log.error("Model server search failed: \(String(describing: error), privacy: .private)")
            state = .failed
            return nil
        }
    }

    /// Checks `base` inside the edit so a server chosen while the search ran stays.
    static func useFirst(of found: [FoundModelServer]) -> DaemonSettings.Edit {
        { base in
            var patch = Aria_Daemon_V1_SettingsPatch()
            if base.providerEndpoint.isEmpty, let first = found.first {
                patch.providerEndpoint = first.endpoint
            }
            return patch
        }
    }
}

struct ModelServerSection: View {
    let editor: SettingsEditor
    @StateObject private var search = ModelServerSearch()
    @State private var isEnteringPort = false
    @State private var portText = ""
    @FocusState private var isPortFocused: Bool

    private enum Selection: Hashable {
        case server(String)
        case otherPort
    }

    private var endpoint: String { editor.snapshot.providerEndpoint }

    var body: some View {
        Section {
            LabeledContent {
                HStack {
                    searchButton
                    if Self.offersOtherServers(search.found, endpoint: endpoint), !isEnteringPort, !isPortFocused {
                        serverPicker
                    } else {
                        portField
                    }
                }
            } label: {
                Text("Port")
                if let detail = Self.detail(endpoint: endpoint, search: search.state) {
                    Text(detail)
                }
            }
        } header: {
            Text("Model Server")
        } footer: {
            Text("Text cleanup’s model uses this server too.")
        }
        .task {
            showPort()
            if endpoint.isEmpty { await searchAndUse() }
        }
        .onChange(of: endpoint) { showPort() }
    }

    private var serverPicker: some View {
        let found = search.found
        return Picker("Port", selection: Binding(get: { Selection.server(endpoint) }, set: { select($0) })) {
            if !found.contains(where: { $0.endpoint == endpoint }) {
                Text(Self.label(endpoint: endpoint)).tag(Selection.server(endpoint))
            }
            ForEach(found, id: \.endpoint) { server in
                Text(Self.label(server)).tag(Selection.server(server.endpoint))
            }
            Text("Other Port…").tag(Selection.otherPort)
        }
        .labelsHidden()
    }

    private var portField: some View {
        TextField("Port", text: $portText, prompt: Text("11434"))
            .labelsHidden()
            .multilineTextAlignment(.trailing)
            .focused($isPortFocused)
            .onAppear { if isEnteringPort { isPortFocused = true } }
            .onSubmit { usePort() }
            .onChange(of: isPortFocused) { _, focused in
                if !focused { usePort() }
            }
    }

    @ViewBuilder private var searchButton: some View {
        if search.state == .searching {
            ProgressView()
                .controlSize(.small)
        } else {
            Button("Search Again", systemImage: "arrow.clockwise") {
                Task { await searchAndUse() }
            }
            .labelStyle(.iconOnly)
            .buttonStyle(.borderless)
            .foregroundStyle(.secondary)
            .help("Search Again")
        }
    }

    static func detail(endpoint: String, search: ModelServerSearch.State) -> String? {
        switch search {
        case .idle: return nil
        case .searching: return "Looking for a model server on your Mac…"
        case .failed: return "Aria couldn’t look for model servers. Try again."
        case .finished(let found):
            if found.count > 1 { return "Found \(found.count) model servers" }
            guard let server = found.first else { return "No model server answered on the usual ports" }
            if server.endpoint == endpoint { return "Found on your Mac · \(models(server))" }
            return "Found a model server on port \(server.port)"
        }
    }

    static func offersOtherServers(_ found: [FoundModelServer], endpoint: String) -> Bool {
        endpoint.isEmpty ? found.count > 1 : found.contains { $0.endpoint != endpoint }
    }

    static func label(_ server: FoundModelServer) -> String {
        "Port \(server.port) · \(models(server))"
    }

    static func label(endpoint: String) -> String {
        ProviderEndpoint.port(of: endpoint).map { "Port \($0)" } ?? endpoint
    }

    private static func models(_ server: FoundModelServer) -> String {
        switch server.modelCount {
        case 0: "No models yet"
        case 1: "1 model"
        default: "\(server.modelCount) models"
        }
    }

    private func select(_ selection: Selection) {
        switch selection {
        case .server(let endpoint):
            save(endpoint)
        case .otherPort:
            isEnteringPort = true
        }
    }

    private func showPort() {
        guard !isPortFocused else { return }
        portText = currentPort
    }

    private var currentPort: String {
        ProviderEndpoint.port(of: endpoint).map(String.init) ?? ""
    }

    private func searchAndUse() async {
        guard let found = await search.search(), !found.isEmpty else { return }
        await editor.store.edit(ModelServerSearch.useFirst(of: found))
    }

    private func usePort() {
        isEnteringPort = false
        guard let port = ProviderEndpoint.port(portText) else {
            portText = currentPort
            return
        }
        save(ProviderEndpoint.endpoint(port: port, keepingHostOf: endpoint))
        // The person can still say no, so the field keeps the server in use until they agree.
        portText = currentPort
        isPortFocused = false
    }

    private func save(_ endpoint: String) {
        guard endpoint != self.endpoint else { return }
        editor.set(\.providerEndpoint, to: endpoint)
    }
}
