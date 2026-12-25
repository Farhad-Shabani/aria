import Foundation

struct PromptDraft: Equatable {
    /// What a prompt's file held when the draft read it.
    enum Contents: Equatable {
        case text(String)
        case missing
        case unreadable
    }

    /// Why the draft can't be saved yet.
    enum Problem: Equatable {
        case unreadable
        case blankName
        case longName
        case controlInName
        case blankInstructions
        case longInstructions

        /// `nil` for a blank field, which speaks for itself.
        var message: String? {
            switch self {
            case .unreadable: "Aria can’t read this prompt’s file."
            case .longName: "The name is too long."
            case .controlInName: "Names can’t have tabs or line breaks."
            case .longInstructions: "Instructions can be up to \(PromptFile.maximumKilobytes) KB."
            case .blankName, .blankInstructions: nil
            }
        }
    }

    /// Why the daemon didn't save a prompt or read its file.
    enum Failure: Error, Equatable {
        case full, missing, unreadable, unwritable, changed, offline, failed

        init(_ failure: DaemonFailure) {
            self =
                switch failure {
                case _ where failure.isOffline: .offline
                case .refused(.promptsFull): .full
                case .refused(.promptMissing): .missing
                case .refused(.promptUnreadable): .unreadable
                case .refused(.promptWriteFailed): .unwritable
                case .refused(.promptChanged): .changed
                case .refused, .unavailable, .unimplemented, .timeout, .cancelled, .invalidResponse, .other: .failed
                }
        }

        init(_ error: any Error) {
            self = (error as? DaemonFailure).map(Self.init) ?? .failed
        }

        var message: String {
            switch self {
            case .full:
                "You have \(PromptEdits.maximumPrompts) prompts, the most Aria keeps. Remove one, then try again."
            case .missing: "This prompt was removed. Copy your instructions into a new prompt."
            case .unreadable:
                "Aria can’t use this file. Choose a Markdown file with up to \(PromptFile.maximumKilobytes) KB of instructions."
            case .unwritable: "Aria couldn’t save the prompt file."
            case .changed: PromptDraft.newerFile
            case .offline: DaemonFailure.offlineMessage
            case .failed: "Something went wrong. Try again."
            }
        }
    }

    /// The daemon refuses a longer name.
    static let maximumNameBytes = 128
    private static let newerFile = "This prompt’s file changed since you opened it. Saving replaces it."

    /// Tells this draft from any other, saved or not. A new prompt has no
    /// `id` to do that.
    let identity = UUID()
    private(set) var id: String?
    var name: String
    var kind: Aria_Daemon_V1_PromptKind
    /// `nil` for a new file in the prompts folder, made on save.
    private(set) var file: URL?
    var instructions: String
    /// What the file held when last read. A save replaces the file only while it still holds this.
    private(set) var contents = Contents.missing
    private var original = Entry()
    private var failed: Failed?
    private var isFileNewer = false

    private struct Failed: Equatable {
        let failure: Failure
        let entry: Entry
        let instructions: String
    }

    fileprivate struct Entry: Equatable {
        var name = ""
        var kind = Aria_Daemon_V1_PromptKind.rewrite
        var file: URL?
    }

    init() {
        id = nil
        name = original.name
        kind = original.kind
        instructions = ""
    }

    /// A new prompt holding `instructions`. It starts with unsaved changes.
    init(instructions: String, kind: Aria_Daemon_V1_PromptKind) {
        self.init()
        self.instructions = instructions
        self.kind = kind
    }

    init(editing entry: Aria_Daemon_V1_Prompt, contents: Contents) {
        id = entry.id
        original = Entry(entry)
        name = original.name
        kind = original.kind
        file = original.file
        instructions = contents.text
        self.contents = contents
    }

    var isNew: Bool { id == nil }

    var isReadable: Bool { contents != .unreadable }

    var hasChanges: Bool { entry != original || hasNewInstructions }

    private var hasNewInstructions: Bool { instructions != contents.text }

    private var entry: Entry { Entry(name: name, kind: kind, file: file) }

    /// Why the last save or file read failed, until a field changes.
    var failure: Failure? {
        guard let failed, failed.entry == entry, failed.instructions == instructions else { return nil }
        return failed.failure
    }

    mutating func fail(_ failure: Failure) {
        failed = Failed(failure: failure, entry: entry, instructions: instructions)
    }

    /// `saved` is what this draft was when its save began. Fields changed
    /// since stay changed, and a new prompt is now edited as the one saved.
    mutating func didSave(_ saved: PromptDraft, as response: Aria_Daemon_V1_SavePromptResponse) {
        let savedFile = URL(fileURLWithPath: response.file)
        id = response.id
        failed = nil
        // Another file chosen meanwhile has its own text.
        if file == saved.file {
            file = savedFile
            if saved.hasNewInstructions {
                contents = .text(saved.instructions)
                isFileNewer = false
            }
        }
        // A name the save left out can have changed elsewhere meanwhile.
        if saved.name != saved.original.name { original.name = saved.name }
        original.kind = saved.kind
        original.file = savedFile
    }

    mutating func update(from stored: Aria_Daemon_V1_Prompt) {
        let stored = Entry(stored)
        if name == original.name { name = stored.name }
        if kind == original.kind { kind = stored.kind }
        if file == original.file { file = stored.file }
        original = stored
    }

    /// `sent` is text a failed save can have written, so a file that holds it is no conflict.
    mutating func reread(_ contents: Contents, sent: String? = nil) {
        let failure = failure
        if !hasNewInstructions {
            instructions = contents.text
        } else if contents.text == instructions || contents.text == sent {
            isFileNewer = false
        } else if contents != self.contents {
            isFileNewer = true
        }
        self.contents = contents
        // New text from the file must not hide why the last save failed.
        if let failure { fail(failure) }
    }

    /// Uses `file` where it is, with its text as the instructions. A blank
    /// name takes the file's.
    mutating func choose(_ file: URL, contents: Contents) {
        self.file = file
        self.contents = contents
        instructions = contents.text
        isFileNewer = false
        if trimmedName.isEmpty { name = file.deletingPathExtension().lastPathComponent }
    }

    private var trimmedName: String {
        name.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// Mirrors what the daemon and the prompt run refuse.
    var problem: Problem? {
        if !isReadable { return .unreadable }
        if let problem = Self.nameProblem(name) { return problem }
        if instructions.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return .blankInstructions }
        if instructions.utf8.count > PromptFile.maximumBytes { return .longInstructions }
        return nil
    }

    /// The daemon saves a name trimmed, so the check is on the trimmed name.
    static func nameProblem(_ name: String) -> Problem? {
        let name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        if name.isEmpty { return .blankName }
        if name.utf8.count > maximumNameBytes { return .longName }
        if name.unicodeScalars.contains(where: { $0.properties.generalCategory == .control }) {
            return .controlInName
        }
        return nil
    }

    var note: String? {
        failure?.message ?? problem?.message ?? newerFileNote
    }

    private var newerFileNote: String? {
        isFileNewer && hasNewInstructions ? Self.newerFile : nil
    }

    /// Sends only what changed here, so a save leaves another writer's change alone. The daemon
    /// needs the kind every time.
    var saveRequest: Aria_Daemon_V1_SavePromptRequest {
        var request = Aria_Daemon_V1_SavePromptRequest()
        if let id { request.id = id }
        if name != original.name { request.name = trimmedName }
        request.kind = kind
        if let file, file != original.file { request.file = file.standardizedFileURL.path }
        guard hasNewInstructions else { return request }
        request.instructions = instructions
        // A prompt with no file yet gets a new one, which replaces nothing.
        guard file != nil else { return request }
        switch contents {
        case .text(let text): request.expectedInstructions = text
        case .missing: request.expectedMissing = true
        case .unreadable: break
        }
        return request
    }

    /// One change to `entry`, such as its name. The daemon keeps what the change leaves out, and
    /// the file's text, as they are. The request still carries the kind, which the daemon needs.
    static func saveRequest(
        editing entry: Aria_Daemon_V1_Prompt, _ change: (inout Aria_Daemon_V1_SavePromptRequest) -> Void
    ) -> Aria_Daemon_V1_SavePromptRequest {
        var request = Aria_Daemon_V1_SavePromptRequest()
        request.id = entry.id
        request.kind = entry.kind
        change(&request)
        return request
    }

    /// A new rewrite that reads `file` as it is. With no name the daemon
    /// names it after the file, and with no instructions it leaves the file
    /// alone.
    static func saveRequest(adding file: URL) -> Aria_Daemon_V1_SavePromptRequest {
        var request = Aria_Daemon_V1_SavePromptRequest()
        request.kind = .rewrite
        request.file = file.standardizedFileURL.path
        return request
    }
}

extension PromptDraft.Contents {
    fileprivate var text: String {
        if case .text(let text) = self { text } else { "" }
    }
}

extension PromptDraft.Entry {
    fileprivate init(_ prompt: Aria_Daemon_V1_Prompt) {
        self.init(name: prompt.name, kind: prompt.kind, file: URL(fileURLWithPath: prompt.file))
    }
}
