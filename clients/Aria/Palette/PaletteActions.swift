import Foundation

/// What can be done on the palette's page or with its selected row, decided
/// from the state alone. The controller does them.
struct PaletteActions {
    let model: PaletteModel
    /// The last prompt run from the palette, which the result page or a transcript's tab shows.
    var result: PromptRun?
    var isSystemTranscriptionRunning = false
    var isStopping = false
    var transcript = SystemTranscript()
    /// The entry the entry page shows.
    var detail: HistoryItem?
    var isLoadingDetail = false
    /// The chat the chat page shows.
    var chat: Chat?
    var chatTakesFollowUp = false
    /// The chat the selected row replies in, which it can stop.
    var replying: Chat?
    var history = HistoryWork()
    /// Whether an app was in front when the palette opened, to type into.
    var hasFrontApp = false
    var phonePairingStatus = PhonePairing.Status.loading
    var canSwitchPhonePairing = false
    var stats = StatsState.Phase.loading
    /// One edit at a time, so a held key doesn't send the same one again.
    var isEditingDictionary = false
    /// Covers unsaved transcripts and saved sessions.
    var isChangingUnsaved = false
    var dictation = PaletteDictation.Phase.idle
    var needsRestart = false
    var canRestart = false
    var tabs: TranscriptTabs?
    var linkedChat: ChatKey?
    var isLinkedChatReplying = false

    var all: [PaletteAction] {
        pageActions.map { action in
            var action = action
            if action.key == .tab { action.isEnabled = action.isEnabled && tabCanPick }
            return action
        }
    }

    /// A chip replaces the field a recording types into, which would drop the recording.
    private var tabCanPick: Bool { !dictation.takesKeys }

    private var pageActions: [PaletteAction] {
        guard !model.isRenaming else { return [] }
        switch model.page {
        case .commands:
            guard model.input == nil else { return [] }
            if model.isInSettings { return settingActions }
            if model.listing == .missingTranscripts {
                let all = PaletteAction(kind: .restoreAllSessions, isInFooter: true, isEnabled: !isChangingUnsaved)
                return rowActions + [all]
            }
            let add = model.unlistedWord.map {
                [PaletteAction(kind: .addWord($0), isInFooter: true, isEnabled: !isEditingDictionary)]
            }
            return rowActions + (add ?? [])
        case .prompt:
            return []
        case .chat:
            return chat.map(chatActions) ?? []
        case .entry:
            return detail.map { actions(for: $0, isOpen: true) } ?? []
        case .liveTranscript:
            let copy =
                model.lineSelection.text(in: transcript).map { PaletteAction(kind: .copyText($0), isInFooter: true) }
                ?? PaletteAction(kind: .copyTranscript, isInFooter: true, isEnabled: !transcript.lines.isEmpty)
            return isSystemTranscriptionRunning ? [copy, stop] : [copy]
        case .phonePairing:
            switch phonePairingStatus {
            case .live(let invite, let expiresAt):
                return [
                    PaletteAction(kind: .copyPairingCode(invite, expiresAt: expiresAt), isInFooter: true),
                    PaletteAction(kind: .turnOffPhonePairing, isEnabled: canSwitchPhonePairing),
                ]
            case .relayOff:
                return [PaletteAction(kind: .turnOnPhonePairing, isInFooter: true, isEnabled: canSwitchPhonePairing)]
            case .loading, .daemonOff, .failed, .restarting:
                return []
            }
        case .stats:
            let page = PaletteAction(kind: .openSettings(.pane(.stats)), isInFooter: true)
            // Settings has no Stats page while stats are off or empty, so this shows the switch.
            let setting = PaletteAction(kind: .openSettings(.row(.keepUsageStats)), isInFooter: true)
            switch stats {
            case .loaded(.off): return [setting, PaletteAction(kind: .turnOnStats, isInFooter: true)]
            case .loaded(.empty): return [setting]
            case .failed: return [page, PaletteAction(kind: .reloadStats, isInFooter: true)]
            case .loading, .loaded(.available): return [page]
            }
        case .unsaved(let transcript):
            return [
                PaletteAction(kind: .saveTranscript(transcript), isInFooter: true, isEnabled: !isChangingUnsaved),
                PaletteAction(kind: .discardTranscript(transcript), isInFooter: true, isEnabled: !isChangingUnsaved),
            ]
        case .result:
            switch result?.state {
            case .replied(let text)?:
                let copy = [PaletteAction(kind: .copyText(text), isInFooter: true)] + copyCode(in: [text])
                guard case .oneOff(let instructions)? = result?.source else { return copy }
                return copy + [PaletteAction(kind: .saveAsPrompt(instructions: instructions), isInFooter: true)]
            case .failed(let failure)? where failure.canRetry:
                return [PaletteAction(kind: .retry, isInFooter: true)]
            case .failed?, .running?, nil:
                return []
            }
        }
    }

    private var settingActions: [PaletteAction] {
        let restart = PaletteAction(kind: .restartToApply, isInFooter: true, isEnabled: canRestart)
        let open = model.setting?.destination.map { PaletteAction(kind: .openSettings($0), isInFooter: true) }
        return (needsRestart ? [restart] : []) + (open.map { [$0] } ?? [])
    }

    private var rowActions: [PaletteAction] {
        switch model.selected {
        case .entry(let entry):
            return actions(for: entry, isOpen: false) + stop(replying)
        case .chat(let chat):
            return actions(for: chat, isReplying: replying != nil) + stop(replying)
        case .command(let command) where command.action == .showLiveTranscript: return [stop]
        case .command(let command):
            switch command.action {
            case .runPrompt(let id):
                return [
                    PaletteAction(kind: .editPrompt(id: id), isInFooter: true),
                    PaletteAction(kind: .useInChat(.prompt(id: id, name: command.title)), isInFooter: true),
                ]
            case .useGuide(.prompt(let id, _)):
                return [PaletteAction(kind: .editPrompt(id: id), isInFooter: true)]
            case .openSettings(nil): return [PaletteAction(kind: .listSettings, isInFooter: true)]
            case .listedWord(let word):
                return [PaletteAction(kind: .removeWord(word), isInFooter: true, isEnabled: !isEditingDictionary)]
            default: return []
            }
        case .result(let result):
            return [PaletteAction(kind: .copyText(result.text)), PaletteAction(kind: .open(.result(result)))]
        case .session(let session):
            let delete = PaletteAction(kind: .deleteSession(session), isInFooter: true, isEnabled: !isChangingUnsaved)
            let open = session.standsForEntry ? session.entryID.map { [PaletteAction(kind: .openEntry($0))] } : nil
            return session.isFinishing ? [] : [delete] + (open ?? [])
        case .unsaved, .missingTranscripts, nil: return []
        }
    }

    /// A prompt, a rename, and a delete each need the chat's saved asks, so none shows while
    /// history is off.
    private func chatActions(_ chat: Chat) -> [PaletteAction] {
        var actions: [PaletteAction] = []
        let selection = model.messageSelection
        if let text = selection.text(in: chat.asks) {
            actions.append(PaletteAction(kind: .copyText(text), isInFooter: true))
            actions += copyCode(in: selection.replies(in: chat.asks))
            // Kept out of the footer. With no follow-up typed, the footer shows Return typing the text.
            if hasFrontApp { actions.append(PaletteAction(kind: .typeText(text))) }
        }
        let ask = selection.focusedAsk(in: chat.asks)
        if chat.canStop, let key = chat.key { actions.append(PaletteAction(kind: .stopAsk(key), isInFooter: true)) }
        guard model.keepsHistory else { return actions }
        if let entry = ask.flatMap(chat.entry(of:)) {
            actions.append(PaletteAction(kind: .runPrompt(on: entry), isEnabled: model.canAttach(entry)))
        }
        guard let key = chat.key else { return actions }
        actions.append(
            PaletteAction(kind: .renameChat(key), isEnabled: !history.isClearing))
        actions.append(
            PaletteAction(
                kind: .deleteChat(key),
                isEnabled: !chat.isReplying && !history.isClearing && history.deletingID == nil))
        return actions
    }

    /// A replying chat refuses a delete, as on its page.
    private func actions(for chat: SavedChat, isReplying: Bool) -> [PaletteAction] {
        var actions: [PaletteAction] = []
        if chat.newest.canCopy {
            actions.append(PaletteAction(kind: .copyEntry(chat.newest), isEnabled: !history.isClearing))
        }
        actions.append(
            PaletteAction(
                kind: .renameChat(chat.key),
                isEnabled: !history.isClearing))
        actions.append(
            PaletteAction(
                kind: .deleteChat(chat.key), isEnabled: !isReplying && history.canDelete(chat.newest)))
        actions.append(PaletteAction(kind: .open(.chat(chat))))
        return actions
    }

    /// Stop for a row whose chat replies off its page, once the daemon has named it.
    private func stop(_ chat: Chat?) -> [PaletteAction] {
        guard let chat, chat.canStop, let key = chat.key else { return [] }
        return [PaletteAction(kind: .stopAsk(key), isInFooter: true)]
    }

    func typesOnReturn(_ item: PaletteItem) -> Bool {
        hasFrontApp && item.isTypable && !history.isClearing
            && item.entry.map { model.missingSession(of: $0.id) == nil } ?? true
    }

    enum FollowUpReturn: Equatable {
        /// Stops the recording into the follow-up field.
        case dictation
        /// Sends the follow-up in the chat on screen.
        case send
        case followUp(ChatKey)
        /// Starts a chat that quotes the text on screen, from history entry `entry`.
        case start(quote: String, entry: UInt64)
        case type(String)
    }

    /// What Return does on a page with a follow-up field. With something typed it sends or starts
    /// a chat. Otherwise it types the focused text.
    var followUpReturn: FollowUpReturn? {
        if dictation.takesKeys { return .dictation }
        let isTyped = !model.followUp.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        switch model.page {
        case .chat:
            if isTyped { return .send }
            guard hasFrontApp, let asks = chat?.asks, let text = model.messageSelection.text(in: asks)
            else { return nil }
            return .type(text)
        case .entry, .result:
            // The daemon can't take a second question until it replied to the first.
            if isLinkedChatReplying { return nil }
            if isTyped, let linkedChat { return .followUp(linkedChat) }
            guard let quote = followUpQuote, quote.fits else { return nil }
            if isTyped { return .start(quote: quote.text, entry: quote.entry) }
            guard hasFrontApp else { return nil }
            guard let tabs else { return .type(quote.text) }
            // A stray Return must not type a whole call.
            return tabs.result.map { .type($0.text) }
        case .commands, .liveTranscript, .phonePairing, .stats, .prompt, .unsaved:
            return nil
        }
    }

    struct Quote {
        enum Source: String {
            case dictation, transcript, result
        }

        let text: String
        let entry: UInt64
        let source: Source

        var fits: Bool { text.utf8.count <= ChatAsk.quoteLimit }
    }

    /// What a follow-up on the entry or result page quotes: the focused result, else the entry.
    /// A transcript counts only when read in full, and one too long to quote gives way to the result
    /// on screen. A chat's reply has none, since its chat takes follow-ups.
    var followUpQuote: Quote? {
        let quote: Quote
        switch model.page {
        case .entry:
            guard let detail, detail.status != .deletionPending else { return nil }
            if let result = model.focusedResult(on: detail.id) {
                quote = Quote(text: result.text, entry: detail.id, source: .result)
            } else {
                switch detail.kind {
                case .ask: return nil
                case .systemTranscription(_, let read):
                    let whole = Quote(text: detail.copyText, entry: detail.id, source: .transcript)
                    if read == .whole, whole.fits {
                        quote = whole
                    } else if let result = tabs?.result {
                        quote = Quote(text: result.text, entry: detail.id, source: .result)
                    } else {
                        guard read == .whole else { return nil }
                        quote = whole
                    }
                case .dictation: quote = Quote(text: detail.copyText, entry: detail.id, source: .dictation)
                }
            }
        case .result:
            guard let result, case .replied(let reply) = result.state else { return nil }
            quote = Quote(text: reply, entry: result.input.id, source: .result)
        case .commands, .chat, .liveTranscript, .phonePairing, .stats, .prompt, .unsaved:
            return nil
        }
        return quote.text.contains { !$0.isWhitespace } ? quote : nil
    }

    enum AskField: Equatable {
        case on(hint: String)
        /// A disabled field keeps the page from shifting when input becomes available.
        case off(hint: String)
    }

    var askField: AskField? {
        switch model.page {
        case .chat:
            if chat?.isReplying == true { return .off(hint: "Replying…") }
            return chatTakesFollowUp ? .on(hint: "Ask a follow-up") : .off(hint: "Ask a follow-up")
        case .entry:
            guard let detail else { return isLoadingDetail ? .off(hint: "Loading…") : nil }
            guard detail.status != .deletionPending else { return nil }
            if isLinkedChatReplying { return .off(hint: "Replying…") }
            if linkedChat != nil { return .on(hint: "Ask about this transcript") }
            guard let quote = followUpQuote else {
                return tabs == nil && detail.resultCount > 0 ? .off(hint: "Select a result to ask about it") : nil
            }
            return askField(quoting: quote)
        case .result:
            if case .running? = result?.state { return .off(hint: "Ask about this result") }
            return followUpQuote.map(askField(quoting:))
        case .commands, .liveTranscript, .phonePairing, .stats, .prompt, .unsaved:
            return nil
        }
    }

    enum InputButton: Equatable {
        case dictation
        case startChat(PaletteCommand)
        case sendFollowUp
    }

    var inputButton: InputButton? {
        // A chat can stop taking follow-ups mid-recording, which still needs its stop button.
        if dictation.takesKeys { return .dictation }
        guard let button = restingInputButton else { return nil }
        return dictation == .idle ? button : .dictation
    }

    private var restingInputButton: InputButton? {
        switch model.page {
        case .commands:
            return model.canDictate ? .dictation : model.sendCommand.map(InputButton.startChat)
        case .chat:
            guard case .on? = askField, !model.isRenaming else { return nil }
            return model.canDictate ? .dictation : .sendFollowUp
        case .entry, .liveTranscript, .phonePairing, .stats, .prompt, .result, .unsaved:
            return nil
        }
    }

    private func askField(quoting quote: Quote) -> AskField {
        quote.fits ? .on(hint: "Ask about this \(quote.source.rawValue)") : .off(hint: "Too long to ask about")
    }

    var tabChoosesSelected: Bool {
        model.page == .commands && tabCanPick && model.selected?.command?.action.addsChip == true
    }

    func returnTitle(typingInto app: String?) -> String? {
        if model.page == .chat || model.page == .entry || model.page == .result {
            return switch followUpReturn {
            case .dictation?: dictation.title
            case .send?: "Send"
            case .start?, .followUp?: "Ask"
            case .type?: app.map { "Type into \($0)" }
            case nil: nil
            }
        }
        if dictation.takesKeys { return dictation.title }
        return switch model.selected {
        case .command(let command):
            switch command.action {
            case .showLiveTranscript: "Show Transcript"
            case .startTranscription, .startDictation, .startAsk: "Start"
            case .startChat: "Send to \(model.assistantName ?? "Your Assistant")"
            case .useGuide: "Use in Chat"
            case .runPrompt, .runOneOff, .runBuiltInNote: "Run Prompt"
            case .openSettings, .openSettingsFile, .openSetup, .newPrompt: "Open"
            case .changeSetting(_, let title): title
            case .clearHistory: "Clear…"
            case .showHistory, .showPhonePairing, .showStats, .listOptions, .listModels: "Show"
            case .chooseModel: "Set as Default"
            case .addWord: "Add"
            case .listDictionary: "Show"
            case .listedWord: nil
            }
        case .session(let session): session.actionTitle
        case .some(let item):
            if typesOnReturn(item), let app { "Type into \(app)" } else { "Open" }
        case nil: nil
        }
    }

    private var stop: PaletteAction {
        PaletteAction(kind: .stop, isInFooter: true, isEnabled: !isStopping)
    }

    private func copyCode(in replies: [String]) -> [PaletteAction] {
        MarkdownFormatter.code(in: replies).map {
            [PaletteAction(kind: .copyCode($0), isEnabled: !history.isClearing)]
        } ?? []
    }

    /// `isOpen` when the entry's own page shows, where it can be transcribed again.
    private func actions(for entry: HistoryItem, isOpen: Bool) -> [PaletteAction] {
        var actions: [PaletteAction] = []
        let missing = model.missingSession(of: entry.id)
        if entry.canCopy, tabs?.current != .note, isOpen || missing == nil {
            let shown = tabs?.result.map { PaletteAction.Kind.copyText($0.text) } ?? .copyDetail
            actions.append(
                PaletteAction(
                    kind: isOpen ? shown : .copyEntry(entry), isInFooter: isOpen, isEnabled: !history.isClearing))
        }
        if isOpen, let written = tabs?.result?.text ?? model.focusedResult(on: entry.id)?.text ?? entry.reply {
            actions += copyCode(in: [written])
        }
        if isOpen, let result, result.input.id == entry.id, case .replied(let text) = result.state,
            tabs?.result?.text == text, case .oneOff(let instructions)? = result.source
        {
            actions.append(PaletteAction(kind: .saveAsPrompt(instructions: instructions), isInFooter: true))
        }
        if let missing {
            actions.append(
                PaletteAction(kind: .restoreSession(missing), isInFooter: true, isEnabled: !isChangingUnsaved))
        } else if !entry.isTranscriptUnavailable {
            actions.append(
                PaletteAction(kind: .runPrompt(on: entry), isInFooter: tabs == nil, isEnabled: model.canAttach(entry)))
        }
        if isOpen, entry.canRegenerate || entry.isRegenerating || history.regeneratingID == entry.id {
            actions.append(PaletteAction(kind: .transcribeAgain, isEnabled: history.canRegenerate(entry)))
        }
        if entry.canRename {
            actions.append(PaletteAction(kind: .rename(entry), isEnabled: history.canRename(entry.id)))
        }
        if let file = entry.transcriptFile, entry.status != .deletionPending, missing == nil,
            !entry.isTranscriptUnavailable
        {
            actions.append(PaletteAction(kind: .showInFinder(file)))
        }
        actions.append(PaletteAction(kind: .delete(entry), isEnabled: history.canDelete(entry) && !model.isLive(entry)))
        if !isOpen { actions.append(PaletteAction(kind: .open(.entry(entry)))) }
        return actions
    }
}
