import XCTest

@testable import Aria

final class LineSelectionTests: XCTestCase {
    private func transcript(_ lines: [(text: String, seconds: UInt64)]) -> SystemTranscript {
        var transcript = SystemTranscript()
        for line in lines {
            var event = Aria_Daemon_V1_SystemTranscriptionEvent()
            event.stage = .segmentTranscribed
            event.text = line.text
            event.offset = .init(seconds: Int64(line.seconds))
            event.paragraphJoin = .starts
            transcript.apply(event, at: Date(timeIntervalSince1970: 1_000))
        }
        return transcript
    }

    func testTheFirstKeyMarksTheNewestLineAndShiftExtendsInOrder() {
        let transcript = transcript([("One.", 1), ("Two.", 2), ("Three.", 3)])
        var selection = LineSelection()

        selection.markNewestOrMove(by: -1, extending: false, in: transcript.lineIDs)
        XCTAssertEqual(selection.text(in: transcript), "[00:00:03] Three.", "the newest, not the one before it")

        selection.markNewestOrMove(by: -1, extending: true, in: transcript.lineIDs)
        XCTAssertEqual(selection.text(in: transcript), "[00:00:02] Two.\n\n[00:00:03] Three.")
    }

    func testNoLineIsMarkedAtRest() {
        let transcript = transcript([("One.", 1), ("Two.", 2)])
        let selection = LineSelection()

        XCTAssertNil(selection.marked(in: transcript.lineIDs), "not the newest line, where a list's selection rests")
        XCTAssertNil(selection.text(in: transcript))
    }

    func testAShiftClickExtendsFromTheAnchorAndAPlainClickMarksOneLine() {
        let transcript = transcript([("One.", 1), ("Two.", 2), ("Three.", 3)])
        let ids = transcript.lineIDs
        var selection = LineSelection()

        selection.select(ids[1], extending: false, in: ids)
        selection.select(ids[2], extending: true, in: ids)
        XCTAssertEqual(selection.marked(in: ids)?.lines, [ids[1], ids[2]])

        selection.select(ids[0], extending: true, in: ids)
        XCTAssertEqual(selection.marked(in: ids)?.lines, [ids[0], ids[1]], "the anchor stays where the run began")
        XCTAssertEqual(selection.marked(in: ids)?.focus, ids[0], "the line the click reached")

        selection.select(ids[2], extending: false, in: ids)
        XCTAssertEqual(selection.marked(in: ids)?.lines, [ids[2]])
    }

    func testTheSelectionReturnsToRestWhenItsLineLeavesTheTranscript() {
        for left in [[2, 3, 4], []] {
            var selection = LineSelection()
            selection.select(1, extending: false, in: [1, 2, 3])

            selection.follow(left)

            XCTAssertTrue(selection.isResting)
        }
    }

    func testASelectionStaysWhileItsLinesDo() {
        var selection = LineSelection()
        selection.select(2, extending: false, in: [1, 2, 3])
        selection.select(3, extending: true, in: [1, 2, 3])
        let marked = selection

        selection.follow([2, 3, 4])

        XCTAssertEqual(selection, marked)
    }

    func testARangeWhoseAnchorWasTrimmedRunsFromTheFirstLine() {
        var selection = LineSelection()
        selection.select(1, extending: false, in: [1, 2, 3])
        selection.select(3, extending: true, in: [1, 2, 3])

        selection.follow([2, 3, 4])

        XCTAssertEqual(selection.marked(in: [2, 3, 4])?.lines, [2, 3])
        XCTAssertEqual(selection.marked(in: [2, 3, 4])?.focus, 3)
    }

    func testAShiftClickWithNothingMarkedRunsFromTheNewestLine() {
        var selection = LineSelection()

        selection.select(2, extending: true, in: [1, 2, 3, 4])

        XCTAssertEqual(selection.marked(in: [1, 2, 3, 4])?.lines, [2, 3, 4])
    }
}
