import AppKit
import Synchronization

/// One attributed string lets a selection span prose, code, and tables.
struct MarkdownFormatter {
    private struct Block {
        let intents: [PresentationIntent.IntentType]
        var runs: [Run]
        var text: String { runs.lazy.map(\.text).joined() }
        var tableIntent: (identity: Int, columns: [PresentationIntent.TableColumn])? {
            for intent in intents { if case .table(let columns) = intent.kind { return (intent.identity, columns) } }
            return nil
        }
    }

    private struct Run {
        let text: String
        let intent: InlinePresentationIntent
        let link: URL?
    }

    private enum Metrics {
        static let lineSpacing: CGFloat = 3
        static let blockGap: CGFloat = 10
        static let headingGap: CGFloat = 16
        static let itemGap: CGFloat = 4
        static let indent: CGFloat = 22
        // Deep nesting can leave no room for text.
        static let deepestLevel = 8
        static let cellPadding: CGFloat = 6
        static let naturalTableWidth: CGFloat = 560
    }

    // A newline would start another paragraph.
    static let lineSeparator = "\u{2028}"

    private let style: MarkdownStyle
    private let output = NSMutableAttributedString()
    private var quotes: [Int: QuoteBar] = [:]
    private var markedItems: Set<Int> = []
    private var openList: Int?
    private var followsBareMarker = false

    static func format(_ source: String, style: MarkdownStyle) -> NSAttributedString {
        guard let parsed = try? AttributedString(markdown: source) else {
            return NSAttributedString(string: source, attributes: [.font: style.body, .foregroundColor: style.text])
        }
        var formatter = Self(style: style)
        formatter.append(blocks(of: parsed))
        return formatter.output
    }

    // Building the action list on each redraw would reparse the same replies.
    static func code(in replies: [String]) -> String? {
        lastCode.withLock { last in
            if let last, last.replies == replies { return last.code }
            // An unclosed fence must end with its reply.
            let code = replies.flatMap(codeBlocks)
            last = (replies, code.isEmpty ? nil : code.joined(separator: "\n\n"))
            return last?.code
        }
    }

    private static let lastCode = Mutex<(replies: [String], code: String?)?>(nil)

    private static func codeBlocks(in source: String) -> [String] {
        guard let parsed = try? AttributedString(markdown: source) else { return [] }
        return blocks(of: parsed).compactMap { block in
            guard case .codeBlock? = block.intents.first?.kind else { return nil }
            return block.text.trimmingNewline()
        }
    }

    private init(style: MarkdownStyle) { self.style = style }

    private static func blocks(of parsed: AttributedString) -> [Block] {
        var blocks: [Block] = []
        for run in parsed.runs {
            let intents = run.presentationIntent?.components ?? []
            let written = String(parsed[run.range].characters)
            // Foundation uses a placeholder for images without alt text.
            let text = written == "\u{FFFC}" ? run.imageURL?.host() ?? "" : written
            let inline = Run(
                text: text, intent: run.inlinePresentationIntent ?? [],
                link: run.link ?? run.imageURL)
            if let last = blocks.last, last.intents.first?.identity == intents.first?.identity {
                blocks[blocks.count - 1].runs.append(inline)
            } else {
                blocks.append(Block(intents: intents, runs: [inline]))
            }
        }
        return blocks
    }

    private mutating func append(_ blocks: [Block]) {
        var remaining = blocks[...]
        while let block = remaining.first {
            followsBareMarker = false
            if case .tableCell? = block.intents.first?.kind, let table = block.tableIntent {
                let cells = remaining.prefix { $0.tableIntent?.identity == table.identity }
                openList = nil
                markItems(around: block)
                append(table: cells, columns: table.columns, outer: Array(block.intents.drop { $0.kind.isTablePart }))
                remaining.removeFirst(cells.count)
            } else {
                markItems(around: block)
                append(block)
                remaining.removeFirst()
            }
        }
        // A trailing newline adds an empty line.
        if output.string.hasSuffix("\n") {
            output.deleteCharacters(in: NSRange(location: output.length - 1, length: 1))
        }
    }

    private mutating func append(_ block: Block) {
        let list = listPlace(of: block.intents)
        let outermost = block.intents.last { $0.kind.isList }?.identity
        let gap = list.marker != nil && outermost != nil && outermost == openList ? Metrics.itemGap : Metrics.blockGap
        openList = outermost
        switch block.intents.first?.kind {
        case .codeBlock(let language):
            openList = nil
            appendCode(
                block.text.trimmingNewline(), language: language, in: block.intents, indent: list.indent)
        case .thematicBreak:
            let paragraph = NSMutableParagraphStyle()
            let rule = MarkdownRule(color: style.hairline, top: top(Metrics.blockGap), indent: list.indent)
            paragraph.textBlocks = enclosing(block.intents) + [rule]
            append(" \n", font: style.body, color: style.text, paragraph: paragraph)
        case .header(let level):
            appendProse(block, font: style.heading(level), list: list, gap: Metrics.headingGap)
        default:
            appendProse(block, font: style.body, list: list, gap: gap)
        }
    }

    // Without opening prose, the marker needs its own line.
    private mutating func markItems(around block: Block) {
        for (index, intent) in block.intents.enumerated().reversed() {
            guard case .listItem = intent.kind, !markedItems.contains(intent.identity),
                index > 0, index > 1 || !block.intents[0].kind.isProse
            else { continue }
            append(Block(intents: Array(block.intents[index...]), runs: []))
            followsBareMarker = true
        }
    }

    private struct ListPlace {
        var indent: CGFloat = 0
        var marker: (id: Int, text: String)?
    }

    private func listPlace(of intents: [PresentationIntent.IntentType]) -> ListPlace {
        var place = ListPlace()
        for (index, intent) in intents.enumerated() {
            // An indent outside a quote belongs to the quote's block.
            if case .blockQuote = intent.kind { break }
            guard case .listItem(let ordinal) = intent.kind else { continue }
            if place.indent == 0, !markedItems.contains(intent.identity) {
                let ordered = intents.indices.contains(index + 1) && intents[index + 1].kind == .orderedList
                place.marker = (intent.identity, ordered ? "\(ordinal)." : "•")
            }
            place.indent = min(place.indent + Metrics.indent, Metrics.indent * CGFloat(Metrics.deepestLevel))
        }
        return place
    }

    private mutating func appendProse(_ block: Block, font: NSFont, list: ListPlace, gap: CGFloat) {
        let blocks = enclosing(block.intents)
        let color = blocks.isEmpty ? style.text : style.dim
        let paragraph = NSMutableParagraphStyle()
        paragraph.lineSpacing = Metrics.lineSpacing
        paragraph.textBlocks = blocks
        paragraph.headIndent = list.indent
        paragraph.firstLineHeadIndent = list.indent + Self.chipIndent(of: block.runs)
        paragraph.paragraphSpacingBefore = startsBlock(blocks) ? 0 : top(gap)

        var runs = block.runs
        if let item = list.marker {
            markedItems.insert(item.id)
            var marker = item.text
            var markerFont = style.body
            if let first = runs.first, let task = Self.taskMarker(first.text) {
                marker = task
                markerFont = NSFont(name: "AppleSymbols", size: style.body.pointSize + 3) ?? style.body
                let rest = Run(text: String(first.text.dropFirst(4)), intent: first.intent, link: first.link)
                runs.replaceSubrange(0...0, with: rest.text.isEmpty ? [] : [rest])
            }
            paragraph.firstLineHeadIndent = 0
            paragraph.tabStops = [
                NSTextTab(textAlignment: .right, location: list.indent - 7),
                NSTextTab(textAlignment: .left, location: list.indent + Self.chipIndent(of: runs)),
            ]
            append("\t\(marker)\t", font: markerFont, color: style.dim, paragraph: paragraph)
        }
        output.append(text(of: runs, font: font, color: color, paragraph: paragraph))
        append("\n", font: font, color: color, paragraph: paragraph)
    }

    private static func taskMarker(_ text: String) -> String? {
        if text.hasPrefix("[ ] ") { return "☐" }
        return text.hasPrefix("[x] ") || text.hasPrefix("[X] ") ? "☑" : nil
    }

    private static func chipIndent(of runs: [Run]) -> CGFloat {
        runs.first?.intent.contains(.code) == true ? MarkdownLayoutManager.chipPadding : 0
    }

    private func text(
        of runs: [Run], font: NSFont, color: NSColor, paragraph: NSParagraphStyle
    ) -> NSMutableAttributedString {
        let output = NSMutableAttributedString()
        for run in runs {
            var font = font
            var attributes: [NSAttributedString.Key: Any] = [.foregroundColor: color, .paragraphStyle: paragraph]
            if run.intent.contains(.code) {
                font = .monospacedSystemFont(ofSize: font.pointSize - 1, weight: .regular)
                attributes[.backgroundColor] = style.chip
            }
            if run.intent.contains(.stronglyEmphasized) { font = font.adding(.bold) }
            if run.intent.contains(.emphasized) { font = font.adding(.italic) }
            if run.intent.contains(.strikethrough) {
                attributes[.strikethroughStyle] = NSUnderlineStyle.single.rawValue
            }
            // Replies can contain untrusted file and app links.
            if let link = run.link, ["http", "https"].contains(link.scheme?.lowercased()) { attributes[.link] = link }
            attributes[.font] = font
            let isBreak = run.intent.contains(.softBreak) || run.intent.contains(.lineBreak)
            let text = isBreak ? "\n" : run.text.trimmingNewline()
            let start = output.length
            output.append(
                NSAttributedString(
                    string: text.replacingOccurrences(of: "\n", with: Self.lineSeparator), attributes: attributes))
            if run.intent.contains(.code), output.length > start {
                for end in [start - 1, output.length - 1] where end >= 0 {
                    let last = (output.string as NSString).rangeOfComposedCharacterSequence(at: end)
                    output.addAttribute(.kern, value: MarkdownLayoutManager.chipPadding, range: last)
                }
            }
        }
        return output
    }

    private func append(_ text: String, font: NSFont, color: NSColor, paragraph: NSParagraphStyle) {
        output.append(
            NSAttributedString(
                string: text, attributes: [.font: font, .foregroundColor: color, .paragraphStyle: paragraph]))
    }

    private func top(_ gap: CGFloat) -> CGFloat {
        if output.length == 0 { return 0 }
        return followsBareMarker ? Metrics.itemGap : gap
    }

    private mutating func enclosing(_ intents: [PresentationIntent.IntentType]) -> [NSTextBlock] {
        var blocks: [NSTextBlock] = []
        for (index, intent) in intents.enumerated().reversed() {
            guard case .blockQuote = intent.kind, blocks.count < Metrics.deepestLevel else { continue }
            let quote =
                quotes[intent.identity]
                ?? QuoteBar(
                    color: style.quoteBar, top: top(Metrics.blockGap),
                    indent: listPlace(of: Array(intents[(index + 1)...])).indent)
            quotes[intent.identity] = quote
            blocks.append(quote)
        }
        return blocks
    }

    // The block margin already separates its first paragraph from the preceding text.
    private func startsBlock(_ blocks: [NSTextBlock]) -> Bool {
        guard let block = blocks.last, output.length > 0 else { return false }
        let paragraph = output.attribute(.paragraphStyle, at: output.length - 1, effectiveRange: nil)
        return !((paragraph as? NSParagraphStyle)?.textBlocks.contains { $0 === block } ?? false)
    }

    private mutating func appendCode(
        _ code: String, language: String?, in intents: [PresentationIntent.IntentType], indent: CGFloat
    ) {
        let outer = enclosing(intents)
        let label = ["text", "txt", "plaintext", "plain"].contains(language?.lowercased()) ? nil : language
        let card = CodeCard(
            code: code, language: label,
            color: style.hairline, top: startsBlock(outer) ? 0 : top(Metrics.blockGap), indent: indent)
        let advance = ("0" as NSString).size(withAttributes: [.font: style.code]).width
        let blocks = outer + [card]
        let start = output.length
        for line in (code.isEmpty ? " " : code).components(separatedBy: "\n") {
            let paragraph = NSMutableParagraphStyle()
            paragraph.lineSpacing = Metrics.lineSpacing
            paragraph.textBlocks = blocks
            paragraph.defaultTabInterval = advance * 4
            paragraph.tabStops = []
            // Cap the hanging indent so deeply nested code still has room to wrap.
            let leading = line.prefix { $0 == " " || $0 == "\t" }.reduce(0) { $0 + ($1 == "\t" ? 4 : 1) }
            paragraph.headIndent = advance * CGFloat(min(leading, 24) + 2)
            append(line + "\n", font: style.code, color: style.text, paragraph: paragraph)
        }
        for (range, token) in CodeHighlighter.tokens(in: code, language: language) {
            let color =
                switch token {
                case .comment: style.dim
                case .string: style.string
                case .literal: style.literal
                case .keyword: style.keyword
                }
            output.addAttribute(
                .foregroundColor, value: color, range: NSRange(location: start + range.location, length: range.length))
        }
    }

    private mutating func append(
        table cells: ArraySlice<Block>, columns: [PresentationIntent.TableColumn],
        outer: [PresentationIntent.IntentType]
    ) {
        // Foundation omits empty cells and rows.
        var rows: [[Int: (text: NSMutableAttributedString, indent: CGFloat)]] = []
        var widths = Array(repeating: CGFloat(2), count: columns.count)
        var rowID: Int?
        for cell in cells {
            guard cell.intents.count > 1, case .tableCell(let column) = cell.intents[0].kind,
                columns.indices.contains(column)
            else { continue }
            let row = cell.intents[1]
            if row.identity != rowID {
                rowID = row.identity
                rows.append([:])
            }
            let font = row.kind == .tableHeaderRow ? style.body.adding(.bold) : style.body
            let content = text(of: cell.runs, font: font, color: style.text, paragraph: .default)
            let indent = Self.chipIndent(of: cell.runs)
            widths[column] = max(widths[column], (content.size().width + indent).rounded(.up) + 2)
            rows[rows.count - 1][column] = (content, indent)
        }
        let total = widths.reduce(0, +)
        let isNatural = total <= Metrics.naturalTableWidth
        if !isNatural {
            // Reserve space for short columns beside long ones.
            let shares = widths.map { max($0 / total, 0.6 / Double(columns.count)) }
            let sum = shares.reduce(0, +)
            widths = shares.map { 100 * $0 / sum }
        }

        let enclosing = enclosing(outer)
        let gap = startsBlock(enclosing) ? 0 : top(Metrics.blockGap)
        let indent = listPlace(of: outer).indent
        let table = NSTextTable()
        table.numberOfColumns = columns.count
        table.layoutAlgorithm = isNatural ? .automaticLayoutAlgorithm : .fixedLayoutAlgorithm
        for (row, cells) in rows.enumerated() {
            for (column, spec) in columns.enumerated() {
                let block = NSTextTableBlock(
                    table: table, startingRow: row, rowSpan: 1, startingColumn: column, columnSpan: 1)
                block.setContentWidth(widths[column], type: isNatural ? .absolute : .percentage)
                block.setWidth(Metrics.cellPadding, type: .absolute, for: .padding)
                block.setWidth(column == 0 ? 0 : Metrics.cellPadding * 2, type: .absolute, for: .padding, edge: .minX)
                if row == 0 { block.setWidth(gap, type: .absolute, for: .margin, edge: .minY) }
                if column == 0 { block.setWidth(indent, type: .absolute, for: .margin, edge: .minX) }
                if row < rows.count - 1 {
                    block.setWidth(1, type: .absolute, for: .border, edge: .maxY)
                    block.setBorderColor(style.hairline)
                }
                let paragraph = NSMutableParagraphStyle()
                paragraph.lineSpacing = Metrics.lineSpacing
                paragraph.textBlocks = enclosing + [block]
                paragraph.alignment =
                    switch spec.alignment {
                    case .center: .center
                    case .right: .right
                    default: .left
                    }
                if let cell = cells[column] {
                    paragraph.firstLineHeadIndent = cell.indent
                    cell.text.addAttribute(
                        .paragraphStyle, value: paragraph, range: NSRange(location: 0, length: cell.text.length))
                    output.append(cell.text)
                }
                // Trimming the last newline would erase an empty final cell.
                let end = cells[column] == nil ? " \n" : "\n"
                append(end, font: style.body, color: style.text, paragraph: paragraph)
            }
        }
    }
}

extension PresentationIntent.Kind {
    fileprivate var isProse: Bool {
        switch self {
        case .paragraph, .header: true
        default: false
        }
    }

    fileprivate var isList: Bool {
        switch self {
        case .orderedList, .unorderedList: true
        default: false
        }
    }

    fileprivate var isTablePart: Bool {
        switch self {
        case .table, .tableHeaderRow, .tableRow, .tableCell: true
        default: false
        }
    }
}

extension String {
    fileprivate func trimmingNewline() -> String { hasSuffix("\n") ? String(dropLast()) : self }
}
