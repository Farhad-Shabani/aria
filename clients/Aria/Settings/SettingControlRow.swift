import SwiftUI

/// A setting on its page in the Settings window: a switch or a menu, drawn from its control.
struct SettingControlRow<Accessory: View>: View {
    let row: SettingsRow
    @EnvironmentObject private var store: AllSettings
    @State private var asked: AskedEdit?
    @ViewBuilder let accessory: Accessory

    var body: some View {
        if let control = store.control(row) {
            content(control)
                .disabled(!control.isEnabled)
                .settingsRow(row)
                .asksConsent(for: $asked, in: store)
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
        case .entry, .changesElsewhere:
            LabeledContent {
                if let value = control.value { Text(value) }
            } label: {
                label(control)
            }
        case .unknown:
            LabeledContent {
                ProgressView().controlSize(.small).accessibilityLabel("Loading")
            } label: {
                label(control)
            }
        }
    }

    @ViewBuilder
    private func label(_ control: SettingControl) -> some View {
        Text(row.title)
        if let failure = control.failure {
            NoticeText(notice: failure)
        } else if let explanation = control.explanation {
            Text(explanation)
        }
        accessory
    }

    private func apply(_ edit: SettingEdit) {
        asked = store.apply(edit)
    }
}

extension SettingControlRow where Accessory == EmptyView {
    init(_ row: SettingsRow) {
        self.init(row: row, accessory: { EmptyView() })
    }
}
