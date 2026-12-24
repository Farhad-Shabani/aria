import SwiftUI

struct EnginesPage: View {
    @ObservedObject var state: SetupState

    private var serverRecognizes: Bool { state.inspection.sttRunsOn == .server }

    private static let pickerWidth: CGFloat = 210

    var body: some View {
        CardRow { GroupTitle("Engines") }
        CardRow(isDivided: true) {
            picker(
                "Speech model", state.inspection.sttChoices, $state.selections.sttEngineID,
                note: serverRecognizes
                    ? "Your server recognizes speech. Change this in Settings > Recognition." : nil
            )
            .disabled(serverRecognizes)
        }
        CardRow {
            picker("Text to speech", state.inspection.ttsChoices, $state.selections.ttsEngineID)
        }
        DownloadsSection(state: state)
    }

    private func picker(
        _ title: String, _ engines: [Aria_Setup_V1_Choice], _ key: Binding<String>, note: String? = nil
    ) -> some View {
        let chosen = engines.first { $0.id == key.wrappedValue }
        return HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                if let note {
                    Text(note).setupNote()
                } else if let chosen, !chosen.availabilityDetail.isEmpty {
                    Text(chosen.availabilityDetail)
                        .font(.callout)
                        .foregroundStyle(
                            chosen.availability == .unsupported ? AnyShapeStyle(.failure) : AnyShapeStyle(PaneInk.dim))
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            // Both menus start at one width, so the choices line up, and grow with larger text.
            Picker(title, selection: key) {
                ForEach(engines, id: \.id) { engine in
                    let download = EngineDownload(of: engine, in: state.inspection)
                    Text("\(engine.label)   \(Text(download.brief).foregroundStyle(.secondary))")
                        .accessibilityLabel("\(engine.label), \(download.note ?? download.brief)")
                        .tag(engine.id)
                }
                // settings.toml may name an engine setup does not offer; the
                // picker still needs a row for it.
                if chosen == nil {
                    Text("\(key.wrappedValue) (from your settings)").tag(key.wrappedValue)
                }
            }
            .labelsHidden()
            .frame(minWidth: Self.pickerWidth, alignment: .trailing)
        }
    }
}

private struct GroupTitle: View {
    let title: String

    init(_ title: String) { self.title = title }

    var body: some View {
        Text(title)
            .font(.subheadline.weight(.semibold))
            .foregroundStyle(PaneInk.dim)
            .accessibilityAddTraits(.isHeader)
    }
}

/// The models the chosen engines need, each one a switch.
private struct DownloadsSection: View {
    @ObservedObject var state: SetupState

    var body: some View {
        CardRow { GroupTitle("Downloads") }
            .padding(.top, SetupMetrics.rowPadding)
        let models = SetupState.wanted(state.inspection, state.selections)
        ForEach(models, id: \.id) { model in
            CardRow(isDivided: model.id != models.last?.id) { row(model) }
        }
        CardRow {
            DownloadFooter(total: state.downloadTotal, notes: state.selfFetchingNotes)
                .setupNote()
        }
    }

    /// A downloaded or custom model keeps a disabled switch. Its status sits
    /// in the label, on the name's line, so VoiceOver reads it with the switch
    /// and the card fits without scrolling.
    private func row(_ model: Aria_Setup_V1_Model) -> some View {
        let downloaded = model.files == .complete
        let fixed = downloaded || model.files == .external
        return Toggle(isOn: fixed ? .constant(downloaded) : toggle(model.id)) {
            VStack(alignment: .leading, spacing: 2) {
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Text(model.upgradeAvailable ? "Upgrade \(model.title)" : model.title)
                    Spacer(minLength: 0)
                    Text(Self.status(model)).monospacedDigit().setupNote()
                }
                if model.files == .partial {
                    Text("Partly downloaded. Resumes where it stopped.").setupNote()
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .toggleStyle(.switch)
        .controlSize(.small)
        .disabled(fixed)
    }

    private static func status(_ model: Aria_Setup_V1_Model) -> String {
        if model.files == .complete { return "Downloaded" }
        if model.files == .external { return "Custom model" }
        return ModelSize.download(of: [model])
    }

    private func toggle(_ id: String) -> Binding<Bool> {
        Binding(
            get: { state.downloads.contains(id) },
            set: { on in
                if on { state.downloads.insert(id) } else { state.downloads.remove(id) }
            }
        )
    }
}
