import AppKit
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "TranscriptReader")

@MainActor
final class TranscriptReader: ObservableObject {
    struct Effects {
        var read: (_ sessionID: String) async throws -> SessionTranscript
        var rename: (_ sessionID: String, _ speaker: Int, _ name: String) async throws -> SessionTranscript
        var announce: (String) -> Void
        var sleep: (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    }

    private enum Pace {
        static let tryAgain = Duration.seconds(2)
        static let tries = 5
    }

    /// The name being typed, and the line where typing began.
    struct Naming: Equatable {
        let speaker: Int
        let line: Int
        var name: String
    }

    /// The daemon's limit (`RenameSpeaker.name`).
    static let nameLimit = 64

    /// `nil` until the first read, or when the daemon has no lines for it. The page then shows
    /// plain text.
    @Published private(set) var transcript: SessionTranscript?
    @Published var naming: Naming?
    @Published private(set) var error: String? {
        didSet { if let error { effects.announce(error) } }
    }

    private(set) var sessionID: String?
    private var reading: Task<Void, Never>?
    private var renaming: Task<Void, Never>?
    private let effects: Effects

    init(effects: Effects) { self.effects = effects }

    deinit {
        reading?.cancel()
        renaming?.cancel()
    }

    /// `nil` closes what is open.
    func open(_ sessionID: String?) {
        guard sessionID != self.sessionID else { return }
        self.sessionID = sessionID
        transcript = nil
        naming = nil
        error = nil
        renaming?.cancel()
        renaming = nil
        read()
    }

    /// The lines to show in place of `text`, which is the file's. `nil` once someone edited the file,
    /// since the lines then say something else.
    func lines(over text: String) -> SessionTranscript? {
        guard let transcript, !transcript.isFileChanged || text.isEmpty else { return nil }
        return transcript
    }

    var caveat: String? {
        guard let transcript else { return nil }
        if transcript.isFileChanged { return "This file was edited outside Aria, so you can’t name speakers here." }
        if transcript.finalPass == .failed {
            return "Aria couldn’t improve this transcript, so these are the live words."
        }
        return nil
    }

    /// `nil` stands for any session.
    func transcriptChanged(of changed: String?) {
        guard changed == nil || changed == sessionID else { return }
        // Without its field, a failure would stay until the next name is typed.
        if naming == nil, error != nil { error = nil }
        read()
    }

    /// A session that Aria no longer has can't get a better text.
    func isFinal(_ sessionID: String) async -> Bool {
        do {
            return try await !effects.read(sessionID).finalPass.isPending
        } catch { return error as? DaemonFailure == .refused(.unsavedTranscriptMissing) }
    }

    private func read() {
        reading?.cancel()
        guard let sessionID else { return }
        reading = Task { [weak self, effects] in
            // No other change may come, and then nothing would ask again.
            for _ in 0..<Pace.tries {
                do {
                    let transcript = try await effects.read(sessionID)
                    guard !Task.isCancelled else { return }
                    self?.show(transcript)
                    return
                } catch DaemonFailure.refused(.unsavedTranscriptMissing) {
                    guard !Task.isCancelled else { return }
                    self?.leave()
                    return
                } catch {
                    guard !Task.isCancelled else { return }
                    log.error("Reading a transcript failed: \(String(describing: error), privacy: .private)")
                }
                try? await effects.sleep(Pace.tryAgain)
                guard !Task.isCancelled else { return }
            }
        }
    }

    func startNaming(_ speaker: SessionTranscript.Speaker, on line: SessionTranscript.Line) {
        guard transcript?.isFileChanged == false, renaming == nil else { return }
        error = nil
        // A number isn't a name to edit, so the field starts empty.
        naming = Naming(speaker: speaker.id, line: line.id, name: speaker.source == .number ? "" : speaker.name)
    }

    /// Returns `false` when no name was being typed.
    @discardableResult
    func cancelNaming() -> Bool {
        guard naming != nil else { return false }
        naming = nil
        error = nil
        return true
    }

    func submitName() {
        guard let naming, let sessionID, renaming == nil, let speaker = transcript?.speaker(naming.speaker) else {
            return
        }
        let name = naming.name.components(separatedBy: .newlines).joined(separator: " ")
            .trimmingCharacters(in: .whitespaces)
        guard name.unicodeScalars.count <= Self.nameLimit else {
            error = "Use a shorter name."
            return
        }
        guard name != (speaker.source == .number ? "" : speaker.name) else {
            cancelNaming()
            return
        }
        error = nil
        // A read under way may have been answered before the name changed.
        reading?.cancel()
        renaming = Task { [weak self, effects] in
            do {
                let renamed = try await effects.rename(sessionID, naming.speaker, name)
                guard !Task.isCancelled, let self else { return }
                renaming = nil
                self.naming = nil
                show(renamed)
            } catch {
                // The daemon refuses a name once the file was edited outside Aria. The page then says
                // so by itself.
                let isRefused = error as? DaemonFailure == .refused(.invalidRequest)
                let current = isRefused ? try? await effects.read(sessionID) : nil
                guard !Task.isCancelled, let self else { return }
                renaming = nil
                log.error("Naming a speaker failed: \(String(describing: error), privacy: .private)")
                if let current { show(current) }
                if transcript?.isFileChanged != true { self.error = Self.message(for: error) }
            }
            // A change since then can have been read before the daemon's answer came.
            self?.read()
        }
    }

    private func leave() {
        guard transcript != nil else { return }
        transcript = nil
        naming = nil
    }

    private func show(_ transcript: SessionTranscript) {
        let transcript = transcript.withoutRepeats
        // The page has no field for a name then, and its caveat says why.
        if transcript.isFileChanged { cancelNaming() }
        guard transcript != self.transcript else { return }
        self.transcript = transcript
        if let naming, transcript.speaker(naming.speaker) == nil { self.naming = nil }
    }

    private static func message(for failure: Error) -> String {
        switch failure as? DaemonFailure {
        case let failure? where failure.isOffline: DaemonFailure.offlineMessage
        case .refused(.busy): "Aria is busy with this transcript. Try again in a moment."
        case .refused(.unsavedTranscriptMissing): "This transcript is no longer there."
        default: "Aria couldn’t save this name. Try again."
        }
    }
}

extension TranscriptReader {
    static func live() -> TranscriptReader {
        TranscriptReader(
            effects: .init(
                read: { try await SystemTranscriptionClient.transcript(of: $0) },
                rename: { try await SystemTranscriptionClient.rename(speaker: $1, to: $2, in: $0) },
                announce: NSAccessibility.announce))
    }
}
