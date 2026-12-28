import XCTest

@testable import Aria

@MainActor
final class TranscriptReaderTests: XCTestCase {
    private func transcript(
        _ name: String = "Speaker 1", source: SessionTranscript.Speaker.NameSource = .number,
        pass: SessionTranscript.FinalPass = .done, text: String = "Morning.", isFileChanged: Bool = false,
        speaker: Int = 3
    ) -> SessionTranscript {
        SessionTranscript(
            startedAt: .now, duration: 5,
            lines: [
                .init(id: 1, start: 0, text: text, speakerID: speaker),
                .init(id: 2, start: 2, text: "Morning.", speakerID: speaker, isRepeat: true),
            ],
            speakers: [.init(id: speaker, name: name, heardLabel: "Speaker 1", source: source)],
            isFileChanged: isFileChanged,
            finalPass: pass)
    }

    func testItReadsAgainWhenItsSessionChangesAndHidesWhatOnlyRepeats() async {
        var reads: [String] = []
        let reader = TranscriptReader(
            effects: .init(
                read: { [self] session in
                    reads.append(session)
                    return reads.count == 1 ? transcript(pass: .waiting) : transcript(text: "Good morning.")
                }, rename: { _, _, _ in throw DaemonFailure.other }, announce: { _ in }))
        reader.transcriptChanged(of: "call")
        reader.open("call")
        await settled { reader.transcript != nil }
        reader.transcriptChanged(of: "other")
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(reads, ["call"])

        reader.transcriptChanged(of: "call")
        await settled { reader.transcript?.finalPass == .done }
        XCTAssertEqual(reads.count, 2)
        XCTAssertEqual(reader.transcript?.lines.map(\.text), ["Good morning."])
    }

    func testAnEditedFileShowsItsOwnTextAndSaysWhyNamesAreOff() async {
        let reader = TranscriptReader(
            effects: .init(
                read: { [self] in transcript(pass: $0 == "failed" ? .failed : .done, isFileChanged: $0 == "edited") },
                rename: { _, _, _ in throw DaemonFailure.other }, announce: { _ in }))
        for (session, showsLines, caveat) in [
            ("call", true, nil),
            ("edited", false, "This file was edited outside Aria, so you can’t name speakers here."),
            ("failed", true, "Aria couldn’t improve this transcript, so these are the live words."),
        ] {
            reader.open(session)
            await settled { reader.transcript != nil }
            XCTAssertEqual(reader.lines(over: "Good morning.") != nil, showsLines, session)
            XCTAssertNotNil(reader.lines(over: ""), "without history there is no other text")
            XCTAssertEqual(reader.caveat, caveat)
        }
    }

    func testANameBeingTypedLeavesOnceTheFileIsEditedOutsideAria() async throws {
        var isEdited = false
        var said: [String] = []
        let reader = TranscriptReader(
            effects: .init(
                read: { [self] _ in transcript(isFileChanged: isEdited) },
                rename: { _, _, _ in throw DaemonFailure.refused(.invalidRequest) },
                announce: { said.append($0) }))
        reader.open("call")
        await settled { reader.transcript != nil }
        let shown = try XCTUnwrap(reader.transcript)
        reader.startNaming(shown.speakers[0], on: shown.lines[0])
        reader.naming?.name = "Maya"

        isEdited = true
        reader.submitName()
        await settled { reader.transcript?.isFileChanged == true }
        XCTAssertNil(reader.naming, "its field is gone, so the keys must work again")
        XCTAssertNil(reader.error, "the caveat already says why")
        XCTAssertNotNil(reader.caveat)
        XCTAssertEqual(said, [], "trying again can't help")
    }

    func testANameForASpeakerTheFinalPassReplacedSaysItWasNotSaved() async throws {
        var speaker: Int = 3
        let reader = TranscriptReader(
            effects: .init(
                read: { [self] _ in transcript(speaker: speaker) },
                rename: { _, _, _ in throw DaemonFailure.refused(.invalidRequest) }, announce: { _ in }))
        reader.open("call")
        await settled { reader.transcript != nil }
        let shown = try XCTUnwrap(reader.transcript)
        reader.startNaming(shown.speakers[0], on: shown.lines[0])
        reader.naming?.name = "Maya"

        speaker = 4
        reader.submitName()
        await settled { reader.transcript?.speakers.first?.id == 4 }
        XCTAssertNil(reader.naming)
        XCTAssertEqual(reader.error, "Aria couldn’t save this name. Try again.")
        for _ in 0..<10 { try await Task.sleep(for: .milliseconds(2)) }
        XCTAssertNotNil(reader.error, "someone has to see it first")
        reader.transcriptChanged(of: "call")
        XCTAssertNil(reader.error)
    }

    func testAChangeReadBeforeANamesAnswerIsNotLost() async throws {
        var current = transcript()
        var answer: CheckedContinuation<Void, Never>?
        let reader = TranscriptReader(
            effects: .init(
                read: { _ in current },
                rename: { [self] _, _, name in
                    await withCheckedContinuation { answer = $0 }
                    return transcript(name, source: .person)
                }, announce: { _ in }))
        reader.open("call")
        await settled { reader.transcript != nil }
        let shown = try XCTUnwrap(reader.transcript)
        reader.startNaming(shown.speakers[0], on: shown.lines[0])
        reader.naming?.name = "Maya"
        reader.submitName()
        await settled { answer != nil }

        current = transcript("Maya", source: .person, text: "Good morning.")
        reader.transcriptChanged(of: "call")
        await settled { reader.transcript == current.withoutRepeats }
        answer?.resume()
        await settled { reader.naming == nil }
        await settled { reader.transcript == current.withoutRepeats }
        XCTAssertEqual(reader.transcript?.lines.map(\.text), ["Good morning."])
    }

    func testAReaderThatIsGoneWaitsForNoName() async throws {
        var reader: TranscriptReader? = TranscriptReader(
            effects: .init(
                read: { [self] _ in transcript() },
                rename: { [self] _, _, _ in
                    try await Task.sleep(for: .seconds(60))
                    return transcript()
                }, announce: { _ in }))
        reader?.open("call")
        await settled { reader?.transcript != nil }
        let shown = try XCTUnwrap(reader?.transcript)
        reader?.startNaming(shown.speakers[0], on: shown.lines[0])
        reader?.naming?.name = "Maya"
        reader?.submitName()
        try await Task.sleep(for: .milliseconds(20))
        weak let gone = reader
        reader = nil
        XCTAssertNil(gone)
    }

    func testAReadThatFailsIsTriedAgainAndADeletedTranscriptLeaves() async {
        var answers: [Result<SessionTranscript, Error>] = [
            .success(transcript(pass: .waiting)), .failure(DaemonFailure.timeout),
            .success(transcript(text: "Good morning.")),
            .failure(DaemonFailure.refused(.unsavedTranscriptMissing)),
        ]
        let reader = TranscriptReader(
            effects: .init(
                read: { _ in try answers.removeFirst().get() },
                rename: { _, _, _ in throw DaemonFailure.other }, announce: { _ in }, sleep: { _ in }))
        reader.open("call")
        await settled { reader.transcript != nil }
        reader.transcriptChanged(of: "call")
        await settled { reader.transcript?.finalPass == .done }
        XCTAssertEqual(reader.transcript?.lines.map(\.text), ["Good morning."])

        reader.transcriptChanged(of: "call")
        await settled { reader.transcript == nil }
        XCTAssertNil(reader.transcript)
    }

    func testANameIsSavedOnceAndAFailureKeepsWhatWasTyped() async throws {
        var names: [String] = []
        var refuses = true
        var current = transcript()
        let reader = TranscriptReader(
            effects: .init(
                read: { _ in current },
                rename: { [self] _, speaker, name in
                    names.append(name)
                    if refuses { throw DaemonFailure.refused(.busy) }
                    current = transcript(name, source: .person)
                    return current
                }, announce: { _ in }))
        reader.open("call")
        await settled { reader.transcript != nil }
        let shown = try XCTUnwrap(reader.transcript)
        reader.startNaming(shown.speakers[0], on: shown.lines[0])
        XCTAssertEqual(reader.naming?.name, "", "a number is no name to edit")
        reader.naming?.name = " Maya\n"

        reader.submitName()
        await settled { reader.error != nil }
        XCTAssertEqual(reader.naming?.name, " Maya\n")

        refuses = false
        reader.submitName()
        reader.submitName()
        await settled { reader.naming == nil }
        XCTAssertEqual(names, ["Maya", "Maya"], "Return and leaving the field both submit")
        XCTAssertEqual(reader.transcript?.speakers.first?.name, "Maya")
        XCTAssertNil(reader.error)
    }
}
