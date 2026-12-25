/// A settings row that search can find. Its page labels the row with
/// `title`, so a result names the row as the page shows it.
enum SettingsRow: CaseIterable, Identifiable, Searchable {
    // In page order, pane by pane. Search keeps this order among equal matches.
    case openAtLogin
    case assistant
    case showStatusPill
    case glass
    case showInlinePreview
    case showCaptions
    case speakingRate
    case storage
    case ariaSetup
    case speechModel
    case deliver
    case output
    case cleanUpText
    case microphone
    case muteWhileRecording
    case keepMicrophoneOpen
    case returnSends
    case autoStop
    case language
    case onlyTypeMyVoice
    case useProjectVocabulary
    case vocabularyFolder
    case serverRecognition
    case ariaKey
    case openAria
    case ask
    case saveHistory
    case keepAudio
    case transcriptsFolder
    case memory
    case phonePairing
    case phoneReturn
    case checkForUpdates
    case installUpdates

    var id: Self { self }

    var title: String {
        switch self {
        case .openAtLogin: "Open at login"
        case .assistant: "Assistant"
        case .showStatusPill: "Show status pill"
        case .glass: "Glass status pill and search bar"
        case .showInlinePreview: "Show inline preview"
        case .showCaptions: "Show captions"
        case .speakingRate: "Speaking rate"
        case .storage: "Storage"
        case .ariaSetup: "Aria Setup"
        case .speechModel: "Speech model"
        case .deliver: "Deliver"
        case .output: "Output"
        case .cleanUpText: "Clean up text"
        case .microphone: "Microphone"
        case .muteWhileRecording: "Mute while recording"
        case .keepMicrophoneOpen: "Keep microphone open"
        case .returnSends: "Return sends"
        case .autoStop: "Auto-stop"
        case .language: "Language"
        case .onlyTypeMyVoice: "Only type my voice"
        case .useProjectVocabulary: "Use project vocabulary"
        case .vocabularyFolder: "Folder"
        case .serverRecognition: "Recognize speech on your server"
        case .ariaKey: "Aria key"
        case .openAria: "Open Aria"
        case .ask: "Ask"
        case .saveHistory: "Save history"
        case .keepAudio: "Keep audio for 24 hours"
        case .transcriptsFolder: "Transcripts folder"
        case .memory: "Memory"
        case .phonePairing: "Phone pairing"
        case .phoneReturn: "Allow your iPhone to press Return"
        case .checkForUpdates: "Automatically check for updates"
        case .installUpdates: "Automatically download and install"
        }
    }

    var keywords: [String] {
        switch self {
        case .openAtLogin: ["Startup", "login items"]
        case .assistant:
            [
                "chat", "Claude", "Codex", "Antigravity", "agy", "model", "Local Provider", "model server", "Ollama",
                "port", "endpoint",
            ]
        case .showStatusPill: ["On Screen", "indicator"]
        case .glass: ["On Screen", "transparency", "translucent", "Liquid Glass", "frosted"]
        case .showInlinePreview: ["On Screen", "cursor", "ghost"]
        case .showCaptions: ["On Screen", "subtitles", "transcript"]
        case .speakingRate: ["Spoken Content", "speed", "read aloud", "voice"]
        case .storage: ["models", "disk", "space", "delete"]
        case .ariaSetup: ["setup", "permissions", "download"]
        case .speechModel: ["transcription", "engine", "download"]
        case .deliver: ["streaming", "type while speaking"]
        case .output: ["Text", "type", "paste", "copy", "clipboard"]
        case .cleanUpText: ["Text", "filler words", "um", "spoken corrections"]
        case .microphone: ["Recording", "input", "AirPods", "headset"]
        case .muteWhileRecording: ["Recording", "sound", "volume"]
        case .keepMicrophoneOpen: ["Recording", "indicator", "in use"]
        case .returnSends: ["Recording", "Enter", "send"]
        case .autoStop: ["Recording", "silence", "timeout"]
        case .language: ["locale"]
        case .onlyTypeMyVoice: ["Voice", "Your Voice", "speaker", "owner", "guest"]
        case .useProjectVocabulary: ["Vocabulary", "words", "terms"]
        case .vocabularyFolder: ["Vocabulary", "project vocabulary"]
        case .serverRecognition: ["server", "remote", "pair"]
        case .ariaKey: ["keyboard shortcut", "modifier", "dictate", "Option"]
        case .openAria: ["keyboard shortcut", "commands", "prompts", "history"]
        case .ask: ["keyboard shortcut", "assistant", "question"]
        case .saveHistory: ["History", "dictations", "transcripts", "chats"]
        case .keepAudio: ["History", "recordings", "transcribe again"]
        case .transcriptsFolder: ["History", "Mac Audio", "transcripts", "location"]
        case .memory: ["Claude", "facts", "remember"]
        case .phonePairing: ["iPhone", "Apple Watch", "pair", "code"]
        case .phoneReturn: ["iPhone", "Return", "Enter", "send", "hold"]
        case .checkForUpdates: ["updates", "version"]
        case .installUpdates: ["updates", "version"]
        }
    }

    /// What the row says under its title, where that never changes.
    var help: String? {
        switch self {
        case .glass: "What’s behind them shows through."
        case .showInlinePreview: "Words Aria hasn’t typed yet appear faintly at the cursor."
        case .showCaptions: "What Aria hears appears in a panel while you speak."
        case .cleanUpText:
            "When Language is set to English, Aria removes fillers like “um” and words repeated by accident."
        case .muteWhileRecording:
            "Mutes other apps until recording stops. Apps already using the microphone, such as a call, keep playing."
        case .keepMicrophoneOpen:
            "Keeps words you say as you tap the Aria key. With Bluetooth headphones, recording starts right away."
        case .returnSends: "Pressing Return stops recording, then sends what you said."
        case .autoStop: "Stops a tapped recording after this much silence."
        case .saveHistory:
            "Dictations and chats stay on your Mac for up to 30 days. Transcripts stay until you delete them."
        case .keepAudio:
            "Lets you transcribe a dictation again. Audio stays on your Mac and may capture people nearby."
        case .phoneReturn: "Your Mac presses Return only where your iPhone’s text went."
        case .openAtLogin, .assistant, .showStatusPill, .speakingRate, .storage, .ariaSetup, .speechModel, .deliver,
            .output, .microphone, .language, .onlyTypeMyVoice, .useProjectVocabulary, .vocabularyFolder,
            .serverRecognition, .ariaKey, .openAria, .ask, .transcriptsFolder, .memory, .phonePairing,
            .checkForUpdates, .installUpdates:
            nil
        }
    }

    /// The settings file's keys this row changes, so no list shows them a second time.
    var fileKeys: [String] {
        switch self {
        case .assistant: ["assistant.id", "assistant.models", "provider.endpoint"]
        case .speakingRate: ["tts.rate"]
        case .speechModel: ["stt.backend", "stt.model"]
        case .deliver: ["dictation.delivery_mode"]
        case .output: ["dictation.output_mode"]
        case .cleanUpText: ["dictation.cleanup.enabled"]
        case .microphone: ["dictation.microphone"]
        case .muteWhileRecording: ["dictation.mute_sound"]
        case .keepMicrophoneOpen: ["dictation.hold_microphone"]
        case .returnSends: ["dictation.return_sends"]
        case .autoStop: ["dictation.auto_stop_ms"]
        case .language: ["stt.language"]
        case .onlyTypeMyVoice: ["dictation.own_voice_only"]
        case .useProjectVocabulary: ["dictation.vocabulary.enabled"]
        case .vocabularyFolder: ["dictation.vocabulary.dir"]
        case .serverRecognition: ["stt.runs_on"]
        case .ariaKey: ["shortcuts.aria_key"]
        case .openAria: ["shortcuts.prompt_list"]
        case .ask: ["shortcuts.ask"]
        case .saveHistory: ["history.enabled"]
        case .keepAudio: ["history.keep_audio"]
        case .memory: ["memory.enabled"]
        case .phonePairing: [SettingsKey.phoneEnabled]
        case .phoneReturn: ["phone.submits"]
        case .openAtLogin, .showStatusPill, .glass, .showInlinePreview, .showCaptions, .storage, .ariaSetup,
            .transcriptsFolder, .checkForUpdates, .installUpdates:
            []
        }
    }

    var picker: Setting.Picker? {
        switch self {
        case .assistant: .assistantModels
        case .phonePairing: .phonePairing
        case .ariaSetup: .setup
        default: nil
        }
    }

    var pane: SettingsPane {
        switch self {
        case .openAtLogin, .assistant, .showStatusPill, .glass, .showInlinePreview, .showCaptions,
            .speakingRate, .storage, .ariaSetup:
            .general
        case .speechModel, .deliver, .output, .cleanUpText, .microphone, .muteWhileRecording,
            .keepMicrophoneOpen, .returnSends, .autoStop:
            .dictation
        case .language, .onlyTypeMyVoice, .useProjectVocabulary, .vocabularyFolder, .serverRecognition: .recognition
        case .ariaKey, .openAria, .ask: .shortcuts
        case .saveHistory, .keepAudio, .transcriptsFolder, .memory: .privacy
        case .phonePairing, .phoneReturn: .phone
        case .checkForUpdates, .installUpdates: .about
        }
    }

    @MainActor var isAvailable: Bool {
        switch self {
        case .glass: WindowServerGlass.isAvailable
        default: true
        }
    }
}
