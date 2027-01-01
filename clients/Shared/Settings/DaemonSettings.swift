import Foundation
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "DaemonSettings")

/// Keeps this client's settings in step with the daemon, using a queue of edits.
/// The transport decides which daemon and over what; this class does not.
@MainActor
final class DaemonSettings: ObservableObject {
    enum UpdateError: LocalizedError {
        case conflict
        case invalidResponse

        var errorDescription: String? {
            switch self {
            case .conflict: "Settings kept changing. Aria will save your changes on the next sync."
            case .invalidResponse: "Aria didn’t confirm your changes. Try again."
            }
        }
    }

    /// One change the person made. It builds its patch from `base`, this
    /// client's newest copy of the settings when it runs. So a list edit keeps
    /// entries another client added. An edit can run many times, and `base`
    /// may already hold it. So adding an entry that is already there must add
    /// nothing.
    typealias Edit = @MainActor (_ base: Aria_Daemon_V1_Settings) -> Aria_Daemon_V1_SettingsPatch

    /// The daemon's settings with edits it hasn't accepted applied on top. Nil
    /// until the daemon first answers.
    @Published private(set) var snapshot: Aria_Daemon_V1_Settings?
    /// The settings as the daemon last confirmed them, without edits still
    /// on their way. It isn't published itself. Views update because
    /// `snapshot` publishes on every answer.
    var confirmed: Aria_Daemon_V1_Settings? { answer?.settings }
    /// The last failed sync or push; cleared by the next one that succeeds.
    @Published private(set) var lastError: (any Error)?
    /// The chosen assistant's name, as the daemon last said. Nil until it answers.
    @Published private(set) var assistantName: String?
    /// Who gets questions, prompts, and call notes, as the daemon last said. Nil until it answers,
    /// or when an older daemon doesn't say.
    @Published private(set) var assistantInUse: Aria_Daemon_V1_AssistantId?

    /// How many conflicts in a row one edit can hit before Aria stops
    /// retrying and tells the person. By then another writer is probably still
    /// saving, so more retries won't help.
    private static let conflictLimit = 2

    private let transport: any SettingsTransport
    /// The last snapshot the daemon returned.
    private var answer: Aria_Daemon_V1_SettingsSnapshot?
    /// Edits the daemon has not accepted yet, oldest first. Each goes in its
    /// own request, so a refusal drops only that edit.
    private struct PendingEdit {
        let patch: @MainActor (Aria_Daemon_V1_Settings) -> Aria_Daemon_V1_SettingsPatch?
        let accepted: (@MainActor (Aria_Daemon_V1_Settings) -> Void)?
        var isLanguage = false
    }
    private enum LanguageSwitch {
        case awaitingInspection(engine: String, language: String, earlier: [PendingEdit])
        case awaitingDaemon(String)
    }
    private var languageSwitch: LanguageSwitch?
    @Published private var pending: [PendingEdit] = []
    @Published private var isPushing = false
    /// A fetch that overlaps a push may predate it. The revision can't tell:
    /// it's a hash of the file's values, so it has no order.
    private var pushCount = 0
    private var fetchCount = 0
    private var newestFetchSeen = 0

    init(transport: any SettingsTransport) {
        self.transport = transport
    }

    var hasUnsavedChange: Bool {
        !pending.isEmpty && !isPushing
    }

    /// Each output mode that can't stream here, as the daemon last said.
    var streamingUnavailable: [Aria_Daemon_V1_StreamingUnavailableOutput] {
        answer?.streamingUnavailable ?? []
    }

    /// Where Aria saves transcripts, as the daemon last said. Empty before it answers, and
    /// from an older daemon.
    var transcriptsDir: String {
        answer?.transcriptsDir ?? ""
    }

    var isHistoryEnabled: Bool {
        snapshot?.historyEnabled ?? true
    }

    func sync() async {
        guard !isPushing else { return }
        let pushesBefore = pushCount
        fetchCount += 1
        let fetch = fetchCount
        do {
            let fetched = try await transport.snapshot()
            // A snapshot fetched before a push landed is older than what
            // we already know; adopting it would revert the push.
            guard !isPushing, pushCount == pushesBefore, fetch > newestFetchSeen else { return }
            newestFetchSeen = fetch
            adopt(fetched)
            lastError = nil
            if !pending.isEmpty {
                await push()
            }
        } catch {
            // Closing the window cancels its sync; the next one reports the daemon.
            guard !Task.isCancelled else { return }
            log.error("Sync failed: \(String(describing: error), privacy: .private)")
            lastError = error
        }
    }

    /// An edit whose patch does not depend on what the daemon holds.
    func set(_ edit: (inout Aria_Daemon_V1_SettingsPatch) -> Void) async {
        var patch = Aria_Daemon_V1_SettingsPatch()
        edit(&patch)
        await self.edit { _ in patch }
    }

    func setLanguage(_ language: String) {
        if case .awaitingInspection = languageSwitch { languageSwitch = nil }
        let patch = Aria_Daemon_V1_SettingsPatch.with { $0.sttLanguage = language }
        pending.append(PendingEdit(patch: { _ in patch }, accepted: nil, isLanguage: true))
        show()
        Task { await push() }
    }

    func replaceLanguage(
        with language: String, engine: String, using change: @MainActor () async throws -> Void
    ) async throws {
        // Never remove the entry whose reply push() is about to consume.
        while isPushing && pending.contains(where: \.isLanguage) {
            for await pushing in $isPushing.values where !pushing { break }
            try Task.checkCancellation()
        }
        let earlier: [PendingEdit]
        if case .awaitingInspection(_, _, let held) = languageSwitch {
            earlier = held
        } else {
            earlier = pending.filter(\.isLanguage)
            if !earlier.isEmpty {
                pending.removeAll(where: \.isLanguage)
                show()
            }
        }
        do {
            try await change()
        } catch {
            // The helper can exit after the write but before its summary.
            languageSwitch = .awaitingInspection(engine: engine, language: language, earlier: earlier)
            throw error
        }
        languageSwitch = .awaitingDaemon(language)
        show()
    }

    func inspectedSpeechModel(_ engine: String, language: String?) {
        switch languageSwitch {
        case .awaitingInspection(let requestedEngine, let requestedLanguage, let earlier):
            if engine != requestedEngine || language != requestedLanguage {
                pending.append(contentsOf: earlier)
            }
        case .awaitingDaemon(let written):
            guard let language, language != written else { return }
        case nil:
            return
        }
        if let language, language != confirmed?.sttLanguage {
            languageSwitch = .awaitingDaemon(language)
        } else {
            languageSwitch = nil
        }
        show()
    }

    /// Shows the edit right away, then sends it. The daemon's answer replaces
    /// what was shown.
    func edit(_ edit: @escaping Edit) async {
        pending.append(PendingEdit(patch: edit, accepted: nil))
        show()
        await push()
    }

    // A picker reports the result now. A later sync must not apply a choice it reported as failed.
    func submit(
        _ edit: @escaping @MainActor (Aria_Daemon_V1_Settings) -> Aria_Daemon_V1_SettingsPatch?
    ) async -> Aria_Daemon_V1_Settings? {
        var result: Aria_Daemon_V1_Settings?
        pending.append(PendingEdit(patch: edit, accepted: { result = $0 }))
        show()
        if isPushing {
            for await pushing in $isPushing.values where !pushing { break }
        } else {
            await push()
        }
        return result
    }

    private func adopt(_ answer: Aria_Daemon_V1_SettingsSnapshot) {
        if case .awaitingDaemon(let language) = languageSwitch, answer.settings.sttLanguage == language {
            languageSwitch = nil
        }
        self.answer = answer
        assistantName = answer.assistantName.isEmpty ? nil : answer.assistantName
        assistantInUse = answer.assistantInUse == .unspecified ? nil : answer.assistantInUse
        show()
    }

    /// Applies the queued edits on top of the daemon's answer, so a reply to an
    /// older push never flips a control the user has since moved.
    private func show() {
        guard var shown = answer?.settings else { return }
        if case .awaitingDaemon(let language) = languageSwitch { shown.sttLanguage = language }
        for edit in pending {
            edit.patch(shown)?.apply(to: &shown)
        }
        snapshot = shown
    }

    /// True when the daemon rejected the edit itself, so retrying won't help.
    /// An invalid settings file is not a refusal: the edit waits for the fix.
    /// False for any other error, such as an unreachable daemon. The phone's
    /// transport throws the raw status, so it is decoded here.
    nonisolated static func refusesPatch(_ error: any Error) -> Bool {
        let failure = error as? DaemonFailure ?? DaemonFailure(error)
        guard case .refused(let code) = failure else { return false }
        switch code {
        case .invalidRequest, .permissionDenied, .unauthenticated: return true
        default: return false
        }
    }

    private func push() async {
        guard !isPushing else { return }
        isPushing = true
        pushCount += 1
        defer {
            if pending.contains(where: { $0.accepted != nil }) {
                pending.removeAll { $0.accepted != nil }
                show()
            }
            isPushing = false
        }
        // A refused edit is dropped, but its error stays after later edits
        // succeed. That error is how the person learns the control snapped
        // back. A later failure replaces it.
        var refusal: (any Error)?
        var conflicts = 0
        while let next = pending.first {
            do {
                let base = try await currentAnswer()
                guard let patch = next.patch(base.settings) else {
                    pending.removeFirst()
                    show()
                    conflicts = 0
                    continue
                }
                var request = Aria_Daemon_V1_UpdateSettingsRequest()
                request.expectedRevision = base.revision
                request.patch = patch
                switch try await transport.update(request).result {
                case .snapshot(let answer):
                    pending.removeFirst()
                    if patch.hasSttLanguage { languageSwitch = nil }
                    next.accepted?(answer.settings)
                    adopt(answer)
                    conflicts = 0
                case .conflict(let conflict):
                    adopt(conflict.current)
                    conflicts += 1
                    if conflicts == Self.conflictLimit {
                        log.error("Settings update stopped after repeated revision conflicts")
                        lastError = UpdateError.conflict
                        return
                    }
                case nil:
                    throw UpdateError.invalidResponse
                }
            } catch {
                // A push under a window's sync is cancelled when the window
                // closes. The edit stays queued for the next sync.
                guard !Task.isCancelled else { return }
                log.error("Update failed: \(String(describing: error), privacy: .private)")
                guard Self.refusesPatch(error) else {
                    lastError = error
                    return
                }
                // A refused write changed nothing, so the daemon's last answer
                // is still right. Only the view needs updating.
                pending.removeFirst()
                show()
                conflicts = 0
                refusal = error
                lastError = error
            }
        }
        lastError = refusal
    }

    private func currentAnswer() async throws -> Aria_Daemon_V1_SettingsSnapshot {
        try Task.checkCancellation()
        if let answer { return answer }
        let base = try await transport.snapshot()
        adopt(base)
        try Task.checkCancellation()
        return base
    }
}
