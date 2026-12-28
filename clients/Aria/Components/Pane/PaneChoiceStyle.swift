import SwiftUI

struct PaneChoiceStyle: ButtonStyle {
    var isProminent = false
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.callout)
            .foregroundStyle(isProminent ? AnyShapeStyle(.background) : AnyShapeStyle(PaneInk.onChip))
            .padding(.horizontal, 10)
            .frame(minHeight: PaneMetrics.pillHeight)
            .background(isProminent ? AnyShapeStyle(.primary) : AnyShapeStyle(PaneInk.action), in: Capsule())
            .opacity(!isEnabled ? 0.5 : configuration.isPressed ? 0.8 : 1)
            .contentShape(Capsule())
    }
}
