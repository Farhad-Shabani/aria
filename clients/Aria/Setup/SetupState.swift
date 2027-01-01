import Foundation
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "SetupState")

/// The setup wizard, step by step. Decisions live here; the OS effects are
/// injected so tests can walk every step without a daemon.
@MainActor
final class SetupState: ObservableObject {
    struct Effects {
        var inspect: () async throws -> Aria_Setup_V1_Inspection
        var apply:
            (Aria_Setup_V1_ApplyRequest, @escaping @Sendable (Aria_Setup_V1_SetupEvent) -> Void) async throws
                -> Aria_Setup_V1_Summary
        var ariaKeyState: () async -> AriaKeyState
        var openPrivacySettings: (AriaKeyState) -> Void
        var speakers: () async throws -> [EnrolledSpeaker]
        var enroll: (String) async throws -> Void
        /// Returns what to tell the user when launch at login could not be enabled.
        var launchAtLogin: () -> String?
        /// Asks for an administrator's password. Returns what to tell the
        /// user when the command did not land.
        var installCommandLineTool: () -> String?
        /// Nil when unknown, as while pairing is off.
        var hasPairedPhone: () async -> Bool?
        var openAria: () -> Void
        var waitForGrant: () async throws -> Void = { try await Task.sleep(for: .seconds(1)) }
    }

    enum Step: Hashable {
        case inspecting
        case intro
        case welcome
        case choices
        case applying
        case grant
        case voice
        case tryOut
        case phone
        case openAria
        case done
        case failed(String)
    }

    /// Something that landed during the walk, which the sea answers.
    struct News: Equatable {
        enum Kind {
            case installed
            case accessAllowed
            case wordsTyped
            case phonePaired
        }

        let kind: Kind
        let at: Date
    }

    private static let revisitable: Set<Step> = [.grant, .voice, .tryOut, .phone, .openAria]

    struct InstallRow: Equatable {
        enum Progress: Equatable {
            case pending
            case running
            case done
        }

        let step: Aria_Setup_V1_Step
        let title: String
        let progress: Progress
    }

    private static let installSteps: [(step: Aria_Setup_V1_Step, title: String)] = [
        (.settings, "Settings"), (.models, "Models"), (.service, "Background service"),
    ]

    @Published private(set) var step: Step = .inspecting {
        didSet {
            isMovingForward = step.order >= oldValue.order
            progress.record(step)
            if step == .inspecting { forgetLastWalk() }
            retrace(step)
            // Access granted after Skip on Allow Access still reaches Try Dictation and Open Aria.
            if step == .tryOut, !isHotkeyReady { watchGrant() }
        }
    }
    @Published private(set) var progress = SetupProgress()
    /// Whether the last step change moved ahead, so pages slide the right way.
    @Published private(set) var isMovingForward = true
    @Published private(set) var inspection = Aria_Setup_V1_Inspection()
    /// New engines bring a new model list, so the download picks start over.
    @Published var selections = Aria_Setup_V1_Selections() {
        didSet {
            let hasNewEngine =
                oldValue.sttEngineID != selections.sttEngineID || oldValue.ttsEngineID != selections.ttsEngineID
            if step == .choices, hasNewEngine { downloads = defaultDownloads }
            if selections.sttEngineID != switched?.engine { switched = nil }
        }
    }
    @Published private var switched: SpeechModels.Switch?
    @Published var downloads = Set<String>()
    @Published private(set) var applying: Aria_Setup_V1_Step = .unspecified
    @Published private(set) var downloadProgress: [String: Aria_Setup_V1_DownloadProgress] = [:]
    /// What the running install fetches, so its bar counts models not started yet.
    private var fetching: [Aria_Setup_V1_Model] = []
    private var downloadPace = DownloadPace()
    private var summary: Aria_Setup_V1_Summary?
    @Published var voiceName = ""
    /// Nil until the daemon starts recording the voice.
    @Published private(set) var voiceSampling: VoiceSampling?
    @Published private(set) var enrolled: String?
    /// Try Dictation’s field, where dictated words land.
    @Published var typed = ""
    /// What the last dictation typed during Try Dictation, which stays on the
    /// page so the person sees their words land.
    @Published private(set) var typedWordCount: Int?
    @Published private(set) var ariaKeyState = AriaKeyState.needsAccessibility
    /// Whether the Aria key answers, so the last pages can teach it.
    var isHotkeyReady: Bool { ariaKeyState == .armed }
    /// A step's own failure, which setup carries on past.
    @Published private(set) var notice: String?
    /// What install couldn't set up, which the last page names.
    @Published private(set) var installNotice: String?
    @Published private(set) var isBusy = false
    /// The steps walked since the install, in order. Going back cuts it at the step returned to.
    private var trail: [Step] = []
    /// Read once the install is in, without holding it up. Until it answers, the step is offered.
    /// Unknown counts as none: a Mac with pairing off may still have phones, and the step then
    /// offers to pair one more.
    private var hasPairedPhone = false
    private var phoneCheck: Task<Void, Never>?
    @Published private(set) var isPhonePaired = false
    @Published private(set) var news: News?

    private let effects: Effects
    private let runner: SetupRunner
    private var applyTask: Task<Void, Never>?
    private var grantTask: Task<Void, Never>?
    private var voiceTask: Task<Void, Never>?
    private var isWindowOpen = false

    init(effects: Effects, runner: SetupRunner) {
        self.effects = effects
        self.runner = runner
    }

    /// The models the chosen engines want, plus the ones every install
    /// wants, whether on disk or not. While the server recognizes, the
    /// local engine's models wait until recognition comes back.
    static func wanted(_ inspection: Aria_Setup_V1_Inspection, _ selections: Aria_Setup_V1_Selections)
        -> [Aria_Setup_V1_Model]
    {
        let recognizesHere = inspection.sttRunsOn != .server
        return inspection.models.filter { model in
            model.engineID.isEmpty
                || (recognizesHere && model.engineID == selections.sttEngineID)
                || model.engineID == selections.ttsEngineID
        }
    }

    static func plan(_ inspection: Aria_Setup_V1_Inspection, _ selections: Aria_Setup_V1_Selections)
        -> [Aria_Setup_V1_Model]
    {
        wanted(inspection, selections).filter { $0.needsDownload || $0.upgradeAvailable }
    }

    static func expressPlan(_ inspection: Aria_Setup_V1_Inspection, _ selections: Aria_Setup_V1_Selections)
        -> [Aria_Setup_V1_Model]
    {
        plan(inspection, selections).filter(\.downloadByDefault)
    }

    static func total(_ models: [Aria_Setup_V1_Model]) -> String {
        models.isEmpty ? "No downloads needed." : "Total download: \(ModelSize.download(of: models))"
    }

    /// Why the choices cannot be applied: an engine this Mac cannot run.
    private static func blocked(_ selections: Aria_Setup_V1_Selections, in inspection: Aria_Setup_V1_Inspection)
        -> String?
    {
        let chosen = [
            (selections.sttEngineID, inspection.sttChoices),
            (selections.ttsEngineID, inspection.ttsChoices),
        ]
        for (key, engines) in chosen {
            guard let engine = engines.first(where: { $0.id == key }) else { continue }
            if engine.availability == .unsupported { return "\(engine.label): \(engine.availabilityDetail)" }
        }
        return nil
    }

    /// The wizard opens itself once, and only while something is missing. A
    /// speech model setup still has to download reopens it, because the
    /// daemon can't start without one.
    static func shouldOffer(_ inspection: Aria_Setup_V1_Inspection, offeredBefore: Bool) -> Bool {
        guard !wizardWork(in: inspection).isEmpty else { return false }
        return !offeredBefore || SetupStatus.isMissingSttModel(in: inspection)
    }

    /// What the wizard can put in place. A remapped Aria key shows only in
    /// Finish Setting Up.
    static func wizardWork(in inspection: Aria_Setup_V1_Inspection) -> [Aria_Setup_V1_Missing] {
        inspection.missing.filter { missing in
            switch missing.kind {
            case .keyRemapped: false
            case .settings, .wakeword, .model, .service, .grant, .unspecified, .UNRECOGNIZED: true
            }
        }
    }

    /// A voice can be recorded once its model is on disk and nobody is
    /// enrolled yet.
    static func offersVoice(_ summary: Aria_Setup_V1_Summary, speakers: [EnrolledSpeaker]) -> Bool {
        speakers.isEmpty && summary.voiceModelPresent
    }

    /// The intro greets a Mac Aria has never been set up on: one with no
    /// settings file yet. A walk opened later goes straight to Welcome.
    static func opensWithIntro(_ inspection: Aria_Setup_V1_Inspection) -> Bool {
        inspection.missing.contains { $0.kind == .settings }
    }

    var blockedBy: String? { Self.blocked(selections, in: inspection) }

    var speechModelNote: String? { speechModels.note(about: switched) }

    /// The models as if the settings already held the choices.
    private var speechModels: SpeechModels {
        var chosen = inspection
        chosen.defaults.sttEngineID = selections.sttEngineID
        if inspection.hasSttLanguage { chosen.sttLanguage = language }
        return SpeechModels(chosen)
    }

    /// The language setup saves, or the saved one. Sent only when it's new, so
    /// a run never writes back a language that changed meanwhile.
    var language: String {
        get { selections.hasSttLanguage ? selections.sttLanguage : inspection.sttLanguage }
        set {
            if newValue == inspection.sttLanguage {
                selections.clearSttLanguage()
            } else {
                selections.sttLanguage = newValue
            }
            switched = nil
            guard let model = speechModels.bestModel(for: newValue), model.id != selections.sttEngineID else { return }
            selections.sttEngineID = model.id
            switched = SpeechModels.Switch(engine: model.id, language: newValue)
        }
    }

    var languageChoices: [String] {
        speechModels.languageChoices(including: inspection.sttLanguage)
    }

    var speechEngines: [Aria_Setup_V1_Choice] {
        inspection.sttChoices.filter { engine in
            engine.id == selections.sttEngineID || inspection.sttRunsOn == .server || !engine.hasLanguages
                || engine.languages.understands(language)
        }
    }

    /// What Continue downloads. Nil when it downloads nothing.
    var expressTotal: String? {
        let plan = Self.expressPlan(inspection, selections)
        return plan.isEmpty ? nil : Self.total(plan)
    }

    var downloadTotal: String {
        let plan = Self.plan(inspection, selections)
        let chosen = plan.filter { downloads.contains($0.id) }
        return chosen.isEmpty && !plan.isEmpty ? "Nothing selected." : Self.total(chosen)
    }

    /// One note per chosen engine that downloads its own model, which
    /// setup cannot size.
    var selfFetchingNotes: [String] {
        let chosen = [
            (selections.sttEngineID, inspection.sttChoices),
            (selections.ttsEngineID, inspection.ttsChoices),
        ]
        return chosen.compactMap { key, engines in
            engines.first { $0.id == key && $0.modelSource == .fetchedOnFirstUse }
                .map { "\($0.label) downloads its model on first use." }
        }
    }

    /// How far the install has come, 0 to 1: each step done is a share, and
    /// the download fills its share as it runs.
    var installFraction: Double {
        let rows = installRows
        let done = rows.filter { $0.progress == .done }.count
        let running = rows.contains { $0.progress == .running } ? runningDownload?.fraction ?? 0 : 0
        return (Double(done) + running) / Double(rows.count)
    }

    var installRows: [InstallRow] {
        let current = Self.installSteps.firstIndex { $0.step == applying }
        return Self.installSteps.enumerated().map { index, entry in
            let progress: InstallRow.Progress =
                switch current {
                case .some(let running) where index < running: .done
                case .some(let running) where index == running: .running
                default: .pending
                }
            return InstallRow(step: entry.step, title: entry.title, progress: progress)
        }
    }

    /// The models' download while the install fetches them, as one transfer.
    var runningDownload: ModelTransfer? {
        step == .applying && applying == .models ? downloadTransfer : nil
    }

    /// Nil until the pace is known, and once the models are in.
    var downloadTimeLeft: String? {
        runningDownload.flatMap { downloadPace.timeLeft(of: $0.total) }
    }

    /// Every model the install fetches. A model not started yet counts at
    /// the size setup lists for it.
    private var downloadTransfer: ModelTransfer? {
        guard !fetching.isEmpty else { return nil }
        var received: UInt64 = 0
        var total: UInt64 = 0
        for model in fetching {
            let transfer = downloadProgress[model.id].flatMap(ModelTransfer.init)
            let size = transfer?.total ?? model.sizeBytes
            total += size
            received += min(transfer?.received ?? 0, size)
        }
        return ModelTransfer(received: received, total: total)
    }

    func title(ofModel id: String) -> String {
        inspection.models.first { $0.id == id }?.title ?? id
    }

    func start() {
        isWindowOpen = true
        switch step {
        case .inspecting, .intro, .welcome, .done, .failed:
            step = .inspecting
            Task { await inspectNow() }
        case .grant:
            watchGrant()
        case .tryOut where !isHotkeyReady:
            watchGrant()
        default:
            return
        }
    }

    /// Closing the window on the last page ends setup, so reopening starts a new walk.
    func stop() {
        isWindowOpen = false
        grantTask?.cancel()
        cancelRecording()
        if step == .openAria { step = .done }
    }

    /// Inspecting begins every walk, so nothing an earlier walk did carries over.
    private func forgetLastWalk() {
        summary = nil
        switched = nil
        installNotice = nil
        voiceName = ""
        enrolled = nil
        typed = ""
        typedWordCount = nil
        notice = nil
        trail = []
        phoneCheck?.cancel()
        phoneCheck = nil
        hasPairedPhone = false
        isPhonePaired = false
        news = nil
    }

    private func tell(_ kind: News.Kind) {
        news = News(kind: kind, at: .now)
    }

    private func retrace(_ step: Step) {
        guard Self.revisitable.contains(step) else { return }
        if let index = trail.firstIndex(of: step) {
            trail.removeSubrange(trail.index(after: index)...)
        } else {
            trail.append(step)
        }
    }

    func express() {
        guard step == .welcome, blockedBy == nil else { return }
        downloads = defaultDownloads
        runApply()
    }

    func next() {
        switch step {
        case .intro:
            step = .welcome
        case .welcome:
            downloads = defaultDownloads
            step = .choices
        case .choices:
            guard blockedBy == nil else { return }
            runApply()
        case .grant:
            grantTask?.cancel()
            Task { await enterVoice() }
        case .voice:
            step = .tryOut
        case .tryOut:
            step = hasPairedPhone ? .openAria : .phone
        case .phone:
            step = .openAria
        case .openAria:
            effects.openAria()
            step = .done
        default:
            break
        }
    }

    /// The install can't be undone, so Back stops at the first step after it.
    /// A recording in progress holds the page until it ends.
    var canGoBack: Bool {
        !isBusy && (step == .choices || (trail.count > 1 && trail.last == step))
    }

    func back() {
        guard canGoBack else { return }
        if step == .choices {
            step = .welcome
        } else {
            revisit(trail[trail.count - 2])
        }
    }

    func canRevisit(_ stage: SetupProgress.Stage) -> Bool {
        !isBusy && stage != step.stage && trail.contains { $0.stage == stage }
    }

    /// A step returned to keeps what it showed. Access already granted stays
    /// on its page, rather than moving on as a fresh grant does.
    func revisit(_ stage: SetupProgress.Stage) {
        guard canRevisit(stage), let earlier = trail.first(where: { $0.stage == stage }) else { return }
        revisit(earlier)
    }

    private func revisit(_ earlier: Step) {
        grantTask?.cancel()
        news = nil
        step = earlier
        if step == .grant, !isHotkeyReady { watchGrant() }
    }

    private var defaultDownloads: Set<String> {
        Set(Self.expressPlan(inspection, selections).map(\.id))
    }

    func cancel() {
        applyTask?.cancel()
    }

    func retry() {
        guard case .failed = step else { return }
        step = .inspecting
        Task { await inspectNow() }
    }

    func openPrivacySettings() {
        effects.openPrivacySettings(ariaKeyState)
    }

    func recordVoice() {
        let name = voiceName.trimmingCharacters(in: .whitespaces)
        guard !name.isEmpty, !isBusy else { return }
        isBusy = true
        notice = nil
        voiceSampling = VoiceSampling()
        voiceTask = Task {
            do {
                try await effects.enroll(name)
                enrolled = "Voice saved for \(name)."
                step = .tryOut
            } catch {
                notice = Task.isCancelled ? nil : Self.notice(for: error, during: "enroll")
            }
            isBusy = false
            voiceSampling = nil
        }
    }

    /// Dropping the call ends the recording in the daemon.
    func cancelRecording() {
        voiceTask?.cancel()
    }

    func speakerEvent(_ event: Aria_Daemon_V1_SpeakerEvent) {
        guard step == .voice, isBusy else { return }
        voiceSampling?.hear(event)
    }

    /// Try Dictation counts any dictation that typed words, here
    /// or anywhere. Each one that lands is news.
    func dictationEvent(_ event: Aria_Daemon_V1_DictationEvent) {
        guard step == .tryOut, event.stage == .delivered, event.outcome == .inserted, event.wordCount > 0
        else { return }
        tell(.wordsTyped)
        typedWordCount = Int(event.wordCount)
    }

    /// Phone pairing saw a phone pair. Kept for the walk, so the step
    /// returned to still shows it.
    func phonePaired() {
        guard step == .phone, !isPhonePaired else { return }
        isPhonePaired = true
        tell(.phonePaired)
    }

    /// Setup ends once the shortcut it teaches opened Aria.
    func shortcutOpenedAria() {
        guard step == .openAria else { return }
        step = .done
    }

    private func inspectNow() async {
        do {
            let inspection = try await effects.inspect()
            self.inspection = inspection
            selections = inspection.defaults
            notice = nil
            step = Self.opensWithIntro(inspection) ? .intro : .welcome
        } catch {
            step = .failed(Self.message(for: error, during: "inspect", otherwise: Self.inspectFailure))
        }
    }

    private func runApply() {
        let origin = step
        step = .applying
        applying = .unspecified
        downloadProgress = [:]
        fetching = Self.plan(inspection, selections).filter { downloads.contains($0.id) }
        downloadPace = DownloadPace()
        var request = Aria_Setup_V1_ApplyRequest()
        request.selections = selections
        request.downloads = fetching.map(\.id)
        applyTask = Task {
            do {
                let summary = try await runner.run {
                    try await effects.apply(request) { event in
                        Task { @MainActor in self.absorb(event) }
                    }
                }
                await finishApply(summary)
            } catch SetupClientError.cancelled {
                step = origin
            } catch {
                step = .failed(Self.message(for: error, during: "apply", otherwise: Self.applyFailure))
            }
        }
    }

    private func absorb(_ event: Aria_Setup_V1_SetupEvent) {
        switch event.event {
        // Bundled wake-word models are copied in a blink; the app shows no step for it.
        case .started(.wakeword): break
        case .started(let step): applying = step
        case .download(let download):
            downloadProgress[download.modelID] = download
            guard let transfer = downloadTransfer else { return }
            downloadPace.record(transfer.received, at: Date())
        case nil: break
        }
    }

    /// Login and the `aria` command finish the install while the person still
    /// watches it, so the password prompt never lands over another app.
    private func finishApply(_ summary: Aria_Setup_V1_Summary) async {
        self.summary = summary
        phoneCheck = Task {
            let hasPhone = await effects.hasPairedPhone()
            if !Task.isCancelled { hasPairedPhone = hasPhone == true }
        }
        let problems = [effects.launchAtLogin(), effects.installCommandLineTool()].compactMap { $0 }
        installNotice = problems.isEmpty ? nil : problems.joined(separator: " ")
        ariaKeyState = summary.grant == .armed ? .armed : .needsAccessibility
        tell(.installed)
        if summary.grant != .armed {
            step = .grant
            watchGrant()
        } else {
            await enterVoice()
        }
    }

    /// An install or a recording can end after the window closed. Opening it
    /// again starts the check.
    private func watchGrant() {
        grantTask?.cancel()
        guard isWindowOpen else { return }
        grantTask = Task {
            while !Task.isCancelled {
                let state = await effects.ariaKeyState()
                // Skip may have moved on while the check was out.
                guard !Task.isCancelled else { return }
                ariaKeyState = state
                if state == .armed {
                    if step == .grant {
                        tell(.accessAllowed)
                        await enterVoice()
                    }
                    return
                }
                try? await effects.waitForGrant()
            }
        }
    }

    private func enterVoice() async {
        guard let summary else { return }
        do {
            let speakers = try await effects.speakers()
            step = Self.offersVoice(summary, speakers: speakers) ? .voice : .tryOut
        } catch {
            notice = Self.notice(for: error, during: "speaker load")
            step = .tryOut
        }
    }

    static let inspectFailure = "Aria couldn’t check your Mac. Try again, or run `aria doctor` in Terminal to see why."
    static let applyFailure = "Setup couldn’t finish. Try again, or run `aria doctor` in Terminal to see why."
    static let missingBinary = "Aria’s installation is incomplete. Reinstall Aria, then try again."
    static let unknownFailure = "Something went wrong. Try again."

    /// Speaker errors carry text written for the user. Any other
    /// error's text goes to the log instead.
    private static func message(
        for error: any Error, during step: String, otherwise fallback: String = unknownFailure
    ) -> String {
        if error is SpeakerFailure { return error.localizedDescription }
        log.error("Setup \(step, privacy: .public) failed: \(String(describing: error), privacy: .private)")
        if case .ariaBinaryMissing? = error as? DaemonProcessError { return missingBinary }
        return SetupClientError.message(for: error, otherwise: fallback)
    }

    /// Nil for a cancellation, which needs no notice.
    private static func notice(
        for error: any Error, during step: String, otherwise fallback: String = unknownFailure
    ) -> String? {
        error is CancellationError ? nil : message(for: error, during: step, otherwise: fallback)
    }
}

extension SetupState.Step {
    var stage: SetupProgress.Stage? {
        switch self {
        case .welcome: .welcome
        case .choices: .engines
        case .applying: .install
        case .grant: .grant
        case .voice: .voice
        case .tryOut: .tryOut
        case .phone: .phone
        case .openAria: .openAria
        case .inspecting, .intro, .done, .failed: nil
        }
    }

    /// Where the step sits in the walk, so pages slide the right way.
    /// Done closes the window over the last page, so it keeps that page's slot.
    var order: Int {
        if self == .inspecting { return -2 }
        if self == .intro { return -1 }
        if let stage { return stage.rawValue }
        if self == .done { return SetupProgress.Stage.openAria.rawValue }
        return SetupProgress.Stage.allCases.count
    }

    var title: String {
        switch self {
        case .inspecting, .intro: "Aria"
        case .welcome: "Welcome to Aria"
        case .choices: "Choose Your Engines"
        case .applying: "Installing…"
        case .grant: "Allow Access"
        case .voice: "Set Up Your Voice"
        case .tryOut: "Try Dictation"
        case .phone: "Use Your iPhone and Apple Watch"
        case .openAria, .done: "Open Aria"
        case .failed: "Setup Didn’t Finish"
        }
    }

    var caption: String? {
        switch self {
        case .welcome: "Dictation stays on your Mac. Chat uses your selected assistant."
        case .choices: "Speech stays on your Mac. You can change these later."
        case .applying: "This takes a moment. Downloads can be canceled."
        case .grant: "Aria needs permission to hear the Aria key and type for you."
        case .voice: "Aria can tell who is speaking once it knows your voice."
        case .tryOut: "Tap the Aria key and say a few words."
        case .phone: "Get the app, then pair your iPhone. Your words land on your Mac."
        case .openAria, .done: "Try the shortcut now. It works in any app."
        case .inspecting, .intro, .failed: nil
        }
    }
}

extension Aria_Setup_V1_Model {
    var needsDownload: Bool { files == .absent || files == .partial }
}
