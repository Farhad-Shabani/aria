import SwiftUI

struct PaletteChatPage: View {
    @ObservedObject var controller: PaletteController
    @ObservedObject var chats: Chats
    @ObservedObject var history: HistoryState

    var body: some View {
        PaletteAskBars(controller: controller) {
            title
        } detail: {
            Text(place)
        } content: {
            if let chat = chats.shown {
                PaletteChatDetail(
                    chat: chat,
                    selection: controller.model.messageSelection,
                    assistantName: controller.assistantName(of: chat.key),
                    readFailed: chats.error != nil,
                    readEarlier: chats.readEarlier,
                    retryRead: chats.retryRead,
                    openEntry: controller.openEntry(of:))
            }
        } bottom: {
            PaletteFooter {
                footerNote
            } actions: {
                if controller.model.isRenaming {
                    PaletteTitleActions(controller: controller)
                } else {
                    let actions = controller.actions
                    PaletteFooterActions(
                        actions: actions, perform: controller.perform, toggleMenu: controller.toggleMenu)
                    if let title = controller.returnTitle {
                        if !actions.isEmpty { BarDivider() }
                        PaletteFooterButton(title: title, key: .return) { controller.returnOnFollowUp() }
                            .disabled(!controller.canReturnOnFollowUp)
                    }
                }
            }
        }
        .overlay(alignment: .bottomTrailing) { PaletteActionsMenu(controller: controller, history: history) }
        .confirmingDeletion(of: $controller.chatDeletion, perform: controller.deleteChat)
        .announcingNotes(of: history)
        .onChange(of: chats.shown?.asks.last?.state) { old, state in
            guard case .running? = old, let message = state?.announcement else { return }
            NSAccessibility.announce(message)
        }
    }

    @ViewBuilder
    private var title: some View {
        let shown = chats.shown
        let question = shown?.asks.first?.question ?? "Chat"
        if let key = shown?.key, controller.model.renaming == .chat(key) {
            PaletteTitleField(controller: controller, placeholder: question, style: .headline)
        } else {
            Text(shown?.key?.name ?? question)
        }
    }

    private var place: String {
        let shown = chats.shown
        let folder = shown?.folder.map { URL(fileURLWithPath: $0).lastPathComponent }
        return [controller.assistantName(of: shown?.key), folder].compactMap(\.self).joined(separator: " · ")
    }

    @ViewBuilder
    private var footerNote: some View {
        if let failure = chats.lastStop?.failure {
            NoticeText(notice: failure)
        } else if let error = chats.error {
            NoticeText(notice: error.message)
        } else if let error = history.error {
            NoticeText(notice: error.message)
        } else if let notice = history.notice {
            Text(notice)
        } else if !controller.model.keepsHistory {
            Text(LocalizedStringKey(PaletteModel.historyOffNotice))
        }
    }
}

private enum Metrics {
    /// Between one ask's highlight and the next's, so each reads as its own exchange.
    static let askGap: CGFloat = 14
    /// How much shows above an exchange at rest: the last line before it and that line's time.
    static let earlierPeek: CGFloat = 56
    /// Between a question's highlight and its reply's, so neither covers the other.
    static let replyGap: CGFloat = 2
    static let replyLineSpacing: CGFloat = 3
    /// How far a question's bubble stays from the reply side, so it reads as the person's.
    static let bubbleIndent: CGFloat = 160
    static let bubblePadding = EdgeInsets(top: 7, leading: 12, bottom: 7, trailing: 12)
    /// Enough to recognize the text. Its own page shows all of it.
    static let quoteLines = 6
    static let quoteIndent: CGFloat = 10
    static let quoteBarWidth: CGFloat = 3
}

private struct PaletteChatDetail: View {
    let chat: Chat
    let selection: MessageSelection
    let assistantName: String?
    /// The footer shows why the read failed, so the list offers Try Again with no message.
    let readFailed: Bool
    let readEarlier: () -> Void
    let retryRead: () -> Void
    let openEntry: (ChatAsk) -> Void

    var body: some View {
        let selected = selection.isResting ? [] : Set(selection.selected(in: chat.asks))
        let focus = selection.isResting ? nil : selection.focused(in: chat.asks)
        let newest = chat.asks.last?.id
        let margin = PaletteBlockHighlight.verticalMargin
        // Room for the newest exchange to rest under the end of the one before.
        GeometryReader { pane in
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: Metrics.askGap) {
                        if let quote = chat.quote {
                            PaletteQuoteView(quote: quote)
                                .padding(.horizontal, PaletteBarMetrics.textStart - PaletteBarMetrics.listInset)
                        }
                        if readFailed {
                            Button("Try Again", action: retryRead)
                                .frame(maxWidth: .infinity)
                        } else if chat.older != nil {
                            ProgressView()
                                .controlSize(.small)
                                .frame(maxWidth: .infinity)
                        }
                        ForEach(chat.asks) { ask in
                            VStack(alignment: .leading, spacing: Metrics.replyGap) {
                                message(ask, .question, selected: selected) { isSelected in
                                    PaletteQuestionView(question: ask.question, isSelected: isSelected)
                                }
                                message(ask, .reply, selected: selected) { _ in
                                    PaletteReplyView(ask: ask, assistantName: assistantName) { openEntry(ask) }
                                }
                            }
                            .frame(
                                minHeight: ask.id == newest && !startsAtTop
                                    ? pane.size.height - Metrics.earlierPeek - 2 * margin : nil,
                                alignment: .top)
                        }
                    }
                    .scrollTargetLayout()
                    .padding(.horizontal, PaletteBarMetrics.listInset)
                    .textSelection(.enabled)
                    .paletteScrollBar()
                    // Nothing comes before the first message, so it starts above the peek's room.
                    .padding(.top, -Metrics.earlierPeek)
                }
                .contentMargins(.top, Metrics.earlierPeek + margin, for: .scrollContent)
                .contentMargins(.bottom, margin, for: .scrollContent)
                .modifier(EarlierFade(reach: margin + Metrics.earlierPeek - Metrics.askGap))
                .modifier(
                    ChatScrolling(
                        proxy: proxy, newest: newest, older: chat.older, startsAtTop: startsAtTop,
                        focus: focus, readEarlier: readEarlier))
            }
            // A scroll view takes its starting place once, so it starts over when the asks come in.
            .id(chat.asks.isEmpty)
        }
        // Else a chat opens where the last one was scrolled.
        .id(chat.id)
    }

    /// Nothing but its quote comes before the newest exchange, so both show.
    private var startsAtTop: Bool { chat.asks.count <= 1 && chat.older == nil }

    /// A question's highlight fits its bubble, and a reply's takes a selected row's width. A selection
    /// resting on the newest reply shows none, so a page reads clean until the keys move.
    private func message(
        _ ask: ChatAsk, _ side: ChatMessage.Side, selected: Set<ChatMessage>,
        @ViewBuilder content: (_ isSelected: Bool) -> some View
    ) -> some View {
        let message = ChatMessage(ask: ask.id, side: side)
        let isSelected = selected.contains(message)
        let text = content(isSelected)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(
                .horizontal, PaletteBarMetrics.textStart - PaletteBarMetrics.listInset - PaletteBlockHighlight.inset)
        return Group {
            switch side {
            case .question:
                text.padding(PaletteBlockHighlight.inset).accessibilityAddTraits(isSelected ? .isSelected : [])
            case .reply:
                text.modifier(PaletteBlockHighlight(isFocused: isSelected))
            }
        }
        .id(message)
    }
}

/// A chat's quote, above its asks, as a quote shows in Mail.
private struct PaletteQuoteView: View {
    let quote: String

    var body: some View {
        Text(quote)
            .foregroundStyle(PaneInk.dim)
            .lineLimit(Metrics.quoteLines)
            .padding(.leading, Metrics.quoteIndent)
            .overlay(alignment: .leading) {
                Capsule().fill(.tertiary).frame(width: Metrics.quoteBarWidth)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .accessibilityElement(children: .combine)
            .accessibilityLabel("Quoted: \(quote)")
    }
}

private struct PaletteQuestionView: View {
    let question: String
    let isSelected: Bool

    var body: some View {
        HStack(spacing: 0) {
            Spacer(minLength: Metrics.bubbleIndent)
            Text(question)
                .padding(Metrics.bubblePadding)
                .selectionFill(isSelected)
                .background(PaneInk.chip, in: .pane(radius: PaneMetrics.innerRadius))
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("You asked: \(question)")
    }
}

private struct PaletteReplyView: View {
    let ask: ChatAsk
    let assistantName: String?
    let showResults: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            answer
                // One element, so VoiceOver reads only the label, not the spinner and its step.
                .accessibilityElement(children: .ignore)
                .accessibilityLabel(spokenAnswer)
            details
        }
    }

    @ViewBuilder
    private var answer: some View {
        switch ask.state {
        case .running(let step):
            HStack(spacing: 6) {
                ProgressView().controlSize(.mini)
                Text(step)
            }
            .font(.callout)
            .foregroundStyle(.secondary)
        case .replied(let reply):
            // Equatable on its text, so another ask's step changing doesn't parse the Markdown again.
            PaletteReplyText(reply: reply).equatable()
        case .failed(let message, _):
            NoticeText(notice: message)
        case .lost:
            NoticeText(notice: ChatAsk.lost)
        }
    }

    private var spokenAnswer: String {
        let text =
            switch ask.state {
            case .running(let step): step
            case .replied(let reply): reply
            case .failed(let message, _): message
            case .lost: ChatAsk.lost
            }
        return "\(assistantName.map { "\($0) replied" } ?? "Reply"): \(text)"
    }

    private var details: some View {
        HStack(spacing: 6) {
            Text(HistoryDay.time(of: ask.created))
            if ask.resultCount > 0 {
                Text("·").accessibilityHidden(true)
                Button(PromptResult.countLabel(ask.resultCount), action: showResults)
                    .buttonStyle(.borderless)
                    .help("Show Prompt Results")
            }
        }
        .font(.caption)
        .foregroundStyle(.secondary)
    }
}

/// Assistants answer in Markdown. Inline marks show as styles, and line breaks stay.
private struct PaletteReplyText: View, Equatable {
    let reply: String

    var body: some View {
        Text(formatted)
            .lineSpacing(Metrics.replyLineSpacing)
            // A reply is untrusted: it can echo a project's files. Only a web link opens.
            .environment(
                \.openURL,
                OpenURLAction { url in
                    ["http", "https"].contains(url.scheme?.lowercased()) ? .systemAction : .discarded
                })
    }

    private var formatted: AttributedString {
        let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        return (try? AttributedString(markdown: reply, options: options)) ?? AttributedString(reply)
    }
}
