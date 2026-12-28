import Combine
import SwiftUI

struct CallOpenView: View {
    struct Actions {
        let ask: (_ entry: UInt64) -> Void
        let copy: () -> Void
        let copyCode: (String) -> Void
        let showSpeakerSettings: () -> Void
        let openSettingsFile: () -> Void
        let drag: CallDrag
    }

    @ObservedObject var presenter: CallPresenter
    @ObservedObject var page: CallPageModel
    /// The title and the buttons follow its flow and lines, which the presenter doesn't publish.
    @ObservedObject var status: SystemTranscriptionStatus
    @ObservedObject var menu: CallMenu
    let size: CallPageSize
    let speakerFixes: AnyPublisher<UnlabeledSpeakersNote.Fix, Never>
    let actions: Actions
    @Environment(\.paneGround) private var ground
    @State private var speakerFix = UnlabeledSpeakersNote.Fix.download

    private var form: CallForm { .open(size) }

    var body: some View {
        VStack(spacing: size.layout.gap) {
            bar.frame(height: size.layout.barHeight).background { light }
            VStack(spacing: 0) {
                if page.session != nil, page.tabs.items.count > 1 {
                    TranscriptTabPills(tabs: page.tabs, choose: page.choose)
                        .controlSize(size.footerControl)
                        .padding(.horizontal, size.edge)
                        .padding(.top, 10)
                }
                content.frame(maxWidth: .infinity, maxHeight: .infinity)
                if let failure { line(failure).foregroundStyle(PaneFailure()) }
                if let question = presenter.pageQuestionText { line(question) }
                footer
            }
            .background { light }
        }
        .paneInk()
        .environment(\.transcriptStyle, size.transcript)
        .overlay {
            // Takes the click that closes the menu, so it does nothing else.
            if menu.isOpen {
                Color.clear.contentShape(Rectangle()).onTapGesture(perform: menu.close).accessibilityHidden(true)
            }
        }
        .overlay(alignment: .bottomTrailing) { CallActionsMenu(menu: menu, size: size) }
        .onReceive(speakerFixes) { speakerFix = $0 }
    }

    @ViewBuilder
    private var light: some View {
        if ground == .glass { PaneLight(radius: size.layout.radius) }
    }

    private var bar: some View {
        let isRecording = status.isRunning
        return HStack(spacing: CallMetrics.inset(in: form)) {
            Button(action: presenter.collapse) {
                Image(systemName: isRecording ? "chevron.up" : "xmark").font(size.symbol)
            }
            .buttonStyle(CallButtonStyle(form: form, isRound: true))
            .help(isRecording ? "Return to Pill" : "Close")
            .accessibilityLabel(isRecording ? "Return to Pill" : "Close")
            Text(presenter.title).font(size.title).lineLimit(1).allowsHitTesting(false)
            Spacer(minLength: 8)
            switch presenter.surface {
            case .ready?, nil:
                if let session = page.session {
                    Text(session.endedAt.formatted(date: .omitted, time: .shortened))
                        .font(CallMetrics.button(in: form)).foregroundStyle(PaneInk.dim)
                        .padding(.trailing, CallMetrics.wordInset(in: form))
                }
            case let surface?: CallStatusView(presenter: presenter, surface: surface, form: form)
            }
        }
        .padding(.leading, CallMetrics.inset(in: form))
        .modifier(CallMorph(surface: presenter.surface))
        // A gesture on the whole bar would also catch double-clicks on Stop.
        .background { Color.clear.contentShape(Rectangle()).onTapGesture(count: 2, perform: presenter.resize) }
        .contentShape(Rectangle())
        .gesture(actions.drag.gesture)
    }

    @ViewBuilder
    private var content: some View {
        if page.showsLiveLines {
            liveLines
        } else if page.tabs.current == .chat {
            CallChat(questions: page.questions, copyCode: actions.copyCode)
        } else {
            TranscriptTabContent(
                tabs: page.tabs, reader: page.reader, text: page.plainText, note: page.session?.note,
                copyCode: actions.copyCode, actions: .init(retry: { page.session?.retryNote() }))
        }
    }

    private var liveLines: some View {
        VStack(spacing: 0) {
            if status.isUnlabeled {
                UnlabeledSpeakersNote(
                    fix: speakerFix,
                    showSettings: actions.showSpeakerSettings,
                    openSettingsFile: actions.openSettingsFile)
            }
            let marked = presenter.lineSelection.marked(in: status.transcript.lineIDs)
            SystemTranscriptView(
                transcript: status.transcript, sessionID: status.sessionID,
                placeholder: status.isRunning ? status.emptyLabel : nil,
                marked: Set(marked?.lines ?? []), focus: marked?.focus, select: presenter.mark
            )
            .mask { PageFade() }
        }
    }

    private func line(_ text: String) -> some View {
        Text(markdown: text)
            .font(CallMetrics.small)
            .fixedSize(horizontal: false, vertical: true)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, size.edge)
            .padding(.vertical, 4)
    }

    private var failure: String? {
        if let notice = presenter.copyNotice, notice == .failed { return notice.text }
        if case .problem(.failed(_, let message))? = presenter.surface { return message }
        return presenter.unsavedFailure ?? page.reader.error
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

    @ViewBuilder
    private func answers(to question: PageQuestion) -> some View {
        let accept = presenter.acceptPageQuestion
        switch question {
        case .deleteYourWords: PanelFooterButton(title: "Delete", key: .return, role: .destructive, action: accept)
        case .discard: PanelFooterButton(title: "Discard", key: .return, role: .destructive, action: accept)
        case .saveEarly:
            Button("Save Now", action: presenter.saveNow).buttonStyle(.plain)
                .padding(.horizontal, PanelFooterButton.inset)
            PanelFooterButton(title: "Save When Ready", key: .return, action: accept)
        }
    }

    private var footer: some View {
        HStack(spacing: 0) {
            if let notice = presenter.copyNotice, notice == .copied {
                Text(notice.text)
            } else if status.isRunning {
                HStack(spacing: 8) {
                    if let microphone = status.flow.flatMap(CallMicrophone.init) {
                        CallMicrophoneLabel(microphone: microphone).layoutPriority(1)
                    }
                    ForEach(CallCaveat.all(flow: status.flow, compromises: status.compromises)) {
                        CallCaveatLabel(caveat: $0)
                    }
                }
            } else if presenter.pageQuestion == nil, let detail = presenter.saveNote ?? page.duration {
                Text(detail).lineLimit(1)
            }
            Spacer(minLength: 0)
            if let question = presenter.pageQuestion {
                PanelFooterButton(title: "Cancel", key: .escape, action: presenter.dropPageQuestion)
                answers(to: question)
            } else {
                buttons
            }
        }
        .controlSize(size.footerControl)
        .font(CallMetrics.small)
        .foregroundStyle(.secondary)
        .padding(.leading, size.edge)
        .padding(.trailing, size.edge - PanelFooterButton.inset)
        .frame(height: PaneMetrics.pillHeight)
        .padding(.bottom, size.footerInset)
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
