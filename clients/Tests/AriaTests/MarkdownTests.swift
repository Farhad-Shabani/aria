import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class MarkdownTests: XCTestCase {
    private let style = MarkdownStyle(in: EnvironmentValues())

    private func format(_ source: String) -> NSAttributedString {
        MarkdownFormatter.format(source, style: style)
    }

    private func view(showing source: String, width: CGFloat) -> MarkdownTextView {
        let view = MarkdownTextView()
        view.show(source, style: style)
        view.frame.size = NSSize(width: width, height: view.height(for: width))
        view.layoutSubtreeIfNeeded()
        return view
    }

    private func blocks(of text: NSAttributedString, at words: String) -> [NSTextBlock] {
        let range = (text.string as NSString).range(of: words)
        let paragraph = text.attribute(.paragraphStyle, at: range.location, effectiveRange: nil) as? NSParagraphStyle
        return paragraph?.textBlocks ?? []
    }

    func testListsKeepTheirNumbersAndTheTextUnderAnItemStaysWithIt() {
        let text = format(
            "3. three\n\n   more\n\n   ```sh\n   ls\n   ```\n4. four\n   - nested\n- [x] done\n- [ ] todo")
        XCTAssertEqual(
            text.string, "\t3.\tthree\nmore\nls\n\t4.\tfour\n\t•\tnested\n\t☑\tdone\n\t☐\ttodo")
        XCTAssertTrue(blocks(of: text, at: "ls").last is CodeCard)
    }

    func testCodeStartsAtTheSamePlaceAfterACheckboxAsAfterABullet() {
        func tabs(_ item: String) -> [NSTextTab]? {
            (format(item).attribute(.paragraphStyle, at: 0, effectiveRange: nil) as? NSParagraphStyle)?.tabStops
        }
        XCTAssertEqual(tabs("- [x] `ls`"), tabs("- `ls`"))
    }

    func testAnItemThatOpensWithoutProseKeepsItsMarker() {
        XCTAssertEqual(format("1. ```\n   ls\n   ```\n   more\n2. two").string, "\t1.\t\nls\nmore\n\t2.\ttwo")
        XCTAssertEqual(format("- > quoted").string, "\t•\t\nquoted")
        XCTAssertEqual(format("- | A |\n  |---|\n  | 1 |").string, "\t•\t\nA\n1")
    }

    func testOnlyAHeaderRowIsBold() throws {
        func isBold(_ words: String, in source: String) throws -> Bool {
            let text = format(source)
            let place = (text.string as NSString).range(of: words).location
            let font = try XCTUnwrap(text.attribute(.font, at: place, effectiveRange: nil) as? NSFont)
            return font.fontDescriptor.symbolicTraits.contains(.bold)
        }
        XCTAssertTrue(try isBold("k", in: "| k | v |\n|---|---|\n| 1 | 2 |"))
        XCTAssertFalse(try isBold("k", in: "| | |\n|---|---|\n| k | v |"))
    }

    func testCodeInANarrowTableStaysOnOneLine() {
        func height(_ command: String) -> CGFloat {
            view(showing: "| Do | Why |\n|---|---|\n| `\(command)` | Undo it |", width: 700).bounds.height
        }
        XCTAssertEqual(height("git reset --hard"), height("git"))
    }

    func testAnImageWithoutADescriptionNamesItsSite() {
        XCTAssertEqual(format("![](https://c.d/e.png)").string, "c.d")
    }

    func testAnEmptyTableCellKeepsTheOthersInTheirColumns() {
        let text = format("| A | B | C |\n|---|---|---|\n| 1 | | 3 |\n\nafter")
        let cells = ["A", "C", "1", "3"].map { blocks(of: text, at: $0).last as? NSTextTableBlock }
        XCTAssertEqual(cells.map { $0?.startingRow }, [0, 0, 1, 1])
        XCTAssertEqual(cells.map { $0?.startingColumn }, [0, 2, 0, 2])
        XCTAssertEqual(blocks(of: text, at: "after"), [])
    }

    func testCodeInAQuoteSitsInBoth() {
        let blocks = blocks(of: format("> why\n>\n> ```\n> x = 1\n> ```"), at: "x = 1")
        XCTAssertEqual(blocks.count, 2)
        XCTAssertTrue(blocks.first is QuoteBar)
        XCTAssertTrue(blocks.last is CodeCard)
    }

    func testDeeplyNestedTextStillHasRoom() {
        for source in [
            String(repeating: "> ", count: 60) + "deep",
            (0..<60).map { String(repeating: "  ", count: $0) + "- deep" }.joined(separator: "\n"),
        ] {
            let height = view(showing: source, width: 700).bounds.height
            let lines = CGFloat(source.split(separator: "\n").count)
            XCTAssertGreaterThan(height, lines * 10)
            XCTAssertLessThan(height, lines * 30)
        }
    }

    func testNoReplyFreezesThePage() {
        let replies = [
            "one long card": "```\n" + String(repeating: "let a = 1\n", count: 8000) + "```",
            "thousands of cards": String(repeating: "```\na\n```\n", count: 8000),
            "escaped quotes": "```json\n" + String(repeating: "\\\"a\\\": ", count: 16000) + "\n```",
        ]
        for (name, reply) in replies {
            let time = ContinuousClock().measure { _ = view(showing: reply, width: 700) }
            XCTAssertLessThan(time, .seconds(4), name)
        }
    }

    func testOnlyWebLinksOpen() {
        let text = format(
            "[web](https://a.b) [file](file:///etc/passwd) [app](x-apple.systempreferences:x) ![pic](http://c.d)")
        var links: [String] = []
        text.enumerateAttribute(.link, in: NSRange(location: 0, length: text.length)) { link, _, _ in
            if let link = link as? URL { links.append(link.absoluteString) }
        }
        XCTAssertEqual(links, ["https://a.b", "http://c.d"])
        XCTAssertEqual(text.string, "web file app pic")
    }

    func testCopyCodeTakesTheCodeAloneAndIsOfferedOnlyWhenThereIsSome() {
        let reply = "Run:\n\n```sh\nls\n\npwd\n```\n\nor `cd`\n\n1. then\n   ```\n   exit\n   ```"
        XCTAssertEqual(MarkdownFormatter.code(in: [reply]), "ls\n\npwd\n\nexit")
        XCTAssertEqual(
            MarkdownFormatter.code(in: ["```\nls", "Noon works."]), "ls", "an unclosed fence ends with its reply")
        XCTAssertNil(MarkdownFormatter.code(in: ["Use `ls`."]))
    }

    func testHighlightingLeavesQuotesAndHashesThatStartNothing() {
        func marked(_ code: String, _ language: String) -> [String] {
            CodeHighlighter.tokens(in: code, language: language).map { (code as NSString).substring(with: $0.range) }
        }
        XCTAssertEqual(marked("fn a<'x>() // it's", "rust"), ["fn", "// it's"])
        XCTAssertEqual(marked("a = '\\n' + 'b'", "rust"), ["'\\n'", "'b'"])
        XCTAssertEqual(marked("\\\"a\\\" \"b\"", "json"), ["\"b\""])
        XCTAssertEqual(marked("a = 'two words'", "js"), ["'two words'"])
        XCTAssertEqual(marked("echo ${#a} \"é # b\" # c", "sh"), ["echo", "\"é # b\"", "# c"])
        XCTAssertEqual(marked("/* open", "swift"), ["/* open"])
        XCTAssertEqual(marked("\"open \\", "swift"), [])
        XCTAssertEqual(marked("let it be", "text"), [])
    }

    func testCopyingASelectionGivesPlainTextWithItsLines() throws {
        let view = view(showing: "one\ntwo **three**", width: 200)
        view.selectAll(nil)
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        XCTAssertTrue(view.writeSelection(to: pasteboard, types: view.writablePasteboardTypes))
        XCTAssertEqual(pasteboard.string(forType: .string), "one\ntwo three")
        XCTAssertNil(pasteboard.data(forType: .rtf))
        XCTAssertNotNil(pasteboard.data(forType: .concealed), "clipboard managers skip it")
    }

    func testTheLineUnderAChipIsAsStraightAsOneUnderPlainText() throws {
        func leftEdge(_ cell: String) throws -> [NSColor?] {
            let view = view(showing: "| A |\n|---|\n| \(cell) |\n| B |", width: 200)
            return try drawing(of: view, stripHeight: view.bounds.height, columns: [1])
        }
        XCTAssertEqual(try leftEdge("`x`"), try leftEdge("x"))
    }

    private func drawing(of view: NSView, stripHeight: CGFloat, columns: [Int] = [1, 100, 190]) throws -> [NSColor?] {
        let bitmap = try XCTUnwrap(
            NSBitmapImageRep(
                bitmapDataPlanes: nil, pixelsWide: Int(view.bounds.width), pixelsHigh: Int(view.bounds.height),
                bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0))
        let context = try XCTUnwrap(NSGraphicsContext(bitmapImageRep: bitmap)?.cgContext)
        context.translateBy(x: 0, y: view.bounds.height)
        context.scaleBy(x: 1, y: -1)
        NSGraphicsContext.saveGraphicsState()
        defer { NSGraphicsContext.restoreGraphicsState() }
        NSGraphicsContext.current = NSGraphicsContext(cgContext: context, flipped: true)
        for top in stride(from: 0, to: view.bounds.height, by: stripHeight) {
            let strip = NSRect(x: 0, y: top, width: view.bounds.width, height: stripHeight)
            context.saveGState()
            context.clip(to: strip)
            view.draw(strip)
            context.restoreGState()
        }
        return (0..<bitmap.pixelsHigh).flatMap { y in
            columns.map { bitmap.colorAt(x: $0, y: y) }
        }
    }

    func testAReplyDrawnInStripsLooksLikeOneDrawnWhole() throws {
        let view = view(
            showing: "a\n\n```swift\nlet a = 1\n```\n\n> b\n\n| c |\n|---|\n| d |\n\n---\n\ne `f`", width: 200)

        let whole = try drawing(of: view, stripHeight: view.bounds.height)
        XCTAssertGreaterThan(Set(whole).count, 1, "nothing was drawn")
        for height in [4, 9] as [CGFloat] {
            let strips = try drawing(of: view, stripHeight: height)
            XCTAssertEqual(zip(whole, strips).count { $0 != $1 }, 0, "\(height)-point strips")
        }
    }

    func testEachCardsCopyButtonSitsOnItsCardAndCopiesItsCode() throws {
        var copied: [String] = []
        let view = MarkdownTextView()
        view.copyCode = { copied.append($0) }
        view.show("a\n\n```swift\nlet a = 1\nlet b = 2\n```\n\nb\n\n```\nls\n```", style: style)
        view.frame.size = NSSize(width: 400, height: view.height(for: 400))
        // SwiftUI can measure another width before it lays the view out.
        _ = view.height(for: 300)
        view.layoutSubtreeIfNeeded()

        let bars = view.subviews.compactMap { $0 as? CodeCardBar }
        XCTAssertEqual(bars.count, 2)
        XCTAssertGreaterThan(bars[0].frame.minY, 0)
        XCTAssertGreaterThan(bars[0].frame.width, 350)
        XCTAssertGreaterThan(bars[1].frame.minY, bars[0].frame.maxY)
        XCTAssertTrue(bars.allSatisfy { view.bounds.contains($0.frame) })
        for bar in bars { try XCTUnwrap(bar.firstDescendant(NSButton.self)).performClick(nil) }
        let firstLine = NSPoint(x: bars[1].frame.minX + 20, y: bars[1].frame.midY)
        XCTAssertTrue(view.hitTest(firstLine) === view, "a drag from the first line selects")
        XCTAssertEqual(copied, ["let a = 1\nlet b = 2", "ls"])
    }
}
