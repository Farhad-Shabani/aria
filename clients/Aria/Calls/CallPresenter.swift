import AppKit
import Combine
import Foundation

enum PageQuestion {
    case deleteYourWords, discard
    case saveEarly
}

@MainActor
final class CallPresenter: ObservableObject {
    struct Effects {
        var announce: @MainActor (String) -> Void = NSAccessibility.announce
        var sleep: @Sendable (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
        var openSystemSettings: @MainActor () -> Void = SetupClient.openSystemAudioSettings
        var isScreenInSight: @MainActor () -> Bool = { NSScreen.isInSight }
        var choosePlace: @MainActor (UnsavedTranscript) async -> URL? = { transcript in
            let front = NSWorkspace.shared.frontmostApplication
            let savePanel = transcript.savePanel()
            // The transcript can cover a standard save panel, even in full screen.
            savePanel.level = .statusBar
            savePanel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
            NSApp.activate(ignoringOtherApps: true)
            let response = await savePanel.begin()
            if front != .current { front?.activate() }
            return response == .OK ? savePanel.url : nil
        }
    }

    /// How long to wait for what a stopped session left, before the pill goes on without it.
    private static let endWait = Duration.seconds(5)
    /// How many seconds in a row the pill names who gets the text, beside Stop, before Aria sends
    /// anything.
    private static let noticeSeconds = 5

    enum CopyNotice {
        case copied, failed

        @MainActor var text: String {
            switch self {
            case .copied: HistoryState.copiedNotice
            case .failed: HistoryFailure.copyFailed.message
            }
        }
        fileprivate var life: Duration { self == .copied ? .seconds(2) : .seconds(8) }
    }

    private struct Notice {
        let sessionID: EndedSession.ID
        let writer: Aria_Daemon_V1_AssistantId
        var isOver = false
        let timer: Task<Void, Never>
    }

    @Published private(set) var surface: CallSurface?
    @Published private(set) var pageSize: CallPageSize?
    @Published private(set) var copyNotice: CopyNotice?
    @Published private(set) var lineSelection = LineSelection()
    @Published private var asked: (question: PageQuestion, sessionID: String)?
    @Published private var isChoosingPlace = false
    let status: SystemTranscriptionStatus
    let page: CallPageModel
    var draw: () -> Void = {}
    private let endedSessions: EndedSessions
    private let unsaved: UnsavedTranscripts
    private let effects: Effects
    private var dismissedAlert: UInt32?
    private var dismissedSessions: Set<EndedSession.ID> = []
    /// The next call takes their place in the pill for good.
    private var seenReady: Set<EndedSession.ID> = []
    private var dismissedWait: EndedSession.ID?
    private var dismissedProblems: [CallSurface.Problem] = []
    private var notice: Notice?
    private var isHovered = false
    private var expiry: (sessionID: EndedSession.ID?, timer: Task<Void, Never>)?
    private var endWait: Task<Void, Never>?
    private var copied: Task<Void, Never>?
    private var checkingSave: Task<Void, Never>?
    private var changes: Set<AnyCancellable> = []

    init(
        status: SystemTranscriptionStatus, endedSessions: EndedSessions, unsaved: UnsavedTranscripts,
        page: CallPageModel, effects: Effects = Effects()
    ) {
        self.status = status
        self.endedSessions = endedSessions
        self.unsaved = unsaved
        self.page = page
        self.effects = effects
        endedSessions.named = { [weak self] in
            guard let notice = self?.notice, notice.isOver, notice.sessionID == $0 else { return nil }
            return notice.writer
        }
        unsaved.deferredSaveFailed = { [weak self] transcript, message in
            guard let self, isExpanded, !self.status.isRunning, unsavedTranscript?.name == transcript.name
            else { return }
            self.effects.announce(message)
        }
        // Each source fires before its change lands, so this waits a turn to read it.
        status.objectWillChange.merge(with: endedSessions.objectWillChange, unsaved.objectWillChange)
            .receive(on: DispatchQueue.main)
            .sink { [weak self] in self?.update() }
            .store(in: &changes)
        // The page and menu observe the presenter, not the list of unsaved transcripts.
        unsaved.objectWillChange.sink { [weak self] in self?.objectWillChange.send() }.store(in: &changes)
        // Return then answers the name field, and must not delete anything.
        page.reader.$naming.sink { [weak self] in if $0 != nil { self?.dropPageQuestion() } }.store(in: &changes)
        status.$transcript
            .sink { [weak self] transcript in
                // Updating an empty selection would notify observers on every segment.
                guard let self, !lineSelection.isResting else { return }
                lineSelection.follow(transcript.lineIDs)
            }
            .store(in: &changes)
    }

    var isExpanded: Bool { pageSize != nil }

    /// No ended session appears while a call runs or awaits its end event.
    /// An open page stays on its call even if an older transcript finishes.
    var session: EndedSession? {
        guard !status.isRunning, !endedSessions.isAwaitingEnd else { return nil }
        guard isExpanded else { return next }
        guard let shown = page.session else { return endedSessions.last }
        return shown.isGone ? nil : shown
    }

    /// A dismissed session shows again while its note is being written.
    private var next: EndedSession? {
        endedSessions.all.first { $0.stage != .ready || !dismissedSessions.contains($0.id) }
    }

    var title: String {
        status.isRunning ? status.name : session.map { $0.entry?.title ?? $0.title } ?? ""
    }

    private var hasTranscript: Bool {
        if let session = page.session { return !session.isGone }
        return status.isRunning || endedSessions.isAwaitingEnd || endedSessions.last != nil
    }

    var text: String {
        guard hasTranscript else { return "" }
        guard page.showsLiveLines else { return page.text }
        return lineSelection.text(in: status.transcript) ?? status.transcript.text
    }
    var canCopy: Bool {
        hasTranscript && (page.showsLiveLines ? !status.transcript.lines.isEmpty : page.hasText)
    }
    var hasActions: Bool { !CallAction.all(for: self).isEmpty }

    func update() {
        for session in endedSessions.all where session.stage != .ready { seenReady.remove(session.id) }
        if status.isRunning {
            endWait?.cancel()
            endWait = nil
            if let flow = status.flow { endedSessions.follow(flow) }
            dismissedSessions.formUnion(seenReady)
            seenReady = []
        } else if endedSessions.isAwaitingEnd {
            return awaitEnd()
        }
        if isExpanded, !status.isRunning, session == nil { pageSize = nil }
        if let asked, !isExpanded || asked.sessionID != shownSession || !canStillAnswer(asked.question) {
            dropPageQuestion()
        }
        // A closed page reads nothing until the text is final.
        let shown = isExpanded || session?.stage == .ready ? session : nil
        page.show(shown, isLast: shown?.id == endedSessions.last?.id)
        let next = current
        if case .ready? = next, let session { seenReady.insert(session.id) }
        follow(next)
        let changedSession = expiry?.sessionID.map { $0 != session?.id } ?? false
        guard next != surface || changedSession else { return draw() }
        // The clock's start can shift as words arrive, which is no news.
        let isNews = next?.kind != surface?.kind
        let announcement = next?.announcement
        let isUnheard = isNews || announcement != surface?.announcement
        surface = next
        if isNews { isHovered = false }
        if isUnheard, let announcement { effects.announce(announcement) }
        if isNews || changedSession || expiry == nil { waitToLeave() }
        draw()
    }

    private func follow(_ next: CallSurface?) {
        var named: (sessionID: EndedSession.ID, writer: Aria_Daemon_V1_AssistantId)?
        if case .writing? = next, let id = session?.id, let writer { named = (id, writer) }
        guard named?.sessionID != notice?.sessionID || named?.writer != notice?.writer else { return }
        notice?.timer.cancel()
        notice = named.map { named in
            Notice(
                sessionID: named.sessionID, writer: named.writer,
                timer: Task { [weak self, effects] in
                    var seconds = 0
                    while seconds < Self.noticeSeconds, !Task.isCancelled {
                        try? await effects.sleep(.seconds(1))
                        seconds = effects.isScreenInSight() ? seconds + 1 : 0
                    }
                    if !Task.isCancelled { self?.notice?.isOver = true }
                })
        }
    }

    /// Stop's reply can come before the stream says what the session left.
    private func awaitEnd() {
        guard endWait == nil else { return }
        endWait = Task { [weak self, sleep = effects.sleep] in
            try? await sleep(Self.endWait)
            guard !Task.isCancelled, let self else { return }
            endWait = nil
            endedSessions.stopAwaitingEnd()
            update()
        }
    }

    private var current: CallSurface? {
        let problems = problems
        dismissedProblems.removeAll { !problems.contains($0) }
        if let problem = problems.first(where: { !dismissedProblems.contains($0) }) { return .problem(problem) }
        if status.isRunning {
            if let question = status.flow?.question { return .question(question) }
            return .recording(
                .init(
                    since: status.startedAt, heldAt: status.heldAt,
                    warning: status.isFinishing
                        ? nil
                        : .init(flow: status.flow, compromises: status.compromises, isHeld: status.heldAt != nil),
                    isStopping: status.isFinishing))
        }
        if endedSessions.transcriptEmpty { return .transcriptEmpty }
        if let alert = status.callAlert, alert.id != dismissedAlert, !status.isStarting { return .alert(alert) }
        guard let session else { return nil }
        switch session.stage {
        case .finishing where session.isWaitingForPower:
            return dismissedWait == session.id ? nil : .waitingForPower
        case .finishing: return .finishing
        case .naming, .writing: return .writing(writer: (writer ?? .unspecified).writerName)
        case .ready: return .ready(hasNote: session.hasNote)
        }
    }

    /// Who has the text, or who gets it next.
    private var writer: Aria_Daemon_V1_AssistantId? {
        session.flatMap { $0.stage == .writing ? $0.writer : nil } ?? endedSessions.assistant()
    }

    private var problems: [CallSurface.Problem] {
        var problems: [CallSurface.Problem] = []
        if status.didFailToStop {
            problems.append(.failed(label: "couldn’t stop", message: SystemTranscriptionStatus.stopFailure))
        }
        if let message = status.requestFailure {
            problems.append(.failed(label: "couldn’t do that", message: message))
        }
        // The daemon reports the last session's failure each time Aria opens.
        if let failure = status.failure, endedSessions.hasSeenSession {
            problems.append(
                failure == .permissionDenied
                    ? .noAccess : .failed(label: "couldn’t transcribe", message: failure.message))
        }
        if status.didFailToStart {
            problems.append(.failed(label: "couldn’t transcribe", message: SystemTranscriptionStatus.startFailure))
        }
        return problems
    }

    func hover(_ isHovered: Bool) {
        guard isHovered != self.isHovered else { return }
        self.isHovered = isHovered
        if surface?.staysUnderPointer == true { waitToLeave() }
    }

    private func waitToLeave() {
        expiry?.timer.cancel()
        expiry = nil
        guard let surface, let life = surface.life, !isHovered || !surface.staysUnderPointer else { return }
        // An open page keeps its own status, but what hides it still leaves.
        if isExpanded, surface.opens { return }
        let sessionID = surface.opens ? session?.id : nil
        let timer = Task { [weak self, sleep = effects.sleep] in
            try? await sleep(life)
            guard !Task.isCancelled, let self, self.surface?.kind == surface.kind else { return }
            if let sessionID, session?.id != sessionID { return }
            dismiss()
        }
        expiry = (sessionID, timer)
    }

    func dismiss() {
        switch surface {
        case .alert(let alert)?: dismissedAlert = alert.id
        case .ready?: if let session { dismissedSessions.insert(session.id) }
        case .waitingForPower?: dismissedWait = session?.id
        case .transcriptEmpty?: endedSessions.dismissEmptyTranscript()
        case .problem(let problem)?: dismissedProblems.append(problem)
        case .question?, .recording?, .finishing?, .writing?, nil: break
        }
        update()
    }

    func expand() {
        guard surface?.opens == true, !isExpanded else { return }
        open(.corner, on: session)
    }

    func showLarge(_ selected: SystemTranscriptionStatus.Session) {
        guard selected == status.session else { return }
        if status.isRunning || endedSessions.isAwaitingEnd { return open(.large, on: nil) }
        // A daemon without session IDs runs only one call at a time.
        let ended = status.sessionID == "" ? endedSessions.last : endedSessions.all.last { $0.id == status.sessionID }
        guard let ended else { return }
        open(.large, on: ended)
    }

    private func open(_ size: CallPageSize, on session: EndedSession?) {
        if !isExpanded {
            page.show(session, isLast: session?.id == endedSessions.last?.id)
            page.refresh()
            lineSelection = LineSelection()
            copyNotice = nil
            unsaved.clearError()
            // Opening the page can hide the pill without a mouse exit event.
            isHovered = false
        }
        pageSize = size
        settle()
    }

    func resize() {
        guard let pageSize else { return }
        self.pageSize = pageSize.other
        draw()
    }

    /// The large transcript can cover new windows unless it shrinks first.
    func uncoverWindows() {
        if pageSize == .large { resize() }
    }

    func collapse() {
        guard isExpanded else { return }
        if let session, session.stage == .ready { dismissedSessions.insert(session.id) }
        pageSize = nil
        // The next call mustn't inherit a pending confirmation.
        dropPageQuestion()
        settle()
    }

    /// Stop can return before the end event. Until then, `update` skips drawing.
    private func settle() {
        update()
        waitToLeave()
        draw()
    }

    func mark(_ line: SystemTranscript.Line.ID, extending: Bool) {
        let lines = status.transcript.lineIDs
        if !extending, lineSelection.marked(in: lines)?.lines == [line] {
            lineSelection = LineSelection()
        } else {
            lineSelection.select(line, extending: extending, in: lines)
        }
    }

    func moveMark(by step: Int, extending: Bool) {
        lineSelection.markNewestOrMove(by: step, extending: extending, in: status.transcript.lineIDs)
    }

    func unmark() -> Bool {
        guard page.showsLiveLines, !lineSelection.isResting else { return false }
        lineSelection = LineSelection()
        return true
    }

    func transcribe(_ alert: CallAlert) {
        Task { await status.start(answering: alert) }
    }

    func turnOffAlerts(for alert: CallAlert) {
        Task { await status.turnOffCallAlerts(for: alert) }
    }

    func answer(_ question: SessionQuestion, _ answer: SessionAnswer) {
        Task { await status.answer(question.id, answer) }
    }

    func stop() {
        Task { await status.stop() }
    }

    func cancelNote() { session?.cancelNote() }

    var pageQuestion: PageQuestion? { asked?.question }
    var pageQuestionText: String? {
        switch pageQuestion {
        case .deleteYourWords:
            let ownFile = status.transcriptFile.map { !$0.pathComponents.contains(".aria") } ?? false
            return "Delete what you said so far, with any notes and chats about this call? This can’t be undone"
                + (ownFile ? ", and your own file keeps your lines." : ".")
        case .discard:
            return "Discard this transcript? Its file and any saved audio will be deleted. This can’t be undone."
        case .saveEarly:
            return "Aria is still improving this transcript. If you quit Aria before it’s ready, the transcript "
                + "stays in the search bar."
        case nil: return nil
        }
    }

    private var shownSession: String? { status.flow?.sessionID ?? session?.id }

    private func canStillAnswer(_ question: PageQuestion) -> Bool {
        switch question {
        case .deleteYourWords: true
        case .discard: unsavedTranscript != nil
        // Save When Ready needs a session ID to check for the final text.
        case .saveEarly: unsavedTranscript?.sessionID != nil
        }
    }

    func ask(_ question: PageQuestion) {
        guard isExpanded, let shownSession, canStillAnswer(question) else { return }
        dropPageQuestion()
        page.reader.cancelNaming()
        asked = (question, shownSession)
        if let pageQuestionText { effects.announce(pageQuestionText) }
    }

    func dropPageQuestion() {
        checkingSave?.cancel()
        checkingSave = nil
        if asked != nil { asked = nil }
    }

    func acceptPageQuestion() {
        guard let asked else { return }
        dropPageQuestion()
        switch asked.question {
        case .deleteYourWords: deleteYourWords(in: asked.sessionID)
        case .discard: discardTranscript(of: asked.sessionID)
        case .saveEarly: choosePlace(whenReady: true)
        }
    }

    private func deleteYourWords(in session: String) {
        Task { [status, effects, endedSessions, page] in
            guard await status.deleteYourWords(in: session) else { return }
            endedSessions.transcriptChanged(of: session)
            page.transcriptChanged(of: session)
            effects.announce("Aria deleted what you said.")
        }
    }

    var unsavedTranscript: UnsavedTranscript? {
        guard let file = page.session?.transcriptFile?.standardizedFileURL else { return nil }
        return unsaved.transcripts.first { $0.path.standardizedFileURL == file }
    }
    var canChangeUnsaved: Bool { !unsaved.isChanging && !isChoosingPlace }
    var unsavedFailure: String? { unsavedTranscript.flatMap(unsaved.error) }
    var saveNote: String? { unsavedTranscript.flatMap(unsaved.saveNote) }

    /// Saving immediately can prevent Aria from finishing the transcript.
    func saveTranscript() {
        guard let selected = page.session, let transcript = unsavedTranscript else { return }
        dropPageQuestion()
        checkingSave = Task { [weak self, unsaved] in
            guard !Task.isCancelled else { return }
            // A failed status check also returns false.
            let isImproving = await unsaved.isImproving(transcript)
            guard !Task.isCancelled, let self else { return }
            checkingSave = nil
            guard isExpanded, session === selected, let shown = unsavedTranscript, shown.name == transcript.name
            else { return }
            if isImproving || selected.stage == .finishing, shown.sessionID != nil {
                ask(.saveEarly)
            } else {
                choosePlace()
            }
        }
    }

    func saveNow() {
        dropPageQuestion()
        choosePlace()
    }

    private func choosePlace(whenReady: Bool = false) {
        guard !isChoosingPlace, let session = page.session?.id, let transcript = unsavedTranscript else { return }
        isChoosingPlace = true
        Task {
            defer { isChoosingPlace = false }
            guard let place = await effects.choosePlace(transcript) else { return }
            if whenReady { return unsaved.saveWhenReady(transcript, to: place) }
            let isSaved = await unsaved.save(transcript, to: place)
            finish(session, isGone: isSaved, saying: "Aria saved the transcript.")
        }
    }

    private func discardTranscript(of session: String) {
        guard let transcript = unsavedTranscript else { return }
        Task {
            let isDiscarded = await unsaved.discard(transcript)
            finish(session, isGone: isDiscarded, saying: "Aria discarded the transcript.")
        }
    }

    /// Another call may be open by the time the save or discard finishes.
    private func finish(_ session: String, isGone: Bool, saying words: String) {
        guard isGone else {
            if let unsavedFailure { effects.announce(unsavedFailure) }
            return
        }
        endedSessions.transcriptChanged(of: session)
        effects.announce(words)
    }

    func note(_ notice: CopyNotice) {
        effects.announce(notice.text)
        copyNotice = notice
        copied?.cancel()
        copied = Task { [weak self, sleep = effects.sleep] in
            try? await sleep(notice.life)
            if !Task.isCancelled { self?.copyNotice = nil }
        }
    }

    func allowAccess() {
        uncoverWindows()
        effects.openSystemSettings()
        dismiss()
    }
}

extension CallSurface {
    fileprivate enum Kind: Equatable {
        case alert(UInt32)
        case question(SessionQuestion.ID)
        case recording, finishing, writing, waitingForPower, ready, transcriptEmpty
        case problem(Problem)
    }

    /// Leaves out what can change while the same thing shows, so an update isn't announced as news.
    fileprivate var kind: Kind {
        switch self {
        case .alert(let alert): .alert(alert.id)
        case .question(let question): .question(question.id)
        case .recording: .recording
        case .finishing: .finishing
        case .writing: .writing
        case .waitingForPower: .waitingForPower
        case .ready: .ready
        case .transcriptEmpty: .transcriptEmpty
        case .problem(let problem): .problem(problem)
        }
    }
}
