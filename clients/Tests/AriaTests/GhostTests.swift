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
}

final class GhostLayoutTests: XCTestCase {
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
        let layout = try XCTUnwrap(
            GhostLayout(
                caret: CGRect(x: 160, y: 100, width: 0, height: 20),
                field: CGRect(x: 100, y: 90, width: 300, height: 200),
                primaryScreenHeight: 1000,
                ascender: 12,
                descender: -4
            ))
        XCTAssertEqual(layout.firstLineIndent, 60)
        XCTAssertEqual(layout.lineHeight, 20)
        XCTAssertEqual(layout.lineCount, 6)
        XCTAssertEqual(layout.baselineOffset, 2)
        // Six lines down from the caret line, flipped to a bottom-left origin.
        XCTAssertEqual(layout.frame, CGRect(x: 100, y: 780, width: 300, height: 120))
    }

    func testAShortFieldStillHoldsOneLine() throws {
        let layout = try XCTUnwrap(
            GhostLayout(
                caret: CGRect(x: 160, y: 100, width: 0, height: 20),
                field: CGRect(x: 100, y: 95, width: 300, height: 20),
                primaryScreenHeight: 1000,
                ascender: 12,
                descender: -4
            ))
        XCTAssertEqual(layout.lineCount, 1)
        XCTAssertEqual(layout.frame.height, 20)
        XCTAssertEqual(layout.frame.maxY, 900)
    }

    func testPartialRemainingHeightFloorsToWholeLines() throws {
        let layout = try XCTUnwrap(
            GhostLayout(
                caret: CGRect(x: 160, y: 100, width: 0, height: 20),
                field: CGRect(x: 100, y: 80, width: 300, height: 55),
                primaryScreenHeight: 1000,
                ascender: 12,
                descender: -4
            ))
        // 35pt remain below caret.minY: one full 20pt line, never a half-sliced second line.
        XCTAssertEqual(layout.lineCount, 1)
        XCTAssertEqual(layout.frame.height, 20)
    }

    func testWithoutAFieldTheGhostFloatsFromTheCaret() throws {
        let layout = try XCTUnwrap(
            GhostLayout(
                caret: CGRect(x: 160, y: 100, width: 0, height: 20),
                field: nil,
                primaryScreenHeight: 1000,
                ascender: 12,
                descender: -4
            ))
        XCTAssertEqual(layout.firstLineIndent, 0)
        XCTAssertEqual(layout.frame.minX, 160)
        XCTAssertEqual(layout.frame.width, GhostLayout.floatingWidth)
        XCTAssertEqual(layout.frame.maxY, 900)
    }

    func testFloatingLayoutClampsToTheActiveScreenEdges() throws {
        let primary = CGRect(x: 0, y: 0, width: 1000, height: 800)
        let secondary = CGRect(x: 1000, y: 0, width: 1000, height: 800)
        let layout = try XCTUnwrap(
            GhostLayout(
                caret: CGRect(x: 1850, y: 750, width: 0, height: 20),
                field: nil,
                primaryScreenHeight: primary.height,
                screens: [primary, secondary],
                ascender: 12,
                descender: -4
            ))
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
            let floating = try XCTUnwrap(
                GhostLayout(
                    caret: CGRect(x: 160, y: 100, width: 0, height: 20),
                    field: badField,
                    primaryScreenHeight: 1000,
                    ascender: 12,
                    descender: -4
                ))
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
        let layout = try XCTUnwrap(
            GhostLayout(
                caret: CGRect(x: 160.5, y: 100.5, width: 0, height: 20),
                field: CGRect(x: 100.5, y: 90, width: 300, height: 200),
                primaryScreenHeight: 1000,
                ascender: 12,
                descender: -4
            ))
        XCTAssertEqual(layout.windowFrame, layout.frame.integral)
        XCTAssertEqual(layout.windowFrame.minX + layout.drawRect.minX, layout.frame.minX, accuracy: 0.001)
        XCTAssertEqual(layout.windowFrame.maxY - layout.drawRect.minY, layout.frame.maxY, accuracy: 0.001)
        XCTAssertEqual(layout.drawRect.size, layout.frame.size)
    }

    func testEndOfLineWrapsFirstWordIntactInsteadOfSplittingOrDroppingIt() throws {
        let font = NSFont.systemFont(ofSize: 13)
        for caretX in [CGFloat(385), CGFloat(400), CGFloat(410)] {
            let layout = try XCTUnwrap(
                GhostLayout(
                    caret: CGRect(x: caretX, y: 100, width: 0, height: 16),
                    field: CGRect(x: 100, y: 90, width: 300, height: 200),
                    primaryScreenHeight: 1000,
                    ascender: font.ascender,
                    descender: font.descender
                ))
            XCTAssertLessThan(layout.firstLineIndent, layout.frame.width, "caretX=\(caretX)")
            let content = GhostText(font: font, layout: layout, ink: 0.4)
                .attributedString(for: [GhostState.InkRun(text: "world again", ink: 1)])
            let lines = layoutLines(content, size: layout.frame.size)
            XCTAssertEqual(lines.count, 2, "caretX=\(caretX)")
            XCTAssertEqual(lines[1].text, "world again", "caretX=\(caretX)")
            XCTAssertEqual(lines[1].used.minX, 0, accuracy: 0.5, "caretX=\(caretX)")
            // Verify NSStringDrawing (used by GhostTextView.draw) also wraps onto 2 lines.
            let drawn = content.boundingRect(
                with: layout.frame.size,
                options: [.usesLineFragmentOrigin, .truncatesLastVisibleLine]
            )
            XCTAssertEqual(drawn.height, 32, accuracy: 0.5, "caretX=\(caretX)")
        }
    }

    func testNewlineInsideGhostResetsNextParagraphIndentToLeftEdge() throws {
        let font = NSFont.systemFont(ofSize: 13)
        let layout = try XCTUnwrap(
            GhostLayout(
                caret: CGRect(x: 200, y: 100, width: 0, height: 16),
                field: CGRect(x: 100, y: 90, width: 300, height: 200),
                primaryScreenHeight: 1000,
                ascender: font.ascender,
                descender: font.descender
            ))
        let content = GhostText(font: font, layout: layout, ink: 0.4)
            .attributedString(for: [GhostState.InkRun(text: " first\nsecond", ink: 1)])
        let lines = layoutLines(content, size: layout.frame.size)
        XCTAssertEqual(lines.count, 2)
        XCTAssertEqual(lines[0].used.minX, 100, accuracy: 0.5)
        XCTAssertEqual(lines[1].text, "second")
        XCTAssertEqual(lines[1].used.minX, 0, accuracy: 0.5)
    }
}
