import Foundation

struct SettingValues {
    /// Nil until the daemon answers.
    var daemon: Aria_Daemon_V1_Settings?
    var streamingUnavailable: [Aria_Daemon_V1_StreamingUnavailableOutput] = []
    var transcriptsDir = ""
    var assistantName: String?
    var local: Set<LocalSetting> = []
    var microphones: MicrophoneList?
    var microphoneNames: [String: String] = [:]
    var microphoneFailure: String?
    var speechModels = SpeechModels()
    var runsOn = RunsOn.local
    var downloadedBytes: UInt64 = 0
    var hasOwnerVoice = false
    var ownVoiceSummary: String?
    var isPhonePairingOn = false
    var canSwitchPhonePairing = false
}

extension SettingsRow {
    /// Nil on a Mac or with a daemon that doesn't offer the setting.
    @MainActor func control(in values: SettingValues) -> SettingControl? {
        guard isAvailable else { return nil }
        if let control = appControl(in: values) { return control }
        guard let settings = values.daemon else { return SettingControl(kind: .page(value: nil)) }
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
            SettingControl(
                kind: .toggle(isOn: values.isPhonePairingOn, edit: .phonePairing(!values.isPhonePairingOn)),
                offReason: values.canSwitchPhonePairing ? nil : "Aria is checking phone pairing.")
        case .assistant: SettingControl(kind: .page(value: values.assistantName))
        case .storage: SettingControl(kind: .page(value: ModelSize.text(values.downloadedBytes)))
        case .speechModel where values.runsOn == .server:
            SettingControl(
                kind: .page(value: "Your server"),
                offReason: "Your server recognizes speech. Change this in Recognition.")
        case .speechModel: SettingControl(kind: .page(value: values.speechModels.currentLabel))
        case .serverRecognition: SettingControl(kind: .page(value: values.runsOn == .server ? "On" : "Off"))
        case .ariaSetup: SettingControl(kind: .page(value: nil))
        case .speakingRate, .deliver, .output, .cleanUpText, .microphone, .muteWhileRecording, .keepMicrophoneOpen,
            .returnSends, .autoStop, .language, .onlyTypeMyVoice, .useProjectVocabulary, .vocabularyFolder, .ariaKey,
            .openAria, .ask, .saveHistory, .keepAudio, .transcriptsFolder, .memory, .phoneReturn:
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
                note: reason, offReason: reason, title: \.title)
        case .output:
            return .options(\.outputMode, DictationEdits.outputModes, chosen: settings.outputMode, title: \.title)
        case .cleanUpText: return .toggle(\.cleanupEnabled, isOn: settings.cleanupEnabled, note: help)
        case .microphone:
            let choices = Microphones.choices(
                listed: values.microphones, chosen: settings.microphone, names: values.microphoneNames)
            let note =
                values.microphoneFailure
                ?? Microphones.caption(
                    listed: values.microphones, chosen: settings.microphone, names: values.microphoneNames)
            let options = choices.map { choice in
                SettingOption(
                    id: choice.id, title: choice.title, isChosen: choice.id == settings.microphone,
                    edit: .daemon(\.microphone, choice.id))
            }
            return SettingControl(kind: .options(options), note: note)
        case .muteWhileRecording: return .toggle(\.muteSound, isOn: settings.muteSound, note: help)
        case .keepMicrophoneOpen: return .toggle(\.holdMicrophone, isOn: settings.holdMicrophone, note: help)
        case .returnSends: return .toggle(\.returnSends, isOn: settings.returnSends, note: help)
        case .autoStop:
            return .options(
                \.autoStopMs, DictationEdits.autoStopChoices(including: settings.autoStopMs),
                chosen: settings.autoStopMs, note: help, title: DictationEdits.autoStopTitle)
        case .language:
            return .options(
                \.sttLanguage, DictationEdits.languageChoices(including: settings.sttLanguage),
                chosen: settings.sttLanguage, title: DictationEdits.languageTitle)
        case .onlyTypeMyVoice:
            // It can still turn off when the owner's voice is gone, so a stale setting clears.
            return .toggle(
                \.ownVoiceOnly, isOn: settings.ownVoiceOnly, note: values.ownVoiceSummary,
                offReason: values.hasOwnerVoice || settings.ownVoiceOnly ? nil : "Set up your voice first.")
        case .useProjectVocabulary: return .toggle(\.vocabularyEnabled, isOn: settings.vocabularyEnabled)
        case .vocabularyFolder:
            let folder = settings.hasVocabularyDir ? settings.vocabularyDir : nil
            return SettingControl(
                kind: .page(value: folder.map { ($0 as NSString).abbreviatingWithTildeInPath } ?? "No folder chosen"),
                offReason: settings.vocabularyEnabled ? nil : Self.turnOnFirst(.useProjectVocabulary))
        case .ariaKey:
            // An unknown stored key shows as Right Option, but turned off so it stays untouched.
            return .options(
                \.ariaKey, AriaKey.allCases.map(\.wire), chosen: (settings.storedAriaKey ?? .default).wire,
                offReason: settings.storedAriaKey == nil ? "This version of Aria doesn’t know your Aria key." : nil
            ) { AriaKey(wire: $0)?.title ?? "Unknown" }
        case .openAria:
            return SettingControl(kind: .page(value: Self.title(of: settings.promptListShortcut, in: settings)))
        case .ask: return SettingControl(kind: .page(value: Self.title(of: settings.askShortcut, in: settings)))
        case .saveHistory: return .toggle(\.historyEnabled, isOn: settings.historyEnabled, note: help)
        case .keepAudio:
            return .toggle(
                \.historyKeepAudio, isOn: settings.historyKeepAudio, note: help,
                offReason: settings.historyEnabled ? nil : Self.turnOnFirst(.saveHistory))
        case .transcriptsFolder:
            // A daemon from before this row sends none.
            guard !values.transcriptsDir.isEmpty else { return nil }
            return SettingControl(kind: .page(value: (values.transcriptsDir as NSString).abbreviatingWithTildeInPath))
        case .memory: return .toggle(\.memoryEnabled, isOn: settings.memoryEnabled)
        case .phoneReturn:
            return .toggle(
                \.phoneSubmits, isOn: settings.phoneSubmits, note: help,
                offReason: values.isPhonePairingOn ? nil : Self.turnOnFirst(.phonePairing))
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
