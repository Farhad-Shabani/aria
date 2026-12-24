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

        var exactKeywords: [PaletteCommand] = []
        var matches: [PaletteCommand] = []
        for command in commands {
            if command.hasKeyword(term) {
                exactKeywords.append(command)
            } else if command.title.localizedStandardContains(term)
                || command.keywords.contains(where: { $0.localizedStandardContains(term) })
            {
                matches.append(command)
            }
        }
        guard !exactKeywords.isEmpty else { return matches }
        exactKeywords.append(contentsOf: matches)
        return exactKeywords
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
    fileprivate func hasKeyword(_ term: String) -> Bool {
        keywords.contains { $0.localizedCaseInsensitiveCompare(term) == .orderedSame }
    }
}
