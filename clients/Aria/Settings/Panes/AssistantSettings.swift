import SwiftUI

struct AssistantSettings: View {
    @ObservedObject var settings: DaemonSettings
    @ObservedObject var catalog: AssistantCatalog

    var body: some View {
        SettingsForm(settings: settings) { editor in
            let selected = catalog.choices.first { $0.id == editor.snapshot.assistantID }
            ItemPage(title: "Assistant", subtitle: "Chat and Prompts") {
                SettingsIcon(symbol: "sparkles", side: SettingsMetrics.headerIconSide)
            } content: {
                Section {
                    Picker(selection: editor.binding(\.assistantID, \.assistantID)) {
                        if selected == nil {
                            Text("Choose an assistant").tag(editor.snapshot.assistantID)
                        }
                        ForEach(catalog.choices, id: \.id) { assistant in
                            Text(assistant.menuTitle).tag(assistant.id)
                        }
                    } label: {
                        HStack {
                            Text("Assistant")
                            // Always laid out, so the row keeps its size while a check runs.
                            let isChecking = selected != nil && catalog.checking == selected?.id
                            ProgressView()
                                .controlSize(.small)
                                .opacity(isChecking ? 1 : 0)
                                .accessibilityHidden(!isChecking)
                                .accessibilityLabel("Checking")
                        }
                    }
                    .disabled(catalog.choices.isEmpty)
                    if catalog.failure == nil, let selected {
                        AssistantStatus(assistant: selected, catalog: catalog, editor: editor)
                    }
                    if catalog.failure == nil, selected == nil,
                        let suggestion = catalog.suggestion(selected: editor.snapshot.assistantID)
                    {
                        LabeledContent(
                            suggestion.status == .ready
                                ? "\(suggestion.name) is ready" : "\(suggestion.name) is installed"
                        ) {
                            Button("Use \(suggestion.name)") { editor.set(\.assistantID, to: suggestion.id) }
                        }
                    }
                    if catalog.isLoading && catalog.choices.isEmpty {
                        ProgressLabel("Loading assistants…")
                    }
                    if catalog.failure != nil {
                        NoticeText(notice: catalog.failure)
                        Button("Try Again") { Task { await catalog.refresh(selected: editor.snapshot.assistantID) } }
                            .disabled(catalog.isLoading)
                    }
                } footer: {
                    if let requirement = selected?.requirement {
                        Text(requirement)
                    }
                }
                if catalog.failure == nil, selected?.modelServer != nil {
                    ModelServerSection(editor: editor)
                }
                // Both lists come from the daemon, so one failure covers both.
                if catalog.failure == nil, let selected, let modelID = AssistantEdits.modelID(in: editor.snapshot) {
                    AssistantModelSection(
                        assistant: selected,
                        modelID: editor.binding(modelID) { value, patch in
                            AssistantEdits.setModelID(value, for: selected.id, in: &patch)
                        },
                        modelServer: settings.confirmed?.providerEndpoint ?? ""
                    )
                    .id(selected.id)
                }
                if settings.lastError != nil {
                    Section {
                        NoticeText(notice: "Aria couldn’t confirm these settings.")
                        Button("Try Again") { Task { await settings.sync() } }
                    }
                }
            }
        }
        // Leaving the pane or closing the window ends a sign-in. Switching to
        // the browser leaves the pane open, so it doesn't.
        .onDisappear { catalog.cancelSignIn() }
        .onReceive(settings.$snapshot) { catalog.select($0?.assistantID) }
        .task { await catalog.recheckInterrupted(selected: settings.snapshot?.assistantID) }
    }
}

private struct AssistantStatus: View {
    let assistant: Assistant
    @ObservedObject var catalog: AssistantCatalog
    let editor: SettingsEditor
    @Environment(\.openURL) private var openURL

    var body: some View {
        if let attempt = catalog.attempt, attempt.assistantID == assistant.id {
            SignInAttemptRow(assistant: assistant, attempt: attempt, catalog: catalog)
        } else if let message = catalog.retryMessage(for: assistant.id) {
            LabeledContent(message) {
                Button("Try Again") { Task { await catalog.refresh(selected: assistant.id) } }
                    .disabled(catalog.isLoading)
            }
        } else if let problem = assistant.problem {
            AssistantStatusRow(problem: problem, fix: assistant.hint(offersSignIn: offersSignIn)) {
                Group {
                    if assistant.status == .signedOut && offersSignIn {
                        if catalog.offersDeviceCode && assistant.signsInWithDeviceCode {
                            Button("Use Device Code") {
                                Task { await catalog.signIn(selected: assistant.id, method: .deviceCode) }
                            }
                        }
                        Button("Try Again") { Task { await catalog.refresh(selected: assistant.id) } }
                        Button("Sign In") {
                            Task { await catalog.signIn(selected: assistant.id, method: .browser) }
                        }
                        .buttonStyle(.borderedProminent)
                    } else if assistant.status == .notInstalled {
                        if let suggestion = catalog.suggestion(selected: assistant.id) {
                            Button("Use \(suggestion.name)") { editor.set(\.assistantID, to: suggestion.id) }
                        }
                        Button("Try Again") { Task { await catalog.refresh(selected: assistant.id) } }
                        if let page = assistant.commandLineApp?.installURL {
                            Button("Open Install Page") { openURL(page) }
                        }
                    } else if assistant.status.canTryAgain || assistant.status == .signedOut {
                        Button("Try Again") { Task { await catalog.refresh(selected: assistant.id) } }
                    }
                    if let page = assistant.setupPage {
                        Button("Open Setup Guide") { openURL(page) }
                    }
                }
                .disabled(catalog.isLoading)
            }
        }
        if let notice = catalog.notice, notice.assistantID == assistant.id {
            NoticeText(notice: notice.text)
        }
    }

    private var offersSignIn: Bool {
        assistant.signsIn && !catalog.signsInManually(assistant.id)
    }
}

private struct SignInAttemptRow: View {
    static func deviceCodeWarning(name: String) -> String {
        "This code signs \(name) in on your Mac. Enter it only if you started sign-in here. "
            + "Never share it or enter someone else’s code."
    }

    let assistant: Assistant
    let attempt: SignInAttempt
    @ObservedObject var catalog: AssistantCatalog

    private var name: String { assistant.name }

    var body: some View {
        switch attempt.stage {
        case .browser(let page):
            HStack(alignment: .firstTextBaseline) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Finish signing in to \(name) in your browser.")
                    if let app = assistant.commandLineApp, app.browser == .app, !app.terminal.command.isEmpty {
                        let hint =
                            "If \(name) asks for a code, click **Cancel** and run `\(app.terminal.command)` in Terminal."
                        Text(markdown: hint)
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer()
                cancel
                if assistant.commandLineApp?.browser == .client {
                    Button("Open Sign-In Page") { catalog.reopenSignInPage() }
                        .disabled(page == nil)
                }
            }
        case .deviceCode(nil):
            HStack {
                ProgressLabel("Getting a code…")
                Spacer()
                cancel
            }
        case .deviceCode(let code?):
            VStack(alignment: .leading, spacing: 8) {
                Text(Self.deviceCodeWarning(name: name))
                LabeledContent("Code") {
                    Text(code.userCode)
                        .font(.title3.monospaced())
                        .textSelection(.enabled)
                }
                HStack {
                    Spacer()
                    cancel
                    Button("Open Device Page") { catalog.reopenSignInPage() }
                }
            }
        case .finishing:
            ProgressLabel("Checking \(name)…")
        }
    }

    private var cancel: some View {
        Button("Cancel") { Task { await catalog.stopSignIn() } }
    }
}

/// One unready assistant, laid out as System Settings shows an account
/// that needs attention. The window rechecks it on coming to the front.
private struct AssistantStatusRow<Action: View>: View {
    let problem: String
    let fix: String
    @ViewBuilder let action: Action

    var body: some View {
        HStack(alignment: .firstTextBaseline) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(.attention)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text(problem)
                Text((try? AttributedString(markdown: fix)) ?? AttributedString(fix))
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }
            Spacer()
            action
        }
    }
}

extension Assistant {
    static func sentence(fromClause clause: String) -> String {
        guard let first = clause.first else { return clause }
        let sentence = first.uppercased() + clause.dropFirst()
        return sentence.hasSuffix(".") ? sentence : sentence + "."
    }

    fileprivate var fixSentence: String { Self.sentence(fromClause: fix) }

    func hint(offersSignIn: Bool) -> String {
        switch status {
        case .signedOut:
            if offersSignIn {
                let step = "Sign in to \(name) in your browser."
                return commandLineApp?.exclusive == true
                    ? step + " If another \(name) sign-in is open, finish it first." : step
            }
            guard let app = commandLineApp, !app.terminal.command.isEmpty else { return fixSentence }
            let step = "Run `\(app.terminal.command)` in Terminal."
            return app.terminal.replaces
                ? "`\(app.terminal.command)` signs out the \(name) account you use now first. " + step : step
        case .unchecked:
            guard let command = commandLineApp?.statusCommand, !command.isEmpty else { return fixSentence }
            let check = "To check it in Terminal, run `\(command)`."
            return fixSentence.isEmpty ? check : fixSentence + " " + check
        case .notConfigured where modelServer != nil:
            return "Choose a model server below, or enter its port."
        default:
            return fixSentence
        }
    }

    var setupPage: URL? {
        switch status {
        case .notConfigured, .unreachable, .modelMissing: modelServer?.setupURL
        case .ready, .notInstalled, .signedOut, .modelUnset, .unchecked: nil
        }
    }

    var menuTitle: String { status == .notInstalled ? "\(name) (Not Installed)" : name }

    var signsInWithDeviceCode: Bool { commandLineApp?.signInMethods.contains(.deviceCode) == true }

    fileprivate var signsIn: Bool { commandLineApp?.signInMethods.isEmpty == false }

    var requirement: String? {
        switch kind {
        case .commandLineApp: "\(name) needs its command-line app."
        case .modelServer: "\(name) sends your requests to a model server on your Mac, such as Ollama."
        case nil: nil
        }
    }

    var problem: String? {
        switch status {
        case .notInstalled: return "\(name) isn’t installed"
        case .signedOut: return "\(name) isn’t signed in"
        case .notConfigured: return "\(name) isn’t set up"
        case .unreachable: return "\(name) isn’t answering"
        case .modelMissing: return "The chosen model isn’t available"
        // The Model row is where the user fixes this.
        case .modelUnset: return nil
        case .unchecked: return "Aria couldn’t check \(name)"
        case .ready: return nil
        }
    }
}

extension Assistant.Status {
    /// An assistant that doesn't answer always has a `problem` that says why.
    var answers: Bool {
        switch self {
        case .ready, .modelMissing, .modelUnset: return true
        case .notInstalled, .signedOut, .notConfigured, .unreachable, .unchecked: return false
        }
    }

    var canTryAgain: Bool { self == .unchecked || self == .unreachable || self == .notInstalled }
}
