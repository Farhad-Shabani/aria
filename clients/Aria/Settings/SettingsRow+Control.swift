import Foundation

struct SettingValues {
    /// Nil until the daemon answers.
    var daemon: Aria_Daemon_V1_Settings?
    var streamingUnavailable: [Aria_Daemon_V1_StreamingUnavailableOutput] = []
    var transcriptsDir = ""
    var assistantName: String?
    /// The chosen assistant, or Aria's default. `nil` until the daemon says.
    var assistantInUse: Aria_Daemon_V1_AssistantId?
    var hasDaemonFailed = false
    var local: Set<LocalSetting> = []
    var microphones: MicrophoneList?
    var microphoneNames: [String: String] = [:]
    var microphoneFailure: String?
    var speechModels = SpeechModels()
    var runsOn = RunsOn.local
    var downloadedBytes: UInt64 = 0
    var hasOwnerVoice = false
    var ownVoiceSummary: String?
    /// Nil while nothing knows, which is not the same as off.
    var isPhonePairingOn: Bool?
    var isPhonePairingBusy = false
    /// The speech model a running change ends with.
    var changingSpeechModel: String?
    var speechModelFailure: String?
    var offersStats = false
}

extension SettingsRow {
    /// Nil on a Mac or with a daemon that doesn't offer the setting.
    @MainActor func control(in values: SettingValues) -> SettingControl? {
        guard isAvailable else { return nil }
        if let control = appControl(in: values) { return control }
        guard let settings = values.daemon else { return SettingControl(kind: .unknown) }
        return daemonControl(settings, in: values)
    }

    /// Settings that don't wait for the daemon's.
    private func appControl(in values: SettingValues) -> SettingControl? {
        switch self {
        case .openAtLogin: local(.openAtLogin, in: values)
        case .showStatusPill: local(.statusPill, in: values)
        case .glass: local(.glass, in: values)
        case .showInlinePreview: local(.inlinePreview, in: values)
        case .showCaptions: local(.captions, in: values)
        case .checkForUpdates: local(.checkForUpdates, in: values)
        case .installUpdates:
            local(
                .installUpdates, in: values,
                offReason: values.local.contains(.checkForUpdates) ? nil : Self.turnOnFirst(.checkForUpdates))
        case .phonePairing:
            if let isOn = values.isPhonePairingOn {
                SettingControl(
                    kind: .toggle(isOn: isOn, edit: .phonePairing(!isOn)),
                    isBusy: values.isPhonePairingBusy)
            } else {
                SettingControl(kind: .unknown)
            }
        case .assistant: SettingControl(kind: .changesElsewhere(value: Self.assistant(in: values)))
        case .storage: SettingControl(kind: .changesElsewhere(value: ModelSize.text(values.downloadedBytes)))
        case .speechModel where values.runsOn == .server:
            SettingControl(
                kind: .changesElsewhere(value: "Your server"),
                offReason: "Your server recognizes speech and chooses the model.")
        case .speechModel:
            SettingControl(
                kind: .changesElsewhere(
                    value: values.speechModels.shown(changingTo: values.changingSpeechModel)?.label))
        case .serverRecognition: SettingControl(kind: .changesElsewhere(value: values.runsOn == .server ? "On" : "Off"))
        case .ariaSetup: SettingControl(kind: .changesElsewhere(value: nil))
        case .speakingRate, .deliver, .output, .cleanUpText, .microphone, .muteWhileRecording, .keepMicrophoneOpen,
            .returnSends, .autoStop, .language, .onlyTypeMyVoice, .useProjectVocabulary, .vocabularyFolder, .ariaKey,
            .openAria, .ask, .saveHistory, .keepAudio, .transcriptsFolder, .callAlerts, .afterCall, .memory,
            .keepUsageStats, .phoneReturn:
            nil
        }
    }

    @MainActor private func daemonControl(_ settings: Aria_Daemon_V1_Settings, in values: SettingValues)
        -> SettingControl?
    {
        switch self {
        case .speakingRate:
            return SettingControl(kind: .entry(Self.speakingRate(settings.ttsRate)))
        case .deliver:
            let unavailable = DictationEdits.streamingUnavailable(
                for: settings.outputMode, in: values.streamingUnavailable)
            let reason = unavailable?.explanation(model: values.speechModels.currentLabel)
            return .options(
                \.deliveryMode, DictationEdits.deliveryModes,
                chosen: DictationEdits.shownDelivery(settings.deliveryMode, canStream: unavailable == nil),
                offReason: reason, title: \.title)
        case .output:
            return .options(\.outputMode, DictationEdits.outputModes, chosen: settings.outputMode, title: \.title)
        case .cleanUpText: return .toggle(\.cleanupEnabled, isOn: settings.cleanupEnabled, note: help)
        case .microphone:
            let choices = Microphones.choices(
                listed: values.microphones, chosen: settings.microphone, names: values.microphoneNames)
            let note = Microphones.caption(
                listed: values.microphones, chosen: settings.microphone, names: values.microphoneNames)
            let options = choices.map { choice in
                SettingOption(
                    id: choice.id, title: choice.title, isChosen: choice.id == settings.microphone,
                    edit: .daemon(\.microphone, choice.id))
            }
            return SettingControl(kind: .options(options), note: note, failure: values.microphoneFailure)
        case .muteWhileRecording: return .toggle(\.muteSound, isOn: settings.muteSound, note: help)
        case .keepMicrophoneOpen: return .toggle(\.holdMicrophone, isOn: settings.holdMicrophone, note: help)
        case .returnSends: return .toggle(\.returnSends, isOn: settings.returnSends, note: help)
        case .autoStop:
            return .options(
                \.autoStopMs, DictationEdits.autoStopChoices(including: settings.autoStopMs),
                chosen: settings.autoStopMs, note: help, title: DictationEdits.autoStopTitle)
        case .language:
            let models = values.speechModels
            let options = models.languageChoices(including: settings.sttLanguage).map { language in
                let title = DictationEdits.languageTitle(language)
                switch LanguageChoice.Step.resolve(language, saved: settings.sttLanguage, in: models) {
                case .save:
                    return SettingOption(
                        id: language, title: title, isChosen: language == settings.sttLanguage,
                        edit: .language(language))
                case .change(let model):
                    return SettingOption(
                        id: language, title: title, isChosen: false, edit: .speechModel(model, language: language))
                case .offer(let model):
                    return SettingOption(
                        id: language, title: title, isChosen: false, edit: .speechModel(model, language: language),
                        downloadSize: model.size)
                }
            }
            return SettingControl(
                kind: .options(options), failure: values.speechModelFailure, isBusy: values.changingSpeechModel != nil)
        case .onlyTypeMyVoice:
            // It can still turn off when the owner's voice is gone, so a stale setting clears.
            return .toggle(
                \.ownVoiceOnly, isOn: settings.ownVoiceOnly, note: values.ownVoiceSummary,
                offReason: values.hasOwnerVoice || settings.ownVoiceOnly
                    ? nil
                    : values.ownVoiceSummary ?? "Set up your voice first.")
        case .useProjectVocabulary: return .toggle(\.vocabularyEnabled, isOn: settings.vocabularyEnabled)
        case .vocabularyFolder:
            let folder = settings.hasVocabularyDir ? settings.vocabularyDir : nil
            return SettingControl(
                kind: .changesElsewhere(
                    value: folder.map { ($0 as NSString).abbreviatingWithTildeInPath } ?? "No folder chosen"),
                offReason: settings.vocabularyEnabled ? nil : Self.turnOnFirst(.useProjectVocabulary))
        case .ariaKey:
            // An unknown stored key shows as Right Option, but turned off so it stays untouched.
            return .options(
                \.ariaKey, AriaKey.allCases.map(\.wire), chosen: (settings.storedAriaKey ?? .default).wire,
                offReason: settings.storedAriaKey == nil ? "This version of Aria doesn’t know your Aria key." : nil
            ) { AriaKey(wire: $0)?.title ?? "Unknown" }
        case .openAria:
            return SettingControl(
                kind: .changesElsewhere(value: Self.title(of: settings.promptListShortcut, in: settings)))
        case .ask:
            return SettingControl(kind: .changesElsewhere(value: Self.title(of: settings.askShortcut, in: settings)))
        case .saveHistory: return .toggle(\.historyEnabled, isOn: settings.historyEnabled, note: help)
        case .keepAudio:
            return .toggle(
                \.historyKeepAudio, isOn: settings.historyKeepAudio, note: help,
                offReason: settings.historyEnabled ? nil : Self.turnOnFirst(.saveHistory))
        case .transcriptsFolder:
            // A daemon from before this row sends none.
            guard !values.transcriptsDir.isEmpty else { return nil }
            return SettingControl(
                kind: .changesElsewhere(value: (values.transcriptsDir as NSString).abbreviatingWithTildeInPath))
        case .callAlerts:
            return .toggle(\.transcriptionCallAlerts, isOn: settings.transcriptionCallAlerts)
        case .afterCall: return Self.afterCall(settings, in: values)
        case .memory: return .toggle(\.memoryEnabled, isOn: settings.memoryEnabled)
        case .keepUsageStats:
            return values.offersStats ? .toggle(\.statsEnabled, isOn: settings.statsEnabled) : nil
        case .phoneReturn:
            return .toggle(
                \.phoneSubmits, isOn: settings.phoneSubmits, note: help,
                offReason: values.isPhonePairingOn == false ? Self.turnOnFirst(.phonePairing) : nil)
        case .openAtLogin, .assistant, .showStatusPill, .glass, .showInlinePreview, .showCaptions, .storage,
            .ariaSetup, .speechModel, .serverRecognition, .phonePairing, .checkForUpdates, .installUpdates:
            return nil
        }
    }

    private func local(
        _ setting: LocalSetting, in values: SettingValues, offReason: String? = nil
    ) -> SettingControl {
        let isOn = values.local.contains(setting)
        return SettingControl(
            kind: .toggle(isOn: isOn, edit: .local(setting, !isOn)), note: help, offReason: offReason)
    }

    private static func afterCall(_ settings: Aria_Daemon_V1_Settings, in values: SettingValues) -> SettingControl {
        let prompts = settings.prompts.entries.filter(\.enabled)
        // A chosen prompt that is gone or off runs nothing, so the row shows Nothing.
        let stored = AfterCallPrompt(settings.transcriptionAfterCall)
        let chosen = stored.name(among: prompts) == nil ? .nothing : stored
        let choices: [(prompt: AfterCallPrompt, title: String)] =
            [(.builtInNote, PromptSource.builtInNoteTitle)] + prompts.map { (.stored(id: $0.id), $0.name) }
            + [(.nothing, "Nothing")]
        return SettingControl(
            kind: .options(
                choices.map { prompt, title in
                    let wire = prompt.wire
                    return SettingOption(
                        id: wire, title: title, isChosen: prompt == chosen,
                        edit: .daemon(\.transcriptionAfterCall, wire))
                }),
            note: chosen == .nothing ? nil : whoGetsACall(settings, in: values),
            offReason: settings.historyEnabled ? nil : turnOnFirst(.saveHistory))
    }

    private static func whoGetsACall(_ settings: Aria_Daemon_V1_Settings, in values: SettingValues) -> String {
        if settings.assistantID == .localModel { return "The call’s text goes only to the model server on your Mac." }
        let now = (values.assistantName ?? values.assistantInUse?.fullName).map { " Now: \($0)." } ?? ""
        return "Your assistant gets the call’s text.\(now)"
    }

    private static func assistant(in values: SettingValues) -> String {
        if let name = values.assistantName { return name }
        if values.daemon != nil { return "Choose…" }
        return values.hasDaemonFailed ? "Unavailable" : "Connecting…"
    }

    private static func turnOnFirst(_ row: SettingsRow) -> String {
        "Turn on “\(row.title)” first."
    }

    private static func speakingRate(_ rate: Double) -> SettingEntry {
        let rates = Set(DictationEdits.speakingRateChoices + [rate]).sorted()
        return SettingEntry(
            target: .speakingRate, value: DictationEdits.speakingRateTitle(rate),
            options: rates.map {
                SettingOption(
                    id: "\($0)", title: DictationEdits.speakingRateTitle($0), isChosen: $0 == rate,
                    edit: .speakingRate($0))
            })
    }

    private static func title(of shortcut: Aria_Daemon_V1_Shortcut, in settings: Aria_Daemon_V1_Settings) -> String {
        switch shortcut.storedBinding {
        case .combo(let combo): (settings.storedAriaKey ?? .default).gesture(for: combo)
        case .chord(let chord): chord.title
        case nil: "Off"
        }
    }
}
