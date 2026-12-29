import Foundation

enum SystemTranscriptionClock {
    static func elapsed(since startedAt: Date?, at now: Date) -> String {
        guard let startedAt else { return "Live" }
        let seconds = UInt64(max(0, now.timeIntervalSince(startedAt)))
        let duration = Duration.seconds(seconds)
        return seconds < 3600
            ? duration.formatted(.time(pattern: .minuteSecond))
            : duration.formatted(.time(pattern: .hourMinuteSecond))
    }
}
