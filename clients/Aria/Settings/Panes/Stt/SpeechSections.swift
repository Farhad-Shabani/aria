import SwiftUI

struct SpeechSections: View {
    @ObservedObject var setup: SetupStatus
    @ObservedObject var engineChange: SttEngineChange
    let download: ModelDownload
    let saved: String
    @EnvironmentObject private var store: AllSettings
    @State private var choice = LanguageChoice()

    private var models: SpeechModels { setup.speechModels }

    private var language: String { choice.waiting ?? saved }

    var body: some View {
        Section {
            Picker(
                SettingsRow.language.title,
                selection: Binding(get: { language }, set: { choose($0) })
            ) {
                ForEach(models.languageChoices(including: saved), id: \.self) {
                    Text(DictationEdits.languageTitle($0)).tag($0)
                }
            }
            .disabled(engineChange.isRunning)
            .settingsRow(.language)
            // A page that opens during a change shows what it ends with.
            .onAppear { if engineChange.isRunning { choice = LanguageChoice(waiting: engineChange.language) } }
            .onChange(of: saved) { choice.waiting = nil }
            .onChange(of: setup.sttRunsOn) { choice.waiting = nil }
            .onChange(of: [models.current, models.language]) { choice.follow(models) }
            .onChange(of: engineChange.isRunning) { _, isRunning in
                guard !isRunning else { return }
                choice.changeEnded(failed: engineChange.hasFailed, in: models)
            }
        } footer: {
            Text(DictationEdits.languageFooter)
        }
        Section {
            SpeechModelPicker(
                setup: setup, engineChange: engineChange, download: download, language: language,
                waiting: choice.waiting, offer: choice.offer(in: models), note: choice.note(in: models))
        } footer: {
            if models.knowsLanguages { Text(modelsFooter) }
        }
    }

    private var modelsFooter: String {
        language == DictationEdits.automaticLanguage
            ? "Shows models that detect the language you speak."
            : "Shows models that understand \(DictationEdits.languageTitle(language))."
    }

    private func choose(_ language: String) {
        guard language != self.language else { return }
        engineChange.forgetFailure()
        switch choice.choose(language, saved: saved, in: models) {
        case .save: _ = store.apply(.daemon(\.sttLanguage, language))
        case .change(let model): engineChange.start(model.id, language: language) { await setup.refresh() }
        case .offer(let model): NSAccessibility.announce(models.note(offering: model, for: language))
        case nil: break
        }
    }
}
