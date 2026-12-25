import Foundation

struct PaletteCommandSearch {
    let searchesCommandsOnly: Bool
    private let text: Substring

    init(_ query: String, allowsSlash: Bool) {
        searchesCommandsOnly = allowsSlash && query.hasPrefix("/")
        text = searchesCommandsOnly ? query.dropFirst() : query[...]
    }

    func results(in commands: [PaletteCommand]) -> [PaletteCommand] {
        let term = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !term.isEmpty else { return commands }
        if searchesCommandsOnly, term.contains(where: \.isWhitespace) {
            let chats = inlineChats(term, in: commands)
            if !chats.isEmpty { return chats }
        }

        var exact: [PaletteCommand] = []
        var atWordStart: [PaletteCommand] = []
        var partial: [PaletteCommand] = []
        for command in commands {
            switch command.match(term) {
            case .exact: exact.append(command)
            case .wordStart: atWordStart.append(command)
            case .partial: partial.append(command)
            case nil: break
            }
        }
        return exact + atWordStart + partial
    }

    private func inlineChats(_ term: String, in commands: [PaletteCommand]) -> [PaletteCommand] {
        var matches: [PaletteCommand] = []
        var longest = term.startIndex
        for command in commands {
            if command.hasKeyword(term) { return [] }
            guard let prefix = term.range(of: command.title, options: [.anchored, .caseInsensitive]) else { continue }
            let end = prefix.upperBound
            // A full command title takes precedence over a shorter skill name.
            if end == term.endIndex { return [] }
            guard case .useGuide(let guide) = command.action, end >= longest, term[end].isWhitespace else { continue }
            if end > longest {
                matches.removeAll(keepingCapacity: true)
                longest = end
            }
            let message = term[end...].drop(while: \.isWhitespace)
            matches.append(.useGuide(guide, message: String(message)))
        }
        return matches
    }
}

extension PaletteCommand {
    fileprivate enum Match {
        case exact, wordStart, partial
    }

    fileprivate func match(_ term: String) -> Match? {
        if hasKeyword(term) { return .exact }
        var rest = title.startIndex..<title.endIndex
        while let found = title.range(
            of: term, options: [.caseInsensitive, .diacriticInsensitive], range: rest, locale: .current)
        {
            if found == title.startIndex..<title.endIndex { return .exact }
            guard let before = title[..<found.lowerBound].last, before.isLetter || before.isNumber else {
                return .wordStart
            }
            rest = title.index(after: found.lowerBound)..<title.endIndex
        }
        let isPartial =
            title.localizedStandardContains(term) || keywords.contains { $0.localizedStandardContains(term) }
        return isPartial ? .partial : nil
    }

    fileprivate func hasKeyword(_ term: String) -> Bool {
        keywords.contains { $0.localizedCaseInsensitiveCompare(term) == .orderedSame }
    }
}
