import SwiftUI

struct CallStatusView: View {
    @ObservedObject var presenter: CallPresenter
    let surface: CallSurface
    let form: CallForm

    /// Below the screen's rate, because a call can last for hours.
    private static let frameInterval = 1.0 / 30

    var body: some View {
        HStack(spacing: CallMetrics.gap) {
            mark.transition(CallMorph.transition)
            words
                .font(CallMetrics.words)
                .monospacedDigit()
                .lineLimit(1)
                .fixedSize()
                .modifier(CallInk(form: form))
                .id(surface.showsClock)
                .transition(CallMorph.transition)
            control.padding(.leading, 2).transition(CallMorph.transition)
        }
        .padding(.trailing, hasControl ? CallMetrics.inset(in: form) : CallMetrics.wordInset(in: form))
        .frame(height: form == .pill ? CallMetrics.pillHeight : PaneLayout.call.barHeight)
    }

    @ViewBuilder
    private var mark: some View {
        switch surface {
        case .recording where !surface.hasDot, .finishing, .writing:
            // One branch, so the ribbon's motion carries across the hand-off.
            Ribbon(
                state: isListening ? .recording(since: .distantPast) : .transcribing, level: presenter.status.heard,
                voice: nil, isTooQuiet: warning == .macAudio, frameInterval: Self.frameInterval
            )
            .glassMark()
            .accessibilityHidden(true)
        case .recording, .waitingForPower: dot(OverlayStyle.quietTint)
        case .alert: dot(OverlayStyle.recordingTint)
        case .question: dot(OverlayStyle.workingTint)
        case .ready: mark(for: .replied(copied: false))
        case .transcriptEmpty: mark(for: .noSpeech)
        case .problem(let problem): mark(for: .failed(problem.label))
        }
    }

    private var warning: CallSurface.Warning? {
        if case .recording(let recording) = surface { recording.warning } else { nil }
    }

    private var isListening: Bool {
        if case .recording(let recording) = surface { !recording.isStopping } else { false }
    }

    private func mark(for state: PillState) -> some View {
        PillMark(state: state, level: presenter.status.heard).accessibilityHidden(true)
    }

    private func dot(_ tint: Color) -> some View {
        Circle().fill(tint).frame(width: CallMetrics.dot, height: CallMetrics.dot).glassMark().accessibilityHidden(true)
    }

    @ViewBuilder
    private var words: some View {
        switch surface {
        case .alert(let alert): Text(alert.callTitle)
        case .question(let question): Text(question.callTitle)
        case .recording(let recording): CallClock(recording: recording)
        case .writing(let writer): Text("\(writer) · writing")
        case .finishing: words(of: .transcribing)
        case .waitingForPower: Text("waiting · Low Power Mode")
        case .ready(let hasNote): Text(hasNote ? "note ready" : "transcript ready")
        case .transcriptEmpty: Text("no transcript text")
        case .problem(let problem): Text(problem.label)
        }
    }

    @ViewBuilder
    private func words(of state: PillState) -> some View {
        if let label = state.label() { Text(label) }
    }

    @ViewBuilder
    private var control: some View {
        switch surface {
        case .alert(let alert):
            CallSplitButton(title: "Transcribe", form: form) {
                presenter.transcribe(alert)
            } menu: {
                Button("Not Now", action: presenter.dismiss)
                Button(alert.turnOffTitle) { presenter.turnOffAlerts(for: alert) }
            }
        case .question(let question):
            let answers = question.callAnswers
            CallSplitButton(title: answers.first.title, form: form) {
                presenter.answer(question, answers.first.answer)
            } menu: {
                ForEach(answers.others) { choice in
                    Button(choice.title) { presenter.answer(question, choice.answer) }
                }
            }
            // Each question gets its own button, so a press that began on one never answers the
            // next.
            .id(question.id)
        case .recording where isListening, .problem(.failed) where presenter.status.isRunning:
            stop("Stop Transcribing", action: presenter.stop)
        case .writing: stop("Stop Writing", action: presenter.cancelNote)
        case .ready where form == .pill:
            Button("Open", action: presenter.expand).buttonStyle(CallButtonStyle(form: form))
        case .problem(.noAccess):
            Button("Open System Settings", action: presenter.allowAccess).buttonStyle(CallButtonStyle(form: form))
        case .recording, .finishing, .waitingForPower, .ready, .transcriptEmpty, .problem(.failed): EmptyView()
        }
    }

    private var hasControl: Bool {
        switch surface {
        case .alert, .question, .writing, .problem(.noAccess): true
        case .recording: isListening
        case .ready: form == .pill
        case .problem(.failed): presenter.status.isRunning
        case .finishing, .waitingForPower, .transcriptEmpty: false
        }
    }

    private func stop(_ title: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            RoundedRectangle(cornerRadius: 1.25)
                .frame(width: CallMetrics.control(in: form) / 3, height: CallMetrics.control(in: form) / 3)
        }
        .buttonStyle(CallButtonStyle(form: form, isRound: true))
        .help(title)
        .accessibilityLabel(title)
    }
}

/// Animates only as the clock gives way to words, which need more room. The panel takes its new size
/// at once, so it would cut off a pill that shrinks.
struct CallMorph: ViewModifier {
    /// What leaves goes at once, or it would lie over what comes.
    static let transition = AnyTransition.asymmetric(
        insertion: .opacity.animation(.easeOut(duration: 0.16).delay(0.06)), removal: .identity)

    let surface: CallSurface?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func body(content: Content) -> some View {
        let showsClock = surface?.showsClock == true
        content.animation(
            showsClock || reduceMotion ? nil : .timingCurve(0.25, 0.6, 0.3, 1, duration: 0.22), value: showsClock)
    }
}

private struct CallClock: View {
    let recording: CallSurface.Recording
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        if let warning = recording.warning {
            Text(warning.label).help(warning.message).accessibilityLabel(warning.message)
        } else if let label = recording.label {
            Text(label)
        } else {
            TimelineView(.periodic(from: .now, by: 1)) { context in
                let label = SystemTranscriptionClock.elapsed(since: recording.since, at: context.date)
                Text(label)
                    .contentTransition(.numericText())
                    .animation(reduceMotion ? nil : .smooth, value: label)
                    .accessibilityLabel("Transcribing")
                    .accessibilityValue(label)
                    .accessibilityAddTraits(.updatesFrequently)
            }
        }
    }
}

private struct CallInk: ViewModifier {
    let form: CallForm

    func body(content: Content) -> some View {
        switch form {
        case .pill: content.glassInk()
        case .bar: content.foregroundStyle(PaneInk.text)
        }
    }
}

struct CallButtonStyle: ButtonStyle {
    let form: CallForm
    var isRound = false
    @Environment(\.glassLook) private var look
    @Environment(\.isEnabled) private var isEnabled
    @State private var isHovered = false

    func makeBody(configuration: Configuration) -> some View {
        let side = CallMetrics.control(in: form)
        configuration.label
            .font(CallMetrics.button)
            .lineLimit(1)
            .fixedSize()
            .foregroundStyle(Self.ink(in: form, on: look))
            .padding(.horizontal, isRound ? 0 : 8)
            .frame(width: isRound ? side : nil, height: side)
            .background(Self.fill(in: form, on: look, isLit: isHovered || configuration.isPressed), in: Capsule())
            .opacity(isEnabled ? 1 : 0.5)
            .contentShape(Capsule())
            .onHover { isHovered = $0 }
            .animation(.easeOut(duration: 0.12), value: isHovered)
    }

    static func ink(in form: CallForm, on look: GlassLook?) -> AnyShapeStyle {
        form == .bar ? AnyShapeStyle(PaneInk.onChip) : AnyShapeStyle(pillInk(on: look))
    }

    static func fill(in form: CallForm, on look: GlassLook?, isLit: Bool) -> AnyShapeStyle {
        form == .bar
            ? AnyShapeStyle(isLit ? PaneInk.action : PaneInk.chip)
            : AnyShapeStyle(pillInk(on: look).opacity(isLit ? 0.24 : 0.13))
    }

    static func pillInk(on look: GlassLook?) -> Color { look.map { GlassStyle.of($0).ink } ?? OverlayStyle.ink }
}

private struct CallSplitButton<Items: View>: View {
    let title: String
    let form: CallForm
    let action: () -> Void
    @ViewBuilder let menu: Items
    @Environment(\.glassLook) private var look
    @State private var isHovered = false

    var body: some View {
        let ink = CallButtonStyle.ink(in: form, on: look)
        HStack(spacing: 0) {
            Button(action: action) {
                Text(title).padding(.leading, 8).padding(.trailing, 6).frame(maxHeight: .infinity)
                    .contentShape(Rectangle())
            }
            Rectangle().fill(CallButtonStyle.fill(in: form, on: look, isLit: true)).frame(width: 0.75)
                .padding(.vertical, 4)
            Menu {
                menu
            } label: {
                Image(systemName: "chevron.down").font(CallMetrics.symbol).imageScale(.small)
                    .padding(.leading, 5).padding(.trailing, 7).frame(maxHeight: .infinity)
                    .contentShape(Rectangle())
            }
            .menuStyle(.button)
            .menuIndicator(.hidden)
            .accessibilityLabel("More Choices")
        }
        .buttonStyle(.plain)
        .font(CallMetrics.button)
        .foregroundStyle(ink)
        .fixedSize(horizontal: true, vertical: false)
        .frame(height: CallMetrics.control(in: form))
        .background(CallButtonStyle.fill(in: form, on: look, isLit: isHovered), in: Capsule())
        .clipShape(Capsule())
        .onHover { isHovered = $0 }
        .animation(.easeOut(duration: 0.12), value: isHovered)
    }
}
