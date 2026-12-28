import Foundation
import GRPCCore
import GRPCProtobuf

/// An assistant the daemon can run.
struct Assistant: Equatable, Sendable {
    enum Status: Equatable, Sendable, CaseIterable {
        case ready, notInstalled, signedOut, notConfigured, unreachable, modelMissing, modelUnset, unchecked
    }

    /// The wire id, because settings stores the chosen assistant by it.
    let id: Aria_Daemon_V1_AssistantId
    let name: String
    let status: Status
    /// How to make an unready assistant ready, as the daemon writes it: a
    /// clause with commands in backticks.
    let fix: String
    /// It has no default model, so the user must choose one.
    let needsModel: Bool
    /// `nil` when omitted or unknown to this build.
    let kind: Kind?

    enum Kind: Equatable, Sendable {
        case commandLineApp(CommandLineApp)
        case modelServer(ModelServer)
    }

    var commandLineApp: CommandLineApp? {
        guard case .commandLineApp(let app) = kind else { return nil }
        return app
    }

    var modelServer: ModelServer? {
        guard case .modelServer(let server) = kind else { return nil }
        return server
    }

    struct ModelServer: Equatable, Sendable {
        let setupURL: URL?
    }

    struct CommandLineApp: Equatable, Sendable {
        let installURL: URL?
        let signInMethods: [SignInMethod]
        let browser: BrowserOpener
        let exclusive: Bool
        let permission: String?
        let terminal: TerminalSignIn
        let statusCommand: String

        enum BrowserOpener: Equatable, Sendable {
            /// The app opens the browser itself and hands over no link.
            case app
            /// The daemon sends a link for the client to open.
            case client
        }

        struct TerminalSignIn: Equatable, Sendable {
            let command: String
            /// `command` signs out the account in use before it signs in.
            let replaces: Bool
        }
    }

    init(
        id: Aria_Daemon_V1_AssistantId, name: String, status: Status, fix: String = "", needsModel: Bool = false,
        kind: Kind? = nil
    ) {
        self.id = id
        self.name = name
        self.status = status
        self.fix = fix
        self.needsModel = needsModel
        self.kind = kind
    }

    init(_ wire: Aria_Daemon_V1_Assistant) throws {
        switch wire.id {
        case .unspecified, .UNRECOGNIZED: throw DaemonFailure.invalidResponse
        default: break
        }
        let status: Status
        switch wire.status {
        case .ready: status = .ready
        case .notInstalled: status = .notInstalled
        case .signedOut: status = .signedOut
        case .notConfigured: status = .notConfigured
        case .unreachable: status = .unreachable
        case .modelMissing: status = .modelMissing
        case .modelUnset: status = .modelUnset
        case .unchecked: status = .unchecked
        case .unspecified, .UNRECOGNIZED: throw DaemonFailure.invalidResponse
        }
        // Settings renders the name inside Markdown notices.
        guard !wire.name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
            wire.name.utf8.count <= 200,
            !wire.name.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }),
            !Self.hasMarkdownSyntax(wire.name)
        else { throw DaemonFailure.invalidResponse }
        let kind: Kind?
        switch wire.kind {
        case .commandLineApp(let app): kind = .commandLineApp(try CommandLineApp(app))
        case .modelServer(let server): kind = .modelServer(ModelServer(setupURL: try Self.page(server.setupURL)))
        case nil: kind = nil
        }
        self.init(
            id: wire.id, name: wire.name, status: status, fix: wire.fix, needsModel: wire.needsModel, kind: kind)
    }

    fileprivate static func hasMarkdownSyntax(_ text: String) -> Bool {
        text.contains { "[]<>`".contains($0) }
    }

    fileprivate static func page(_ text: String) throws -> URL? {
        if text.isEmpty { return nil }
        guard let parts = URLComponents(string: text), parts.scheme == "https", parts.host?.isEmpty == false,
            let url = parts.url
        else { throw DaemonFailure.invalidResponse }
        return url
    }
}

extension Assistant.CommandLineApp {
    private static let maximumCommandLength = 200
    private static let maximumPermissionLength = 300

    init(_ wire: Aria_Daemon_V1_AssistantCommandLineApp) throws {
        let installURL = try Assistant.page(wire.installURL)
        // Settings renders the commands inside Markdown code spans.
        for command in [wire.terminal.command, wire.statusCommand] {
            guard command.utf8.count <= Self.maximumCommandLength, !command.contains("`"),
                !command.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) })
            else { throw DaemonFailure.invalidResponse }
        }
        let browser: BrowserOpener
        switch wire.browser {
        case .app: browser = .app
        case .client: browser = .client
        case .unspecified, .UNRECOGNIZED: throw DaemonFailure.invalidResponse
        }
        let permission: String?
        if wire.permission.isEmpty {
            permission = nil
        } else {
            // Settings renders the permission inside a Markdown notice.
            guard wire.permission.utf8.count <= Self.maximumPermissionLength,
                !wire.permission.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }),
                !Assistant.hasMarkdownSyntax(wire.permission)
            else { throw DaemonFailure.invalidResponse }
            permission = wire.permission
        }
        self.init(
            installURL: installURL,
            signInMethods: wire.signInMethods.compactMap { method in
                switch method {
                case .browser: .browser
                case .deviceCode: .deviceCode
                case .unspecified, .UNRECOGNIZED: nil
                }
            },
            browser: browser,
            exclusive: wire.exclusive,
            permission: permission,
            terminal: TerminalSignIn(command: wire.terminal.command, replaces: wire.terminal.replaces),
            statusCommand: wire.statusCommand)
    }
}

struct AssistantModel: Equatable, Sendable {
    let id: String
    var name: String
}

struct FoundModelServer: Equatable, Sendable {
    let endpoint: String
    let port: Int
    let modelCount: Int
}

extension FoundModelServer {
    init(_ wire: Aria_Daemon_V1_FoundModelServer) throws {
        guard let port = ProviderEndpoint.port(of: wire.endpoint) else { throw DaemonFailure.invalidResponse }
        self.init(endpoint: wire.endpoint, port: port, modelCount: Int(wire.modelCount))
    }
}

/// Where a new chat goes: the project in front, and the assistant chosen in settings.
struct ChatTarget: Sendable {
    let workdir: String
    let assistantID: Aria_Daemon_V1_AssistantId
}

struct StartedChat: Equatable, Sendable {
    let ticket: UInt64
    let chat: ChatKey
}

enum SignInMethod: Equatable, Sendable {
    case browser
    case deviceCode

    var wire: Aria_Daemon_V1_SignInMethod {
        switch self {
        case .browser: .browser
        case .deviceCode: .deviceCode
        }
    }
}

/// What a sign-in hands over while it waits for the user, exactly as the
/// daemon sent it. Settings validates it before showing or opening any of it.
enum SignInProgress: Equatable, Sendable {
    case link(String)
    case deviceCode(verificationURL: String, userCode: String)
}

extension Aria_Daemon_V1_AssistantId {
    static let supported = allCases.filter { $0 != .unspecified }
}

enum ChatClient {
    static let listAssistantsRequest = Aria_Daemon_V1_ListAssistantsRequest.with {
        $0.supportedIds = Aria_Daemon_V1_AssistantId.supported
    }

    static func assistants() async throws -> [Assistant] {
        try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .listAssistants(request: ClientRequest(message: listAssistantsRequest), options: options) {
                    try assistants(from: $0.message.assistants)
                }
        }
    }

    /// A list the settings picker can show: at least one, each known once.
    static func assistants(from wire: [Aria_Daemon_V1_Assistant]) throws -> [Assistant] {
        let assistants = try wire.map { try Assistant($0) }
        guard !assistants.isEmpty, Set(assistants.map(\.id)).count == assistants.count else {
            throw DaemonFailure.invalidResponse
        }
        return assistants
    }

    /// A daemon without `CheckAssistant` fails as `unimplemented`.
    static func check(_ assistantID: Aria_Daemon_V1_AssistantId, waitForSignIn: Bool) async throws -> Assistant {
        let sent = Aria_Daemon_V1_CheckAssistantRequest.with {
            $0.assistantID = assistantID
            $0.waitForSignIn = waitForSignIn
        }
        let checked = try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .checkAssistant(request: ClientRequest(message: sent), options: options) {
                    let response = try $0.message
                    guard response.hasAssistant else { throw DaemonFailure.invalidResponse }
                    return try Assistant(response.assistant)
                }
        }
        guard checked.id == assistantID else { throw DaemonFailure.invalidResponse }
        return checked
    }

    /// Longer than the daemon's own sign-in limit, so it fires only if the daemon never ends the sign-in.
    static let signInTimeout = Duration.seconds(11 * 60)

    static func signIn(
        _ assistantID: Aria_Daemon_V1_AssistantId,
        method: SignInMethod,
        progress: @escaping @MainActor (SignInProgress) throws -> Void
    ) async throws -> Assistant {
        let sent = Aria_Daemon_V1_SignInAssistantRequest.with {
            $0.assistantID = assistantID
            $0.method = method.wire
        }
        return try await DaemonTransport.call(timeout: signInTimeout) { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .signIn(request: ClientRequest(message: sent), options: options) { response in
                    try await readSignIn(
                        response.messages, assistantID: assistantID, method: method, progress: progress)
                }
        }
    }

    static func readSignIn<Messages: AsyncSequence>(
        _ messages: Messages,
        assistantID: Aria_Daemon_V1_AssistantId,
        method: SignInMethod,
        progress: @MainActor (SignInProgress) throws -> Void
    ) async throws -> Assistant where Messages.Element == Aria_Daemon_V1_SignInAssistantResponse {
        var stream = SignInStream(assistantID: assistantID, method: method)
        for try await message in messages {
            if let step = try stream.read(message) {
                try await progress(step)
            }
        }
        return try stream.finish()
    }

    /// Unknown events are skipped; callers must read to EOF before `finish()` so a trailing error wins.
    private struct SignInStream {
        let assistantID: Aria_Daemon_V1_AssistantId
        let method: SignInMethod
        private var progressed = false
        private var result: Assistant?

        init(assistantID: Aria_Daemon_V1_AssistantId, method: SignInMethod) {
            self.assistantID = assistantID
            self.method = method
        }

        mutating func read(_ message: Aria_Daemon_V1_SignInAssistantResponse) throws -> SignInProgress? {
            guard let event = message.event else { return nil }
            guard result == nil else { throw DaemonFailure.invalidResponse }
            switch event {
            case .link(let link):
                guard method == .browser, !progressed else { throw DaemonFailure.invalidResponse }
                progressed = true
                return .link(link)
            case .deviceCode(let code):
                guard method == .deviceCode, !progressed else { throw DaemonFailure.invalidResponse }
                progressed = true
                return .deviceCode(verificationURL: code.verificationURL, userCode: code.userCode)
            case .assistant(let wire):
                let assistant = try Assistant(wire)
                guard assistant.id == assistantID else { throw DaemonFailure.invalidResponse }
                result = assistant
                return nil
            }
        }

        func finish() throws -> Assistant {
            guard let result else { throw DaemonFailure.invalidResponse }
            return result
        }
    }

    static func models(for assistantID: Aria_Daemon_V1_AssistantId) async throws -> [AssistantModel] {
        var request = Aria_Daemon_V1_ListAssistantModelsRequest()
        request.assistantID = assistantID
        let sent = request
        return try await DaemonTransport.call(timeout: .seconds(40)) { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .listModels(request: ClientRequest(message: sent), options: options) {
                    try $0.message.models.map { AssistantModel(id: $0.id, name: $0.name) }
                }
        }
    }

    static func modelServers() async throws -> [FoundModelServer] {
        try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .findModelServers(request: ClientRequest(message: .init()), options: options) {
                    try $0.message.servers.map(FoundModelServer.init)
                }
        }
    }

    static func listChatSkills() async throws -> [ChatGuide] {
        try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .listChatSkills(request: ClientRequest(message: .init()), options: options) {
                    try chatSkills(from: $0.message)
                }
        }
    }

    static func chatSkills(from wire: Aria_Daemon_V1_ListChatSkillsResponse) throws -> [ChatGuide] {
        guard Aria_Daemon_V1_AssistantId.supported.contains(wire.assistantID),
            wire.assistantID != .localModel || wire.names.isEmpty, wire.names.count <= 256
        else { throw DaemonFailure.invalidResponse }
        var previous = ""
        return try wire.names.map { name in
            guard (1...64).contains(name.utf8.count), name > previous,
                name.unicodeScalars.allSatisfy({
                    ("a"..."z").contains($0) || ("0"..."9").contains($0) || $0 == "-" || $0 == "_"
                })
            else { throw DaemonFailure.invalidResponse }
            previous = name
            return .skill(name: name, assistantID: wire.assistantID)
        }
    }

    static func resolve() async throws -> ChatTarget {
        try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .resolve(request: ClientRequest(message: .init()), options: options) {
                    let resolved = try $0.message
                    return ChatTarget(workdir: resolved.workdir, assistantID: resolved.assistantID)
                }
        }
    }

    /// The daemon names the chat. The reply comes back only as the ticket's REPLIED event.
    static func start(
        text: String, context: ChatContext?, at target: ChatTarget, ownVoice: Bool, tapCancels: Bool
    ) async throws -> StartedChat {
        let sent = startRequest(
            text: text, context: context, at: target, ownVoice: ownVoice, tapCancels: tapCancels)
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .ask(request: ClientRequest(message: sent), options: options) { try started($0.message) }
        }
    }

    /// With no output mode, the daemon types nothing.
    static func startRequest(
        text: String, context: ChatContext?, at target: ChatTarget, ownVoice: Bool, tapCancels: Bool
    ) -> Aria_Daemon_V1_AskRequest {
        var request = Aria_Daemon_V1_AskRequest()
        request.text = text
        request.assistantID = target.assistantID
        switch context {
        case .guide(let guide):
            request.guided = .with {
                $0.workdir = target.workdir
                switch guide {
                case .prompt(let id, _): $0.promptID = id
                case .skill(let name, _): $0.skill = name
                }
            }
        case .quote, nil:
            request.start = .with {
                $0.workdir = target.workdir
                if let source = context?.source {
                    $0.quote = source.text
                    $0.quotedEntryID = source.entry
                }
            }
        }
        request.ownVoice = ownVoice
        request.tapCancels = tapCancels
        return request
    }

    /// A daemon without chats answers with no key, which leaves nothing to follow up in.
    static func started(_ response: Aria_Daemon_V1_AskResponse) throws -> StartedChat {
        guard response.hasChat else { throw DaemonFailure.invalidResponse }
        return StartedChat(ticket: response.ticket, chat: try ChatKey(response.chat))
    }

    /// The reply comes back only as the returned ticket's REPLIED event.
    static func ask(
        text: String, in chat: ChatKey, folder: String?, ownVoice: Bool, tapCancels: Bool
    ) async throws -> UInt64 {
        let sent = askRequest(text: text, in: chat, folder: folder, ownVoice: ownVoice, tapCancels: tapCancels)
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .ask(request: ClientRequest(message: sent), options: options) { try $0.message.ticket }
        }
    }

    /// With no output mode, the daemon types nothing.
    static func askRequest(
        text: String, in chat: ChatKey, folder: String?, ownVoice: Bool, tapCancels: Bool
    ) -> Aria_Daemon_V1_AskRequest {
        var request = Aria_Daemon_V1_AskRequest()
        request.text = text
        request.assistantID = chat.assistantID
        request.named = .with {
            $0.name = chat.name
            // The daemon uses this only for a chat whose folder record it lost, such as to its
            // record cap. Without it the daemon would refuse the ask. A recorded folder wins.
            $0.workdir = folder ?? ""
        }
        request.ownVoice = ownVoice
        request.tapCancels = tapCancels
        return request
    }

    /// Runs a stored prompt from a press and returns its ticket. The result
    /// is typed only into `application`, the app that was in front.
    static func runPrompt(text: String, promptID: String, application: String?) async throws -> UInt64 {
        var request = Aria_Daemon_V1_RunPromptRequest()
        request.text = text
        request.promptID = promptID
        request.applicationID = application ?? ""
        request.tapCancels = true
        request.escapeCancels = true
        request.outputMode = .insertOrCopy
        let sent = request
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .runPrompt(request: ClientRequest(message: sent), options: options) { try $0.message.ticket }
        }
    }

    /// Runs a prompt on a history entry and types nothing. The result comes back only as its
    /// ticket's REPLIED event. The daemon saves it under the entry when history is on.
    static func runPromptForReply(entry: UInt64, source: PromptSource) async throws -> UInt64 {
        if case .callNote(let sessionID, let assistant) = source {
            return try await writeNote(on: sessionID, by: assistant)
        }
        let sent = replyRequest(entry: entry, source: source)
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .runPrompt(request: ClientRequest(message: sent), options: options) { try $0.message.ticket }
        }
    }

    /// With no output mode, the daemon types nothing.
    static func replyRequest(entry: UInt64, source: PromptSource) -> Aria_Daemon_V1_RunPromptRequest {
        var request = Aria_Daemon_V1_RunPromptRequest()
        request.historyEntryID = entry
        switch source {
        case .stored(let id): request.promptID = id
        case .oneOff(let instructions): request.instructions = instructions
        case .builtInNote: request.builtIn = .note
        case .callNote: break
        }
        return request
    }

    static func owedNotes() async throws -> [OwedNote] {
        try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .listOwedNotes(request: ClientRequest(message: .init()), options: options) {
                    try $0.message.notes.map(OwedNote.init)
                }
        }
    }

    /// Sends the call's transcript to `assistant`, or to nobody when the settings name another one.
    /// `nil` only joins a note being written. The note arrives as a prompt's reply does.
    static func writeNote(on sessionID: String, by assistant: Aria_Daemon_V1_AssistantId?) async throws -> UInt64 {
        let sent = Aria_Daemon_V1_WriteNoteRequest.with {
            $0.sessionID = sessionID
            if let assistant { $0.assistantID = assistant }
        }
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .writeNote(request: ClientRequest(message: sent), options: options) { try $0.message.ticket }
        }
    }

    static func cancelNote(on sessionID: String) async throws {
        let sent = Aria_Daemon_V1_CancelNoteRequest.with { $0.sessionID = sessionID }
        try await DaemonTransport.call { client, options in
            _ = try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .cancelNote(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }

    /// `chat`'s asks the daemon runs or has waiting, the running one first.
    static func pendingAsks(in chat: ChatKey) async throws -> [Aria_Daemon_V1_PendingAsk] {
        let sent = Aria_Daemon_V1_ListPendingAsksRequest.with { $0.chat = chat.wire }
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .listPendingAsks(request: ClientRequest(message: sent), options: options) { try $0.message.asks }
        }
    }

    static func cancel(ticket: UInt64) async throws {
        let sent = Aria_Daemon_V1_CancelAskRequest.with { $0.ticket = ticket }
        _ = try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .cancel(request: ClientRequest(message: sent), options: options) { try $0.message.wasPending }
        }
    }

    /// Stops `chat`'s running ask and every one waiting behind it.
    static func cancel(chat: ChatKey) async throws {
        let sent = Aria_Daemon_V1_CancelChatRequest.with { $0.chat = chat.wire }
        _ = try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .cancelChat(request: ClientRequest(message: sent), options: options) {
                    try $0.message.cancelledCount
                }
        }
    }

    /// Deletes every saved ask of `chat` and forgets what continues it. A chat already gone
    /// succeeds. One with an ask running or waiting fails as busy.
    static func deleteChat(_ chat: ChatKey) async throws {
        let sent = Aria_Daemon_V1_DeleteChatRequest.with { $0.chat = chat.wire }
        _ = try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .deleteChat(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }

    /// Returns `chat` under the name the daemon kept. A name another chat of the assistant has
    /// fails as taken. An ask running or waiting under either name fails as busy.
    static func renameChat(_ chat: ChatKey, to name: String) async throws -> ChatKey {
        let sent = Aria_Daemon_V1_RenameChatRequest.with {
            $0.chat = chat.wire
            $0.name = name
        }
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .renameChat(request: ClientRequest(message: sent), options: options) {
                    let response = try $0.message
                    guard response.hasChat else { throw DaemonFailure.invalidResponse }
                    return try ChatKey(response.chat)
                }
        }
    }

    /// Writes a prompt's file when the request carries instructions, then its entry in the prompt list.
    static func savePrompt(
        _ request: Aria_Daemon_V1_SavePromptRequest
    ) async throws -> Aria_Daemon_V1_SavePromptResponse {
        let sent = request
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .savePrompt(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }

    /// Takes the prompt off the list. Its file stays where it is.
    static func removePrompt(id: String) async throws {
        let sent = Aria_Daemon_V1_RemovePromptRequest.with { $0.id = id }
        _ = try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .removePrompt(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }

    /// `file` as a run would read it.
    static func getPrompt(file: URL) async throws -> PromptDraft.Contents {
        let request = Aria_Daemon_V1_GetPromptRequest.with { $0.file = file.standardizedFileURL.path }
        do {
            let response = try await DaemonTransport.call { client, options in
                try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                    .getPrompt(request: ClientRequest(message: request), options: options) { try $0.message }
            }
            return try PromptDraft.Contents(response)
        } catch DaemonFailure.refused(.promptUnreadable) {
            return .unreadable
        }
    }

    /// The daemon types no more at once (`DeliverRequest.text`).
    static let maximumDeliveryBytes = 64 * 1024

    static func fitsDelivery(_ text: String) -> Bool {
        text.utf8.count <= maximumDeliveryBytes
    }

    /// Types `text` into `application`, the app that was in front, or copies
    /// it where that app refuses insertion.
    static func deliver(text: String, application: String?) async throws -> Aria_Daemon_V1_DeliveryOutcome {
        var request = Aria_Daemon_V1_DeliverRequest()
        request.text = text
        request.applicationID = application ?? ""
        request.outputMode = .insertOrCopy
        let sent = request
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_ChatService.Client(wrapping: client)
                .deliver(request: ClientRequest(message: sent), options: options) { try $0.message.outcome }
        }
    }
}

extension PromptDraft.Contents {
    init(_ response: Aria_Daemon_V1_GetPromptResponse) throws {
        switch response.contents {
        case .instructions(let text): self = .text(text)
        case .missing: self = .missing
        case nil: throw DaemonFailure.invalidResponse
        }
    }
}

extension ChatKey {
    init(_ wire: Aria_Daemon_V1_ChatKey) throws {
        switch wire.assistantID {
        case .unspecified, .UNRECOGNIZED: throw DaemonFailure.invalidResponse
        default: break
        }
        guard !wire.name.isEmpty else { throw DaemonFailure.invalidResponse }
        self.init(assistantID: wire.assistantID, name: wire.name)
    }

    var wire: Aria_Daemon_V1_ChatKey {
        .with {
            $0.assistantID = assistantID
            $0.name = name
        }
    }
}
