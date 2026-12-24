import SwiftUI

/// A move from one setup page to another.
struct StepChange {
    let page: Int
    /// How far the incoming page slides in from the right, or from the left when negative.
    let slide: CGFloat

    /// The outgoing page is gone before the incoming one shows, so their words never cross.
    var transition: AnyTransition {
        .asymmetric(
            insertion: .opacity.combined(with: .offset(x: slide))
                .animation(.smooth(duration: 0.35).delay(0.12)),
            removal: .opacity.animation(.easeOut(duration: 0.12)))
    }
}

/// The part of a page that changes with the step, inside one that stays.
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
