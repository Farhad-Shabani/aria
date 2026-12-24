import SwiftUI

extension View {
    /// The one button a page answers Return with.
    func setupPrimary() -> some View {
        buttonStyle(InkButtonStyle()).keyboardShortcut(.defaultAction)
    }

    func setupQuiet() -> some View {
        buttonStyle(QuietButtonStyle())
    }

    func setupTitle() -> some View {
        font(.largeTitle.weight(.semibold)).foregroundStyle(BrandColor.ink).accessibilityAddTraits(.isHeader)
    }

    /// A note under a control, as a form's footer reads.
    func setupNote() -> some View {
        font(.callout).foregroundStyle(PaneInk.dim)
    }

    /// A text field whose hairline edge brightens while it has focus. AppKit draws the system focus
    /// ring where the field stood when focus arrived, so on a page sliding in, the ring stays behind.
    func setupField(isFocused: Bool) -> some View {
        textFieldStyle(.plain)
            .focusEffectDisabled()
            .padding(.horizontal, 10)
            .padding(.vertical, 7)
            .background(
                BrandColor.ink.color.opacity(0.04), in: RoundedRectangle(cornerRadius: SetupMetrics.controlRadius)
            )
            .overlay(
                RoundedRectangle(cornerRadius: SetupMetrics.controlRadius)
                    .strokeBorder(isFocused ? BrandColor.ink.color.opacity(0.4) : BrandColor.hairline)
            )
            .animation(.easeOut(duration: 0.15), value: isFocused)
    }
}

/// Ink on dark: color stays for what is alive, so actions never take it.
private struct InkButtonStyle: ButtonStyle {
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .fontWeight(.medium)
            .foregroundStyle(BrandColor.paper)
            .padding(.horizontal, 18)
            .padding(.vertical, 8)
            .background(
                BrandColor.ink.color.opacity(configuration.isPressed ? 0.8 : 1),
                in: RoundedRectangle(cornerRadius: SetupMetrics.controlRadius)
            )
            .opacity(isEnabled ? 1 : SetupMetrics.disabledOpacity)
            .contentShape(RoundedRectangle(cornerRadius: SetupMetrics.controlRadius))
    }
}

private struct QuietButtonStyle: ButtonStyle {
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .foregroundStyle(configuration.isPressed ? AnyShapeStyle(BrandColor.ink) : AnyShapeStyle(PaneInk.dim))
            .padding(.vertical, 8)
            .opacity(isEnabled ? 1 : SetupMetrics.disabledOpacity)
            .contentShape(Rectangle())
    }
}
