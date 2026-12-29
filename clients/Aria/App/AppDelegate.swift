import AppKit
import Combine
import SwiftUI
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "AppDelegate")

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    let settings = WindowPresentation()
    let settingsPaneRequest = SettingsPaneRequest()
    let setup = WindowPresentation()
    let setupRunner = SetupRunner()
    lazy var setupState: SetupState = SetupState(
        effects: .live(openAria: { [weak self] in self?.palette.open() }), runner: setupRunner)
    let setupStatus = SetupStatus()
    lazy var announcements = ReleaseAnnouncements(setup: setupStatus)
    lazy var modelDownload = ModelDownload(effects: .live, runner: setupRunner)
    lazy var sttEngineChange = SttEngineChange(effects: .live, runner: setupRunner)
    let voices: VoiceProfiles
    lazy var serverStt = ServerStt(effects: .live, setup: setupStatus, runner: setupRunner)
    let updates = UpdateController()
    let history = HistoryState(effects: HistoryClient.effects)
    let chats = Chats(effects: .live)
    let stats = StatsState(effects: .live)

    private static let setupOfferedKey = "setupOffered"

    private let dockPresence = DockPresence()
    private let events = DaemonEvents()
    private let panel = FloatingPanel(
        width: OverlayStyle.captionWidth, bottomMargin: OverlayStyle.captionBottomMargin)
    let status: StatusController
    let systemTranscriptionStatus: SystemTranscriptionStatus
    let unsavedTranscripts: UnsavedTranscripts
    let endedSessions: EndedSessions
    let transcriptChats = TranscriptChats(read: HistoryClient.transcriptChat)
    private let callEffects: CallPresenter.Effects
    private(set) lazy var callPresenter = CallPresenter(
        status: systemTranscriptionStatus, endedSessions: endedSessions, unsaved: unsavedTranscripts,
        page: CallPageModel(chats: transcriptChats), effects: callEffects)
    private var callPanel: CallPanel?
    private let recordingCaret = RecordingCaretController()
    private let ghost = GhostController()
    private(set) lazy var askShortcut: PressController = PressController(
        events: events,
        operation: .ask(
            chats, target: { [weak self] in self?.palette.askTarget },
            show: { [weak self] in self?.palette.showChat() },
            feedback: { [weak self] in self?.status.askFeedback($0) }))
    let promptHotkeys: PromptHotkeys
    private var caption = CaptionState()
    private var shownCommitted: String?
    private var shownProvisional: String?
    private var expiryTimer: Timer?
    private var daemonSettings: DaemonSettings?
    private var askChordChange: AnyCancellable?
    private var writerChange: AnyCancellable?
    private var promptsChange: AnyCancellable?
    private var runsChange: AnyCancellable?
    private var statsSettingChange: AnyCancellable?
    private var statsDateChange: AnyCancellable?
    private(set) lazy var allSettings = AllSettings(
        voices: voices, setup: setupStatus, engineChange: sttEngineChange, microphones: Microphones(),
        health: settingsHealth,
        effects: .live(loginItem: LoginItem(), updates: updates))
    private(set) lazy var palette = PaletteController(
        prompts: promptHotkeys, ask: askShortcut, systemTranscription: systemTranscriptionStatus, history: history,
        chats: chats, unsaved: unsavedTranscripts, endedSessions: endedSessions, transcriptChats: transcriptChats,
        events: events,
        setup: setupStatus, allSettings: allSettings, stats: stats, announcements: announcements,
        openSettings: { [weak self] in self?.openSettings($0) },
        openSetup: { [weak self] in self?.setup.request() },
        showLiveTranscript: { [weak self] in self?.callPresenter.showLarge($0) },
        willOpen: { [weak self] in self?.callPresenter.collapse() },
        delivered: { [weak status] outcome in status?.noteDelivery(outcome) },
        openedByShortcut: { [weak self] in self?.setupState.shortcutOpenedAria() })
    lazy var settingsHealth = SettingsHealth(
        effects: .live(reloadSettings: { [weak self] in await self?.daemonSettings?.sync() }))

    override convenience init() {
        self.init(callEffects: .init())
    }

    init(callEffects: CallPresenter.Effects) {
        self.callEffects = callEffects
        promptHotkeys = PromptHotkeys(events: events)
        voices = VoiceProfiles(effects: .live)
        let status = StatusController(events: events, effects: .live(prompts: promptHotkeys))
        self.status = status
        systemTranscriptionStatus = SystemTranscriptionStatus(events: events)
        unsavedTranscripts = UnsavedTranscripts(events: events)
        endedSessions = EndedSessions(events: events)
        super.init()
        for window in [settings, setup] {
            window.willOpen = { [weak self] in
                self?.palette.cancelTranscriptOpening()
                self?.callPresenter.uncoverWindows()
            }
        }
        events.onChat { [weak self] event in
            self?.chats.apply(event)
            if event?.stage == .replied { self?.stats.reload() }
            guard let event, event.hasHistoryEntryID else { return }
            self?.history.askSaved()
        }
        events.onStreamOpened { [weak chats, weak stats] in
            chats?.reconnected()
            stats?.reload()
        }
        events.onSessionTranscript { [weak self] session in
            guard let self else { return }
            palette.transcriptChanged(of: session)
            callPresenter.page.transcriptChanged(of: session)
        }
        status.elsewhere = .init(
            shows: { [weak self] ticket in
                guard let self else { return false }
                return palette.shows(ticket: ticket) || endedSessions.shows(ticket: ticket)
            },
            awaitsTicket: { [weak self] in
                guard let self else { return false }
                return palette.awaitsTicket || endedSessions.awaitsTicket
            })
        events.onHotkey { [weak self] combo in
            self?.run(combo)
        }
        events.onDictation { [weak self] event in
            guard let event, [.delivered, .failed, .cancelled].contains(event.stage) else { return }
            self?.history.dictationEnded()
            if event.stage == .delivered { self?.stats.reload() }
        }
        events.onSystemTranscription { [weak self] event in
            guard let event, [.started, .stopped, .failed].contains(event.stage) else { return }
            self?.history.systemTranscriptionChanged()
            if event.stage == .stopped { self?.stats.reload() }
        }
        statsDateChange = Publishers.MergeMany(
            [.NSCalendarDayChanged, .NSSystemTimeZoneDidChange].map {
                NotificationCenter.default.publisher(for: $0)
            }
        )
        .receive(on: DispatchQueue.main)
        .sink { [weak stats] _ in stats?.reload() }
    }

    private func openSettings(_ destination: SettingsPaneRequest.Destination?) {
        if let destination { settingsPaneRequest.destination = destination }
        settings.request()
    }

    private func followCalls() {
        endedSessions.afterCall = { [weak self] in
            // Before the settings arrive, this only names the prompt. The daemon decides which one
            // runs.
            guard let settings = self?.daemonSettings?.snapshot else {
                return .init(name: PromptSource.builtInNoteTitle)
            }
            return AfterCallPrompt.prompt(in: settings)
        }
        endedSessions.assistant = { [weak self] in self?.daemonSettings?.assistantInUse }
        callPanel = CallPanel(
            presenter: callPresenter,
            links: .init(
                openInSearchBar: { [weak self] in self?.palette.show(entry: $0) },
                prompts: { [weak self] in self?.enabledPrompts ?? [] },
                copy: Pasteboard.copyConcealed,
                speakerFixes: setupStatus.$speakerModel.map { .init($0) }.eraseToAnyPublisher(),
                openSpeakerSettings: { [weak self] in
                    NSApp.activate(ignoringOtherApps: true)
                    self?.openSettings(.pane(.recognition))
                },
                openSettingsFile: { [weak self] in
                    NSApp.activate(ignoringOtherApps: true)
                    Task { await self?.settingsHealth.openSettingsFile { self?.openSettings(nil) } }
                }))
        callPresenter.update()
    }

    private var enabledPrompts: [Aria_Daemon_V1_Prompt] {
        daemonSettings?.snapshot?.prompts.entries.filter(\.enabled) ?? []
    }

    /// Before the first snapshot no action holds a combo, so nothing runs.
    private func run(_ combo: ShortcutCombo) {
        guard let snapshot = daemonSettings?.snapshot else { return }
        switch ComboAction(combo: combo, in: snapshot) {
        case .ask: askShortcut.press()
        case .palette: palette.press()
        case nil: break
        }
    }

    /// A menu bar scene body sits idle while the menu is closed, so the
    /// stored chords are watched rather than read through a SwiftUI
    /// `onChange`.
    func trackHotkeys(_ settings: DaemonSettings) {
        self.daemonSettings = settings
        events.onSettings { [weak self] status in
            guard let health = self?.settingsHealth else { return }
            Task { await health.receive(status) }
        }
        events.onStreamOpened { [weak self] in
            guard let health = self?.settingsHealth else { return }
            Task { await health.streamOpened() }
        }
        askChordChange = settings.$snapshot
            .map { $0?.askShortcut.storedChord }
            .sink { [weak self] chord in
                Task { @MainActor in self?.askShortcut.chord.bind(chord) }
            }
        writerChange = settings.$assistantInUse
            .removeDuplicates()
            .receive(on: DispatchQueue.main)
            .sink { [weak self] _ in self?.callPresenter.update() }
        promptsChange = settings.$snapshot
            .map { $0?.prompts.entries }
            .removeDuplicates()
            .receive(on: DispatchQueue.main)
            .sink { [weak self] _ in self?.callPanel?.menu.follow() }
        runsChange = Publishers.Merge3(
            palette.promptRun.objectWillChange, chats.objectWillChange, endedSessions.runsChanged
        )
        .receive(on: DispatchQueue.main)
        .sink { [weak status] _ in MainActor.assumeIsolated { status?.elsewhereChanged() } }
        statsSettingChange = settings.$snapshot
            .compactMap { $0 }
            .sink { [weak self, weak settings] shown in
                self?.stats.settingChanged(
                    isOn: shown.statsEnabled, isConfirmedOn: settings?.confirmed?.statsEnabled ?? false)
            }
        promptHotkeys.track(settings)
        allSettings.track(settings)
        palette.track(settings)
    }

    func applicationWillTerminate(_ notification: Notification) {
        do {
            try DaemonProcess.signalStop()
        } catch {
            log.error("Daemon not stopped on quit: \(String(describing: error), privacy: .private)")
        }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        dockPresence.start()
        let launchKind = NSAppleEventManager.shared().currentAppleEvent?
            .paramDescriptor(forKeyword: keyAEPropData)?.enumCodeValue
        if launchKind != keyAELaunchedAsLogInItem { palette.open() }
        UserDefaults.standard.register(defaults: [CaptionState.enabledKey: CaptionState.isEnabledByDefault])

        caption.setEnabled(UserDefaults.standard.bool(forKey: CaptionState.enabledKey))
        events.onCaption { [weak self] snapshot in
            guard let self else { return }
            caption.apply(snapshot, now: ProcessInfo.processInfo.systemUptime)
            render()
        }
        let timer = Timer(timeInterval: 0.25, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.caption.expire(now: ProcessInfo.processInfo.systemUptime)
                self.render()
            }
        }
        RunLoop.main.add(timer, forMode: .common)
        expiryTimer = timer
        // The Settings toggle writes to UserDefaults; react without waiting
        // for the next caption. The notification can arrive on any thread.
        NotificationCenter.default.addObserver(
            forName: UserDefaults.didChangeNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.caption.setEnabled(UserDefaults.standard.bool(forKey: CaptionState.enabledKey))
                self.render()
            }
        }

        events.onDictation { [weak self] event in
            guard let self, let event else { return }
            setupState.dictationEvent(event)
        }

        events.onSpeaker { [weak self] event in
            guard let self, let event else { return }
            setupState.speakerEvent(event)
            voices.speakerEvent(event)
        }

        status.start()
        recordingCaret.start(events: events)
        ghost.start(events: events)
        followCalls()
        events.start()
        offerSetup()
    }

    private func offerSetup() {
        let defaults = UserDefaults.standard
        Task { [weak self] in
            do {
                let inspection = try await SetupClient.inspect()
                self?.setupStatus.show(inspection)
                let offeredBefore = defaults.bool(forKey: Self.setupOfferedKey)
                guard SetupState.shouldOffer(inspection, offeredBefore: offeredBefore) else { return }
                defaults.set(true, forKey: Self.setupOfferedKey)
                self?.setup.request()
            } catch {
                log.error("Setup inspection failed: \(String(describing: error), privacy: .private)")
            }
        }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        // AppKit restores a minimized window only when this returns true.
        if DockPresence.needsDockIcon(windows: sender.windows) { return true }
        palette.open()
        return false
    }

    private func render() {
        guard caption.finalized != shownCommitted || caption.provisional != shownProvisional else {
            return
        }
        shownCommitted = caption.finalized
        shownProvisional = caption.provisional
        if caption.finalized.isEmpty && caption.provisional.isEmpty {
            panel.hide()
        } else {
            panel.show(CaptionView(finalized: caption.finalized, provisional: caption.provisional))
        }
    }
}

extension UnlabeledSpeakersNote.Fix {
    init(_ speakerModel: SpeakerModelState) {
        switch speakerModel {
        case .absent, .unknown: self = .download
        case .onDisk: self = .nextTranscription
        case .external: self = .settingsFile
        }
    }
}
