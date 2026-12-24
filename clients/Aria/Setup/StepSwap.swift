import SwiftUI

struct StepChange {
    let page: Int
    let slide: CGFloat

    /// The incoming fade must wait for the outgoing text to disappear.
    var transition: AnyTransition {
        .asymmetric(
            insertion: .opacity.combined(with: .offset(x: slide))
                .animation(.smooth(duration: 0.35).delay(0.12)),
            removal: .opacity.animation(.easeOut(duration: 0.12)))
    }
}

struct StepSwap<Content: View>: View {
    let change: StepChange
    @ViewBuilder let content: Content

    var body: some View {
        ZStack(alignment: .top) {
            content
                .id(change.page)
                .transition(change.transition)
        }
        .geometryGroup()
    }
}
