import Foundation

/// The lines of the system transcription Aria has followed, built from the event stream. The daemon
/// writes the whole transcript to a file.
struct SystemTranscript: Equatable {
    /// An hours-long session stays small in memory. Older lines stay in the
    /// transcript file.
    static let lineLimit = 2000
    /// From a daemon that marks no paragraphs, a gap this long between segments opens a new line.
    static let paragraphGap: TimeInterval = 3

    struct Line: Equatable, Identifiable {
        let id: Int
        /// The daemon's number for the line, counted from the session's first. `nil` from a
        /// daemon that doesn't number lines.
        var number: UInt32?
        let offsetSeconds: UInt64
        var speakerLabel: String
        var text: String
    }

    private(set) var lines: [Line] = []
    /// The furthest offset any event reported, in seconds into the recording.
    private(set) var offsetSeconds: UInt64 = 0
    private var nextID = 0
    private var lastSegmentAt: Date?
    private var hasMissedEvents = false

    mutating func apply(_ event: Aria_Daemon_V1_SystemTranscriptionEvent, at now: Date) {
        offsetSeconds = max(offsetSeconds, event.offsetSeconds)
        switch event.stage {
        case .started:
            self = SystemTranscript()
        case .segmentTranscribed:
            append(event, at: now)
        // A daemon that numbers lines leaves set lines as they are.
        case .speakerMerged where lines.last?.number == nil:
            relabel(event.mergedFromLabel, as: event.speakerLabel)
        case .speakerMerged:
            break
        case .linesRevised:
            revise(from: event.revisedFrom, with: event.revisedLines)
        case .stopped, .failed, .flowChanged, .unspecified, .UNRECOGNIZED:
            break
        }
    }

    /// The event stream went down. A new one replays nothing, so the next segment that goes on
    /// a paragraph opens a line of its own. The paragraph's start may be missing.
    mutating func markStreamDown() {
        hasMissedEvents = true
    }

    var text: String { Self.text(of: lines) }

    static func text(of lines: [Line]) -> String {
        lines.map { written($0.text, by: $0.speaker, at: $0.offsetSeconds) }.joined(separator: "\n\n")
    }

    /// As the transcript file writes a line.
    static func written(_ text: String, by speaker: String?, at seconds: UInt64) -> String {
        "\(stamp(seconds)) \(named(text, by: speaker))"
    }

    /// VoiceOver names the speaker on every line, since it can't see the one above.
    static func spoken(_ text: String, by speaker: String?, at seconds: UInt64) -> String {
        "\(shortStamp(seconds)), \(named(text, by: speaker))"
    }

    private static func named(_ text: String, by speaker: String?) -> String {
        speaker.map { "\($0): \(text)" } ?? text
    }

    /// `[HH:MM:SS]`, the transcript file's stamp.
    static func stamp(_ seconds: UInt64) -> String {
        String(format: "[%02llu:%02llu:%02llu]", seconds / 3600, seconds % 3600 / 60, seconds % 60)
    }

    static func shortStamp(_ seconds: UInt64) -> String {
        let hours = seconds / 3600
        let minutes = seconds % 3600 / 60
        return hours > 0
            ? String(format: "%llu:%02llu:%02llu", hours, minutes, seconds % 60)
            : String(format: "%llu:%02llu", minutes, seconds % 60)
    }

    var lineIDs: [Line.ID] { lines.map(\.id) }

    func startsSpeaker(_ line: Line) -> Bool {
        guard !line.speakerLabel.isEmpty else { return false }
        let place = place(of: line.id)
        return place == 0 || lines[place - 1].speakerLabel != line.speakerLabel
    }

    /// IDs only go up, with gaps where a revision dropped lines.
    private func place(of id: Line.ID) -> Int {
        var (low, high) = (0, lines.count)
        while low < high {
            let middle = (low + high) / 2
            if lines[middle].id < id { low = middle + 1 } else { high = middle }
        }
        return low
    }

    private mutating func append(_ event: Aria_Daemon_V1_SystemTranscriptionEvent, at now: Date) {
        let text = event.text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        defer {
            lastSegmentAt = now
            hasMissedEvents = false
        }
        let number = event.hasLine ? event.line : nil
        let opensLine =
            if let number {
                hasMissedEvents || lines.last?.number != number
            } else {
                switch event.paragraphJoin {
                case .starts: true
                case .continues, .takesBackClosingMark: hasMissedEvents
                case .unspecified, .UNRECOGNIZED:
                    lines.last?.speakerLabel != event.speakerLabel
                        || lastSegmentAt.map { now.timeIntervalSince($0) >= Self.paragraphGap } ?? true
                }
            }
        // `paragraphJoin` is for followers that print as heard. A numbered line goes by `lineJoin`.
        let join = number == nil ? event.paragraphJoin : event.lineJoin
        if let last = lines.indices.last, !opensLine {
            if join == .takesBackClosingMark, let mark = lines[last].text.last, ".?!".contains(mark) {
                lines[last].text.removeLast()
            }
            lines[last].text += " " + text
            return
        }
        append(
            Line(
                id: nextID, number: number, offsetSeconds: event.offsetSeconds,
                // A tentative label is the tracker's guess, for followers that can't revise.
                speakerLabel: event.tentativeSpeaker ? "" : event.speakerLabel,
                text: text))
    }

    private mutating func append(_ line: Line) {
        lines.append(line)
        nextID = line.id + 1
        if lines.count > Self.lineLimit {
            lines.removeFirst(lines.count - Self.lineLimit)
        }
    }

    /// Replaces every held line from `from` on, and drops revised lines older than the first held
    /// one. A replaced line keeps its id, so a selection on it stays.
    private mutating func revise(from: UInt32, with revised: [Aria_Daemon_V1_TranscriptLine]) {
        // A revision carries the newest lines whole, so none are missing now.
        hasMissedEvents = false
        let firstKept = max(from, lines.first?.number ?? from)
        let start = lines.firstIndex { ($0.number ?? .max) >= from } ?? lines.endIndex
        var replaced = lines[start...].map(\.id).makeIterator()
        // An id a dropped line had may still be selected, so no new line takes it.
        var fresh = nextID
        lines.removeSubrange(start...)
        for (offset, line) in revised.enumerated() {
            let number = from + UInt32(offset)
            guard number >= firstKept else { continue }
            let id = replaced.next() ?? fresh
            fresh = max(fresh, id + 1)
            append(
                Line(
                    id: id, number: number, offsetSeconds: UInt64(max(0, line.offset.seconds)),
                    speakerLabel: line.speakerLabel, text: line.text))
        }
        offsetSeconds = max(offsetSeconds, lines.last?.offsetSeconds ?? 0)
        nextID = fresh
    }

    private mutating func relabel(_ old: String, as new: String) {
        guard !old.isEmpty else { return }
        for index in lines.indices where lines[index].speakerLabel == old {
            lines[index].speakerLabel = new
        }
    }
}

extension Aria_Daemon_V1_SystemTranscriptionEvent {
    fileprivate var offsetSeconds: UInt64 { UInt64(max(0, offset.seconds)) }
}
