import SwiftUI

/// What the person agrees to before a change that can send more of their text off their Mac.
struct SettingConsent: Equatable {
    static let memory = SettingConsent(
        title: "Turn On Memory?",
        message:
            "Aria sends the requests you speak to Claude to find facts about you. This includes Local Provider chats.",
        action: "Turn On")

    static func modelServer(_ server: String) -> SettingConsent {
        SettingConsent(
            title: "Change Model Server?",
            message: "Use \(server)? The new server also handles text cleanup and receives earlier messages when you "
                + "resume a local chat. It may send this text off your Mac.",
            action: "Change Server")
    }

    let title: String
    let message: String
    let action: String
}

/// An edit that waits for the person to agree.
struct AskedEdit: Equatable {
    let edit: SettingEdit
    let consent: SettingConsent
}

extension View {
    func asksConsent<Subject>(
        for asked: Binding<Subject?>, _ consent: @escaping (Subject) -> SettingConsent,
        agree: @escaping (Subject) -> Void
    ) -> some View {
        confirmationDialog(
            asked.wrappedValue.map(consent)?.title ?? "",
            isPresented: Binding(get: { asked.wrappedValue != nil }, set: { if !$0 { asked.wrappedValue = nil } }),
            titleVisibility: .visible, presenting: asked.wrappedValue
        ) { subject in
            // Return opens this from the search bar, so a second Return must not agree. Giving Cancel
            // the Return key instead would take away its Esc. The message says which key does agree.
            Button(consent(subject).action) { agree(subject) }
                .keyboardShortcut(.return, modifiers: .command)
            Button("Cancel", role: .cancel) {}
        } message: { subject in
            Text("\(consent(subject).message)\n\nPress Command-Return to agree.")
        }
    }

    func asksConsent(for asked: Binding<AskedEdit?>, in store: AllSettings) -> some View {
        asksConsent(for: asked, \.consent) { _ = store.apply($0.edit, hasConsent: true) }
    }
}
