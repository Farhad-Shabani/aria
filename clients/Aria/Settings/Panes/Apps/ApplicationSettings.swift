import SwiftUI

/// One app's page inside Apps.
struct ApplicationSettings: View {
    let bundleID: String
    let settings: DaemonSettings

    var body: some View {
        SettingsForm(settings: settings) { editor in
            let apps = editor.snapshot.applicationOverrides
            if let overrides = ApplicationOverrideEdits.overrides(for: bundleID, in: apps) {
                let app = InstalledApp.lookUp(bundleID)
                let excluded = ApplicationOverrideEdits.isExcluded(bundleID, in: apps)
                ItemPage(title: app.name) {
                    Image(nsImage: app.icon)
                        .resizable()
                        .frame(width: SettingsMetrics.headerIconSide, height: SettingsMetrics.headerIconSide)
                        .accessibilityHidden(true)
                } accessory: {
                    Toggle("Aria in \(app.name)", isOn: isOn(excluded, editor))
                        .labelsHidden()
                        .toggleStyle(.switch)
                } content: {
                    Section {
                        if !excluded {
                            ForEach(AppSetting.allCases, id: \.self) { setting in
                                control(setting, overrides: overrides, editor)
                            }
                        }
                    }
                    // Aria can offer this while the app isn't in front, so the switch shows even with Aria
                    // off in the app.
                    Section {
                        Toggle(SettingsRow.callAlerts.title, isOn: callAlerts(editor))
                    }
                }
            }
        }
    }

    /// On clears the app's own choice when the switch for all apps is on. Off is always saved.
    private func callAlerts(_ editor: SettingsEditor) -> Binding<Bool> {
        let bundleID = bundleID
        let all = editor.snapshot.transcriptionCallAlerts
        return Binding(
            get: {
                ApplicationOverrideEdits.areCallAlertsOn(
                    for: bundleID, in: editor.snapshot.applicationOverrides, otherwise: all)
            },
            set: { isOn in
                let choice = isOn && all ? nil : isOn
                editor.editLatest(\.applicationOverrides, \.applicationOverrides) {
                    ApplicationOverrideEdits.setCallAlerts(choice, for: bundleID, in: &$0)
                }
            }
        )
    }

    private func isOn(_ excluded: Bool, _ editor: SettingsEditor) -> Binding<Bool> {
        let bundleID = bundleID
        return Binding(
            get: { !excluded },
            set: { on in
                editor.editLatest(\.applicationOverrides, \.applicationOverrides) {
                    ApplicationOverrideEdits.setExcluded(!on, for: bundleID, in: &$0)
                }
            }
        )
    }

    @ViewBuilder
    private func control(
        _ setting: AppSetting,
        overrides: Aria_Daemon_V1_DictationOverrides,
        _ editor: SettingsEditor
    ) -> some View {
        let global = editor.snapshot
        switch setting {
        case .output:
            picker(
                setting.title,
                modes: DictationEdits.outputModes,
                chosen: overrides.hasOutputMode ? overrides.outputMode : nil,
                dictation: global.outputMode,
                title: \.title,
                editor,
                ApplicationOverrideEdits.setOutput
            )
        case .delivery:
            let output = overrides.hasOutputMode ? overrides.outputMode : global.outputMode
            let canStream =
                DictationEdits.streamingUnavailable(for: output, in: editor.settings.streamingUnavailable) == nil
            picker(
                setting.title,
                modes: DictationEdits.deliveryModes,
                chosen: canStream ? (overrides.hasDeliveryMode ? overrides.deliveryMode : nil) : .complete,
                dictation: global.deliveryMode,
                title: \.title,
                editor,
                ApplicationOverrideEdits.setDelivery
            )
            .disabled(!canStream)
        }
    }

    /// Lists each mode once. Dictation's own choice is marked Default and
    /// picking it clears the app's setting.
    private func picker<Mode: Hashable>(
        _ label: String,
        modes: [Mode],
        chosen: Mode?,
        dictation: Mode,
        title: KeyPath<Mode, String>,
        _ editor: SettingsEditor,
        _ edit: @escaping (Mode?, String, inout Aria_Daemon_V1_ApplicationOverrides) -> Void
    ) -> some View {
        let bundleID = bundleID
        let selection = Binding(
            get: { ApplicationOverrideEdits.choice(chosen, dictation: dictation) },
            set: { mode in
                editor.editLatest(\.applicationOverrides, \.applicationOverrides) { edit(mode, bundleID, &$0) }
            }
        )
        return Picker(label, selection: selection) {
            ForEach(modes, id: \.self) { mode in
                let isDefault = mode == dictation
                Text(isDefault ? "\(mode[keyPath: title]) (Default)" : mode[keyPath: title])
                    .tag(isDefault ? nil : Optional(mode))
            }
        }
    }
}
