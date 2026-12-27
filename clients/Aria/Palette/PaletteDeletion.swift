import SwiftUI

extension View {
    /// Asks before deleting `entry` from history, since it can’t be undone.
    func confirmingDeletion(
        of entry: Binding<HistoryItem?>, perform delete: @escaping (HistoryItem) -> Void
    ) -> some View {
        confirmationDialog(
            PaletteDeletion.title(entry.wrappedValue?.kind),
            isPresented: Binding(get: { entry.wrappedValue != nil }, set: { if !$0 { entry.wrappedValue = nil } }),
            titleVisibility: .visible,
            presenting: entry.wrappedValue
        ) { entry in
            // Return confirms, so ⌘⌫ then Return deletes, as in Finder.
            Button("Delete", role: .destructive) { delete(entry) }
                .keyboardShortcut(.defaultAction)
            Button("Cancel", role: .cancel) {}
        } message: { entry in
            Text(PaletteDeletion.message(entry))
        }
    }
}

extension View {
    func confirmingDeletion(
        of chat: Binding<ChatKey?>, perform delete: @escaping (ChatKey) -> Void
    ) -> some View {
        confirmationDialog(
            "Delete This Chat?",
            isPresented: Binding(
                get: { chat.wrappedValue != nil }, set: { if !$0 { chat.wrappedValue = nil } }),
            titleVisibility: .visible,
            presenting: chat.wrappedValue
        ) { chat in
            Button("Delete", role: .destructive) { delete(chat) }
                .keyboardShortcut(.defaultAction)
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text("Its questions, replies, and prompt results will be deleted. The assistant keeps its own records.")
        }
    }
}

extension View {
    func confirmingDeletion(
        of session: Binding<SavedSession?>, perform delete: @escaping (SavedSession) -> Void
    ) -> some View {
        confirmationDialog(
            PaletteDeletion.title(.systemTranscription(transcript: "", read: nil)),
            isPresented: Binding(
                get: { session.wrappedValue != nil }, set: { if !$0 { session.wrappedValue = nil } }),
            titleVisibility: .visible,
            presenting: session.wrappedValue
        ) { session in
            Button("Delete", role: .destructive) { delete(session) }
                .keyboardShortcut(.defaultAction)
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text(
                "Its transcript, audio, note, prompt results, and chats will be deleted for good. "
                    + PaletteDeletion.assistantRecords)
        }
    }
}

private enum PaletteDeletion {
    static func title(_ kind: HistoryItem.Kind?) -> String {
        switch kind {
        case .systemTranscription: "Delete This Transcript?"
        case .ask: "Delete This Chat?"
        case .dictation, nil: "Delete This Dictation?"
        }
    }

    static let assistantRecords = "Your assistant keeps its own records of chats."

    static func message(_ entry: HistoryItem) -> String {
        let deletion = "“\(String(entry.name.prefix(80)))” will be deleted for good"
        if case .systemTranscription = entry.kind {
            return deletion + ", with its file, audio, note, prompt results, and chats. " + assistantRecords
        }
        var parts: [String] = []
        if case .available = entry.audio { parts.append("recording") }
        if entry.resultCount > 0 { parts.append("prompt results") }
        return deletion + (parts.isEmpty ? "." : ", with its " + parts.joined(separator: " and ") + ".")
    }
}
