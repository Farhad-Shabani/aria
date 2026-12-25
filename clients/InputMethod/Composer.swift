import Foundation

@MainActor
protocol MarkedTextField: AnyObject {
    var markedRange: NSRange { get }
    var selectedRange: NSRange { get }
    /// Replaces the marked text, or marks `text` at the caret.
    func mark(_ text: String)
    /// Replaces the marked text with text that is no longer marked.
    func insert(_ text: String)
}

enum CompositionOutcome {
    case applied
    /// Not carried out. Words already in the field stay.
    case refused
    case unconfirmed
}

@MainActor
final class Composer {
    private struct Composition {
        let id: UInt64
        var text: String
        let field: any MarkedTextField

        /// VS Code can report wrong positions for marked text, so only its
        /// length is compared.
        @MainActor var isIntact: Bool {
            field.hasMarkedText && field.markedRange.length == text.utf16.count
        }
    }

    private static let pollInterval = Duration.milliseconds(3)

    /// Under half the daemon's wait for an answer, since a command can queue
    /// behind another.
    private let settleLimit: Duration
    private var composition: Composition?
    /// IDs only grow on one daemon, so a late command can't reopen an ended
    /// composition.
    private var lastEnded: UInt64?

    init(settleLimit: Duration = .milliseconds(250)) {
        self.settleLimit = settleLimit
    }

    func compose(_ text: String, id: UInt64, in field: (any MarkedTextField)?) async -> CompositionOutcome {
        if let composition, composition.id != id { keep() }
        guard let field, !text.isEmpty, lastEnded.map({ id > $0 }) ?? true else { return .refused }
        if let composition {
            guard composition.field === field, composition.isIntact else {
                keep()
                return .refused
            }
        } else {
            let caret = field.selectedRange
            guard !field.hasMarkedText, caret.location != NSNotFound, caret.length == 0 else {
                return .refused
            }
        }
        composition = Composition(id: id, text: text, field: field)
        field.mark(text)
        return await settles { [weak self] in
            guard let composition = self?.composition, composition.id == id else { return false }
            return composition.isIntact
        }
    }

    func keep(id: UInt64) async -> CompositionOutcome {
        guard let composition, composition.id == id, composition.field.hasMarkedText else {
            end(id)
            return .refused
        }
        keep()
        return await settles { !composition.field.hasMarkedText }
    }

    func remove(id: UInt64) async -> CompositionOutcome {
        guard let composition, composition.id == id else {
            end(id)
            return .refused
        }
        guard composition.isIntact else {
            keep()
            return .refused
        }
        let field = composition.field
        end(id)
        field.mark("")
        return await settles { !field.hasMarkedText }
    }

    func leave(_ field: any MarkedTextField) {
        if composition?.field === field { keep() }
    }

    /// The next daemon numbers its compositions from the start again.
    func detach() {
        keep()
        lastEnded = nil
    }

    func keep() {
        guard let composition else { return }
        end(composition.id)
        let field = composition.field
        // A click can make the app keep the words by itself. Inserting them
        // then would type them twice.
        guard field.hasMarkedText else { return }
        field.insert(composition.text)
    }

    private func end(_ id: UInt64) {
        if composition?.id == id { composition = nil }
        lastEnded = max(lastEnded ?? id, id)
    }

    private func settles(_ isSettled: () -> Bool) async -> CompositionOutcome {
        let clock = ContinuousClock()
        let deadline = clock.now + settleLimit
        while !isSettled() {
            guard clock.now < deadline else { return .unconfirmed }
            try? await Task.sleep(for: Self.pollInterval)
        }
        return .applied
    }
}

extension MarkedTextField {
    fileprivate var hasMarkedText: Bool {
        let marked = markedRange
        return marked.location != NSNotFound && marked.length > 0
    }
}
