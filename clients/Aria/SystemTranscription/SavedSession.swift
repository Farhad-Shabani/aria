import Foundation

struct SavedSession: Equatable, Sendable {
    enum State: Equatable, Sendable {
        case interrupted
        case finishing
        /// Its transcript or history entry is gone, and nobody deleted it in Aria.
        case missing
        /// The live transcript is saved, but the final pass failed.
        case passFailed
    }

    let id: String
    let startedAt: Date
    var state: State
    /// When Aria deletes its audio. `nil` when the audio stays.
    let audioDeadline: Date?
    var hasFinishFailed: Bool
    /// Its history entry, which stays while the file is missing.
    var entryID: UInt64?
    /// What history calls it.
    var entryName: String?

    static func missingTitle(count: Int) -> String { "\(count) Missing Transcripts" }

    /// Its entry has no whole transcript, so one row shows both.
    var standsForEntry: Bool { state == .missing || state == .interrupted }

    var isFinishing: Bool { state == .finishing }

    /// An interrupted session finishes by itself, so it shows only once that failed.
    var isShown: Bool { state != .interrupted || hasFinishFailed }

    /// Aria needs the audio to finish or improve the transcript.
    var showsDeadline: Bool { isShown && (state == .interrupted || state == .passFailed) }

    var title: String { entryName ?? stateTitle }

    private var stateTitle: String {
        switch state {
        case .interrupted: "Couldn’t Finish Transcript"
        case .finishing: "Finishing Transcript"
        case .missing: "Missing Transcript"
        case .passFailed: "Couldn’t Improve Transcript"
        }
    }

    /// `nil` while Aria works on it.
    var actionTitle: String? {
        switch state {
        case .interrupted, .passFailed: "Try Again"
        case .missing: "Restore"
        case .finishing: nil
        }
    }

    /// What a search can find it by.
    var names: [String] { [entryName, stateTitle].compactMap(\.self) }

    func rowDetail(now: Date) -> String {
        let date = startedAt.formatted(date: .abbreviated, time: .shortened)
        let started = entryName == nil ? date : "\(stateTitle) · \(date)"
        guard showsDeadline, let audioDeadline else { return started }
        guard audioDeadline > now else { return "\(started) · audio will be deleted soon" }
        return "\(started) · audio kept until \(audioDeadline.formatted(.dateTime.month(.abbreviated).day()))"
    }
}

extension SavedSession {
    /// `nil` for a state this build doesn't know, so one such session doesn't hide the rest.
    init?(_ wire: Aria_Daemon_V1_SavedSession) throws {
        guard !wire.id.isEmpty, wire.hasStartedAt else { throw DaemonFailure.invalidResponse }
        let state: State
        switch wire.state {
        case .interrupted: state = .interrupted
        case .finishing: state = .finishing
        case .missing: state = .missing
        case .passFailed: state = .passFailed
        case .unspecified, .UNRECOGNIZED: return nil
        }
        self.init(
            id: wire.id, startedAt: wire.startedAt.date, state: state,
            audioDeadline: wire.hasAudioDeadline ? wire.audioDeadline.date : nil, hasFinishFailed: wire.finishFailed,
            entryID: wire.hasEntryID ? wire.entryID : nil)
    }
}
