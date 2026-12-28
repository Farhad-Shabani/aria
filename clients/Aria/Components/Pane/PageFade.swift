import SwiftUI

/// A mask that fades what scrolls out of a pane's page.
struct PageFade: View {
    private static let reach = PaneMetrics.inset

    var body: some View {
        VStack(spacing: 0) {
            LinearGradient(
                stops: [.init(color: .clear, location: 0.5), .init(color: .black, location: 1)],
                startPoint: .top, endPoint: .bottom
            )
            .frame(height: Self.reach)
            Color.black
            LinearGradient(colors: [.black, .clear], startPoint: .top, endPoint: .bottom)
                .frame(height: Self.reach)
        }
    }
}
