import AppKit
import XCTest

@testable import Aria

final class GhostStateTests: XCTestCase {
    private func snapshot(text: String = "", typed: UInt32 = 0, placed: Bool = true) -> Aria_Daemon_V1_GhostSnapshot {
        var snapshot = Aria_Daemon_V1_GhostSnapshot()
        snapshot.text = text
        snapshot.typedScalars = typed
        if placed {
            snapshot.placement.caret.height = 16
        }
        return snapshot
    }

    private func enabled(showing first: Aria_Daemon_V1_GhostSnapshot? = nil) -> GhostState {
        var state = GhostState()
        state.setEnabled(true)
        if let first {
            state.apply(first, now: 0)
        }
        return state
    }

    func testPlacedWordsShowUntilTheyLand() {
        var state = enabled()
        state.apply(snapshot(text: "turn lift"), now: 0)
        XCTAssertTrue(state.isVisible(now: 0))
        XCTAssertEqual(state.text, "turn lift")
        state.apply(snapshot(), now: 1)
        XCTAssertFalse(state.isVisible(now: 1))
    }

    func testWordsWithoutACaretShowNothing() {
        var state = enabled()
        state.apply(snapshot(text: "turn lift", placed: false), now: 0)
        XCTAssertFalse(state.isVisible(now: 0))
    }

    func testTurningItOffClearsAndKeepsItHidden() {
        var state = enabled()
        state.apply(snapshot(text: "words"), now: 0)
        state.setEnabled(false)
        XCTAssertFalse(state.isVisible(now: 0))
        state.apply(snapshot(text: "words"), now: 1)
        XCTAssertFalse(state.isVisible(now: 1))
    }

    func testAGhostLeftAloneExpires() {
        var state = enabled()
        state.apply(snapshot(text: "words"), now: 0)
        state.expire(now: GhostState.expiry - 0.1)
        XCTAssertTrue(state.isVisible(now: GhostState.expiry - 0.1))
        state.expire(now: GhostState.expiry)
        XCTAssertFalse(state.isVisible(now: GhostState.expiry))
        XCTAssertNil(state.remainingExpiry(now: GhostState.expiry))
    }

    func testRemainingExpiryTracksTimeUntilExpiry() {
        var state = enabled()
        state.apply(snapshot(text: "words"), now: 10)
        XCTAssertEqual(state.remainingExpiry(now: 12) ?? -1, GhostState.expiry - 2, accuracy: 0.001)
        XCTAssertEqual(state.remainingExpiry(now: 20) ?? -1, 0, accuracy: 0.001)
    }

    private func assertRuns(
        _ state: GhostState,
        now: TimeInterval,
        _ expected: [(text: String, ink: Double)],
        file: StaticString = #filePath,
        line: UInt = #line
    ) {
        let runs = state.inkRuns(now: now)
        XCTAssertEqual(runs.map(\.text), expected.map(\.text), file: file, line: line)
        for (run, want) in zip(runs, expected) {
            XCTAssertEqual(run.ink, want.ink, accuracy: 0.001, file: file, line: line)
        }
    }

    func testUntypedWordsDrawInOneFullRun() {
        var state = enabled()
        state.apply(snapshot(text: "turn lift"), now: 0)
        assertRuns(state, now: GhostState.appearDuration, [("turn lift", 1)])
    }

    func testTypedLettersDrawClearAndTheRestInFull() {
        var state = enabled()
        state.reducesMotion = true
        state.apply(snapshot(text: "hello world"), now: 0)
        state.apply(snapshot(text: "hello world", typed: 5), now: 1)
        assertRuns(state, now: 1, [("hello", 0), (" world", 1)])
        XCTAssertTrue(state.isVisible(now: 1))

        state.apply(snapshot(text: "hello world", typed: 11), now: 2)
        XCTAssertFalse(state.isVisible(now: 2))
    }

    func testATypedLetterFadesOutAfterPosting() {
        var state = enabled(showing: snapshot(text: "hello"))
        state.apply(snapshot(text: "hello", typed: 2), now: 1)
        assertRuns(state, now: 1, [("hello", 1)])
        assertRuns(state, now: 1 + GhostState.solidifyDuration / 2, [("he", 0.5), ("llo", 1)])
        assertRuns(state, now: 1 + GhostState.solidifyDuration, [("he", 0), ("llo", 1)])
        XCTAssertTrue(state.isFading(now: 1.01))
        XCTAssertFalse(state.isFading(now: 1.2))
    }

    func testTypedLettersFadeOutWhileTheRestStillAppears() {
        var state = enabled()
        state.apply(snapshot(text: "hello"), now: 0)
        let typedAt = GhostState.appearDuration / 2
        state.apply(snapshot(text: "hello", typed: 2), now: typedAt)
        let now = typedAt + GhostState.solidifyDuration / 2
        assertRuns(state, now: now, [("he", 0.25), ("llo", now / GhostState.appearDuration)])
    }

    func testAnOlderFadeInCannotBringBackAPostedLetter() {
        var state = enabled(showing: snapshot(text: "hello"))
        state.apply(snapshot(text: "hello", typed: 1), now: 0.01)
        let now = 0.1
        state.apply(snapshot(text: "hello", typed: 1), now: now)
        let runs = state.inkRuns(now: now)
        XCTAssertEqual(runs.map(\.text), ["h", "ello"])
        for (run, ink) in zip(runs, [0, now / GhostState.appearDuration]) {
            XCTAssertEqual(run.ink, ink, accuracy: 0.001)
        }
    }

    func testOnlyNewWordsFadeIn() {
        var state = enabled()
        state.apply(snapshot(text: "hello"), now: 0)
        state.apply(snapshot(text: "hello world"), now: 1)
        assertRuns(state, now: 1, [("hello", 1), (" world", 0)])
        assertRuns(state, now: 1 + GhostState.appearDuration / 2, [("hello", 1), (" world", 0.5)])
        assertRuns(state, now: 1 + GhostState.appearDuration, [("hello world", 1)])
    }

    func testLettersKeepTheirInkWhenTheGhostMovesToTheCaret() {
        var state = enabled()
        state.apply(snapshot(text: "hello world"), now: 0)
        var moved = snapshot(text: "lo world again")
        moved.placement.caret.x = 40
        state.apply(moved, now: 1)
        assertRuns(state, now: 1, [("lo world", 1), (" again", 0)])
    }

    func testReduceMotionChangesInkAtOnce() {
        var state = enabled()
        state.reducesMotion = true
        state.apply(snapshot(text: "hello"), now: 0)
        state.apply(snapshot(text: "hello", typed: 2), now: 1)
        state.apply(snapshot(text: "hello world", typed: 2), now: 1)
        assertRuns(state, now: 1, [("he", 0), ("llo world", 1)])
        XCTAssertFalse(state.isFading(now: 1))
    }

    func testTurningOnReduceMotionFinishesBothFadesWithoutAnotherSnapshot() {
        var state = enabled(showing: snapshot(text: "hello"))
        state.apply(snapshot(text: "hello world", typed: 5), now: 1)
        let now = 1 + GhostState.solidifyDuration / 2
        XCTAssertTrue(state.isFading(now: now))

        state.reducesMotion = true
        let runs = state.inkRuns(now: now)
        XCTAssertEqual(runs.map(\.text), ["hello", " world"])
        for (run, ink) in zip(runs, [0.0, 1.0]) {
            XCTAssertEqual(run.ink, ink, accuracy: 0.001)
        }
        XCTAssertFalse(state.isFading(now: now))

        state.reducesMotion = false
        XCTAssertFalse(state.isFading(now: now))
    }

    func testALongGhostKeepsItsStartWhereItIsPlaced() {
        var state = enabled()
        state.apply(snapshot(text: "a" + String(repeating: "b", count: 3000)), now: 0)
        XCTAssertEqual(state.text.unicodeScalars.count, 2048)
        XCTAssertTrue(state.text.hasPrefix("ab"))
    }

    func testTypedResetAtSamePlacementDoesNotHideUntypedWords() {
        var state = enabled()
        state.apply(snapshot(text: "hello world"), now: 0)
        state.apply(snapshot(text: "hello world", typed: 5), now: 1)
        state.apply(snapshot(text: " world more", typed: 0), now: 1.02)
        assertRuns(state, now: 1.02, [(" world", 1), (" more", 0)])
        assertRuns(state, now: 1.2, [(" world more", 1)])
    }

    func testPrefixMismatchAtSamePlacementDoesNotShowTypedWords() {
        var state = enabled()
        state.apply(snapshot(text: "hi"), now: 0)
        state.apply(snapshot(text: "hello world", typed: 5), now: 0.02)
        assertRuns(state, now: 0.02, [("hello world", 0)])
        assertRuns(state, now: 0.02 + GhostState.appearDuration / 2, [("hello", 0), (" world", 0.5)])
        assertRuns(state, now: 0.2, [("hello", 0), (" world", 1)])
    }

    func testFullyTypedGhostHidesOnceSolidifyFinishes() {
        var state = enabled()
        state.apply(snapshot(text: "hello"), now: 0)
        state.apply(snapshot(text: "hello", typed: 5), now: 1)
        XCTAssertTrue(state.isVisible(now: 1))
        XCTAssertTrue(state.isVisible(now: 1 + GhostState.solidifyDuration / 2))
        XCTAssertFalse(state.isVisible(now: 1 + GhostState.solidifyDuration))
    }

    func testEnablingReduceMotionMidFadeClearsActiveFades() {
        var state = enabled()
        state.apply(snapshot(text: "hello"), now: 0)
        state.apply(snapshot(text: "hello", typed: 2), now: 0.02)
        XCTAssertTrue(state.isFading(now: 0.02))

        state.reducesMotion = true
        state.apply(snapshot(text: "hello", typed: 5), now: 0.03)
        XCTAssertFalse(state.isFading(now: 0.03))
        XCTAssertFalse(state.isVisible(now: 0.03))
    }

    func testMultiScalarGraphemeIsNeverSplitAcrossInkRuns() {
        var state = enabled()
        state.apply(snapshot(text: "👍"), now: 0)
        state.apply(snapshot(text: "👍🏽"), now: 1)
        assertRuns(state, now: 1, [("👍🏽", 0)])

        state.apply(snapshot(text: "🇺🇸"), now: 2)
        var moved = snapshot(text: "🇸🇪")
        moved.placement.caret.x = 40
        state.apply(moved, now: 3)
        assertRuns(state, now: 3, [("🇸🇪", 0)])
    }

    func testARecordingKeepsTheDirectionOfItsFirstLetter() {
        var state = enabled(showing: snapshot(text: " 20"))
        XCTAssertFalse(state.isRightToLeft)
        state.apply(snapshot(text: " 20 سلام"), now: 1)
        XCTAssertTrue(state.isRightToLeft)
        state.apply(snapshot(text: "iPhone جدید"), now: 2)
        XCTAssertTrue(state.isRightToLeft)
        var inEnglishLine = snapshot(text: "جدید")
        inEnglishLine.placement.lineStart = .left
        state.apply(inEnglishLine, now: 2)
        XCTAssertFalse(state.isRightToLeft)
        var next = snapshot(text: "hello سلام")
        next.recordingID = 2
        state.apply(next, now: 3)
        XCTAssertFalse(state.isRightToLeft)
        next.placement.lineStart = .right
        state.apply(next, now: 4)
        XCTAssertTrue(state.isRightToLeft)
    }

    func testPersianDigitsPunctuationAndMarksWaitForALetterToSetDirection() {
        for prefix in ["۱۲", "،", "\u{064E}"] {
            var state = enabled(showing: snapshot(text: prefix))
            XCTAssertFalse(state.isRightToLeft)
            state.apply(snapshot(text: "\(prefix) hello"), now: 1)
            XCTAssertFalse(state.isRightToLeft)
            state.apply(snapshot(text: "سلام"), now: 2)
            XCTAssertFalse(state.isRightToLeft)
        }
        var state = enabled(showing: snapshot(text: "۱۲،"))
        state.apply(snapshot(text: "۱۲، سلام"), now: 1)
        XCTAssertTrue(state.isRightToLeft)
    }

    func testSwitchingAppsDuringAFadeKeepsTheOriginalPreviewStyle() {
        var state = enabled()
        var words = snapshot(text: "a")
        state.apply(words, now: 0, inNotes: true)
        words.text = "a word"
        state.apply(words, now: 0.02, inNotes: false)
        XCTAssertTrue(state.isFading(now: 0.03))
        XCTAssertTrue(state.isNotes)

        words.recordingID += 1
        state.apply(words, now: 1, inNotes: false)
        XCTAssertFalse(state.isNotes)
    }

    private struct Line {
        var state = GhostState()
        var next = Aria_Daemon_V1_GhostSnapshot()
        let style: GhostText
        let width: CGFloat

        init() throws {
            let font = NSFont.systemFont(ofSize: 14)
            next.placement.field.width = 1000
            next.placement.field.height = 200
            next.placement.caret.height = 17
            next.placement.fontName = font.fontName
            next.placement.fontSize = font.pointSize
            next.text = " word more"
            style = try XCTUnwrap(
                GhostText(
                    placement: next.placement,
                    screens: [CGRect(x: 0, y: 0, width: 1200, height: 900)],
                    isNotes: false
                ))
            width = NSAttributedString(string: " word", attributes: [.font: font]).size().width
            state.setEnabled(true)
            state.apply(next, now: 0)
        }

        mutating func advance(
            _ times: Int = 1, byError error: CGFloat,
            change: (inout Aria_Daemon_V1_GhostSnapshot) -> Void = { _ in }
        ) {
            for _ in 0..<times {
                next.typedScalars = 5
                state.apply(next, now: 0, measuringWith: style.advance)
                next.placement.caret.x += width + error
                next.typedScalars = 0
                change(&next)
                state.apply(next, now: 0, measuringWith: style.advance)
            }
        }

        var drawnWidth: CGFloat {
            style.attributedString(for: [.init(text: " word", ink: 1)], tracking: state.tracking).size().width
        }
    }

    func testRepeatedDriftCorrectsPreviewWidthOnlyAfterFreshCaretReads() throws {
        for error: CGFloat in [3, -2] {
            var line = try Line()
            line.advance(4, byError: error)
            for _ in 0..<8 { line.state.apply(line.next, now: 0, measuringWith: line.style.advance) }
            XCTAssertEqual(line.drawnWidth, line.width, accuracy: 0.01)
            line.advance(byError: error)
            XCTAssertEqual(line.drawnWidth, line.width + error, accuracy: 0.1)
            line.advance(byError: error)
            XCTAssertEqual(line.drawnWidth, line.width + error, accuracy: 0.1)
        }
    }

    func testRoundingNoiseOrChangingDirectionDoesNotStretchThePreview() throws {
        var line = try Line()
        for error: CGFloat in [90, 2, 2, 2, 2, -2, -2, 0.5, 0.5, 0.5, 0.5, 0.5] {
            line.advance(byError: error)
            XCTAssertEqual(line.drawnWidth, line.width, accuracy: 0.01)
        }
    }

    func testRoundingPreservesLearnedSpacingUntilDriftReverses() throws {
        var line = try Line()
        line.advance(5, byError: 1.2)
        line.advance(byError: 0.4)
        XCTAssertEqual(line.drawnWidth, line.width + 1.2, accuracy: 0.1)
        line.advance(byError: -2)
        XCTAssertEqual(line.drawnWidth, line.width, accuracy: 0.01)
    }

    func testSpacingRelearnsSmallerDriftInTheSameDirection() throws {
        var line = try Line()
        line.advance(5, byError: 3)
        XCTAssertEqual(line.drawnWidth, line.width + 3, accuracy: 0.1)
        line.advance(4, byError: 0.6)
        XCTAssertEqual(line.drawnWidth, line.width, accuracy: 0.1)
        line.advance(byError: 0.6)
        XCTAssertEqual(line.drawnWidth, line.width + 0.6, accuracy: 0.1)
    }

    func testSpacingDoesNotCrossLinesStylesFieldsOrRecordings() throws {
        var line = try Line()
        line.advance(5, byError: 3)
        let changes: [(inout Aria_Daemon_V1_GhostSnapshot) -> Void] = [
            { $0.placement.caret.y += 17 },
            { $0.placement.fontSize += 1 },
            { $0.placement.field.y += 1 },
            { $0.placement.caret.x -= 60 },
            { $0.recordingID += 1 },
            { $0.clearPlacement() },
        ]
        for change in changes {
            var moved = line
            moved.advance(byError: 3, change: change)
            XCTAssertEqual(moved.drawnWidth, line.width, accuracy: 0.01)
        }
        line.state.clear()
        XCTAssertEqual(line.drawnWidth, line.width, accuracy: 0.01)
    }
}

final class GhostLayoutTests: XCTestCase {
    private func preview(
        font: NSFont = .systemFont(ofSize: 13), height: CGFloat = 16, isNotes: Bool = true
    ) throws -> GhostText {
        var placement = Aria_Daemon_V1_Placement()
        placement.fontName = font.fontName
        placement.fontSize = font.pointSize
        placement.caret.x = 100
        placement.caret.y = 200 - height
        placement.caret.height = height
        return try XCTUnwrap(
            GhostText(
                placement: placement, screens: [CGRect(x: 0, y: 0, width: 1000, height: 800)], isNotes: isNotes
            ))
    }

    func testNotesMatchesTheAdvanceOfTypedLettersWithoutChangingOtherEditors() throws {
        let font = NSFont.systemFont(ofSize: 13)
        let runs = [GhostState.InkRun(text: "aaaaa", ink: 1)]
        let notes = try preview(font: font).attributedString(for: runs)
        // Notes reports this width for body text through AXBoundsForRange.
        XCTAssertEqual(notes.size().width, 39.55, accuracy: 0.1)
        let regular = try preview(font: font, isNotes: false).attributedString(for: runs)
        let standard = NSAttributedString(string: "aaaaa", attributes: [.font: font])
        XCTAssertEqual(regular.size().width, standard.size().width, accuracy: 0.01)
    }

    func testNotesKeepsTheSameBaselineWhenTheFirstLetterLands() throws {
        let empty = try preview(height: 17)
        let typed = try preview(height: 16)
        XCTAssertEqual(empty.layout, typed.layout)
        XCTAssertEqual(try preview(height: 22).layout.lineHeight, 22)
        XCTAssertEqual(try preview(height: 17, isNotes: false).layout.lineHeight, 17)
        let mono = NSFont.monospacedSystemFont(ofSize: 13, weight: .regular)
        XCTAssertEqual(try preview(font: mono, height: 17).layout.lineHeight, 17)
    }

    private func makeLayout(
        caret: CGRect,
        field: CGRect? = nil,
        isRightToLeft: Bool = false,
        primaryScreenHeight: CGFloat = 1000,
        screens: [CGRect] = [],
        ascender: CGFloat = 12,
        descender: CGFloat = -4
    ) throws -> GhostLayout {
        try XCTUnwrap(
            GhostLayout(
                caret: caret,
                field: field,
                isRightToLeft: isRightToLeft,
                primaryScreenHeight: primaryScreenHeight,
                screens: screens,
                ascender: ascender,
                descender: descender
            ))
    }

    private func layoutLines(
        _ content: NSAttributedString,
        size: CGSize
    ) -> [(text: String, used: CGRect)] {
        let storage = NSTextStorage(attributedString: content)
        let container = NSTextContainer(size: size)
        container.lineFragmentPadding = 0
        let manager = NSLayoutManager()
        manager.addTextContainer(container)
        storage.addLayoutManager(manager)
        manager.ensureLayout(for: container)

        let full = content.string as NSString
        var lines: [(String, CGRect)] = []
        var glyph = 0
        while glyph < manager.numberOfGlyphs {
            var glyphRange = NSRange()
            _ = manager.lineFragmentRect(forGlyphAt: glyph, effectiveRange: &glyphRange)
            let used = manager.lineFragmentUsedRect(forGlyphAt: glyph, effectiveRange: nil)
            let charRange = manager.characterRange(forGlyphRange: glyphRange, actualGlyphRange: nil)
            lines.append((full.substring(with: charRange), used))
            glyph = NSMaxRange(glyphRange)
        }
        return lines
    }

    func testAFieldWrapsTheGhostLikeItsOwnText() throws {
        let layout = try makeLayout(
            caret: CGRect(x: 160, y: 100, width: 0, height: 20),
            field: CGRect(x: 100, y: 90, width: 300, height: 200)
        )
        XCTAssertEqual(layout.firstLineIndent, 60)
        XCTAssertEqual(layout.lineHeight, 20)
        XCTAssertEqual(layout.lineCount, 6)
        XCTAssertEqual(layout.baselineOffset, 2)
        // Six lines down from the caret line, flipped to a bottom-left origin.
        XCTAssertEqual(layout.frame, CGRect(x: 100, y: 780, width: 300, height: 120))
    }

    func testAShortFieldStillHoldsOneLine() throws {
        let layout = try makeLayout(
            caret: CGRect(x: 160, y: 100, width: 0, height: 20),
            field: CGRect(x: 100, y: 95, width: 300, height: 20)
        )
        XCTAssertEqual(layout.lineCount, 1)
        XCTAssertEqual(layout.frame.height, 20)
        XCTAssertEqual(layout.frame.maxY, 900)
    }

    func testPartialRemainingHeightFloorsToWholeLines() throws {
        let layout = try makeLayout(
            caret: CGRect(x: 160, y: 100, width: 0, height: 20),
            field: CGRect(x: 100, y: 80, width: 300, height: 55)
        )
        XCTAssertEqual(layout.lineCount, 1)
        XCTAssertEqual(layout.frame.height, 20)
    }

    /// The left and right edges of what each line draws, as the ghost's view draws it. NSLayoutManager
    /// aligns right-to-left text differently.
    private func inkEdges(_ words: String, in layout: GhostLayout) throws -> [ClosedRange<CGFloat>] {
        let ghost = GhostText(font: .systemFont(ofSize: 13), layout: layout)
        let size = layout.frame.size
        let rep = try XCTUnwrap(
            NSBitmapImageRep(
                bitmapDataPlanes: nil, pixelsWide: Int(size.width), pixelsHigh: Int(size.height), bitsPerSample: 8,
                samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0,
                bitsPerPixel: 0))
        NSGraphicsContext.saveGraphicsState()
        defer { NSGraphicsContext.restoreGraphicsState() }
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
        ghost.attributedString(for: [GhostState.InkRun(text: words, ink: 1)]).draw(
            with: CGRect(origin: .zero, size: size),
            options: [.usesLineFragmentOrigin, .truncatesLastVisibleLine])
        let lineHeight = Int(layout.lineHeight)
        return try (0..<2).map { line in
            let inked = (0..<rep.pixelsWide).filter { x in
                (line * lineHeight..<(line + 1) * lineHeight).contains {
                    (rep.colorAt(x: x, y: $0)?.alphaComponent ?? 0) > 0.1
                }
            }
            let first = try XCTUnwrap(inked.first, "No ink on line \(line)")
            let last = try XCTUnwrap(inked.last)
            return CGFloat(first)...CGFloat(last)
        }
    }

    func testRightToLeftWordsStartAtTheCaretAndWrapAtTheSideTheFieldUses() throws {
        let words = "سلام دنیا این یک متن بلند برای آزمایش است که باید به خط بعد برود"
        let field = CGRect(x: 100, y: 90, width: 300, height: 200)
        let middle = try inkEdges(
            words,
            in: makeLayout(
                caret: CGRect(x: 340, y: 100, width: 0, height: 16), field: field, isRightToLeft: true))
        XCTAssertEqual(middle[0].upperBound, 240, accuracy: 3)
        XCTAssertEqual(middle[1].upperBound, 300, accuracy: 3)
        // A field that keeps the same words at its left.
        let atLeft = try inkEdges(
            words, in: makeLayout(caret: CGRect(x: 160, y: 100, width: 0, height: 16), field: field))
        XCTAssertEqual(atLeft[0].lowerBound, 60, accuracy: 3)
        XCTAssertEqual(atLeft[1].lowerBound, 0, accuracy: 3)
    }

    func testRightToLeftWordsMoveToTheRightOnlyForALeftCaretOnAnEmptyLine() throws {
        var placement = Aria_Daemon_V1_Placement()
        placement.caret.height = 16
        placement.field.x = 100
        placement.field.width = 300
        placement.field.height = 200
        let cases: [(Double, Aria_Daemon_V1_LineStart, CGFloat)] = [
            (100, .unspecified, 0),
            (250, .unspecified, 150),
            (100, .right, 299),
        ]
        for (caret, start, indent) in cases {
            placement.caret.x = caret
            placement.lineStart = start
            let ghost = try XCTUnwrap(
                GhostText(
                    placement: placement, screens: [CGRect(x: 0, y: 0, width: 1000, height: 1000)],
                    isNotes: false, isRightToLeft: true))
            XCTAssertEqual(ghost.layout.firstLineIndent, indent, "caret \(caret), start \(start)")
        }
    }

    func testTrackingDoesNotPullJoinedPersianLettersApart() throws {
        let layout = try makeLayout(caret: CGRect(x: 500, y: 100, width: 0, height: 16), isRightToLeft: true)
        let ghost = GhostText(font: .systemFont(ofSize: 13), layout: layout)
        let runs = [GhostState.InkRun(text: "سلام", ink: 1)]
        XCTAssertEqual(ghost.attributedString(for: runs, tracking: 3), ghost.attributedString(for: runs))
    }

    func testRightToLeftWordsWithoutAFieldFloatLeftOfTheCaret() throws {
        let layout = try makeLayout(
            caret: CGRect(x: 200, y: 100, width: 0, height: 16), isRightToLeft: true,
            screens: [CGRect(x: 0, y: 0, width: 1000, height: 1000)])
        XCTAssertEqual(layout.frame.maxX, 200)
        XCTAssertEqual(layout.frame.width, 200)
    }

    func testWithoutAFieldTheGhostFloatsFromTheCaret() throws {
        let layout = try makeLayout(caret: CGRect(x: 160, y: 100, width: 0, height: 20))
        XCTAssertEqual(layout.firstLineIndent, 0)
        XCTAssertEqual(layout.frame.minX, 160)
        XCTAssertEqual(layout.frame.width, GhostLayout.floatingWidth)
        XCTAssertEqual(layout.frame.maxY, 900)
    }

    func testFloatingLayoutClampsToTheActiveScreenEdges() throws {
        let primary = CGRect(x: 0, y: 0, width: 1000, height: 800)
        let secondary = CGRect(x: 1000, y: 0, width: 1000, height: 800)
        let layout = try makeLayout(
            caret: CGRect(x: 1850, y: 750, width: 0, height: 20),
            primaryScreenHeight: primary.height,
            screens: [primary, secondary]
        )
        XCTAssertEqual(layout.frame.minX, 1850)
        XCTAssertEqual(layout.frame.width, 150)
        XCTAssertEqual(layout.lineCount, 2)
        XCTAssertEqual(layout.frame.height, 40)
    }

    func testBogusOrNegativeFieldFallsBackToFloatingAndInvalidCaretIsRejected() throws {
        for badField in [
            CGRect(x: 100, y: 90, width: 0, height: 20),
            CGRect(x: 100, y: 90, width: -10, height: 20),
            CGRect(x: 100, y: 90, width: 300, height: -20),
        ] {
            let floating = try makeLayout(
                caret: CGRect(x: 160, y: 100, width: 0, height: 20),
                field: badField
            )
            XCTAssertEqual(floating.frame.minX, 160)
            XCTAssertEqual(floating.frame.width, GhostLayout.floatingWidth)
        }

        for badCaret in [
            CGRect(x: 160, y: 100, width: 0, height: 0),
            CGRect(x: 160, y: 100, width: -2, height: 20),
            CGRect(x: 160, y: 100, width: 0, height: -20),
        ] {
            XCTAssertNil(
                GhostLayout(
                    caret: badCaret,
                    field: nil,
                    primaryScreenHeight: 1000,
                    ascender: 12,
                    descender: -4
                ))
        }
    }

    func testFractionalFrameSnapsWindowToWholePointsWithoutShiftingDrawRect() throws {
        let layout = try makeLayout(
            caret: CGRect(x: 160.5, y: 100.5, width: 0, height: 20),
            field: CGRect(x: 100.5, y: 90, width: 300, height: 200)
        )
        XCTAssertEqual(layout.windowFrame, CGRect(x: 100, y: 779, width: 301, height: 121))
        XCTAssertEqual(layout.windowFrame.minX + layout.drawRect.minX, layout.frame.minX, accuracy: 0.001)
        XCTAssertEqual(layout.windowFrame.maxY - layout.drawRect.minY, layout.frame.maxY, accuracy: 0.001)
        XCTAssertEqual(layout.drawRect.size, layout.frame.size)
    }

    func testEndOfLineWrapsFirstWordIntactInsteadOfSplittingOrDroppingIt() throws {
        let font = NSFont.systemFont(ofSize: 13)
        for caretX in [CGFloat(385), CGFloat(400), CGFloat(410)] {
            let layout = try makeLayout(
                caret: CGRect(x: caretX, y: 100, width: 0, height: 16),
                field: CGRect(x: 100, y: 90, width: 300, height: 200),
                ascender: font.ascender,
                descender: font.descender
            )
            XCTAssertLessThan(layout.firstLineIndent, layout.frame.width, "caretX=\(caretX)")
            let content = GhostText(font: font, layout: layout)
                .attributedString(for: [GhostState.InkRun(text: "world again", ink: 1)])
            let lines = layoutLines(content, size: layout.frame.size)
            XCTAssertEqual(lines.count, 2, "caretX=\(caretX)")
            XCTAssertEqual(lines[1].text, "world again", "caretX=\(caretX)")
            XCTAssertEqual(lines[1].used.minX, 0, accuracy: 0.5, "caretX=\(caretX)")
            // NSStringDrawing (GhostTextView.draw) can diverge from NSLayoutManager at EOL.
            let drawn = content.boundingRect(
                with: layout.frame.size,
                options: [.usesLineFragmentOrigin, .truncatesLastVisibleLine]
            )
            XCTAssertEqual(drawn.height, 32, accuracy: 0.5, "caretX=\(caretX)")
        }
    }

    func testNewlineInsideGhostResetsNextParagraphIndentToLeftEdge() throws {
        let font = NSFont.systemFont(ofSize: 13)
        let layout = try makeLayout(
            caret: CGRect(x: 200, y: 100, width: 0, height: 16),
            field: CGRect(x: 100, y: 90, width: 300, height: 200),
            ascender: font.ascender,
            descender: font.descender
        )
        let content = GhostText(font: font, layout: layout)
            .attributedString(for: [GhostState.InkRun(text: " first\nsecond", ink: 1)])
        let lines = layoutLines(content, size: layout.frame.size)
        XCTAssertEqual(lines.count, 2)
        XCTAssertEqual(lines[0].used.minX, 100, accuracy: 0.5)
        XCTAssertEqual(lines[1].text, "second")
        XCTAssertEqual(lines[1].used.minX, 0, accuracy: 0.5)
    }
}
