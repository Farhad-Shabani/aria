import SwiftUI

struct CallOpenView: View {
    struct Actions {
        let ask: (_ entry: UInt64) -> Void
        let copy: () -> Void
        let copyCode: (String) -> Void
        let drag: CallDrag
    }

    private static let layout = PaneLayout.call

    @ObservedObject var presenter: CallPresenter
    @ObservedObject var page: CallPageModel
    /// The title and the buttons follow its flow and lines, which the presenter doesn't publish.
    @ObservedObject var status: SystemTranscriptionStatus
    @ObservedObject var menu: CallMenu
    let actions: Actions
    @Environment(\.paneGround) private var ground

    var body: some View {
        VStack(spacing: Self.layout.gap) {
            bar.frame(height: Self.layout.barHeight).background { light }
            VStack(spacing: 0) {
                if page.session != nil, page.tabs.items.count > 1 {
                    TranscriptTabPills(tabs: page.tabs, choose: page.choose)
                        .controlSize(.small)
                        .padding(.horizontal, CallMetrics.pageInset - 2)
                        .padding(.top, 10)
                }
                content.frame(maxWidth: .infinity, maxHeight: .infinity)
                if let failure { line(failure).foregroundStyle(PaneFailure()) }
                if presenter.asksToDeleteYourWords { line(presenter.deletionQuestion) }
                footer
            }
            .background { light }
        }
        .paneInk()
        .environment(\.transcriptStyle, .panel)
        .overlay {
            // Takes the click that closes the menu, so it does nothing else.
            if menu.isOpen {
                Color.clear.contentShape(Rectangle()).onTapGesture(perform: menu.close).accessibilityHidden(true)
            }
        }
        .overlay(alignment: .bottomTrailing) { CallActionsMenu(menu: menu) }
    }

    @ViewBuilder
    private var light: some View {
        if ground == .glass { PaneLight(radius: Self.layout.radius) }
    }

    private var bar: some View {
        let isRecording = status.isRunning
        return HStack(spacing: 8) {
            Button(action: presenter.collapse) {
                Image(systemName: isRecording ? "chevron.up" : "xmark").font(CallMetrics.symbol)
            }
            .buttonStyle(CallButtonStyle(form: .bar, isRound: true))
            .help(isRecording ? "Make Small" : "Close")
            .accessibilityLabel(isRecording ? "Make Small" : "Close")
            Text(presenter.title).font(CallMetrics.title).lineLimit(1)
            Spacer(minLength: 8)
            switch presenter.surface {
            case .ready?, nil:
                if let session = page.session {
                    Text(session.endedAt.formatted(date: .omitted, time: .shortened))
                        .font(CallMetrics.button).foregroundStyle(PaneInk.dim)
                        .padding(.trailing, CallMetrics.wordInset(in: .bar))
                }
            case let surface?: CallStatusView(presenter: presenter, surface: surface, form: .bar)
            }
        }
        .padding(.leading, CallMetrics.inset(in: .bar))
        .modifier(CallMorph(surface: presenter.surface))
        .contentShape(Rectangle())
        .gesture(actions.drag.gesture)
    }

    @ViewBuilder
    private var content: some View {
        if page.showsLiveLines {
            CallLiveLines(status: status)
        } else if page.tabs.current == .chat {
            CallChat(questions: page.questions, copyCode: actions.copyCode)
        } else {
            TranscriptTabContent(
                tabs: page.tabs, reader: page.reader, text: page.plainText, note: page.session?.note,
                copyCode: actions.copyCode, actions: .init(retry: { page.session?.retryNote() }))
        }
    }

    private func line(_ text: String) -> some View {
        Text(text)
            .font(CallMetrics.small)
            .fixedSize(horizontal: false, vertical: true)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, CallMetrics.pageInset - 2)
            .padding(.vertical, 4)
    }

    private var failure: String? {
        if case .problem(.failed(_, let message))? = presenter.surface { return message }
        return page.reader.error
    }

    @ViewBuilder
    private var buttons: some View {
        if let entry = page.session?.entry {
            PanelFooterButton(title: "Ask", key: .return) { actions.ask(entry.id) }
        }
        PanelFooterButton(title: "Copy", key: .copy, action: actions.copy).disabled(!presenter.canCopy)
        PanelFooterButton(title: "Actions", key: .actions, action: menu.toggle)
            .disabled(!presenter.hasActions)
    }

    private var footer: some View {
        HStack(spacing: 0) {
            if presenter.showsCopied {
                Text(HistoryState.copiedNotice)
            } else if status.isRunning {
                HStack(spacing: 8) {
                    if let microphone = status.flow.flatMap(CallMicrophone.init) {
                        CallMicrophoneLabel(microphone: microphone).layoutPriority(1)
                    }
                    ForEach(CallCaveat.all(flow: status.flow, compromises: status.compromises)) {
                        CallCaveatLabel(caveat: $0)
                    }
                }
            } else if let duration = page.duration {
                Text(duration).lineLimit(1)
            }
            Spacer(minLength: 0)
            if presenter.asksToDeleteYourWords {
                PanelFooterButton(title: "Cancel", key: .escape, action: presenter.keepYourWords)
                PanelFooterButton(
                    title: "Delete", key: .return, role: .destructive, action: presenter.deleteYourWords)
            } else {
                buttons
            }
        }
        .controlSize(.small)
        .font(CallMetrics.small)
        .foregroundStyle(.secondary)
        .padding(.leading, CallMetrics.pageInset - 2)
        .padding(.trailing, CallMetrics.pageInset - 2 - PanelFooterButton.inset)
        .frame(height: PaneMetrics.pillHeight)
        .padding(.bottom, CallMetrics.footerInset)
    }
}

private struct CallLiveLines: View {
    @ObservedObject var status: SystemTranscriptionStatus
    @Environment(\.transcriptStyle) private var style

    var body: some View {
        let transcript = status.transcript
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(transcript.lines) { line in
                    let startsSpeaker = transcript.startsSpeaker(line)
                    TranscriptLineRow(seconds: line.offsetSeconds, isSelected: false) {
                        if startsSpeaker { Text(line.speakerLabel) }
                    } words: {
                        Text(line.text).textSelection(.enabled)
                    }
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel(line.spoken)
                    .padding(.top, startsSpeaker && line.id != transcript.lines.first?.id ? style.speakerGap : 0)
                }
            }
            .padding(.horizontal, style.inset - PaneBlockHighlight.inset)
            .paletteScrollBar()
        }
        .defaultScrollAnchor(.bottom, for: .initialOffset)
        .defaultScrollAnchor(.bottom, for: .sizeChanges)
        .contentMargins(.vertical, PaneBlockHighlight.verticalMargin, for: .scrollContent)
        .overlay {
            if transcript.lines.isEmpty, status.isRunning {
                Text(status.emptyLabel).font(style.text).foregroundStyle(PaneInk.dim)
            }
        }
    }
}

private struct CallChat: View {
    let questions: [HistoryItem]
    let copyCode: (String) -> Void
    @Environment(\.transcriptStyle) private var style

    var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 14) {
                ForEach(questions) { item in
                    Text(item.text)
                        .font(style.text)
                        .textSelection(.enabled)
                        .padding(.horizontal, 11)
                        .padding(.vertical, 6)
                        .background(PaneInk.chip, in: .pane(radius: 13))
                        .padding(.leading, 48)
                        .frame(maxWidth: .infinity, alignment: .trailing)
                        .accessibilityLabel("You asked: \(item.text)")
                    if let reply = item.reply {
                        MarkdownText(source: reply, copyCode: copyCode)
                            .accessibilityElement(children: .contain)
                            .accessibilityLabel("Reply")
                    }
                }
            }
            .padding(.horizontal, style.inset)
            .paletteScrollBar()
        }
        .defaultScrollAnchor(.bottom, for: .initialOffset)
        .defaultScrollAnchor(.bottom, for: .sizeChanges)
        .contentMargins(
            .vertical, PaneBlockHighlight.verticalMargin + PaneBlockHighlight.inset, for: .scrollContent
        )
    }
}
