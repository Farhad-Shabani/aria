import Foundation

/// Something found by typing part of its title or a keyword.
protocol Searchable {
    var title: String { get }
    var keywords: [String] { get }
}

extension Sequence where Element: Searchable {
    /// The elements `term` finds: those it names in full, then those with a word in the title that
    /// starts with it, then the rest. Each group keeps the sequence's order.
    func matching(_ term: String) -> [Element] {
        var exact: [Element] = []
        var atWordStart: [Element] = []
        var partial: [Element] = []
        for element in self {
            switch element.match(term) {
            case .exact: exact.append(element)
            case .wordStart: atWordStart.append(element)
            case .partial: partial.append(element)
            case nil: break
            }
        }
        return exact + atWordStart + partial
    }
}

private enum SearchMatch {
    case exact, wordStart, partial
}

extension Searchable {
    func hasKeyword(_ term: String) -> Bool {
        keywords.contains { $0.localizedCaseInsensitiveCompare(term) == .orderedSame }
    }

    fileprivate func match(_ term: String) -> SearchMatch? {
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
}
