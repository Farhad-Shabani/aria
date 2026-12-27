import Foundation

struct SessionTranscript: Equatable, Sendable {
    struct Line: Equatable, Identifiable, Sendable {
        let id: Int
        /// Seconds into the session.
        let start: TimeInterval
        let text: String
        /// `nil` when the speaker is unknown.
        let speakerID: Int?
        /// The microphone only heard the others' words from the loudspeakers. The saved file leaves
        /// this line out.
        var isRepeat = false

        var seconds: UInt64 { UInt64(max(0, start)) }
    }

    struct Speaker: Hashable, Identifiable, Sendable {
        enum NameSource: Equatable, Sendable {
            case number, person, voiceProfile
        }

        let id: Int
        let name: String
        /// What Aria called the voice, such as “Speaker 1”.
        let heardLabel: String
        let source: NameSource
    }

    /// Aria transcribes the whole recording again once the session ended. The new lines replace the
    /// live ones.
    enum FinalPass: Equatable, Sendable {
        case done, waiting, running, failed

        var isPending: Bool { self == .waiting || self == .running }
    }

    let startedAt: Date
    let duration: TimeInterval
    /// In the order they were said.
    var lines: [Line]
    let speakers: [Speaker]
    /// Someone changed the file outside Aria, so the daemon refuses every change.
    var isFileChanged = false
    var finalPass = FinalPass.done

    var withoutRepeats: SessionTranscript {
        var transcript = self
        transcript.lines.removeAll(where: \.isRepeat)
        return transcript
    }

    func speaker(_ id: Speaker.ID?) -> Speaker? {
        id.flatMap { id in speakers.first { $0.id == id } }
    }

    func startsSpeaker(at index: Int) -> Bool {
        guard let speaker = lines[index].speakerID else { return false }
        return index == 0 || lines[index - 1].speakerID != speaker
    }

    func text() -> String {
        lines.filter { !$0.isRepeat }
            .map { SystemTranscript.written($0.text, by: speaker($0.speakerID)?.name, at: $0.seconds) }
            .joined(separator: "\n\n")
    }
}

extension SessionTranscript {
    init(_ wire: Aria_Daemon_V1_Transcript) throws {
        guard wire.hasStartedAt else { throw DaemonFailure.invalidResponse }
        self.init(
            startedAt: wire.startedAt.date, duration: wire.duration.timeInterval,
            lines: wire.lines.map { line in
                Line(
                    id: Int(line.id), start: line.start.timeInterval, text: line.text,
                    speakerID: line.hasSpeakerID ? Int(line.speakerID) : nil, isRepeat: line.repeat)
            },
            speakers: wire.speakers.map { speaker in
                Speaker(
                    id: Int(speaker.id), name: speaker.name, heardLabel: speaker.heardLabel,
                    source: .init(speaker.nameSource))
            },
            isFileChanged: wire.fileChanged, finalPass: .init(wire.finalPass.state))
    }
}

extension SessionTranscript.FinalPass {
    fileprivate init(_ wire: Aria_Daemon_V1_FinalPassState) {
        switch wire {
        case .waiting: self = .waiting
        case .running: self = .running
        case .failed: self = .failed
        // An older daemon makes no final pass.
        case .done, .unspecified, .UNRECOGNIZED: self = .done
        }
    }
}

extension SessionTranscript.Speaker.NameSource {
    fileprivate init(_ wire: Aria_Daemon_V1_SpeakerNameSource) {
        switch wire {
        case .person: self = .person
        case .voiceProfile: self = .voiceProfile
        case .number, .unspecified, .UNRECOGNIZED: self = .number
        }
    }
}
