import Foundation

enum DictationEdits {
    static let outputModes: [Aria_Daemon_V1_OutputMode] = [.insert, .insertAndSubmit, .insertOrCopy, .copy]
    static let deliveryModes: [Aria_Daemon_V1_DeliveryMode] = [.streaming, .complete]
    static let speakingRateRange = 0.25...4.0
    static let speakingRateStep = 0.05
    static let speakingRateChoices = [0.75, 1, 1.25, 1.5, 1.75, 2]
    /// Milliseconds; 0 is off.
    static let autoStopChoices: [UInt64] = [0, 3000, 5000, 10000, 15000, 20000, 30000, 45000, 60000]

    /// Why the daemon says dictation with `output` can't stream. Looking up
    /// the output shown keeps the answer right while an edit to it is pending.
    static func streamingUnavailable(
        for output: Aria_Daemon_V1_OutputMode, in unavailable: [Aria_Daemon_V1_StreamingUnavailableOutput]
    ) -> Aria_Daemon_V1_StreamingUnavailable? {
        unavailable.first { $0.outputMode == output }?.reason
    }

    /// What Deliver shows: Complete while streaming is unavailable, which
    /// leaves the stored choice in place for when it's possible again.
    static func shownDelivery(_ stored: Aria_Daemon_V1_DeliveryMode, canStream: Bool) -> Aria_Daemon_V1_DeliveryMode {
        canStream ? stored : .complete
    }

    static func roundedSpeakingRate(_ rate: Double) -> Double {
        let rounded = (rate / speakingRateStep).rounded() * speakingRateStep
        return min(max(rounded, speakingRateRange.lowerBound), speakingRateRange.upperBound)
    }

    static func speakingRateTitle(_ rate: Double) -> String {
        "\(rate.formatted(.number.precision(.fractionLength(2))))×"
    }

    /// The daemon accepts any whole millisecond in range, so a value set
    /// elsewhere is listed too and the menu always has a match.
    static func autoStopChoices(including current: UInt64) -> [UInt64] {
        autoStopChoices.contains(current) ? autoStopChoices : (autoStopChoices + [current]).sorted()
    }

    static func autoStopTitle(_ milliseconds: UInt64) -> String {
        guard milliseconds > 0 else { return "Off" }
        let seconds = Double(milliseconds) / 1000
        return "\(seconds.formatted(.number.precision(.fractionLength(0...1)))) s"
    }

    static let languageFooter =
        "Only English uses the built-in rules for numbers, symbols, and filler words. Automatic skips them."

    static let automaticLanguage = "auto"

    static func languageChoices(including current: String) -> [String] {
        let standard = [automaticLanguage, "en"]
        if standard.contains(current) || current.isEmpty {
            return standard
        }
        return standard + [current]
    }

    static func languageTitle(_ code: String) -> String {
        switch code {
        case automaticLanguage: return "Automatic"
        case "en": return "English"
        default: return Locale.current.localizedString(forIdentifier: code) ?? code
        }
    }
}

extension Aria_Daemon_V1_OutputMode {
    var title: String {
        switch self {
        case .insert: return "Insert at the cursor"
        case .insertAndSubmit: return "Insert, then press Return"
        case .insertOrCopy: return "Insert, or copy if that fails"
        case .copy: return "Copy to the clipboard"
        case .unspecified, .UNRECOGNIZED: return "Unknown"
        }
    }
}

extension Aria_Daemon_V1_DeliveryMode {
    var title: String {
        switch self {
        case .streaming: return "While speaking"
        case .complete: return "After recording stops"
        case .unspecified, .UNRECOGNIZED: return "Unknown"
        }
    }
}

extension Aria_Daemon_V1_StreamingUnavailable {
    func explanation(model: String?) -> String {
        switch self {
        case .copy: return "Copying always delivers after recording stops."
        case .platform: return "Aria pastes here, so it delivers after recording stops."
        case .model: return "\(model ?? "Your Mac’s speech model") can’t type while you speak."
        case .unspecified, .UNRECOGNIZED: return "Aria delivers after recording stops."
        }
    }
}

extension Aria_Daemon_V1_SettingsPatch {
    func apply(to patch: inout Aria_Daemon_V1_SettingsPatch) {
        if hasOutputMode { patch.outputMode = outputMode }
        if hasDeliveryMode { patch.deliveryMode = deliveryMode }
        if hasSilenceDurationMs { patch.silenceDurationMs = silenceDurationMs }
        if hasAutoStopMs { patch.autoStopMs = autoStopMs }
        if hasMicrophone { patch.microphone = microphone }
        if hasHoldMicrophone { patch.holdMicrophone = holdMicrophone }
        if hasMuteSound { patch.muteSound = muteSound }
        if hasReturnSends { patch.returnSends = returnSends }
        if hasPhoneSubmits { patch.phoneSubmits = phoneSubmits }
        if hasCleanupEnabled { patch.cleanupEnabled = cleanupEnabled }
        if hasCleanupFillers { patch.cleanupFillers = cleanupFillers }
        if hasCleanupBacktrack { patch.cleanupBacktrack = cleanupBacktrack }
        if hasCleanupLlmEnabled { patch.cleanupLlmEnabled = cleanupLlmEnabled }
        if hasOwnVoiceOnly { patch.ownVoiceOnly = ownVoiceOnly }
        if hasVocabularyEnabled { patch.vocabularyEnabled = vocabularyEnabled }
        if hasVocabularyDir { patch.vocabularyDir = vocabularyDir }
        if hasHistoryEnabled { patch.historyEnabled = historyEnabled }
        if hasHistoryKeepAudio { patch.historyKeepAudio = historyKeepAudio }
        if hasTranscriptionLanguage { patch.transcriptionLanguage = transcriptionLanguage }
        if hasTranscriptionCallAlerts { patch.transcriptionCallAlerts = transcriptionCallAlerts }
        if hasTranscriptionAudioRetention { patch.transcriptionAudioRetention = transcriptionAudioRetention }
        if hasTranscriptionAfterCall { patch.transcriptionAfterCall = transcriptionAfterCall }
        if hasStatsEnabled { patch.statsEnabled = statsEnabled }
        if hasAssistantID { patch.assistantID = assistantID }
        for entry in assistantModels {
            patch.assistantModels.removeAll { $0.assistantID == entry.assistantID }
            patch.assistantModels.append(entry)
        }
        if hasMemoryEnabled { patch.memoryEnabled = memoryEnabled }
        if hasPrompts { patch.prompts = prompts }
        if hasApplicationOverrides { patch.applicationOverrides = applicationOverrides }
        if hasAriaKey { patch.ariaKey = ariaKey }
        if hasAskShortcut { patch.askShortcut = askShortcut }
        if hasPromptListShortcut { patch.promptListShortcut = promptListShortcut }
        if hasSttLanguage { patch.sttLanguage = sttLanguage }
        if hasTtsRate { patch.ttsRate = ttsRate }
        if hasProviderEndpoint { patch.providerEndpoint = providerEndpoint }
    }

    func apply(to settings: inout Aria_Daemon_V1_Settings) {
        if hasOutputMode { settings.outputMode = outputMode }
        if hasDeliveryMode { settings.deliveryMode = deliveryMode }
        if hasSilenceDurationMs { settings.silenceDurationMs = silenceDurationMs }
        if hasAutoStopMs {
            // 0 turns it off on the wire; the snapshot shows none.
            if autoStopMs == 0 {
                settings.clearAutoStopMs()
            } else {
                settings.autoStopMs = autoStopMs
            }
        }
        if hasMicrophone { settings.microphone = microphone }
        if hasHoldMicrophone { settings.holdMicrophone = holdMicrophone }
        if hasMuteSound { settings.muteSound = muteSound }
        if hasReturnSends { settings.returnSends = returnSends }
        if hasPhoneSubmits { settings.phoneSubmits = phoneSubmits }
        if hasCleanupEnabled { settings.cleanupEnabled = cleanupEnabled }
        if hasCleanupFillers { settings.cleanupFillers = cleanupFillers }
        if hasCleanupBacktrack { settings.cleanupBacktrack = cleanupBacktrack }
        if hasCleanupLlmEnabled { settings.cleanupLlmEnabled = cleanupLlmEnabled }
        if hasOwnVoiceOnly { settings.ownVoiceOnly = ownVoiceOnly }
        if hasVocabularyEnabled { settings.vocabularyEnabled = vocabularyEnabled }
        if hasVocabularyDir {
            // Empty clears on the wire; the snapshot shows none.
            if vocabularyDir.isEmpty {
                settings.clearVocabularyDir()
            } else {
                settings.vocabularyDir = vocabularyDir
            }
        }
        if hasHistoryEnabled { settings.historyEnabled = historyEnabled }
        if hasHistoryKeepAudio { settings.historyKeepAudio = historyKeepAudio }
        if hasTranscriptionLanguage { settings.transcriptionLanguage = transcriptionLanguage }
        if hasTranscriptionCallAlerts { settings.transcriptionCallAlerts = transcriptionCallAlerts }
        if hasTranscriptionAudioRetention { settings.transcriptionAudioRetention = transcriptionAudioRetention }
        if hasTranscriptionAfterCall { settings.transcriptionAfterCall = transcriptionAfterCall }
        if hasStatsEnabled { settings.statsEnabled = statsEnabled }
        if hasAssistantID { settings.assistantID = assistantID }
        for entry in assistantModels {
            settings.assistantModels.removeAll { $0.assistantID == entry.assistantID }
            if !entry.modelID.isEmpty { settings.assistantModels.append(entry) }
        }
        if hasMemoryEnabled { settings.memoryEnabled = memoryEnabled }
        if hasPrompts { settings.prompts = prompts }
        if hasApplicationOverrides { settings.applicationOverrides = applicationOverrides }
        if hasAriaKey { settings.ariaKey = ariaKey }
        if hasAskShortcut { settings.askShortcut = askShortcut }
        if hasPromptListShortcut { settings.promptListShortcut = promptListShortcut }
        if hasSttLanguage { settings.sttLanguage = sttLanguage }
        if hasTtsRate { settings.ttsRate = ttsRate }
        if hasProviderEndpoint {
            if providerEndpoint.isEmpty {
                settings.clearProviderEndpoint()
            } else {
                settings.providerEndpoint = providerEndpoint
            }
        }
    }
}
