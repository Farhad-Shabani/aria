/// Something to do with the call on the open page. ⌘K lists them.
struct CallAction: Identifiable, Equatable {
    enum Kind: Hashable {
        case pause, goOn
        case includeMicrophone, leaveOutMicrophone
        /// Asks first, since it can't be undone.
        case deleteYourWords
        case refuseNote
        case saveTranscript
        /// Asks first, since it can't be undone.
        case discardTranscript
        /// Lists the prompts.
        case runPrompt
        case builtInNote
        case prompt(id: String)
        case openInSearchBar
        case showInFinder
        case resize
    }

    let kind: Kind
    let title: String
    var isEnabled = true

    var id: Kind { kind }
}

extension CallAction {
    @MainActor static func all(for presenter: CallPresenter) -> [CallAction] {
        let status = presenter.status
        guard !status.isRunning else { return live(presenter) }
        guard let session = presenter.page.session else { return presenter.isExpanded ? [resize(presenter)] : [] }
        var actions: [CallAction] = []
        if let entry = session.entry {
            actions = [
                .init(
                    kind: .runPrompt, title: "Run Prompt",
                    isEnabled: session.stage == .ready && !entry.isTranscriptUnavailable),
                .init(kind: .openInSearchBar, title: "Open in Search Bar"),
            ]
        }
        let isUnsaved = presenter.unsavedTranscript != nil
        if isUnsaved {
            actions.append(.init(kind: .saveTranscript, title: "Save…", isEnabled: presenter.canChangeUnsaved))
        }
        if session.transcriptFile != nil { actions.append(showInFinder) }
        actions.append(resize(presenter))
        // Return defaults to the first enabled action. Keep destructive actions last.
        if session.stage == .finishing, session.prompt != nil {
            actions.append(.init(kind: .refuseNote, title: "Don’t Write a Note"))
        }
        if isUnsaved {
            actions.append(.init(kind: .discardTranscript, title: "Discard…", isEnabled: presenter.canChangeUnsaved))
        }
        return actions
    }

    private static let showInFinder = CallAction(kind: .showInFinder, title: "Show in Finder")

    @MainActor private static func resize(_ presenter: CallPresenter) -> CallAction {
        .init(kind: .resize, title: presenter.pageSize == .large ? "Show in Corner" : "Show Large")
    }

    @MainActor private static func live(_ presenter: CallPresenter) -> [CallAction] {
        let status = presenter.status
        var actions: [CallAction] = []
        if let flow = status.flow {
            actions.append(
                flow.isPaused
                    ? .init(kind: .goOn, title: "Continue", isEnabled: status.canPause)
                    : .init(kind: .pause, title: "Pause", isEnabled: status.canPause))
        }
        if let includesMicrophone = status.includesMicrophone {
            actions.append(
                includesMicrophone
                    ? .init(
                        kind: .leaveOutMicrophone, title: "Leave Out Your Microphone",
                        isEnabled: status.canSetMicrophone)
                    : .init(
                        kind: .includeMicrophone, title: "Include Your Microphone", isEnabled: status.canSetMicrophone))
        }
        if status.transcriptFile != nil { actions.append(showInFinder) }
        actions.append(resize(presenter))
        if status.flow?.hasMicrophoneAudio == true {
            actions.append(
                .init(
                    kind: .deleteYourWords, title: "Delete What You Said So Far…", isEnabled: status.canDeleteYourWords)
            )
        }
        return actions
    }
}
