import XCTest

@testable import Aria

final class SystemTranscriptTests: XCTestCase {
    private func event(
        _ stage: Aria_Daemon_V1_SystemTranscriptionStage, text: String = "", speakerLabel: String = "",
        at offset: UInt64 = 0, mergedFrom: String = "", joining join: Aria_Daemon_V1_ParagraphJoin = .starts
    ) -> Aria_Daemon_V1_SystemTranscriptionEvent {
        var event = Aria_Daemon_V1_SystemTranscriptionEvent()
        event.stage = stage
        event.text = text
        event.speakerLabel = speakerLabel
        event.offset = .init(seconds: Int64(offset))
        event.mergedFromLabel = mergedFrom
        event.paragraphJoin = join
        return event
    }

    private let start = Date(timeIntervalSince1970: 1_000)

    func testSegmentsBecomeLinesAndCopyAsTheFileWritesThem() {
        var transcript = SystemTranscript()
        transcript.apply(event(.segmentTranscribed, text: " Morning. ", speakerLabel: "Speaker 1", at: 3), at: start)
        transcript.apply(event(.segmentTranscribed, text: "   ", at: 4), at: start)
        transcript.apply(event(.segmentTranscribed, text: "Hi.", at: 3725), at: start)

        XCTAssertEqual(transcript.text, "[00:00:03] Speaker 1: Morning.\n\n[01:02:05] Hi.")
        XCTAssertEqual(transcript.offsetSeconds, 3725)
    }

    func testASegmentJoinsTheLineUntilOneStartsAParagraph() {
        var transcript = SystemTranscript()
        transcript.apply(event(.segmentTranscribed, text: "One"), at: start)
        transcript.apply(event(.segmentTranscribed, text: "two.", joining: .continues), at: start)
        transcript.apply(event(.segmentTranscribed, text: "Three."), at: start)

        XCTAssertEqual(transcript.lines.map(\.text), ["One two.", "Three."])
    }

    func testAMarkedSegmentJoinsTheLineOverAPauseAndASpeakerChange() {
        var transcript = SystemTranscript()
        transcript.apply(event(.segmentTranscribed, text: "One", speakerLabel: "Speaker 1"), at: start)
        transcript.apply(
            event(.segmentTranscribed, text: "two.", speakerLabel: "Speaker 2", joining: .continues),
            at: start.addingTimeInterval(SystemTranscript.paragraphGap))

        XCTAssertEqual(transcript.lines.map(\.text), ["One two."])
    }

    func testASegmentThatGoesOnPastAClosingMarkTakesItBackFromItsOwnLine() {
        var transcript = SystemTranscript()
        transcript.apply(event(.segmentTranscribed, text: "Taken from the series Friends."), at: start)
        transcript.apply(
            event(.segmentTranscribed, text: "when Joey committed.", joining: .continuesPastClosingMark),
            at: start)
        transcript.apply(event(.segmentTranscribed, text: "Next."), at: start)

        XCTAssertEqual(transcript.lines.map(\.text), ["Taken from the series Friends when Joey committed.", "Next."])
    }

    func testASegmentAfterTheStreamWentDownOpensALine() {
        var transcript = SystemTranscript()
        transcript.apply(event(.segmentTranscribed, text: "One.", speakerLabel: "Speaker 1"), at: start)
        transcript.markStreamDown()
        // Its paragraph started while the stream was down.
        let segments: [(String, Aria_Daemon_V1_ParagraphJoin)] = [
            ("missed start", .continuesPastClosingMark), ("goes on", .continues),
        ]
        for (text, join) in segments {
            transcript.apply(
                event(.segmentTranscribed, text: text, speakerLabel: "Speaker 2", joining: join), at: start)
        }

        XCTAssertEqual(transcript.lines.map(\.text), ["One.", "missed start goes on"])
        XCTAssertEqual(transcript.lines.map(\.speakerLabel), ["Speaker 1", "Speaker 2"])
    }

    func testAFollowerThatJoinsMidParagraphStillOpensALine() {
        var transcript = SystemTranscript()
        transcript.apply(event(.segmentTranscribed, text: "late words", joining: .continues), at: start)

        XCTAssertEqual(transcript.lines.map(\.text), ["late words"])
    }

    func testAMergedSpeakerRelabelsEarlierLines() {
        var transcript = SystemTranscript()
        transcript.apply(event(.segmentTranscribed, text: "One.", speakerLabel: "Speaker 2"), at: start)
        transcript.apply(event(.segmentTranscribed, text: "Two.", speakerLabel: "Speaker 1"), at: start)

        transcript.apply(event(.speakerMerged, speakerLabel: "Speaker 1", mergedFrom: "Speaker 2"), at: start)

        XCTAssertEqual(transcript.lines.map(\.speakerLabel), ["Speaker 1", "Speaker 1"])
    }

    func testANewSessionStartsAnEmptyTranscript() {
        var transcript = SystemTranscript()
        transcript.apply(event(.segmentTranscribed, text: "Old.", at: 90), at: start)

        transcript.apply(event(.started), at: start)

        XCTAssertEqual(transcript, SystemTranscript())
    }

    func testADaemonWithoutParagraphMarksStillSplitsOnASpeakerChange() {
        var transcript = SystemTranscript()
        for (text, label) in [("One", "Speaker 1"), ("two.", "Speaker 1"), ("Three.", "Speaker 2")] {
            transcript.apply(
                event(.segmentTranscribed, text: text, speakerLabel: label, joining: .unspecified), at: start)
        }

        XCTAssertEqual(transcript.lines.map(\.text), ["One two.", "Three."])
    }

    func testADaemonWithoutParagraphMarksStillSplitsAfterAPause() {
        var transcript = SystemTranscript()
        for (text, seconds) in [("One", 0), ("two.", 2), ("Three.", 2 + SystemTranscript.paragraphGap)] {
            transcript.apply(
                event(.segmentTranscribed, text: text, speakerLabel: "Speaker 1", joining: .unspecified),
                at: start.addingTimeInterval(seconds))
        }

        XCTAssertEqual(transcript.lines.map(\.text), ["One two.", "Three."])
    }

    func testOnlyTheNewestLinesAreKept() {
        var transcript = SystemTranscript()
        for index in 0...SystemTranscript.lineLimit {
            transcript.apply(event(.segmentTranscribed, text: "Line \(index).", at: UInt64(index)), at: start)
        }

        XCTAssertEqual(transcript.lines.count, SystemTranscript.lineLimit)
        XCTAssertEqual(transcript.lines.first?.text, "Line 1.")
    }

    func testTheShortStampShowsHoursOnlyFromAnHourOn() {
        XCTAssertEqual(SystemTranscript.shortStamp(0), "0:00")
        XCTAssertEqual(SystemTranscript.shortStamp(59), "0:59")
        XCTAssertEqual(SystemTranscript.shortStamp(754), "12:34")
        XCTAssertEqual(SystemTranscript.shortStamp(3600), "1:00:00")
    }

    func testASpeakerStartsOnlyWhereTheLabelChanges() {
        var transcript = SystemTranscript()
        for label in ["Speaker 1", "Speaker 1", "Speaker 2", "", "Speaker 2"] {
            transcript.apply(event(.segmentTranscribed, text: "Line.", speakerLabel: label), at: start)
        }

        XCTAssertEqual(transcript.lines.map(transcript.startsSpeaker), [true, false, true, false, true])
    }

    func testASpeakerStillStartsWhereTheLabelChangesOnceOlderLinesLeft() {
        var transcript = SystemTranscript()
        for index in 0..<SystemTranscript.lineLimit + 3 {
            let label = index < SystemTranscript.lineLimit + 1 ? "Speaker 1" : "Speaker 2"
            transcript.apply(event(.segmentTranscribed, text: "Line.", speakerLabel: label), at: start)
        }

        XCTAssertEqual(transcript.lines.suffix(3).map(transcript.startsSpeaker), [false, true, false])
        XCTAssertEqual(transcript.lines.first.map(transcript.startsSpeaker), true)
    }
}
