/// Something to do with the call on the open page. ⌘K lists them.
struct CallAction: Identifiable, Equatable {
    enum Kind: Hashable {
        case pause, goOn
        case includeMicrophone, leaveOutMicrophone
        /// Asks first, since it can't be undone.
        case deleteYourWords
        case refuseNote
        /// Lists the prompts.
        case runPrompt
        case builtInNote
        case prompt(id: String)
        case openInSearchBar
        case showInFinder
    }

    let kind: Kind
    let title: String
    var isEnabled = true

    var id: Kind { kind }
}

extension CallAction {
    @MainActor static func all(for presenter: CallPresenter) -> [CallAction] {
        let status = presenter.status
        guard !status.isRunning else { return live(status) }
        guard let session = presenter.page.session else { return [] }
        var actions: [CallAction] = []
        if let entry = session.entry {
            actions = [
                .init(
                    kind: .runPrompt, title: "Run Prompt",
                    isEnabled: session.stage == .ready && !entry.isTranscriptUnavailable),
                .init(kind: .openInSearchBar, title: "Open in Search Bar"),
            ]
        }
        if session.transcriptFile != nil { actions.append(.init(kind: .showInFinder, title: "Show in Finder")) }
        // Last, since Return runs the first one that can run.
        if session.stage == .finishing, session.prompt != nil {
            actions.append(.init(kind: .refuseNote, title: "Don’t Write a Note"))
        }
        return actions
    }

    @MainActor private static func live(_ status: SystemTranscriptionStatus) -> [CallAction] {
        guard let flow = status.flow else { return [] }
        var actions: [CallAction] = [
            flow.isPaused
                ? .init(kind: .goOn, title: "Continue", isEnabled: status.canPause)
                : .init(kind: .pause, title: "Pause", isEnabled: status.canPause)
        ]
        if let includesMicrophone = status.includesMicrophone {
            actions.append(
                includesMicrophone
                    ? .init(
                        kind: .leaveOutMicrophone, title: "Leave Out Your Microphone",
                        isEnabled: status.canSetMicrophone)
                    : .init(
                        kind: .includeMicrophone, title: "Include Your Microphone", isEnabled: status.canSetMicrophone))
        }
        if flow.hasMicrophoneAudio {
            actions.append(
                .init(
                    kind: .deleteYourWords, title: "Delete What You Said So Far…", isEnabled: status.canDeleteYourWords)
            )
        }
        return actions
    }
}
