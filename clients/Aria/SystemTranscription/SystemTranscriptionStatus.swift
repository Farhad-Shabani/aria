import Foundation

/// Whether a system transcription is running, whichever caller started it, and
/// the transcript followed so far.
@MainActor
final class SystemTranscriptionStatus: ObservableObject {
    static let unlabeledNote = "Speakers aren’t labeled"
    static let startFailure = "Aria couldn’t start transcribing. Try again."
    static let stopFailure = "Aria couldn’t stop transcribing. Try again."
    static let callOverFailure = "That call is over, so Aria didn’t start."

    enum Failure: Equatable {
        case permissionDenied
        case lost
        case other

        init(_ code: Aria_Daemon_V1_ErrorCode) {
            self = code == .systemTranscriptionPermissionDenied ? .permissionDenied : .other
        }

        var message: String {
            switch self {
            case .permissionDenied:
                "Aria couldn’t hear your Mac’s audio. Allow access, then try again."
            case .lost: "Aria stopped transcribing. Start a new transcription to continue."
            case .other: "Aria couldn’t keep transcribing. Try again."
            }
        }

        var opensSystemSettings: Bool { self == .permissionDenied }
    }

    /// How a session ended other than by a stop.
    enum Ending: Equatable {
        /// The daemon keeps reporting a failed session, so a dismissed failure
        /// stays here.
        case failed(Failure, isDismissed: Bool = false)

        var failure: Failure? {
            if case .failed(let failure, isDismissed: false) = self { failure } else { nil }
        }
    }

    enum Activity: Equatable {
        case hearing
        case paused
        case asking(isHearing: Bool)
        case finishing
    }

    private struct FailedRequest: Equatable {
        enum Lifetime: Equatable {
            case session
            case untilNextSession
            case untilAnotherAlert(than: UInt32)
            case whileAlert(UInt32)
        }

        let message: String
        let lifetime: Lifetime
    }

    /// A request that runs at most once at a time.
    enum SessionRequest: Hashable, Sendable {
        /// Pause or Continue.
        case pause(sessionID: String)
        case answer(SessionQuestion.ID)
        case microphone(sessionID: String)
        case deleteYourWords(sessionID: String)
        case turnOffCallAlerts
    }

    @Published private(set) var isRunning = false {
        didSet {
            if isRunning {
                if !oldValue {
                    switch failedRequest?.lifetime {
                    case .untilNextSession, .untilAnotherAlert: failedRequest = nil
                    case .session, .whileAlert, nil: break
                    }
                }
                ending = nil
                show(nil as CallAlert?)
            } else {
                flow = nil
                compromises = SessionCompromises()
                if oldValue, failedRequest?.lifetime == .session { failedRequest = nil }
                level.value = 0
                hasHeardMac = false
                microphoneLevel = 0
                heard.value = 0
            }
        }
    }
    /// How loud the Mac's audio is. Silent whenever no session runs.
    let level = LiveLevel()
    /// Whether the running session's Mac audio was ever more than silence.
    private var hasHeardMac = false
    private var microphoneLevel: Float = 0
    let heard = LiveLevel()
    @Published private(set) var isStarting = false
    @Published private(set) var didFailToStart = false
    @Published private(set) var isStopping = false
    @Published private(set) var didFailToStop = false
    @Published private(set) var transcript = SystemTranscript()
    /// When the session began, worked out from the first stage seen. `nil`
    /// until a stage arrives, as for a session that began before Aria opened.
    @Published private(set) var startedAt: Date?
    /// The running session's file, or the file the last one kept. A session
    /// with no transcript text keeps none.
    @Published private(set) var transcriptFile: URL?
    /// The running or last session started without the speaker model.
    @Published private(set) var isUnlabeled = false
    @Published private(set) var ending: Ending? {
        didSet {
            isSessionUnaccounted = false
        }
    }
    var failure: Failure? { ending?.failure }

    /// `nil` while no session runs, or when the daemon sends no flow.
    @Published private(set) var flow: SessionFlow?
    @Published private(set) var compromises = SessionCompromises()
    /// When the session was held. `nil` while it isn't.
    private(set) var heldAt: Date?
    /// `nil` while a session runs.
    @Published private(set) var callAlert: CallAlert? {
        didSet {
            switch failedRequest?.lifetime {
            case .untilAnotherAlert(let id)? where callAlert != nil && callAlert?.id != id: failedRequest = nil
            case .whileAlert(let id)? where callAlert?.id != id: failedRequest = nil
            default: break
            }
        }
    }
    /// Counts the alerts from the stream, so a status read doesn't overwrite one that came
    /// meanwhile.
    private var alertsSeen = 0
    @Published private(set) var requests: Set<SessionRequest> = []
    @Published private var failedRequest: FailedRequest?
    /// What to say about the last request that failed or won't last.
    var requestFailure: String? { failedRequest?.message }
    var isHearing: Bool { isRunning && flow?.isHeld != true }
    /// What the page says while the running session has no words yet.
    var emptyLabel: String {
        guard isHearing else { return "Paused" }
        return flow?.microphone == .waiting && !hasHeardMac ? "Waiting for the call…" : "Listening…"
    }
    var activity: Activity? {
        guard isRunning else { return nil }
        if flow?.hasEnded == true { return .finishing }
        if flow?.question != nil { return .asking(isHearing: isHearing) }
        return isHearing ? .hearing : .paused
    }
    var title: String { flow?.title ?? SessionFlow.everythingTitle }
    var name: String { SessionFlow.transcriptTitle(callName: flow?.callName) }
    var stateLabel: String { isFinishing ? "Finishing" : flow?.heldLabel ?? "Transcribing" }
    var symbol: String { isHearing || flow?.hasEnded == true ? "waveform" : "pause.fill" }
    var isFinishing: Bool { isStopping || flow?.hasEnded == true }

    typealias ReadStatus = @Sendable () async throws -> SystemTranscriptionSnapshot
    typealias StartSession =
        @Sendable (_ callAlert: UInt32?) async throws -> SystemTranscriptionStarted
    typealias StopSession = @Sendable () async throws -> Void

    struct SessionRequests: Sendable {
        var pause: @Sendable (_ sessionID: String) async throws -> Void
        var goOn: @Sendable (_ sessionID: String) async throws -> Void
        var answer: @Sendable (SessionQuestion.ID, SessionAnswer) async throws -> Void
        var setMicrophone: @Sendable (_ sessionID: String, _ isOn: Bool) async throws -> Void
        var deleteYourWords: @Sendable (_ sessionID: String) async throws -> Void
        var turnOffCallAlerts: @Sendable (_ callAlert: UInt32) async throws -> Bool

        static let live = SessionRequests(
            pause: SystemTranscriptionClient.pause, goOn: SystemTranscriptionClient.goOn,
            answer: SystemTranscriptionClient.answer, setMicrophone: SystemTranscriptionClient.setMicrophone,
            deleteYourWords: SystemTranscriptionClient.deleteYourWords,
            turnOffCallAlerts: SystemTranscriptionClient.turnOffCallAlerts)
    }

    private let readStatus: ReadStatus
    private let startSession: StartSession
    private let stopSession: StopSession
    private let sessionRequests: SessionRequests
    /// Counts the stream updates that a status read could contradict. A read that began before one
    /// is dropped.
    private var stagesSeen = 0
    /// The stream dropped during a session, and nothing has said yet how it ended.
    private var isSessionUnaccounted = false
    /// Turning Aria off ends its session too, but the stream closes before the session can say so.
    var isAriaTurnedOff: @MainActor () -> Bool = { false }
    /// An audio level can reveal a running session before the daemon sends its ID.
    struct Session: Equatable {
        fileprivate var number = 0
    }
    private(set) var session = Session()
    /// The session this follows, or followed last. `nil` until its ID arrives.
    private(set) var sessionID: String?
    /// It ended by a stage, a read, or the answer to Stop. What the stream still has queued of it
    /// says nothing new.
    private var hasEnded = false
    /// The stream just came back, and the session it tells of first can be another one.
    private var isStreamNew = false
    private let reconcileInterval: Duration
    private var reconciling: Task<Void, Never>?

    init(
        readStatus: @escaping ReadStatus, startSession: @escaping StartSession,
        stopSession: @escaping StopSession, sessionRequests: SessionRequests,
        reconcileInterval: Duration = .seconds(15)
    ) {
        self.readStatus = readStatus
        self.startSession = startSession
        self.stopSession = stopSession
        self.sessionRequests = sessionRequests
        self.reconcileInterval = reconcileInterval
    }

    convenience init(events: DaemonEvents) {
        self.init(
            readStatus: SystemTranscriptionClient.status, startSession: SystemTranscriptionClient.start,
            stopSession: SystemTranscriptionClient.stop, sessionRequests: .live)
        events.onSystemTranscription { [weak self] event in self?.handle(event) }
        events.onSystemAudioLevel { [weak self] level in self?.hear(level: level) }
        events.onSessionMicrophoneLevel { [weak self] level in self?.hear(microphoneLevel: level) }
        events.onCallAlert { [weak self] alert in self?.hear(alert) }
        events.onStreamOpened { [weak self] in self?.startReconciling() }
    }

    deinit {
        reconciling?.cancel()
    }

    /// Stages can be lost, and a session that panics emits no ending, so the
    /// daemon's status keeps correcting the state while the stream is up.
    func startReconciling() {
        reconciling?.cancel()
        reconciling = Task { [weak self, reconcileInterval] in
            while !Task.isCancelled {
                await self?.catchUp()
                try? await Task.sleep(for: reconcileInterval)
            }
        }
    }

    /// `nil` means the stream is down. The daemon may be gone, so the state
    /// says no session until a later read or stage reports one.
    func handle(_ event: Aria_Daemon_V1_SystemTranscriptionEvent?, now: Date = Date()) {
        guard let event else {
            stagesSeen += 1
            if isRunning, !isStopping, !isAriaTurnedOff() { isSessionUnaccounted = true }
            // Asks at once, since a daemon that stays down never opens another stream.
            if isSessionUnaccounted { startReconciling() } else { reconciling?.cancel() }
            isRunning = false
            show(nil as CallAlert?)
            // A new stream replays nothing from before it.
            hasEnded = false
            isStreamNew = true
            transcript.markStreamDown()
            return
        }
        guard takes(event) else { return }
        isStreamNew = false
        if let sessionID, !event.sessionID.isEmpty, event.sessionID != sessionID {
            stagesSeen += 1
            follow(event.sessionID)
        }
        transcript.apply(event, at: now)
        switch event.stage {
        case .started:
            stagesSeen += 1
            didFailToStop = false
            follow(event.sessionID, started: true)
            startedAt = now
            heldAt = nil
            transcriptFile = SystemTranscriptionClient.transcriptFile(atPath: event.transcriptPath)
            isUnlabeled = event.speakerModelMissing
        case .segmentTranscribed, .speakerMerged, .linesRevised:
            join(event.sessionID)
            if startedAt == nil, event.hasOffset {
                startedAt = now.addingTimeInterval(-event.offset.timeInterval)
            }
        case .flowChanged:
            guard event.hasFlow, let flow = SessionFlow(event.flow) else { return }
            stagesSeen += 1
            follow(flow.sessionID)
            show(flow, at: now)
        case .stopped:
            stagesSeen += 1
            sessionID = event.sessionID
            end()
            ending = nil
            transcriptFile = SystemTranscriptionClient.transcriptFile(atPath: event.transcriptPath)
        case .failed:
            stagesSeen += 1
            sessionID = event.sessionID
            end()
            ending = .failed(Failure(event.errorCode))
            transcriptFile = SystemTranscriptionClient.transcriptFile(atPath: event.transcriptPath)
        case .unspecified, .UNRECOGNIZED:
            break
        }
    }

    /// Two sessions' stages can mix, since one can start while another writes its last words. This
    /// follows the one that started last.
    private func takes(_ event: Aria_Daemon_V1_SystemTranscriptionEvent) -> Bool {
        guard let sessionID, !event.sessionID.isEmpty else { return true }
        guard event.sessionID == sessionID else {
            return isStreamNew || event.stage == .started || event.stage == .flowChanged && !event.flow.ended
        }
        return !hasEnded || event.stage == .stopped || event.stage == .failed
    }

    private func follow(_ id: String?, started: Bool = false) {
        // A level on a new stream can belong to a call that started while disconnected.
        let rejoinsWithoutID = isStreamNew && !isRunning && id == nil
        let replacesSession = hasEnded || rejoinsWithoutID || (id != nil && sessionID != nil && id != sessionID)
        let isUnidentified = sessionID == nil || sessionID == ""
        if replacesSession || (isUnidentified && (started || !isRunning)) { session.number += 1 }
        if replacesSession {
            if id != sessionID {
                startedAt = nil
                transcript = SystemTranscript()
                transcriptFile = nil
            }
            sessionID = nil
            hasEnded = false
            isStopping = false
            didFailToStop = false
            didFailToStart = false
            heldAt = nil
            failedRequest = nil
            compromises = SessionCompromises()
            show(nil)
        }
        if let id { sessionID = id }
        isRunning = true
    }

    /// A missing ID cannot rule out the current session.
    private func isStill(_ id: String?) -> Bool { id == nil || id == sessionID }

    /// A line or a level shows that a session runs, but neither says whether it is paused. So the
    /// first one asks at once.
    private func join(_ id: String?) {
        if isRunning {
            if sessionID == nil, let id { sessionID = id }
            return
        }
        stagesSeen += 1
        follow(id)
        startReconciling()
    }

    /// The clock counts only recorded time, so it stands still while the session is held.
    private func show(_ flow: SessionFlow?, at now: Date = Date()) {
        guard flow != self.flow else { return }
        if failedRequest?.lifetime == .session { failedRequest = nil }
        if flow?.isHeld == true {
            heldAt = heldAt ?? now
            level.value = 0
        } else if let held = heldAt {
            startedAt = startedAt?.addingTimeInterval(now.timeIntervalSince(held))
            heldAt = nil
        }
        self.flow = flow
        if flow?.microphone != .on || flow?.isHeld == true { microphoneLevel = 0 }
    }

    func hear(_ alert: CallAlert?) {
        alertsSeen += 1
        show(isRunning ? nil : alert)
    }

    private func show(_ alert: CallAlert?) {
        if alert != callAlert { callAlert = alert }
    }

    private func end() {
        hasEnded = true
        if didFailToStop { didFailToStop = false }
        isRunning = false
    }

    /// Only a running session sends levels, so one shows the session even
    /// before a stage or a status read does, as when Aria opens partway
    /// through. The daemon sends the last level before the session's end.
    func hear(level: Float) {
        guard !hasEnded else { return }
        // Levels come 20 times a second. Only the first, and the first sound of a call, may
        // publish, or every observer redraws with each one and every status read is dropped.
        join(nil)
        self.level.value = isHearing ? level : 0
        if self.level.value > 0, !hasHeardMac {
            if flow?.microphone == .waiting { objectWillChange.send() }
            hasHeardMac = true
        }
        heard.value = max(self.level.value, microphoneLevel)
    }

    /// Shows no session, unlike the Mac's level. Only the flow says that the session records the
    /// microphone.
    func hear(microphoneLevel level: Float) {
        guard isHearing, flow?.microphone == .on else { return }
        microphoneLevel = level
        heard.value = max(self.level.value, level)
    }

    /// The stream doesn't replay a session that started before it connected.
    /// A read that fails leaves the state alone; the transport logs why. One
    /// that finds no daemon loses the session the stream dropped.
    func catchUp() async {
        let stagesAtRead = stagesSeen
        let alertsAtRead = alertsSeen
        let snapshot: SystemTranscriptionSnapshot
        do {
            snapshot = try await readStatus()
        } catch {
            guard stagesSeen == stagesAtRead, case DaemonFailure.unavailable = error else { return }
            if isSessionUnaccounted {
                end()
                ending = .failed(.lost)
            }
            return
        }
        guard stagesSeen == stagesAtRead else { return }
        if snapshot.isRunning {
            follow(snapshot.flow?.sessionID)
            show(snapshot.flow)
            if snapshot.compromises != compromises { compromises = snapshot.compromises }
        } else {
            end()
            if alertsSeen == alertsAtRead { show(snapshot.callAlert) }
        }
        guard snapshot.isRunning || snapshot.ending != nil else {
            // After Stop, the read knows no session either, and the last one's state stays.
            if isSessionUnaccounted { ending = .failed(.lost) }
            return
        }
        transcriptFile = snapshot.transcriptFile
        isUnlabeled = snapshot.isUnlabeled
        switch snapshot.ending {
        case .failed(let code):
            let failure = Failure(code)
            // A repeated read of one failure, or a daemon that gives no code, tells nothing new.
            if case .failed(let known, _) = ending, known == failure || code == .unspecified { break }
            ending = .failed(failure)
        case .stopped, nil: ending = nil
        }
    }

    /// Answers once the daemon accepted the session. Capture can still fail
    /// after that, which the FAILED stage reports.
    ///
    /// `alert` is the one the person answered. Nothing starts once its call is over.
    func start(answering alert: CallAlert? = nil) async {
        guard !isRunning, !isStarting else { return }
        isStarting = true
        defer { isStarting = false }
        didFailToStart = false
        failedRequest = nil
        do {
            let stagesAtStart = stagesSeen
            let started = try await startSession(alert?.id)
            // The stream can bring the session's stages, even its end, before this reply.
            if stagesSeen == stagesAtStart {
                // Drops a status read that began before the session, since it would say that none runs.
                stagesSeen += 1
                follow(started.sessionID)
                if let file = started.transcriptFile { transcriptFile = file }
                isUnlabeled = started.isUnlabeled
                show(started.sessionID.map { SessionFlow(sessionID: $0) })
            }
            if isRunning, isStill(started.sessionID) { compromises.textOnlyReason = started.textOnlyReason }
        } catch {
            if let alert, error as? DaemonFailure == .refused(.sessionChanged) {
                await catchUp()
                failedRequest = FailedRequest(
                    message: Self.callOverFailure, lifetime: .untilAnotherAlert(than: alert.id))
            } else {
                // The daemon can still begin the session after the call timed out.
                await catchUp()
                didFailToStart = !isRunning
            }
        }
    }

    func dismissFailures() {
        if let failure { ending = .failed(failure, isDismissed: true) }
        if failedRequest != nil { failedRequest = nil }
        if didFailToStart { didFailToStart = false }
        if didFailToStop { didFailToStop = false }
    }

    /// A session that failed while stopping reports that failure from Stop, yet
    /// has ended. Only a session that outlives the call counts as a failed stop.
    /// Stop answers once the session's file is written, and a newer session can run by then.
    func stop() async {
        guard !isStopping else { return }
        let stopping = sessionID
        isStopping = true
        defer { if isStill(stopping) { isStopping = false } }
        didFailToStop = false
        do {
            try await stopSession()
            guard isStill(stopping) else { return }
            end()
        } catch {
            guard isStill(stopping) else { return }
            await catchUp()
            if isStill(stopping) { didFailToStop = isRunning }
        }
    }
}

extension SystemTranscriptionStatus {
    func togglePause() async {
        guard let flow else { return }
        let sessionID = flow.sessionID
        let pauses = !flow.isPaused
        await make(
            .pause(sessionID: sessionID),
            otherwise: pauses
                ? "Aria couldn’t pause. Try again." : "Aria couldn’t continue transcribing. Try again."
        ) { [sessionRequests] in
            try await pauses ? sessionRequests.pause(sessionID) : sessionRequests.goOn(sessionID)
        } isDone: {
            self.flow?.sessionID != sessionID || self.flow?.hasEnded == true || self.flow?.isPaused == pauses
        }
    }

    func answer(_ question: SessionQuestion.ID, _ answer: SessionAnswer) async {
        guard flow?.question?.id == question else { return }
        await make(.answer(question), otherwise: "Aria couldn’t take your answer. Try again.") { [sessionRequests] in
            try await sessionRequests.answer(question, answer)
        } isDone: {
            answer == .startNew
                ? self.isRunning && self.sessionID != question.sessionID
                : self.flow?.question?.id != question
        }
    }

    /// `nil` when the session can't record the microphone.
    var includesMicrophone: Bool? { flow?.microphone.map { $0 != .off } }

    func setMicrophone(included: Bool) async {
        guard let sessionID = flow?.sessionID, let includesMicrophone, includesMicrophone != included, canSetMicrophone
        else {
            return
        }
        await make(
            .microphone(sessionID: sessionID),
            otherwise: included
                ? "Aria couldn’t include your microphone. Try again."
                : "Aria couldn’t leave out your microphone. Try again."
        ) { [sessionRequests] in
            try await sessionRequests.setMicrophone(sessionID, included)
        } isDone: {
            self.flow?.sessionID != sessionID || self.includesMicrophone == included
        }
    }

    /// Deletes what the microphone recorded of `session` so far: its audio and its lines, also when
    /// it has ended meanwhile. Returns whether they are gone.
    func deleteYourWords(in sessionID: String) async -> Bool {
        let isDone = await make(
            .deleteYourWords(sessionID: sessionID),
            otherwise: "Aria couldn’t delete what you said. Try again.", failsFor: .untilNextSession
        ) { [sessionRequests] in
            try await sessionRequests.deleteYourWords(sessionID)
        } isDone: {
            // An ended session has no microphone, whatever it recorded.
            self.flow?.sessionID == sessionID && self.flow?.hasEnded == false
                && self.flow?.hasMicrophoneAudio == false
        }
        // The stream revises the lines only while the session runs.
        if isDone, hasEnded, sessionID == self.sessionID { transcript = SystemTranscript() }
        return isDone
    }

    /// `requestFailure` says when this failed, or lasts only until Aria restarts.
    func turnOffCallAlerts(for alert: CallAlert) async {
        guard requests.insert(.turnOffCallAlerts).inserted else { return }
        defer { requests.remove(.turnOffCallAlerts) }
        failedRequest = nil
        let app = alert.appName ?? "this app"
        do {
            let isSaved = try await sessionRequests.turnOffCallAlerts(alert.id)
            takeBack(alert)
            if !isSaved {
                failedRequest = FailedRequest(
                    message: "Aria can’t save this for \(app), so it holds until Aria restarts.",
                    lifetime: .untilAnotherAlert(than: alert.id))
            }
        } catch DaemonFailure.refused(.sessionChanged) {
            // An earlier run of the daemon sent this alert, so trying again can't work.
            failedRequest = FailedRequest(
                message: "Aria couldn’t turn this off for \(app). You can do that in Settings > Apps.",
                lifetime: .untilAnotherAlert(than: alert.id))
        } catch {
            let isOffline = (error as? DaemonFailure)?.isOffline == true
            // The alert can go while the request runs.
            failedRequest = FailedRequest(
                message: isOffline
                    ? DaemonFailure.offlineMessage : "Aria couldn’t turn this off for \(app). Try again.",
                lifetime: callAlert?.id == alert.id ? .whileAlert(alert.id) : .untilAnotherAlert(than: alert.id))
        }
    }

    private func takeBack(_ alert: CallAlert) {
        if callAlert?.id == alert.id { callAlert = nil }
        // A read that began before the answer would bring the alert back.
        alertsSeen += 1
        startReconciling()
    }

    var canPause: Bool {
        guard let flow else { return false }
        return !isFinishing && !requests.contains(.pause(sessionID: flow.sessionID))
    }

    var canSetMicrophone: Bool {
        guard let flow, flow.microphone != nil else { return false }
        return !isFinishing && !requests.contains(.microphone(sessionID: flow.sessionID))
    }

    var canDeleteYourWords: Bool {
        guard let flow, flow.hasMicrophoneAudio else { return false }
        return !isFinishing && !requests.contains(.deleteYourWords(sessionID: flow.sessionID))
    }

    /// Sends `request` unless it already runs. The stream can lose the stage that confirms it, and the
    /// daemon's answer can get lost too. So a status read settles what `isDone` can't tell. A
    /// refusal only means that the screen was out of date.
    ///
    /// Returns whether it is done.
    @discardableResult
    private func make(
        _ request: SessionRequest, otherwise message: String, failsFor lifetime: FailedRequest.Lifetime = .session,
        send: () async throws -> Void, isDone: () -> Bool
    ) async -> Bool {
        guard requests.insert(request).inserted else { return false }
        defer { requests.remove(request) }
        if failedRequest != nil { failedRequest = nil }
        // A read that a stage overtook says nothing, so this reads again. Any other read is final,
        // and one more would only keep the button off.
        func settle() async {
            for _ in 0..<3 where !isDone() {
                let stagesAtRead = stagesSeen
                await catchUp()
                if stagesSeen == stagesAtRead { return }
            }
        }
        do {
            try await send()
            await settle()
            return true
        } catch {
            await settle()
            if isDone() { return true }
            switch error as? DaemonFailure {
            case .refused(.sessionChanged): break
            case let failure? where failure.isOffline:
                failedRequest = FailedRequest(message: DaemonFailure.offlineMessage, lifetime: lifetime)
            default: failedRequest = FailedRequest(message: message, lifetime: lifetime)
            }
            return false
        }
    }
}
