import SwiftUI

/// Setup's window over the sea: Welcome and failure as a centered hero page,
/// and every other step with its words on the left and its card on the right.
struct SetupView: View {
    /// One size for every page, so the window never jumps between steps. A
    /// card scrolls when large text needs more room.
    private static let size = CGSize(width: 800, height: 520)
    private static let columnWidth: CGFloat = 280
    private static let columnGap: CGFloat = 44
    private static let margin: CGFloat = 52
    private nonisolated static let backGap: CGFloat = 12
    private static let actionGap: CGFloat = 20

    @ObservedObject var state: SetupState
    @ObservedObject var settings: DaemonSettings
    @ObservedObject var pairing: PhonePairing
    @EnvironmentObject private var runner: SetupRunner
    @Environment(\.dismiss) private var dismiss
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        ZStack {
            SetupSea(
                mood: seaMood, progress: seaProgress, news: horizonNews,
                isListening: state.voiceSampling?.isListening == true)
            VStack(spacing: 0) {
                ZStack {
                    page
                        .id(pageID)
                        .transition(change.transition)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                StepDashes(state: state)
                    .padding(.vertical, 15)
                    .opacity(state.step.stage == nil ? 0 : 1)
                    .disabled(state.step.stage == nil)
                    .accessibilityHidden(state.step.stage == nil)
            }
        }
        .frame(width: Self.size.width, height: Self.size.height)
        .preferredColorScheme(.dark)
        .animation(reduceMotion ? .easeInOut(duration: 0.25) : .smooth(duration: 0.45), value: state.step)
        .onAppear {
            // A menu bar app is not active, so its window would open behind others.
            NSApplication.shared.activate()
            state.start()
        }
        .onChange(of: state.step) { _, new in
            if new == .done { dismiss() }
        }
        .onChange(of: pairing.phonePairedAt) { _, pairedAt in
            if pairedAt != nil { state.phonePaired() }
        }
        .onDisappear { state.stop() }
    }

    /// Words arriving roll a crest; anything else that lands glints.
    private var horizonNews: HorizonLine.News? {
        state.news.map { HorizonLine.News(kind: $0.kind == .wordsTyped ? .crest : .glint, at: $0.at) }
    }

    @ViewBuilder private var page: some View {
        switch state.step {
        case .inspecting:
            ProgressLabel("Checking your Mac…")
        case .intro:
            IntroPage(moveOn: state.next)
        case .welcome:
            hero { WelcomePage(state: state) }
        case .failed(let message):
            hero { FailedPage(message: message) }
        case .choices, .applying, .grant, .voice, .tryOut, .phone, .openAria, .done:
            cardPage
        }
    }

    /// Steps with a card share one page, so its glass reshapes instead of two cards showing at once.
    /// Reduce Motion fades whole pages, so nothing moves.
    private var pageID: Int {
        switch state.step {
        case .inspecting, .intro, .welcome, .failed: state.step.order
        case .choices, .applying, .grant, .voice, .tryOut, .phone, .openAria, .done:
            reduceMotion ? state.step.order : SetupProgress.Stage.engines.rawValue
        }
    }

    /// Keyed by order, so Done keeps Open Aria's page.
    private var change: StepChange {
        StepChange(page: state.step.order, slide: reduceMotion ? 0 : state.isMovingForward ? 12 : -12)
    }

    private func hero(@ViewBuilder content: () -> some View) -> some View {
        VStack(spacing: 28) {
            content()
            HStack(spacing: Self.actionGap) { actions }
        }
        .padding(.horizontal, Self.margin)
    }

    private var cardPage: some View {
        HStack(spacing: Self.columnGap) {
            StepSwap(change: change) { words }
                .frame(width: Self.columnWidth, alignment: .leading)
            SetupCard(change: change, drawingStandsAbove: drawsKeys) {
                drawing
            } content: {
                card
            }
        }
        .padding(.horizontal, Self.margin)
        .padding(.top, 8)
    }

    private var words: some View {
        VStack(alignment: .leading, spacing: 0) {
            // Back floats above the title, so the words center on the card and its drawing.
            Text(state.step.title)
                .setupTitle()
                .overlay(alignment: .topLeading) {
                    back.alignmentGuide(.top) { $0[.bottom] + Self.backGap }
                }
            if let caption = state.step.caption {
                Text(markdown: caption)
                    .foregroundStyle(PaneInk.dim)
                    .padding(.top, SetupMetrics.titleGap)
            }
            HStack(spacing: Self.actionGap) { actions }
                .padding(.top, 22)
        }
        .fixedSize(horizontal: false, vertical: true)
        .frame(width: Self.columnWidth, alignment: .leading)
    }

    @ViewBuilder private var card: some View {
        switch state.step {
        case .choices: EnginesPage(state: state)
        case .applying: InstallingPage(state: state)
        case .grant: GrantPage(ariaKey: state.ariaKeyState)
        case .voice: VoicePage(state: state)
        case .tryOut: TryOutPage(state: state, ariaKey: ariaKey, askCombo: askCombo)
        case .phone: PhonePage(phase: phonePhase, pairing: pairing)
        case .openAria, .done: OpenAriaPage(state: state, shortcut: openAriaShortcut)
        case .inspecting, .intro, .welcome, .failed: EmptyView()
        }
    }

    @ViewBuilder private var drawing: some View {
        switch state.step {
        case .choices: StepDrawing(subject: .engines)
        case .applying: StepDrawing(subject: .install(state.installFraction))
        case .grant:
            AriaKeySpot(key: ariaKey, showsPress: state.isHotkeyReady)
                .tint(state.isHotkeyReady ? BrandColor.glow.color : BrandColor.ink.color)
        case .voice: StepDrawing(subject: .voice(isListening: state.voiceSampling?.isListening == true))
        case .tryOut: AriaKeySpot(key: ariaKey).tint(BrandColor.ink.color)
        case .phone: StepDrawing(subject: .phone(isPaired: state.isPhonePaired))
        case .openAria, .done: shortcutDrawing
        case .inspecting, .intro, .welcome, .failed: EmptyView()
        }
    }

    @ViewBuilder private var shortcutDrawing: some View {
        switch openAriaShortcut?.storedBinding {
        case .combo(let combo): AriaKeySpot(key: ariaKey, combo: combo).tint(BrandColor.ink.color)
        case .chord(let chord): ChordLabel(chord: chord).font(.title)
        case nil: HairlineMark(figure: MarkMotion.resting).frame(width: 56, height: 56).accessibilityHidden(true)
        }
    }

    private var drawsKeys: Bool {
        switch state.step {
        case .grant, .tryOut: true
        case .openAria, .done: if case .combo = openAriaShortcut?.storedBinding { true } else { false }
        default: false
        }
    }

    private var phonePhase: PhoneStepPhase {
        PhoneStepPhase(
            status: pairing.status, isTurningOn: pairing.targetIsOn == true, isPaired: state.isPhonePaired,
            actionError: pairing.actionError, canSwitch: pairing.canSwitch)
    }

    private var seaMood: SetupSea.Mood {
        switch state.step {
        case .inspecting, .intro: .arriving
        case .openAria, .done: .returning
        default: .resting
        }
    }

    private var seaProgress: Double {
        Double(max(0, state.step.order)) / Double(SetupProgress.Stage.allCases.count - 1)
    }

    /// The daemon's default until it answers.
    private var ariaKey: AriaKey {
        settings.snapshot?.storedAriaKey ?? .default
    }

    private var askCombo: ShortcutCombo? {
        guard let hotkey = settings.snapshot?.askShortcut else { return .shift }
        if case .combo(let combo) = hotkey.storedBinding { return combo }
        return nil
    }

    /// The daemon's default until it answers.
    private var openAriaShortcut: Aria_Daemon_V1_Shortcut? {
        guard let snapshot = settings.snapshot else { return Aria_Daemon_V1_Shortcut(.combo(.command)) }
        return snapshot.hasPromptListShortcut ? snapshot.promptListShortcut : nil
    }

    /// Every page holds its actions in the same places: the step's main
    /// action first, then the way past it, and Back alone above the title.
    /// Clicking through fast then never lands on Back.
    @ViewBuilder private var actions: some View {
        primary
        secondary
    }

    @ViewBuilder private var primary: some View {
        switch state.step {
        case .inspecting, .intro, .applying:
            EmptyView()
        case .welcome:
            Button("Continue") { state.express() }
                .setupPrimary()
                .disabled(state.blockedBy != nil || runner.isRunning)
        case .choices:
            Button("Set Up") { state.next() }
                .setupPrimary()
                .disabled(state.blockedBy != nil || runner.isRunning)
        case .grant:
            if state.isHotkeyReady {
                Button("Continue") { state.next() }.setupPrimary()
            } else {
                Button("Open System Settings") { state.openPrivacySettings() }.setupPrimary()
            }
        case .voice:
            Button("Record") { state.recordVoice() }
                .setupPrimary()
                .disabled(state.isBusy || state.voiceName.trimmingCharacters(in: .whitespaces).isEmpty)
        case .tryOut:
            Button("Continue") { state.next() }.setupPrimary().disabled(state.typedWordCount == nil)
        case .phone:
            if phonePhase.pairButton == .hidden {
                Button("Continue") { state.next() }.setupPrimary().disabled(!state.isPhonePaired)
            } else {
                Button("Pair Your iPhone") { Task { await pairing.turn(on: true) } }
                    .setupPrimary()
                    .disabled(phonePhase.pairButton == .disabled)
            }
        case .openAria, .done:
            Button("Done") { state.next() }.setupPrimary()
        case .failed:
            Button("Try Again") { state.retry() }.setupPrimary()
        }
    }

    @ViewBuilder private var secondary: some View {
        switch state.step {
        case .welcome:
            Button("Customize…") { state.next() }.setupQuiet()
        case .applying:
            // Only a download can be cut short cleanly; the other steps
            // are too quick to catch, and a half-installed service is not
            // something to leave behind.
            Button("Cancel") { state.cancel() }.setupQuiet().disabled(state.applying != .models)
        case .grant:
            if !state.isHotkeyReady {
                Button("Skip") { state.next() }.setupQuiet()
            }
        case .voice:
            Button("Skip") { state.next() }.setupQuiet().disabled(state.isBusy)
        case .tryOut:
            if state.typedWordCount == nil {
                Button("Skip") { state.next() }.setupQuiet()
            }
        case .phone:
            if !state.isPhonePaired {
                Button("Not Now") { state.next() }.setupQuiet()
            }
        case .failed:
            Button("Close") { dismiss() }.setupQuiet()
        case .inspecting, .intro, .choices, .openAria, .done:
            EmptyView()
        }
    }

    private var back: some View {
        Button {
            state.back()
        } label: {
            Label("Back", systemImage: "chevron.left").labelStyle(.titleAndIcon)
        }
        .setupQuiet()
        .opacity(state.canGoBack ? 1 : 0)
        .disabled(!state.canGoBack)
        .accessibilityHidden(!state.canGoBack)
    }
}
