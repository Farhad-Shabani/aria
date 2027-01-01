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

    private func segment(
        _ text: String, line: UInt32, speakerLabel: String, heardAs heard: Aria_Daemon_V1_ParagraphJoin = .continues,
        joiningLine lineJoin: Aria_Daemon_V1_ParagraphJoin = .continues
    ) -> Aria_Daemon_V1_SystemTranscriptionEvent {
        var segment = event(.segmentTranscribed, text: text, speakerLabel: speakerLabel, joining: heard)
        segment.line = line
        segment.lineJoin = lineJoin
        segment.tentativeSpeaker = true
        return segment
    }

    private func revision(from: UInt32, _ lines: [(String, String)]) -> Aria_Daemon_V1_SystemTranscriptionEvent {
        var revision = event(.linesRevised)
        revision.revisedFrom = from
        revision.revisedLines = lines.map { label, text in
            .with {
                $0.speakerLabel = label
                $0.text = text
            }
        }
        return revision
    }

    func testWaitingTextSetsIntoALineForEachSpeaker() {
        var transcript = SystemTranscript()
        transcript.apply(revision(from: 0, [("Speaker 1", "Hello.")]), at: start)
        for text in ["I think so", "Do you?", "of course"] {
            transcript.apply(segment(text, line: 1, speakerLabel: "Speaker 2"), at: start)
        }
        XCTAssertEqual(transcript.lines.map(\.speakerLabel), ["Speaker 1", ""], "waiting text shows no speaker")
        let held = transcript.lines

        transcript.apply(
            revision(from: 1, [("Speaker 2", "I think so"), ("Speaker 3", "Do you?"), ("Speaker 2", "of course")]),
            at: start)

        XCTAssertEqual(transcript.lines.map(\.text), ["Hello.", "I think so", "Do you?", "of course"])
        XCTAssertEqual(transcript.lines.map(\.speakerLabel), ["Speaker 1", "Speaker 2", "Speaker 3", "Speaker 2"])
        XCTAssertEqual(transcript.lines.first, held.first, "the line before the revision stays as it set")
        XCTAssertEqual(Array(transcript.lineIDs.prefix(2)), held.map(\.id), "a replaced line keeps its id")
    }

    /// This happens when the person deletes what their microphone recorded.
    func testARevisionCanStartAtALineThatHadSet() {
        var transcript = SystemTranscript()
        transcript.apply(
            revision(
                from: 0,
                [
                    ("Speaker 1", "Hello."), ("Your Microphone", "Hi."), ("Speaker 1", "Shall we?"),
                    ("Your Microphone", "Yes."), ("Speaker 2", "Go on."),
                ]), at: start)

        transcript.apply(revision(from: 1, [("Speaker 1", "Shall we?"), ("Speaker 2", "Go on.")]), at: start)

        XCTAssertEqual(transcript.lines.map(\.text), ["Hello.", "Shall we?", "Go on."])
        XCTAssertEqual(transcript.lines.map(\.number), [0, 1, 2])

        transcript.apply(revision(from: 3, [("Speaker 2", "Now."), ("Speaker 1", "Fine.")]), at: start)
        XCTAssertEqual(transcript.lines.map(transcript.startsSpeaker), [true, false, true, false, true])

        transcript.apply(revision(from: 0, []), at: start)
        XCTAssertEqual(transcript.lines, [], "only the microphone had words")
    }

    func testARevisionOfLinesThisFollowerNeverHeldTouchesOnlyTheLinesItHolds() {
        var transcript = SystemTranscript()
        transcript.apply(segment("Late.", line: 5, speakerLabel: "Speaker 1"), at: start)

        transcript.apply(
            revision(from: 3, [("Speaker 2", "Missed."), ("Speaker 2", "Missed too."), ("Speaker 4", "Late.")]),
            at: start)

        XCTAssertEqual(transcript.lines.map(\.text), ["Late."])
        XCTAssertEqual(transcript.lines.map(\.speakerLabel), ["Speaker 4"])
    }

    func testARevisionThatJoinsLinesDropsTheOnesItJoined() {
        var transcript = SystemTranscript()
        transcript.apply(segment("Late.", line: 3, speakerLabel: "Speaker 2"), at: start)
        transcript.apply(segment("Later.", line: 4, speakerLabel: "Speaker 1"), at: start)

        // Line 3 set under the speaker of line 2, so it joined that line.
        transcript.apply(revision(from: 2, [("Speaker 1", "Early. Late."), ("Speaker 1", "Later.")]), at: start)

        XCTAssertEqual(transcript.lines.map(\.text), ["Later."])
        XCTAssertEqual(transcript.lines.map(\.number), [3])
    }

    func testALineAfterARevisionThatJoinsLinesTakesAnIDNoDroppedLineHad() {
        var transcript = SystemTranscript()
        for (number, text) in ["One.", "Two.", "Three."].enumerated() {
            transcript.apply(segment(text, line: UInt32(number), speakerLabel: "Speaker 1"), at: start)
        }
        let dropped = transcript.lineIDs.dropFirst()

        transcript.apply(revision(from: 0, [("Speaker 1", "One. Two. Three.")]), at: start)
        transcript.apply(segment("Four.", line: 1, speakerLabel: "Speaker 2"), at: start)

        XCTAssertFalse(dropped.contains(transcript.lineIDs[1]), "a selection on a dropped line stays off it")
    }

    func testAMergeLeavesNumberedLinesAsTheySet() {
        var transcript = SystemTranscript()
        transcript.apply(revision(from: 0, [("Speaker 3", "Hello.")]), at: start)

        transcript.apply(event(.speakerMerged, speakerLabel: "Speaker 1", mergedFrom: "Speaker 3"), at: start)

        XCTAssertEqual(transcript.lines.map(\.speakerLabel), ["Speaker 3"])
    }

    func testANumberedSegmentTakesAMarkBackAsItsLineDid() {
        var transcript = SystemTranscript()
        transcript.apply(segment("The report came in late.", line: 0, speakerLabel: "Speaker 1"), at: start)
        // A new guess starts a printed paragraph, but the line goes on.
        transcript.apply(
            segment(
                "when it ended.", line: 0, speakerLabel: "Speaker 2", heardAs: .starts,
                joiningLine: .takesBackClosingMark), at: start)
        transcript.apply(
            segment(
                "Next", line: 0, speakerLabel: "Speaker 2", heardAs: .takesBackClosingMark, joiningLine: .continues),
            at: start)

        XCTAssertEqual(transcript.lines.map(\.text), ["The report came in late when it ended. Next"])
    }

    func testASegmentOpensALineWhereTheDaemonNumbersANewOne() {
        var transcript = SystemTranscript()
        transcript.apply(segment("One", line: 0, speakerLabel: "Speaker 1"), at: start)
        transcript.apply(segment("two.", line: 0, speakerLabel: "Speaker 1"), at: start)
        transcript.apply(segment("Three.", line: 1, speakerLabel: "Speaker 1"), at: start)

        XCTAssertEqual(transcript.lines.map(\.text), ["One two.", "Three."])
    }

    func testSegmentsBecomeLinesAndCopyAsTheFileWritesThem() {
        var transcript = SystemTranscript()
        transcript.apply(event(.segmentTranscribed, text: " Morning. ", speakerLabel: "Speaker 1", at: 3), at: start)
        transcript.apply(event(.segmentTranscribed, text: "   ", at: 4), at: start)
        transcript.apply(event(.segmentTranscribed, text: "Hi.", at: 3725), at: start)

        XCTAssertEqual(transcript.text, "[00:00:03] Speaker 1: Morning.\n\n[01:02:05] Hi.")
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
        transcript.apply(event(.segmentTranscribed, text: "The report came in late."), at: start)
        transcript.apply(
            event(.segmentTranscribed, text: "when the review ended.", joining: .takesBackClosingMark),
            at: start)
        transcript.apply(event(.segmentTranscribed, text: "Next."), at: start)

        XCTAssertEqual(transcript.lines.map(\.text), ["The report came in late when the review ended.", "Next."])

        var persian = SystemTranscript()
        persian.apply(event(.segmentTranscribed, text: "خوبی؟"), at: start)
        persian.apply(event(.segmentTranscribed, text: "امروز؟", joining: .takesBackClosingMark), at: start)

        XCTAssertEqual(persian.lines.map(\.text), ["خوبی امروز؟"])
    }

    func testASegmentAfterTheStreamWentDownOpensALine() {
        var transcript = SystemTranscript()
        transcript.apply(event(.segmentTranscribed, text: "One.", speakerLabel: "Speaker 1"), at: start)
        transcript.markStreamDown()
        // Its paragraph started while the stream was down.
        let segments: [(String, Aria_Daemon_V1_ParagraphJoin)] = [
            ("missed start", .takesBackClosingMark), ("goes on", .continues),
        ]
        for (text, join) in segments {
            transcript.apply(
                event(.segmentTranscribed, text: text, speakerLabel: "Speaker 2", joining: join), at: start)
        }

        XCTAssertEqual(transcript.lines.map(\.text), ["One.", "missed start goes on"])
        XCTAssertEqual(transcript.lines.map(\.speakerLabel), ["Speaker 1", "Speaker 2"])
    }

    func testANumberedSegmentAfterTheStreamWentDownOpensALine() {
        var transcript = SystemTranscript()
        transcript.apply(segment("We should ship", line: 7, speakerLabel: "Speaker 1"), at: start)
        transcript.markStreamDown()
        // "it on Monday" went to line 7 while the stream was down.
        transcript.apply(segment("and tell sales", line: 7, speakerLabel: "Speaker 1"), at: start)

        XCTAssertEqual(transcript.lines.map(\.text), ["We should ship", "and tell sales"])
    }

    func testASegmentAfterARevisionJoinsItsLineThoughTheStreamWentDown() {
        var transcript = SystemTranscript()
        transcript.apply(segment("We should ship", line: 7, speakerLabel: "Speaker 1"), at: start)
        transcript.markStreamDown()
        // The revision brings line 7 whole, with what the stream missed.
        transcript.apply(revision(from: 7, [("Speaker 1", "We should ship it on Monday")]), at: start)

        transcript.apply(segment("and tell sales", line: 7, speakerLabel: "Speaker 1"), at: start)

        XCTAssertEqual(transcript.lines.map(\.text), ["We should ship it on Monday and tell sales"])
    }

    func testReconnectingAfterTheOnlyLineWasErasedClearsWhatCopyTakes() {
        var transcript = SystemTranscript()
        transcript.apply(segment("Private.", line: 0, speakerLabel: "You"), at: start)
        transcript.markStreamDown()
        transcript.apply(revision(from: 0, []), at: start)
        XCTAssertTrue(transcript.text.isEmpty)

        transcript.apply(segment("Next.", line: 0, speakerLabel: "Speaker 1"), at: start)
        XCTAssertEqual(transcript.text, "[00:00:00] Next.")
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
