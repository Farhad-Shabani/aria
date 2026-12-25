import SwiftUI

/// A setting on its page in the Settings window: a switch or a menu, drawn from its control.
struct SettingRow<Accessory: View>: View {
    let row: SettingsRow
    @EnvironmentObject private var store: SettingsStore
    @State private var asking: SettingEdit?
    /// Shown under the title, such as a wait in progress.
    @ViewBuilder let accessory: Accessory

    var body: some View {
        if let control = store.control(row) {
            content(control)
                .disabled(!control.isEnabled)
                .settingsRow(row)
                .confirmsSetting($asking, in: store)
        }
    }

    @ViewBuilder
    private func content(_ control: SettingControl) -> some View {
        switch control.kind {
        case .toggle(let isOn, let edit):
            Toggle(isOn: Binding(get: { isOn }, set: { if $0 != isOn { apply(edit) } })) { label(control) }
        case .options(let options):
            Picker(
                selection: Binding(
                    get: { options.first(where: \.isChosen)?.id },
                    set: { id in
                        guard let option = options.first(where: { $0.id == id }), !option.isChosen else { return }
                        apply(option.edit)
                    })
            ) {
                ForEach(options) { Text($0.title).tag(Optional($0.id)) }
            } label: {
                label(control)
            }
        case .entry, .page:
            LabeledContent {
                if let value = control.value { Text(value) }
            } label: {
                label(control)
            }
        }
    }

    @ViewBuilder
    private func label(_ control: SettingControl) -> some View {
        Text(row.title)
        if let note = control.note { Text(note) }
        accessory
    }

    private func apply(_ edit: SettingEdit) {
        if !store.apply(edit) { asking = edit }
    }
}

extension SettingRow where Accessory == EmptyView {
    init(_ row: SettingsRow) {
        self.init(row: row, accessory: { EmptyView() })
    }
}

extension View {
    /// Asks before `edit`, which `SettingsStore` wouldn't make without the person's consent.
    func confirmsSetting(_ edit: Binding<SettingEdit?>, in store: SettingsStore) -> some View {
        confirmationDialog(
            "Turn On Memory?",
            isPresented: Binding(get: { edit.wrappedValue != nil }, set: { if !$0 { edit.wrappedValue = nil } }),
            titleVisibility: .visible, presenting: edit.wrappedValue
        ) { asked in
            Button("Turn On") { _ = store.apply(asked, hasConsent: true) }
        } message: { _ in
            Text(
                "Aria sends the requests you speak to Claude to find facts about you. This includes Local Provider chats."
            )
        }
    }
}
