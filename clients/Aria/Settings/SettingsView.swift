import SwiftUI

struct SettingsView: View {
    @ObservedObject var settings: DaemonSettings
    @ObservedObject var poller: StatusPoller
    let phonePairing: PhonePairing
    let updates: UpdateController
    let promptHotkeys: PromptHotkeys
    let askChord: ChordBinding
    let paletteChord: ChordBinding
    @ObservedObject var setupStatus: SetupStatus
    let modelDownload: ModelDownload
    let sttEngineChange: SttEngineChange
    let setupState: SetupState
    let openSetup: () -> Void
    let voices: VoiceProfiles
    let serverStt: ServerStt
    @ObservedObject var stats: StatsState
    @ObservedObject var settingsHealth: SettingsHealth
    @ObservedObject var paneRequest: SettingsPaneRequest
    @StateObject private var assistantCatalog = AssistantCatalog()
    @State private var history = SettingsHistory(current: .pane(.general))
    @State private var revealed: SettingsRow?
    @State private var focusRequest: SettingsRow?
    @State private var requestedLanguage: String?

    private var setupItems: [SetupItem] {
        SetupItem.all(setup: setupStatus, health: settingsHealth, poller: poller)
    }

    private var showsStats: Bool {
        settings.offersStats && settings.snapshot?.statsEnabled == true && !stats.phase.hasNothingToShow
    }

    var body: some View {
        SidebarWindow {
            SettingsSidebar(
                selection: Binding(get: { history.current.pane }, set: { history.open(.pane($0)) }),
                daemon: poller.state,
                items: setupItems,
                showsStats: showsStats,
                reveal: reveal,
                focusRequest: $focusRequest
            )
        } detail: {
            ScrollViewReader { proxy in
                page.environment(\.settingsScroll, proxy)
            }
            .environment(\.revealedRow, $revealed)
            .environment(\.focusRequest, $focusRequest)
            .safeAreaInset(edge: .top, spacing: 0) {
                VStack(spacing: 8) {
                    SettingsAttentionView(poller: poller)
                }
                .padding(.horizontal, 20)
                .padding(.vertical, 4)
            }
            .toolbar {
                ToolbarItemGroup(placement: .navigation) {
                    Button("Back", systemImage: "chevron.left") { history.goBack() }
                        .disabled(!history.canGoBack)
                        .keyboardShortcut("[", modifiers: .command)
                    Button("Forward", systemImage: "chevron.right") { history.goForward() }
                        .disabled(!history.canGoForward)
                        .keyboardShortcut("]", modifiers: .command)
                }
            }
        }
        .onChange(of: history.current) { _, page in
            // A row that has left the screen can't clear its own reveal or
            // focus request, so a page that doesn't show the row drops both.
            if let revealed, !page.shows(revealed) { self.revealed = nil }
            if let focusRequest, !page.shows(focusRequest) { self.focusRequest = nil }
            if !page.shows(.language) { requestedLanguage = nil }
        }
        .onChange(of: history.current.pane) { leaveMissingPane() }
        .onChange(of: setupItems.isEmpty, initial: true) { leaveMissingPane() }
        .onChange(of: showsStats) { leaveMissingPane() }
        .onChange(of: paneRequest.destination, initial: true) { openRequestedPage() }
        .onDisappear { requestedLanguage = nil }
        // The speech model comes from the settings file, and another client can change it.
        .onChange(of: settingsHealth.status?.revision) { Task { await setupStatus.refresh() } }
        .task { await stats.run() }
        .task { await settings.sync() }
        .task { await assistantCatalog.load() }
        // Recheck readiness when the CLI, phone, or settings file changes the assistant or model.
        .onChange(of: settings.confirmed.map(AssistantChoice.init)) { old, _ in
            guard old != nil else { return }
            Task { await assistantCatalog.checkConfirmedSelection(in: settings) }
        }
        .onChange(of: poller.state) { _, state in
            guard state == .running else { return }
            Task { await assistantCatalog.checkAgain(selected: settings.snapshot?.assistantID) }
        }
        // Returning from System Settings or closing the setup window both
        // make this window key, and either may have finished a step.
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didBecomeKeyNotification)) { _ in
            // `aria stats reset` sends no event.
            stats.reload()
            Task {
                await settings.sync()
                await setupStatus.refresh()
                await voices.refresh()
                await assistantCatalog.checkAgain(selected: settings.snapshot?.assistantID)
            }
        }
    }

    @ViewBuilder
    private var page: some View {
        switch history.current {
        case .pane(let pane): page(pane)
        case .assistant: AssistantSettings(settings: settings, catalog: assistantCatalog)
        case .storage:
            StorageSettings(setup: setupStatus)
        case .item(let pane, let id): item(id, in: pane)
        }
    }

    @ViewBuilder
    private func item(_ id: String, in pane: SettingsPane) -> some View {
        let snapshot = settings.snapshot
        switch pane {
        case .apps
        where snapshot.flatMap({ ApplicationOverrideEdits.overrides(for: id, in: $0.applicationOverrides) }) != nil:
            ApplicationSettings(bundleID: id, settings: settings)
                .id(id)
        case .prompts where snapshot.flatMap({ PromptEdits.entry(id, in: $0.prompts) }) != nil:
            PromptSettings(id: id, settings: settings, hotkeys: promptHotkeys)
                .id(id)
        default:
            // A pane with no item pages, or an item removed since it opened.
            page(pane)
        }
    }

    @ViewBuilder
    private func page(_ pane: SettingsPane) -> some View {
        let openPrompt = { history.open(.item(.prompts, id: $0)) }
        switch pane {
        case .stats: StatsSettings(stats: stats)
        case .finishSetup:
            FinishSetupSettings(
                items: setupItems, download: modelDownload, downloaded: setupStatus.refresh,
                health: settingsHealth, open: { history.open(.pane($0)) })
        case .general:
            GeneralSettings(
                settings: settings,
                openAssistant: { history.open(.assistant) },
                openStorage: { history.open(.storage) },
                openSetup: openSetup)
        case .dictation:
            DictationSettings(settings: settings)
        case .recognition:
            RecognitionSettings(
                settings: settings, voices: voices, serverStt: serverStt,
                setup: setupStatus, engineChange: sttEngineChange, download: modelDownload,
                requestedLanguage: $requestedLanguage)
        case .shortcuts:
            ShortcutsSettings(
                settings: settings,
                askChord: askChord,
                paletteChord: paletteChord,
                openPrompt: openPrompt
            )
        case .prompts:
            PromptsSettings(settings: settings, selected: selection(for: .prompts), open: openPrompt)
        case .apps:
            AppsSettings(settings: settings, selected: selection(for: .apps)) {
                history.open(.item(.apps, id: $0))
            }
        case .privacy: PrivacySettings(settings: settings, stats: stats)
        case .phone: PhoneSettings(pairing: phonePairing, settings: settings)
        case .about: AboutSettings(updates: updates)
        }
    }

    private func openRequestedPage() {
        switch paneRequest.destination {
        case .pane(.stats) where !showsStats: focus(on: .keepUsageStats)
        case .pane(let pane): history.open(.pane(pane))
        case .row(let row): focus(on: row)
        case .language(let language):
            requestedLanguage = language
            reveal(.language)
        case nil: return
        }
        paneRequest.destination = nil
    }

    private func focus(on row: SettingsRow) {
        reveal(row)
        focusRequest = row
    }

    private func reveal(_ row: SettingsRow) {
        history.open(.pane(row.pane))
        revealed = row
    }

    /// Back can revisit a pane that no longer exists.
    private func leaveMissingPane() {
        let isMissing =
            switch history.current.pane {
            case .stats: !showsStats
            case .finishSetup: setupItems.isEmpty
            default: false
            }
        if isMissing { history.replace(with: .pane(.general)) }
    }

    private func selection(for pane: SettingsPane) -> Binding<String?> {
        Binding(get: { history.selectedItem(in: pane) }, set: { history.selectItem($0, in: pane) })
    }
}
