import SwiftUI

struct SystemTranscriptionClock: View {
    let startedAt: Date?
    let isRunning: Bool
    /// Set while the session is held. The clock then stands still at `heldAt`.
    var heldLabel: String?
    var heldAt: Date?
    /// The last offset the session reported, for the ended label.
    let endedAfterSeconds: UInt64
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        Group {
            if isRunning, let heldLabel {
                Text(
                    startedAt == nil
                        ? heldLabel : "\(heldLabel) · \(Self.elapsed(since: startedAt, at: heldAt ?? .now))")
            } else if isRunning {
                TimelineView(.periodic(from: .now, by: 1)) { context in
                    let label = Self.elapsed(since: startedAt, at: context.date)
                    Text(label)
                        .contentTransition(.numericText())
                        .animation(reduceMotion ? nil : .smooth, value: label)
                }
            } else {
                Text("Ended · \(Duration.seconds(endedAfterSeconds).lengthLabel)")
            }
        }
        .monospacedDigit()
        .foregroundStyle(.secondary)
    }

    static func elapsed(since startedAt: Date?, at now: Date) -> String {
        guard let startedAt else { return "Live" }
        let seconds = UInt64(max(0, now.timeIntervalSince(startedAt)))
        let duration = Duration.seconds(seconds)
        return seconds < 3600
            ? duration.formatted(.time(pattern: .minuteSecond))
            : duration.formatted(.time(pattern: .hourMinuteSecond))
    }
}

extension SystemTranscriptionClock {
    init(_ systemTranscription: SystemTranscriptionStatus) {
        self.init(
            startedAt: systemTranscription.startedAt, isRunning: systemTranscription.isRunning,
            heldLabel: systemTranscription.flow?.heldLabel, heldAt: systemTranscription.heldAt,
            endedAfterSeconds: systemTranscription.transcript.offsetSeconds)
    }
}
