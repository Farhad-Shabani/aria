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
        case .speakerMerged:
            relabel(event.mergedFromLabel, as: event.speakerLabel)
        case .stopped, .failed, .unspecified, .UNRECOGNIZED:
            break
        }
    }

    /// The event stream went down. A new one replays nothing, so the next segment may go on
    /// in a paragraph whose start was missed, and it opens a line of its own.
    mutating func markStreamDown() {
        hasMissedEvents = true
    }

    var text: String { Self.text(of: lines) }

    /// As the transcript file writes them.
    static func text(of lines: [Line]) -> String {
        lines.map { line in
            let stamp = stamp(line.offsetSeconds)
            return line.speakerLabel.isEmpty ? "\(stamp) \(line.text)" : "\(stamp) \(line.speakerLabel): \(line.text)"
        }
        .joined(separator: "\n\n")
    }

    /// `[HH:MM:SS]`, the transcript file's stamp.
    static func stamp(_ seconds: UInt64) -> String {
        String(format: "[%02llu:%02llu:%02llu]", seconds / 3600, seconds % 3600 / 60, seconds % 60)
    }

    /// `M:SS`, or `H:MM:SS` from an hour on, as a player shows a time.
    static func shortStamp(_ seconds: UInt64) -> String {
        let hours = seconds / 3600
        let minutes = seconds % 3600 / 60
        return hours > 0
            ? String(format: "%llu:%02llu:%02llu", hours, minutes, seconds % 60)
            : String(format: "%llu:%02llu", minutes, seconds % 60)
    }

    var lineIDs: [Line.ID] { lines.map(\.id) }

    func startsSpeaker(_ line: Line) -> Bool {
        guard !line.speakerLabel.isEmpty, let first = lines.first else { return false }
        // Ids count up by one and lines leave only from the front, so an id gives its line's place.
        let before = line.id - first.id - 1
        return !lines.indices.contains(before) || lines[before].speakerLabel != line.speakerLabel
    }

    /// A line starts where the daemon says the transcript file starts a paragraph. From a
    /// daemon that doesn't say, a speaker change or a `paragraphGap` wait starts one.
    private mutating func append(_ event: Aria_Daemon_V1_SystemTranscriptionEvent, at now: Date) {
        let text = event.text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        defer {
            lastSegmentAt = now
            hasMissedEvents = false
        }
        let opensLine =
            switch event.paragraphJoin {
            case .starts: true
            case .continues, .continuesPastClosingMark: hasMissedEvents
            case .unspecified, .UNRECOGNIZED:
                lines.last?.speakerLabel != event.speakerLabel
                    || lastSegmentAt.map { now.timeIntervalSince($0) >= Self.paragraphGap } ?? true
            }
        if let last = lines.indices.last, !opensLine {
            if event.paragraphJoin == .continuesPastClosingMark, let mark = lines[last].text.last,
                ".?!".contains(mark)
            {
                lines[last].text.removeLast()
            }
            lines[last].text += " " + text
            return
        }
        lines.append(Line(id: nextID, offsetSeconds: event.offsetSeconds, speakerLabel: event.speakerLabel, text: text))
        nextID += 1
        if lines.count > Self.lineLimit {
            lines.removeFirst(lines.count - Self.lineLimit)
        }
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
