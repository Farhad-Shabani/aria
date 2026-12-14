import AppKit
import os

/// The assistants Settings offers, and the one sign-in it may run. Every
/// load, check, and sign-in captures its own ID, and only the latest may
/// publish, so a late reply never overwrites a newer one or opens a page.
@MainActor
final class AssistantCatalog: ObservableObject {
    typealias SignIn =
        @MainActor (
            Aria_Daemon_V1_AssistantId, SignInMethod, @escaping @MainActor (SignInProgress) throws -> Void
        ) async throws -> Assistant

    struct Notice: Equatable {
        let assistantID: Aria_Daemon_V1_AssistantId
        let text: String
    }

    private static let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "AssistantCatalog")

    @Published private(set) var choices: [Assistant] = []
    @Published private(set) var isLoading = false
    @Published private(set) var checking: Aria_Daemon_V1_AssistantId?
    @Published private(set) var failure: String?
    @Published private(set) var attempt: SignInAttempt?
    @Published private(set) var notice: Notice?
    @Published private var busyChecks: [Aria_Daemon_V1_AssistantId: String] = [:]
    /// True only after a browser sign-in ended and a fresh check still found
    /// the assistant signed out.
    @Published private(set) var offersDeviceCode = false
    @Published private var daemonLacksSignIn = false
    @Published private var unsupportedSignIn: Set<Aria_Daemon_V1_AssistantId> = []

    func signsInManually(_ id: Aria_Daemon_V1_AssistantId) -> Bool {
        daemonLacksSignIn || unsupportedSignIn.contains(id)
    }

    /// The assistant to offer when none is chosen or the chosen one isn't
    /// installed: a ready one first, then one that only needs sign-in.
    func suggestion(selected: Aria_Daemon_V1_AssistantId?) -> Assistant? {
        let chosen = choices.first { $0.id == selected }
        guard chosen == nil || chosen?.status == .notInstalled else { return nil }
        return choices.first { $0.status == .ready } ?? choices.first { $0.status == .signedOut }
    }

    private let list: @MainActor () async throws -> [Assistant]
    private let checkOne: @MainActor (Aria_Daemon_V1_AssistantId, Bool) async throws -> Assistant
    private let signIn: SignIn
    private let open: @MainActor (URL) -> Void
    private var loadID: UUID?
    private var checkAfterLoad: Aria_Daemon_V1_AssistantId?
    private var attemptID: UUID?
    private var signInTask: Task<Void, Never>?
    private var endedBrowserSignIn: Aria_Daemon_V1_AssistantId?
    /// Assistants whose sign-in ended unseen, when the pane closed or another
    /// assistant was chosen. The CLI may have saved credentials anyway.
    private var interrupted: Set<Aria_Daemon_V1_AssistantId> = []

    init(
        list: @escaping @MainActor () async throws -> [Assistant] = ChatClient.assistants,
        check: @escaping @MainActor (Aria_Daemon_V1_AssistantId, Bool) async throws -> Assistant = ChatClient.check,
        signIn: @escaping SignIn = ChatClient.signIn,
        open: @escaping @MainActor (URL) -> Void = { NSWorkspace.shared.open($0) }
    ) {
        self.list = list
        self.checkOne = check
        self.signIn = signIn
        self.open = open
    }

    func retryMessage(for id: Aria_Daemon_V1_AssistantId) -> String? {
        busyChecks[id]
    }

    /// Checks the chosen assistant even when it was ready: its CLI can sign
    /// out outside Aria. One that isn't installed reloads the list, because
    /// the user may have installed another instead.
    func checkAgain(selected: Aria_Daemon_V1_AssistantId?) async {
        guard let selected, let chosen = choices.first(where: { $0.id == selected }), chosen.status != .notInstalled
        else {
            await load()
            return
        }
        await check(selected: selected)
    }

    func refresh(selected: Aria_Daemon_V1_AssistantId?) async {
        notice = nil
        if let selected { unsupportedSignIn.remove(selected) }
        await checkAgain(selected: selected)
    }

    func load() async {
        let loadID = UUID()
        self.loadID = loadID
        isLoading = true
        checking = nil
        failure = nil
        defer {
            if self.loadID == loadID { isLoading = false }
        }
        do {
            let choices = try await list()
            guard !Task.isCancelled, self.loadID == loadID else { return }
            self.choices = choices
            daemonLacksSignIn = false
            unsupportedSignIn = []
            offersDeviceCode = false
            busyChecks = [:]
            if let notice, choices.contains(where: { $0.id == notice.assistantID }) { self.notice = nil }
            if let selected = checkAfterLoad {
                checkAfterLoad = nil
                await check(selected: selected)
            }
        } catch {
            guard !Task.isCancelled, self.loadID == loadID else { return }
            Self.log.error("Assistant catalog failed: \(String(describing: error), privacy: .private)")
            failure = "Aria couldn’t load the assistants. Try again."
        }
    }

    func select(_ selected: Aria_Daemon_V1_AssistantId?) {
        if let attempt, attempt.assistantID != selected { cancelSignIn() }
        if let checking, checking != selected {
            loadID = nil
            isLoading = false
            self.checking = nil
        }
        if let notice, notice.assistantID != selected { self.notice = nil }
        if let endedBrowserSignIn, endedBrowserSignIn != selected {
            self.endedBrowserSignIn = nil
            offersDeviceCode = false
        }
    }

    func checkConfirmedSelection(in settings: DaemonSettings) async {
        guard let selected = settings.confirmed?.assistantID, selected == settings.snapshot?.assistantID else { return }
        await check(selected: selected)
    }

    func check(selected: Aria_Daemon_V1_AssistantId) async {
        select(selected)
        guard attempt == nil else { return }
        if choices.isEmpty && isLoading {
            checkAfterLoad = selected
            return
        }
        await recheck(selected)
    }

    func recheckInterrupted(selected: Aria_Daemon_V1_AssistantId?) async {
        guard let selected, attempt == nil, interrupted.contains(selected) else { return }
        await check(selected: selected)
    }

    /// A check that ends a sign-in waits for the daemon to finish it. After
    /// the user's own **Cancel**, a busy daemon is still stopping that sign-in.
    private enum CheckReason {
        case automatic, signInEnded, signInStopped
    }

    private func recheck(_ selected: Aria_Daemon_V1_AssistantId, reason: CheckReason = .automatic) async {
        guard choices.contains(where: { $0.id == selected }) else { return }
        let loadID = UUID()
        self.loadID = loadID
        isLoading = true
        checking = selected
        failure = nil
        defer {
            if self.loadID == loadID {
                isLoading = false
                checking = nil
            }
        }
        do {
            let waitForSignIn = reason != .automatic || interrupted.contains(selected)
            let checked = try await checkOrList(selected, waitForSignIn: waitForSignIn)
            guard !Task.isCancelled, self.loadID == loadID else { return }
            daemonLacksSignIn = checked.daemonLacksSignIn
            replace(checked.assistant)
            busyChecks[selected] = nil
            interrupted.remove(selected)
            offersDeviceCode = endedBrowserSignIn == selected && checked.assistant.status == .signedOut
            if notice?.assistantID == selected && checked.assistant.status == .ready { notice = nil }
        } catch DaemonFailure.refused(.busy) {
            guard !Task.isCancelled, self.loadID == loadID else { return }
            interrupted.remove(selected)
            busyChecks[selected] =
                reason == .signInStopped
                ? "Aria is still stopping the last sign-in. Try again."
                : "Another sign-in is running. Finish it, then try again."
        } catch {
            guard !Task.isCancelled, self.loadID == loadID else { return }
            Self.log.error("Assistant check failed: \(String(describing: error), privacy: .private)")
            failure = "Aria couldn’t check the assistant. Try again."
        }
    }

    /// A daemon without `CheckAssistant` has no sign-in either.
    private func checkOrList(_ selected: Aria_Daemon_V1_AssistantId, waitForSignIn: Bool) async throws
        -> (assistant: Assistant, daemonLacksSignIn: Bool)
    {
        do {
            return (try await checkOne(selected, waitForSignIn), false)
        } catch DaemonFailure.unimplemented {
            let listed = try await list()
            guard let row = listed.first(where: { $0.id == selected }) else { throw DaemonFailure.invalidResponse }
            return (row, true)
        }
    }

    /// Never retried: each attempt is one click.
    func signIn(selected: Aria_Daemon_V1_AssistantId, method: SignInMethod) async {
        guard attempt == nil, choices.contains(where: { $0.id == selected }) else { return }
        let attemptID = UUID()
        self.attemptID = attemptID
        loadID = nil
        isLoading = false
        checking = nil
        notice = nil
        offersDeviceCode = false
        endedBrowserSignIn = nil
        attempt = SignInAttempt(
            assistantID: selected, method: method,
            stage: method == .browser ? .browser(page: nil) : .deviceCode(nil))
        let task = Task { await run(attemptID, selected, method) }
        signInTask = task
        await task.value
    }

    private func run(_ attemptID: UUID, _ selected: Aria_Daemon_V1_AssistantId, _ method: SignInMethod) async {
        do {
            let checked = try await signIn(selected, method) { [weak self] progress in
                try self?.show(progress, for: attemptID)
            }
            guard self.attemptID == attemptID else { return }
            self.attemptID = nil
            signInTask = nil
            attempt = nil
            replace(checked)
            if checked.status == .signedOut {
                notice = Notice(assistantID: selected, text: "\(checked.name) still isn’t signed in. Try again.")
                if method == .browser && checked.signsInWithDeviceCode {
                    endedBrowserSignIn = selected
                    offersDeviceCode = true
                }
            }
        } catch {
            guard self.attemptID == attemptID else { return }
            Self.log.error("Assistant sign-in failed: \(String(describing: error), privacy: .private)")
            await fail(error as? DaemonFailure ?? .cancelled, attemptID, selected, method)
        }
    }

    /// Opens or shows only what passes validation. Any invalid progress ends
    /// the attempt, which hangs up on the daemon.
    private func show(_ progress: SignInProgress, for attemptID: UUID) throws {
        guard self.attemptID == attemptID, let attempt else { return }
        switch (progress, attempt.stage) {
        case (.link(let link), .browser(page: nil)):
            let assistantID = attempt.assistantID
            // Aria never opens the unverified backup link of an assistant that opens its own browser.
            guard choices.first(where: { $0.id == assistantID })?.commandLineApp?.browser != .app else {
                return
            }
            guard let page = SignInDestination.validateLink(link, for: assistantID) else {
                throw DaemonFailure.invalidResponse
            }
            self.attempt?.stage = .browser(page: page)
            open(page)
        case (.deviceCode(let page, let userCode), .deviceCode(nil)):
            guard
                let code = SignInDestination.validateDeviceCode(
                    page: page, userCode: userCode, for: attempt.assistantID)
            else {
                throw DaemonFailure.invalidResponse
            }
            self.attempt?.stage = .deviceCode(code)
        default:
            throw DaemonFailure.invalidResponse
        }
    }

    private func fail(
        _ failure: DaemonFailure, _ attemptID: UUID, _ selected: Aria_Daemon_V1_AssistantId, _ method: SignInMethod
    ) async {
        let assistant = choices.first { $0.id == selected }
        let name = assistant?.name ?? "the assistant"
        signInTask = nil
        switch failure {
        case .unimplemented:
            daemonLacksSignIn = true
            return end(attemptID)
        case .refused(.unsupported) where method == .browser:
            unsupportedSignIn.insert(selected)
            return end(attemptID)
        case .refused(.busy):
            notice = Notice(assistantID: selected, text: "Another sign-in is running. Finish it, then try again.")
            return end(attemptID)
        case .refused(.assistantUnavailable):
            break
        case .refused(.assistantTimeout), .timeout:
            notice = Notice(assistantID: selected, text: "Signing in to \(name) took too long. Try again.")
        case .refused(.cancelled), .cancelled:
            notice = Notice(assistantID: selected, text: "Signing in to \(name) stopped. Try again.")
        // An assistant refuses device code sign-in as unsupported when the account or workspace turned it off.
        // It fails for other causes too, so the fix is offered only for that one.
        case .refused(.assistantFailed) where method == .deviceCode, .refused(.unsupported):
            var text = "Aria couldn’t sign in to \(name) with a code. Try again."
            if let permission = assistant?.commandLineApp?.permission {
                text += " If your account refuses device codes, \(permission)" + (permission.hasSuffix(".") ? "" : ".")
            }
            notice = Notice(assistantID: selected, text: text)
        case .refused(.assistantFailed), .refused(.invalidRequest), .invalidResponse:
            notice = Notice(assistantID: selected, text: "Aria couldn’t sign in to \(name). Try again.")
        case _ where failure.isOffline:
            notice = Notice(assistantID: selected, text: DaemonFailure.offlineMessage)
            return end(attemptID)
        default:
            notice = Notice(
                assistantID: selected, text: "Aria couldn’t tell whether \(name) signed in. Click **Try Again**.")
        }
        await finish(attemptID, selected, method)
    }

    /// Ends the attempt: its link or code goes at once, and a fresh check
    /// decides what the row shows next.
    private func finish(
        _ attemptID: UUID, _ selected: Aria_Daemon_V1_AssistantId, _ method: SignInMethod,
        reason: CheckReason = .signInEnded
    ) async {
        guard self.attemptID == attemptID else { return }
        attempt?.stage = .finishing
        if method == .browser && choices.contains(where: { $0.id == selected && $0.signsInWithDeviceCode }) {
            endedBrowserSignIn = selected
        }
        await recheck(selected, reason: reason)
        end(attemptID)
    }

    private func end(_ attemptID: UUID) {
        guard self.attemptID == attemptID else { return }
        self.attemptID = nil
        attempt = nil
    }

    // The check uses another connection and may reach the daemon before the hang-up.
    func stopSignIn() async {
        guard let attempt, attempt.stage != .finishing else { return }
        let stream = signInTask
        stream?.cancel()
        signInTask = nil
        let finishID = UUID()
        attemptID = finishID
        self.attempt?.stage = .finishing
        await stream?.value
        await finish(finishID, attempt.assistantID, attempt.method, reason: .signInStopped)
    }

    /// Abandons the attempt without checking again, for an assistant no
    /// longer on screen. It gets checked when it is next shown.
    func cancelSignIn() {
        if let attempt { interrupted.insert(attempt.assistantID) }
        signInTask?.cancel()
        signInTask = nil
        attemptID = nil
        attempt = nil
    }

    func reopenSignInPage() {
        switch attempt?.stage {
        case .browser(let page?): open(page)
        case .deviceCode(let code?): open(code.page)
        default: break
        }
    }

    private func replace(_ assistant: Assistant) {
        guard let index = choices.firstIndex(where: { $0.id == assistant.id }) else { return }
        choices[index] = assistant
    }
}
