import Foundation

struct Pill: Equatable {
    let state: PillState
    let prompt: String?
    let voice: VoiceEmphasis?
    let glows: Bool
    let capturedOn: CapturedOn?
    let vocabulary: VocabularyReadiness?
    /// Only while recording: once it stops, how loud it was no longer matters.
    let isTooQuiet: Bool

    /// Shown in the clock's place while the recording is too quiet.
    static let tooQuiet = "too quiet"

    var label: String? { state.label(prompt: prompt) }
}

/// Where a press's project names stand, as its VOCABULARY events say.
enum VocabularyReadiness: Equatable {
    case loading
    case ready

    var accessibilityLabel: String {
        switch self {
        case .loading: "Project names loading"
        case .ready: "Project names ready"
        }
    }
}

/// Where a recording captures, when it's not on your Mac, as its CAPTURING
/// event says.
enum CapturedOn: Equatable {
    /// The attached iPhone, recording for a press on your Mac.
    case attachedPhone
    /// A remote recording: the device records it itself.
    case remote(RecordingDevice)

    enum RecordingDevice: Equatable {
        case phone
        case watch
    }

    var symbol: String {
        switch self {
        case .attachedPhone, .remote(.phone): "iphone"
        case .remote(.watch): "applewatch"
        }
    }

    var accessibilityLabel: String {
        switch self {
        case .attachedPhone, .remote(.phone): "iPhone"
        case .remote(.watch): "Apple Watch"
        }
    }
}

extension Pill {
    /// Only Aria's own work glows: a chat's recording, or a ticketed run with no prompt.
    /// Dictation and prompts do not. `chat` is the last recording a chat
    /// press started, and `prompt` the prompt behind the run.
    static func glows(run: RunID?, chat: RunID?, prompt: String?) -> Bool {
        guard prompt == nil else { return false }
        switch run {
        case .ticket: return true
        case .recording: return run == chat
        case nil: return false
        }
    }
}

/// How the waves show the voice heard: brighter while its words are typed,
/// faint while they are kept out.
enum VoiceEmphasis: Equatable {
    case typed
    case keptOut

    init(_ voice: HeardSpeaker.Voice) {
        switch voice {
        case .named: self = .typed
        case .keptOut: self = .keptOut
        }
    }
}

extension Pill {
    /// Only a press is spoken; an agent's step has no voice to show.
    @MainActor
    init(_ selection: PillPicker.Selection, press: PressPill, prompt: String?) {
        let voice: VoiceEmphasis? =
            switch selection.run {
            case .ticket: nil
            case .recording, nil: selection.isForeground ? press.voice.map(VoiceEmphasis.init) : nil
            }
        self.init(
            state: selection.state,
            prompt: prompt,
            voice: voice,
            glows: Self.glows(run: selection.run, chat: press.askRecording, prompt: prompt),
            capturedOn: press.capturedOn,
            vocabulary: press.vocabulary,
            isTooQuiet: press.isTooQuiet && selection.state.isRecording)
    }
}
