import Foundation

struct PaletteCommandSearch {
    let searchesCommandsOnly: Bool
    private let text: Substring

    init(_ query: String, allowsSlash: Bool) {
        searchesCommandsOnly = allowsSlash && query.hasPrefix("/")
        text = searchesCommandsOnly ? query.dropFirst() : query[...]
    }

    func results(in commands: [PaletteCommand]) -> [PaletteCommand] {
        let term = text.trimmingCharacters(in: .whitespaces)
        guard !term.isEmpty else { return commands }

        var exactKeywords: [PaletteCommand] = []
        var matches: [PaletteCommand] = []
        for command in commands {
            if command.keywords.contains(where: { $0.localizedCaseInsensitiveCompare(term) == .orderedSame }) {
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
}
