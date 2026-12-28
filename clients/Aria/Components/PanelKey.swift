import AppKit
import Carbon.HIToolbox

struct PanelKey: Equatable {
    /// Text selected on the page takes ⌘C first.
    static let copy = PanelKey(character: "c", modifiers: .command, label: "⌘C")
    static let copyCode = PanelKey(character: "c", modifiers: [.command, .shift], label: "⇧⌘C")
    /// Return sends the follow-up typed on the chat page.
    static let typeText = PanelKey(character: "\r", modifiers: .command, label: "⌘↩")
    /// Selects every question and reply on the chat page. A typed follow-up takes ⌘A first.
    static let selectAll = PanelKey(character: "a", modifiers: .command, label: "⌘A")
    static let rename = PanelKey(character: "e", modifiers: .command, label: "⌘E")
    static let editPrompt = PanelKey(character: "e", modifiers: .command, label: "⌘E")
    /// Return types a row into the app in front. ⌘↩ opens it instead.
    static let open = PanelKey(character: "\r", modifiers: .command, label: "⌘↩")
    /// Return alone types a new line in the instructions.
    static let save = PanelKey(character: "\r", modifiers: .command, label: "⌘↩")
    static let saveAsPrompt = PanelKey(character: "s", modifiers: .command, label: "⌘S")
    static let saveTranscript = PanelKey(character: "s", modifiers: .command, label: "⌘S")
    static let showInFinder = PanelKey(character: "r", modifiers: [.command, .shift], label: "⇧⌘R")
    static let addWord = PanelKey(character: "d", modifiers: .command, label: "⌘D")
    static let delete = PanelKey(character: "\u{7F}", modifiers: .command, label: "⌘⌫")
    static let transcribeAgain = PanelKey(character: "r", modifiers: .command, label: "⌘R")
    static let tab = PanelKey(character: "\t", modifiers: [], label: "⇥")
    static let actions = PanelKey(character: "k", modifiers: .command, label: "⌘K")
    static let stop = PanelKey(character: ".", modifiers: .command, label: "⌘.")
    static let retry = PanelKey(character: "r", modifiers: .command, label: "⌘R")
    static let restart = PanelKey(character: "r", modifiers: .command, label: "⌘R")
    /// Not Return, which opened the page: a held or doubled Return would turn it on unasked.
    static let turnOn = PanelKey(character: "\r", modifiers: .command, label: "⌘↩")
    static let settings = PanelKey(character: ",", modifiers: .command, label: "⌘,")
    /// ⌃N and ⌃P move through a list, as in other pickers on macOS.
    static let next = PanelKey(character: "n", modifiers: .control, label: "⌃N")
    static let previous = PanelKey(character: "p", modifiers: .control, label: "⌃P")
    /// ⌃Tab and ⌃⇧Tab step through the section pills, as through tabs.
    static let nextSection = PanelKey(character: "\t", modifiers: .control, label: "⌃⇥")
    static let previousSection = PanelKey(character: "\u{19}", modifiers: [.control, .shift], label: "⌃⇧⇥")
    static let escape = PanelKey(character: "\u{1B}", modifiers: [], label: "⎋")
    static let returnToSearch = PanelKey(character: "\u{1B}", modifiers: .command, label: "⌘⎋")
    /// The search, title, and follow-up fields handle Return themselves. The entry and result
    /// pages match it too, so Return works wherever focus is.
    static let `return` = PanelKey(character: "\r", modifiers: [], label: "↩")
    private static let keypadEnter = PanelKey(character: "\u{3}", modifiers: [], label: "⌅")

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

    static func step(for event: NSEvent) -> Int? {
        if next.matches(event) { return 1 }
        if previous.matches(event) { return -1 }
        return nil
    }

    static func arrowStep(for event: NSEvent) -> Int? { arrowStep(for: event, modifiers: []) }

    static func extendStep(for event: NSEvent) -> Int? { arrowStep(for: event, modifiers: .shift) }

    private static func arrowStep(for event: NSEvent, modifiers: NSEvent.ModifierFlags) -> Int? {
        guard event.modifierFlags.intersection(chordModifiers) == modifiers else { return nil }
        switch Int(event.keyCode) {
        case kVK_DownArrow: return 1
        case kVK_UpArrow: return -1
        default: return nil
        }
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
