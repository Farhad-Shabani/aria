import SwiftUI

struct SpeechModelPicker: View {
    /// Tags the server's row, which names no local engine.
    private static let serverTag = "server"

    @ObservedObject var setup: SetupStatus
    @ObservedObject var engineChange: SttEngineChange
    let download: ModelDownload
    let language: String
    /// Set while `language` waits for a model that understands it.
    let waiting: String?
    /// The model to download for `waiting`.
    let offer: SpeechModels.Model?
    let note: String?
    @EnvironmentObject private var runner: SetupRunner
    @EnvironmentObject private var store: AllSettings
    @State private var confirmation: String?

    private var models: SpeechModels { setup.speechModels }

    private var offered: SpeechModels { models.offering(language) }

    private var target: SpeechModels.Model? {
        engineChange.engine.flatMap(models.model)
    }

    private var usesServer: Bool { setup.sttRunsOn == .server }

    private var shown: String {
        if usesServer { return Self.serverTag }
        return models.shown(changingTo: engineChange.runningEngine ?? offer?.id)?.id ?? ""
    }

    var body: some View {
        LabeledContent {
            HStack {
                accessory
                picker
            }
        } label: {
            Text(SettingsRow.speechModel.title)
            status
        }
        .onChange(of: engineChange.state) { _, state in
            guard case .failed(let message) = state, target != nil else { return }
            NSAccessibility.announce(message)
        }
        .onChange(of: models.current) { previous, current in
            guard previous != nil, let model = current.flatMap(models.model) else { return }
            NSAccessibility.announce(note ?? "Using \(model.label)")
        }
        .onChange(of: shown) { confirmation = nil }
        .settingsRow(.speechModel)

        if let upgradeRow {
            upgradeRow
        } else if let message = confirmation {
            Label {
                Text(message)
            } icon: {
                Image(systemName: "checkmark.circle.fill").foregroundStyle(.tint)
                    .accessibilityHidden(true)
            }
            .task {
                do {
                    try await Task.sleep(for: .seconds(3))
                } catch {
                    return
                }
                confirmation = nil
            }
        }
    }

    var upgradeRow: ModelDownloadRow? {
        guard !engineChange.isRunning, let upgrade = models.upgrade else { return nil }
        let engine = models.current
        return ModelDownloadRow(
            id: upgrade.id, title: upgrade.title, detail: upgrade.detail, download: download,
            upgradeLabel: upgrade.label
        ) {
            await setup.refresh()
            let message = "\(upgrade.label) upgraded"
            NSAccessibility.announce(message)
            if !usesServer, models.current == engine, models.upgrade == nil { confirmation = message }
        }
    }

    /// The rest of a switch takes only a moment, so it gets a spinner and no Cancel.
    @ViewBuilder
    private var accessory: some View {
        if let target, engineChange.isRunning {
            switch engineChange.state {
            case .downloading:
                Button("Cancel") { engineChange.cancel() }
            case .finishing:
                ProgressView()
                    .controlSize(.small)
                    .accessibilityLabel("Switching to \(target.label)")
            case .idle, .failed:
                EmptyView()
            }
        } else if let offer {
            Button("Download") {
                store.changeSpeechModel(offer.id, language: waiting, installedOnly: false)
            }
            .accessibilityLabel("Download \(offer.label)")
            .disabled(runner.isRunning)
        } else if !usesServer, let download = models.currentDownload {
            Button("Download") {
                engineChange.start(download.id) { await setup.refresh() }
            }
            .accessibilityLabel("Download \(download.label)")
            .disabled(runner.isRunning)
        }
    }

    @ViewBuilder
    private var status: some View {
        if let reason = store.control(.speechModel)?.offReason {
            Text(reason)
        } else if let target, case .downloading(let transfer) = engineChange.state {
            if let transfer {
                Text(
                    "Downloading \(target.label)… \(transfer.progress)"
                )
                .monospacedDigit()
                ProgressView(value: transfer.fraction)
                    .accessibilityLabel("Downloading \(target.label)")
            } else {
                Text("Downloading \(target.label)…")
            }
        } else if case .failed(let message) = engineChange.state, target != nil {
            Text(message).foregroundStyle(.failure)
        } else if !engineChange.isRunning, let note {
            Text(note)
        }
    }

    private var picker: some View {
        Picker(SettingsRow.speechModel.title, selection: Binding(get: { shown }, set: { choose($0) })) {
            if usesServer {
                Text(store.control(.speechModel)?.value ?? "").tag(Self.serverTag)
            }
            ForEach(offered.onMac) { model in
                Text(model.label).tag(model.id)
            }
            if !offered.toDownload.isEmpty {
                Section("Download") {
                    ForEach(offered.toDownload) { model in
                        let size = model.size ?? ""
                        Text("\(model.label)   \(Text(size).foregroundStyle(.secondary))")
                            .accessibilityLabel("\(model.label), download size: \(size)")
                            .tag(model.id)
                    }
                }
            }
        }
        .labelsHidden()
        .fixedSize()
        .disabled(usesServer || runner.isRunning || engineChange.isRunning)
    }

    private func choose(_ id: String) {
        guard id != models.current, models.model(id) != nil else { return }
        store.changeSpeechModel(id, language: waiting, installedOnly: false)
    }
}
