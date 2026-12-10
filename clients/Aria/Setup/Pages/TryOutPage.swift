import SwiftUI

struct TryOutPage: View {
    @ObservedObject var state: SetupState
    let ariaKey: AriaKey
    /// Nil when the Ask shortcut holds a chord or nothing.
    let askCombo: ShortcutCombo?
    @FocusState private var isFieldFocused: Bool
    @State private var isLit = false

    var body: some View {
        CardRow(isDivided: askGesture != nil) {
            VStack(alignment: .leading, spacing: SetupMetrics.fieldNoteGap) {
                if state.isHotkeyReady {
                    TextField(
                        "Dictation", text: $state.typed, prompt: Text("What you say shows up here."), axis: .vertical
                    )
                    .labelsHidden()
                    .lineLimit(3...)
                    .focused($isFieldFocused)
                    .setupField(isFocused: isFieldFocused)
                    // Words landing light the field's edge for a moment, so the card never changes size.
                    .overlay {
                        RoundedRectangle(cornerRadius: SetupMetrics.controlRadius)
                            .strokeBorder(BrandColor.glow.color.opacity(isLit ? 0.9 : 0))
                            .shadow(color: BrandColor.glow.color.opacity(isLit ? 0.5 : 0), radius: 6)
                    }
                    // The daemon types where focus is, so the field takes it
                    // whenever it shows, even in a window that already has focus.
                    .onAppear { isFieldFocused = true }
                } else {
                    AriaKeyAccessNote(keyState: state.ariaKeyState)
                }
                Group {
                    if let enrolled = state.enrolled {
                        Text(enrolled)
                    }
                    NoticeText(notice: state.notice)
                }
                .setupNote()
            }
        }
        .task(id: wordsLandedAt) { await light() }
        // Ask is held on the Aria key too, so it's named here with dictation.
        if let askGesture {
            CardRow {
                LabeledContent("Ask your assistant", value: askGesture)
            }
        }
    }

    private var wordsLandedAt: Date? {
        state.news?.kind == .wordsTyped ? state.news?.at : nil
    }

    /// Focus stays in the field, so VoiceOver announces the count.
    private func light() async {
        guard wordsLandedAt != nil, let count = state.typedWordCount else { return }
        NSAccessibility.announce(String(Self.typed(count).characters))
        withAnimation(.easeOut(duration: 0.15)) { isLit = true }
        do { try await Task.sleep(for: .seconds(0.9)) } catch { return }
        withAnimation(.easeInOut(duration: 0.8)) { isLit = false }
    }

    private var askGesture: String? {
        guard state.isHotkeyReady, let askCombo else { return nil }
        return ariaKey.gesture(for: askCombo)
    }

    private static func typed(_ count: Int) -> AttributedString {
        AttributedString(localized: "Aria typed ^[\(count) word](inflect: true).")
    }
}
