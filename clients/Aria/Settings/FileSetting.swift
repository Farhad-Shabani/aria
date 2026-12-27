/// A setting only the settings file holds, so the search bar shows it and the Settings window doesn't.
enum FileSetting: String, CaseIterable {
    case recordingPause = "dictation.silence_duration_ms"
    case longestRecording = "dictation.max_recording_secs"
    case longestDictation = "dictation.timeout_secs"
    case removeFillers = "dictation.cleanup.fillers"
    case fixCorrections = "dictation.cleanup.backtrack"
    case cleanUpWithModel = "dictation.cleanup.llm.enabled"
    case cleanupModel = "dictation.cleanup.llm.model"
    case macAudioEngine = "transcription.backend"
    case macAudioModel = "transcription.model"
    case macAudioProcessor = "transcription.device"
    case macAudioLanguage = "transcription.language"
    case macAudioRetention = "transcription.audio_retention"
    case assistantFolder = "assistant.workdir"
    case projectFolders = "assistant.project_roots"
    case longestReply = "assistant.timeout_secs"
    case memoryModel = "memory.extract_model"
    case factsPerChat = "memory.max_facts_per_session"
    case memoryFolder = "memory.dir"
    case wakeWord = "wake.enabled"
    case wakeWordEngine = "wake.backend"
    case wakeWordModel = "wake.model"
    case wakeWordStrictness = "wake.threshold"
    case pairingPort = "phone.port"
    case speechModelProcessor = "stt.device"
    case parakeetPython = "stt.interpreter"
    case voiceEngine = "tts.backend"
    case backupVoice = "tts.fallback"
    case systemVoice = "tts.system.voice"
    case kokoroModel = "tts.kokoro.model"
    case kokoroVoicesFile = "tts.kokoro.voices"
    case kokoroVoice = "tts.kokoro.voice"
    case qwenModel = "tts.qwen.model"
    case qwenTokenizer = "tts.qwen.tokenizer"
    case qwenVoice = "tts.qwen.voice"
    case speakerModel = "speaker.model"
    case speakerTimingModel = "speaker.segmentation_model"
    case voicesFolder = "speaker.profiles_dir"

    var title: String {
        switch self {
        case .recordingPause: "Pause that ends a recording"
        case .longestRecording: "Longest recording"
        case .longestDictation: "Longest dictation"
        case .removeFillers: "Remove filler words"
        case .fixCorrections: "Fix spoken corrections"
        case .cleanUpWithModel: "Clean up text with a model"
        case .cleanupModel: "Text cleanup model"
        case .macAudioEngine: "Transcription engine"
        case .macAudioModel: "Transcription model"
        case .macAudioProcessor: "Transcription processor"
        case .macAudioLanguage: "Transcription language"
        case .macAudioRetention: "Keep transcription audio"
        case .assistantFolder: "Assistant folder"
        case .projectFolders: "Project folders"
        case .longestReply: "Longest reply"
        case .memoryModel: "Memory model"
        case .factsPerChat: "Facts per chat"
        case .memoryFolder: "Memory folder"
        case .wakeWord: "Wake word"
        case .wakeWordEngine: "Wake word engine"
        case .wakeWordModel: "Wake word model"
        case .wakeWordStrictness: "Wake word strictness"
        case .pairingPort: "Phone pairing port"
        case .speechModelProcessor: "Speech model processor"
        case .parakeetPython: "Python for Parakeet MLX"
        case .voiceEngine: "Voice engine"
        case .backupVoice: "Backup voice"
        case .systemVoice: "System voice"
        case .kokoroModel: "Kokoro model"
        case .kokoroVoicesFile: "Kokoro voices file"
        case .kokoroVoice: "Kokoro voice"
        case .qwenModel: "Qwen model"
        case .qwenTokenizer: "Qwen speech files"
        case .qwenVoice: "Qwen voice"
        case .speakerModel: "Speaker recognition model"
        case .speakerTimingModel: "Speaker timing model"
        case .voicesFolder: "Voices folder"
        }
    }

    /// What it does.
    var help: String {
        switch self {
        case .recordingPause: "How long a silence ends a recording that stops by itself."
        case .longestRecording: "A recording stops after this long."
        case .longestDictation: "Aria gives up on a dictation after this long, recording included."
        case .removeFillers:
            "Drops “um”, “uh”, and words repeated by accident while “Clean up text” is on. English only."
        case .fixCorrections:
            "Keeps only your correction when you change what you said, while “Clean up text” is on. English only."
        case .cleanUpWithModel: "Your model server also cleans up your text while “Clean up text” is on."
        case .cleanupModel: "The model on your model server that cleans up your text."
        case .macAudioEngine: "The speech engine that transcribes calls and videos."
        case .macAudioModel: "The model that transcribes calls and videos."
        case .macAudioProcessor: "The part of your Mac that transcribes calls and videos. Only Parakeet uses it."
        case .macAudioLanguage: "The language spoken in the calls and videos you transcribe."
        case .macAudioRetention: "How long the audio of calls and videos stays on your Mac, encrypted."
        case .assistantFolder: "The folder your assistant works in."
        case .projectFolders: "Folders with the projects you can name in a chat."
        case .longestReply: "Aria stops waiting for your assistant after this long."
        case .memoryModel: "The model that finds facts about you after a chat."
        case .factsPerChat: "The most facts Aria remembers from one chat."
        case .memoryFolder: "The folder with the facts Aria remembers."
        case .wakeWord: "Say the wake word to start dictating. Your microphone stays open to hear it."
        case .wakeWordEngine: "The engine that listens for the wake word."
        case .wakeWordModel: "The model trained on your wake word."
        case .wakeWordStrictness: "A higher number means fewer false starts."
        case .pairingPort: "The port your iPhone uses to reach your Mac."
        case .speechModelProcessor: "The part of your Mac that runs the speech model. Only Parakeet uses it."
        case .parakeetPython: "The copy of Python that runs Parakeet MLX."
        case .voiceEngine: "The engine that reads text aloud."
        case .backupVoice: "The voice that reads aloud when the voice engine can’t."
        case .systemVoice: "The macOS voice that reads text aloud."
        case .kokoroModel: "The model that runs Kokoro’s voices."
        case .kokoroVoicesFile: "The file that holds every Kokoro voice."
        case .kokoroVoice: "The Kokoro voice that reads text aloud."
        case .qwenModel: "The model that runs Qwen’s voices."
        case .qwenTokenizer: "The files Qwen needs to turn text into speech."
        case .qwenVoice: "The Qwen voice that reads text aloud."
        case .speakerModel: "The model that tells voices apart."
        case .speakerTimingModel: "The model that finds who speaks when in transcriptions."
        case .voicesFolder: "The folder with the voices you set up."
        }
    }

    /// Which values work. Nil where every choice does.
    var accepts: String? {
        switch self {
        case .recordingPause: "Use milliseconds, from 100 to 10,000."
        case .longestRecording: "Use seconds, fewer than “Longest dictation”."
        case .longestDictation: "Use seconds, up to 660."
        case .removeFillers, .fixCorrections, .cleanUpWithModel, .macAudioEngine, .macAudioProcessor,
            .macAudioRetention, .projectFolders, .wakeWord, .wakeWordEngine, .speechModelProcessor, .voiceEngine,
            .backupVoice:
            nil
        case .cleanupModel, .memoryModel: "Use a model name without spaces."
        case .macAudioModel: "Use the full path to a file or folder."
        case .macAudioLanguage: "Use a language code, such as fr, or auto to detect it."
        case .assistantFolder, .memoryFolder, .qwenModel, .qwenTokenizer, .voicesFolder:
            "Use the full path to a folder."
        case .longestReply: "Use seconds, up to 570."
        case .factsPerChat: "Use a whole number."
        case .wakeWordModel, .parakeetPython, .kokoroModel, .kokoroVoicesFile, .speakerModel, .speakerTimingModel:
            "Use the full path to a file."
        case .wakeWordStrictness: "Use a number above 0, up to 1."
        case .pairingPort: "Use a whole number, up to 65535."
        case .systemVoice: "Use a voice name, such as Samantha."
        case .kokoroVoice: "Use a voice name, such as af_heart."
        case .qwenVoice: "Use a voice name, such as vivian."
        }
    }

    /// One of the file's words as people know it.
    static func title(ofChoice word: String) -> String {
        switch word {
        case "24h": "24 hours"
        case "auto": "Automatic"
        case "cpu": "CPU"
        case "gpu": "GPU"
        case "linked": "As long as the transcript"
        case "livekit": "LiveKit"
        case "openwakeword": "openWakeWord"
        case "temporary": "Until the transcript is done"
        default: word.capitalized
        }
    }
}
