import XCTest

@MainActor
final class ComposerTests: XCTestCase {
    private let composer = Composer(settleLimit: .milliseconds(20))

    func testWordsGrowInPlaceAndRemovingThemRestoresTheField() async {
        let field = EditorField("say  twice", caret: 4)

        for words in ["héllo", "héllo 𝄞", "héllo 𝄞 there"] {
            let outcome = await composer.compose(words, id: 1, in: field)
            XCTAssertEqual(outcome, .applied)
            XCTAssertEqual(field.text, "say \(words) twice")
        }
        let removed = await composer.remove(id: 1)

        XCTAssertEqual(removed, .applied)
        XCTAssertEqual(field.text, "say  twice")
    }

    func testKeptWordsStayWhenRemovedLate() async {
        let field = EditorField("", caret: 0)
        _ = await composer.compose("hello", id: 1, in: field)

        let kept = await composer.keep(id: 1)
        let removed = await composer.remove(id: 1)
        let late = await composer.compose("hello there", id: 1, in: field)

        XCTAssertEqual(kept, .applied)
        XCTAssertEqual(removed, .refused)
        XCTAssertEqual(late, .refused)
        XCTAssertEqual(field.text, "hello")
        XCTAssertFalse(field.isMarked)
    }

    func testOldPositionsFromTheAppStopNeitherWordsNorRemoval() async {
        let field = EditorField("say  twice", caret: 4)
        field.reportsOldPositions = true

        for words in ["hello", "hello there"] {
            let outcome = await composer.compose(words, id: 1, in: field)
            XCTAssertEqual(outcome, .applied)
            XCTAssertEqual(field.text, "say \(words) twice")
        }
        let removed = await composer.remove(id: 1)
        XCTAssertEqual(removed, .applied)
        XCTAssertEqual(field.text, "say  twice")

        _ = await composer.compose("again", id: 2, in: field)
        let kept = await composer.keep(id: 2)
        XCTAssertEqual(kept, .applied)
        XCTAssertEqual(field.text, "say again twice")
    }

    func testWordsTheAppStoppedMarkingAreNotRemovedOrExtended() async {
        for next in ["remove", "compose"] {
            let field = EditorField("tail", caret: 0)
            let composer = Composer(settleLimit: .milliseconds(20))
            _ = await composer.compose("hello ", id: 1, in: field)
            field.unmark()

            let outcome =
                if next == "remove" {
                    await composer.remove(id: 1)
                } else {
                    await composer.compose("hello there ", id: 1, in: field)
                }

            XCTAssertEqual(outcome, .refused, next)
            XCTAssertEqual(field.text, "hello tail", next)
        }
    }

    func testWordsTheAppKeptByItselfAreNotTypedTwice() async {
        let field = EditorField("", caret: 0)
        _ = await composer.compose("hello", id: 1, in: field)
        field.unmark()

        let kept = await composer.keep(id: 1)

        XCTAssertEqual(kept, .refused)
        XCTAssertEqual(field.text, "hello")
    }

    func testANewDaemonCanStartItsNumbersAgain() async {
        let field = EditorField("", caret: 0)
        _ = await composer.compose("hello", id: 500, in: field)

        composer.detach()
        XCTAssertEqual(field.text, "hello")
        XCTAssertFalse(field.isMarked)

        let outcome = await composer.compose(" there", id: 1, in: field)
        XCTAssertEqual(outcome, .applied)
        XCTAssertEqual(field.text, "hello there")
    }

    func testSelectedOrMarkedTextIsLeftAlone() async {
        let selected = EditorField("mine", caret: 0)
        selected.selectedRange = NSRange(location: 0, length: 4)
        let overSelection = await composer.compose("hello", id: 1, in: selected)
        XCTAssertEqual(overSelection, .refused)
        XCTAssertEqual(selected.text, "mine")

        let marked = EditorField("", caret: 0)
        marked.mark("にほ")
        let overMarkedText = await composer.compose("hello", id: 2, in: marked)
        XCTAssertEqual(overMarkedText, .refused)
        XCTAssertEqual(marked.text, "にほ")
    }

    func testLeavingTheFieldKeepsTheWords() async {
        let field = EditorField("", caret: 0)
        let other = EditorField("", caret: 0)
        _ = await composer.compose("hello", id: 1, in: field)

        composer.leave(other)
        XCTAssertTrue(field.isMarked)
        composer.leave(field)

        XCTAssertFalse(field.isMarked)
        XCTAssertEqual(field.text, "hello")
    }

    func testAnotherFieldNeverTakesTheRestOfTheWords() async {
        let field = EditorField("", caret: 0)
        let other = EditorField("", caret: 0)
        _ = await composer.compose("hello", id: 1, in: field)

        let outcome = await composer.compose("hello there", id: 1, in: other)

        XCTAssertEqual(outcome, .refused)
        XCTAssertEqual(field.text, "hello")
        XCTAssertEqual(other.text, "")
    }

    func testAFieldThatIgnoresMarkedTextStaysUnconfirmed() async {
        let field = EditorField("", caret: 0)
        field.ignoresMarkedText = true

        let outcome = await composer.compose("hello", id: 1, in: field)

        XCTAssertEqual(outcome, .unconfirmed)
    }
}

private final class EditorField: MarkedTextField {
    private(set) var content: NSMutableString
    private var marked = NSRange(location: NSNotFound, length: 0)
    private var selected: NSRange
    var ignoresMarkedText = false
    var reportsOldPositions = false

    var text: String { content as String }
    var isMarked: Bool { marked.location != NSNotFound }
    var markedRange: NSRange {
        reportsOldPositions && isMarked ? NSRange(location: 0, length: marked.length) : marked
    }
    var selectedRange: NSRange {
        get { reportsOldPositions ? NSRange(location: 1, length: selected.length) : selected }
        set { selected = newValue }
    }

    init(_ text: String, caret: Int) {
        content = NSMutableString(string: text)
        selected = NSRange(location: caret, length: 0)
    }

    func mark(_ text: String) {
        guard !ignoresMarkedText else { return }
        replace(with: text)
        marked =
            text.isEmpty
            ? NSRange(location: NSNotFound, length: 0)
            : NSRange(location: selected.location - text.utf16.count, length: text.utf16.count)
    }

    func insert(_ text: String) {
        replace(with: text)
        unmark()
    }

    func unmark() { marked = NSRange(location: NSNotFound, length: 0) }

    private func replace(with text: String) {
        let target = isMarked ? marked : selected
        content.replaceCharacters(in: target, with: text)
        selected = NSRange(location: target.location + text.utf16.count, length: 0)
    }
}
