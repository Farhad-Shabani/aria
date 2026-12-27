import Foundation

enum CodeHighlighter {
    enum Token {
        case comment, string, literal, keyword
    }

    private struct Syntax {
        var lineComments = ["//"]
        var hasBlockComments = true
        // Two Rust lifetimes can look like a single-quoted string.
        var apostropheIsCharacter = false
        var keywords = CodeHighlighter.keywords
    }

    static func tokens(in code: String, language: String?) -> [(range: NSRange, token: Token)] {
        guard let syntax = syntax(for: language) else { return [] }
        let text = Array(code.utf16)
        var found: [(NSRange, Token)] = []
        var index = 0

        func starts(_ mark: String) -> Bool { text[index...].starts(with: mark.utf16) }
        func close(_ start: Int, _ token: Token) {
            found.append((NSRange(location: start, length: index - start), token))
        }

        while index < text.count {
            let start = index
            let unit = text[index]
            // Keep the # in ${#name} and URL fragments out of comments.
            let startsWord = index == 0 || isSpace(text[index - 1])
            if syntax.lineComments.contains(where: { starts($0) && ($0 != "#" || startsWord) }) {
                while index < text.count, text[index] != newline { index += 1 }
                close(start, .comment)
            } else if syntax.hasBlockComments, starts("/*") {
                index += 2
                while index < text.count, !starts("*/") { index += 1 }
                index = min(index + 2, text.count)
                close(start, .comment)
            } else if unit == quote || unit == backtick || unit == apostrophe {
                let isCharacter = unit == apostrophe && syntax.apostropheIsCharacter
                guard let end = stringEnd(in: text, from: index),
                    !isCharacter || holdsOne(text[(index + 1)..<(end - 1)])
                else {
                    index += 1
                    continue
                }
                index = end
                close(start, .string)
            } else if unit == backslash {
                // Treating escaped quotes as openers can rescan the whole line for each one.
                index = min(index + 2, text.count)
            } else if isWord(unit) {
                while index < text.count, isWord(text[index]) { index += 1 }
                let word = String(decoding: text[start..<index], as: UTF16.self)
                if isDigit(unit) || literals.contains(word) {
                    close(start, .literal)
                } else if syntax.keywords.contains(word) {
                    close(start, .keyword)
                }
            } else {
                index += 1
            }
        }
        return found
    }

    private static func stringEnd(in text: [UInt16], from start: Int) -> Int? {
        var index = start + 1
        while index < text.count, text[index] != newline {
            if text[index] == text[start] { return index + 1 }
            index += text[index] == backslash ? 2 : 1
        }
        return nil
    }

    private static func holdsOne(_ units: ArraySlice<UInt16>) -> Bool {
        units.first == backslash || String(decoding: units, as: UTF16.self).count == 1
    }

    private static func syntax(for language: String?) -> Syntax? {
        switch language?.lowercased() {
        case "swift", "rust", "rs", "c", "cpp", "c++", "objc", "go", "java", "kotlin", "kt", "cs", "csharp", "scala",
            "zig":
            Syntax(apostropheIsCharacter: true)
        case "js", "jsx", "javascript", "ts", "tsx", "typescript", "dart", "proto", "protobuf": Syntax()
        case "json", "jsonc": Syntax(keywords: [])
        case "css", "scss": Syntax(lineComments: [], keywords: [])
        case "php": Syntax(lineComments: ["//", "#"])
        case "sql": Syntax(lineComments: ["--"], keywords: sqlKeywords)
        case "lua", "haskell", "hs": Syntax(lineComments: ["--"], hasBlockComments: false)
        case "py", "python", "rb", "ruby", "sh", "bash", "zsh", "shell", "fish", "yaml", "yml", "toml", "ini",
            "make", "makefile", "dockerfile", "r", "elixir", "perl":
            Syntax(lineComments: ["#"], hasBlockComments: false)
        default: nil
        }
    }

    private static let newline = UInt16(ascii: "\n")
    private static let quote = UInt16(ascii: "\"")
    private static let apostrophe = UInt16(ascii: "'")
    private static let backtick = UInt16(ascii: "`")
    private static let backslash = UInt16(ascii: "\\")

    private static func isSpace(_ unit: UInt16) -> Bool { unit == newline || unit == 32 || unit == 9 }
    private static func isDigit(_ unit: UInt16) -> Bool { (48...57).contains(unit) }
    private static func isWord(_ unit: UInt16) -> Bool {
        isDigit(unit) || (65...90).contains(unit) || (97...122).contains(unit) || unit == 95 || unit > 127
    }

    private static let literals: Set = [
        "true", "false", "nil", "null", "None", "True", "False", "undefined", "self", "Self", "this", "super",
    ]
    private static let keywords: Set = [
        "abstract", "actor", "and", "as", "async", "await", "break", "case", "catch", "class", "const", "continue",
        "crate", "def", "default", "defer", "del", "do", "done", "echo", "elif", "else", "end", "enum", "esac",
        "except", "export", "extends", "extension", "fi", "final", "finally", "fn", "for", "from", "func", "function",
        "go", "guard", "if", "impl", "implements", "import", "in", "init", "interface", "internal", "is", "lambda",
        "let", "local", "loop", "match", "mod", "mut", "new", "not", "or", "override", "package", "pass", "private",
        "protected", "protocol", "pub", "public", "raise", "ref", "return", "select", "static", "struct", "switch",
        "then", "throw", "throws", "trait", "try", "type", "typealias", "unsafe", "use", "var", "void", "where",
        "while", "with", "yield",
    ]
    private static let sqlKeywords: Set<String> = {
        let words = [
            "select", "from", "where", "and", "or", "not", "insert", "into", "values", "update", "set", "delete",
            "create", "table", "index", "drop", "alter", "join", "left", "right", "inner", "outer", "on", "as",
            "group", "by", "order", "having", "limit", "offset", "union", "all", "distinct", "case", "when", "then",
            "else", "end", "is", "in", "like", "between", "exists", "primary", "key", "with",
        ]
        return Set(words + words.map { $0.uppercased() })
    }()
}

extension UInt16 {
    fileprivate init(ascii: Unicode.Scalar) { self = UInt16(UInt8(ascii: ascii)) }
}
