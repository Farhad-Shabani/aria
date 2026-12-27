import AppKit
import Carbon.HIToolbox

struct PaletteKey: Equatable {
    /// Text selected on the page takes ⌘C first.
    static let copy = PaletteKey(character: "c", modifiers: .command, label: "⌘C")
    static let copyCode = PaletteKey(character: "c", modifiers: [.command, .shift], label: "⇧⌘C")
    /// Return sends the follow-up typed on the chat page.
    static let typeText = PaletteKey(character: "\r", modifiers: .command, label: "⌘↩")
    /// Selects every question and reply on the chat page. A typed follow-up takes ⌘A first.
    static let selectAll = PaletteKey(character: "a", modifiers: .command, label: "⌘A")
    static let rename = PaletteKey(character: "e", modifiers: .command, label: "⌘E")
    static let editPrompt = PaletteKey(character: "e", modifiers: .command, label: "⌘E")
    /// Return types a row into the app in front. ⌘↩ opens it instead.
    static let open = PaletteKey(character: "\r", modifiers: .command, label: "⌘↩")
    /// Return alone types a new line in the instructions.
    static let save = PaletteKey(character: "\r", modifiers: .command, label: "⌘↩")
    static let saveAsPrompt = PaletteKey(character: "s", modifiers: .command, label: "⌘S")
    static let saveTranscript = PaletteKey(character: "s", modifiers: .command, label: "⌘S")
    static let showInFinder = PaletteKey(character: "r", modifiers: [.command, .shift], label: "⇧⌘R")
    static let addWord = PaletteKey(character: "d", modifiers: .command, label: "⌘D")
    static let delete = PaletteKey(character: "\u{7F}", modifiers: .command, label: "⌘⌫")
    static let transcribeAgain = PaletteKey(character: "r", modifiers: .command, label: "⌘R")
    static let tab = PaletteKey(character: "\t", modifiers: [], label: "⇥")
    static let actions = PaletteKey(character: "k", modifiers: .command, label: "⌘K")
    static let stop = PaletteKey(character: ".", modifiers: .command, label: "⌘.")
    static let retry = PaletteKey(character: "r", modifiers: .command, label: "⌘R")
    static let restart = PaletteKey(character: "r", modifiers: .command, label: "⌘R")
    /// Not Return, which opened the page: a held or doubled Return would turn it on unasked.
    static let turnOn = PaletteKey(character: "\r", modifiers: .command, label: "⌘↩")
    static let settings = PaletteKey(character: ",", modifiers: .command, label: "⌘,")
    /// ⌃N and ⌃P move through a list, as in other pickers on macOS.
    static let next = PaletteKey(character: "n", modifiers: .control, label: "⌃N")
    static let previous = PaletteKey(character: "p", modifiers: .control, label: "⌃P")
    /// ⌃Tab and ⌃⇧Tab step through the section pills, as through tabs.
    static let nextSection = PaletteKey(character: "\t", modifiers: .control, label: "⌃⇥")
    static let previousSection = PaletteKey(character: "\u{19}", modifiers: [.control, .shift], label: "⌃⇧⇥")
    static let escape = PaletteKey(character: "\u{1B}", modifiers: [], label: "⎋")
    static let returnToSearch = PaletteKey(character: "\u{1B}", modifiers: .command, label: "⌘⎋")
    /// The search, title, and follow-up fields handle Return themselves. The entry and result
    /// pages match it too, so Return works wherever focus is.
    static let `return` = PaletteKey(character: "\r", modifiers: [], label: "↩")
    private static let keypadEnter = PaletteKey(character: "\u{3}", modifiers: [], label: "⌅")

    /// Caps Lock is held state, not part of the chord.
    static let chordModifiers: NSEvent.ModifierFlags = [.command, .option, .control, .shift]

    let character: Character
    let modifiers: NSEvent.ModifierFlags
    let label: String

    static func submits(_ event: NSEvent) -> Bool {
        `return`.matches(event) || keypadEnter.matches(event)
    }

    func matches(_ event: NSEvent) -> Bool {
        event.modifierFlags.intersection(Self.chordModifiers) == modifiers
            && event.charactersIgnoringModifiers?.lowercased().first == character
    }

    // Aria sends dictated digits with the A key's code.
    static func digit(of event: NSEvent) -> Int? {
        guard Int(event.keyCode) != kVK_ANSI_A, let character = event.charactersIgnoringModifiers?.first,
            character.isASCII
        else { return nil }
        return character.wholeNumberValue
    }
}

extension NSEvent {
    /// Asking any other kind of event whether it repeats raises an exception.
    var isHeldKey: Bool { type == .keyDown && isARepeat }
}
