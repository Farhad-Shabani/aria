import SwiftUI

struct FailedPage: View {
    let message: String

    var body: some View {
        VStack(spacing: SetupMetrics.titleGap) {
            Image(systemName: "exclamationmark.triangle")
                .font(.largeTitle)
                .foregroundStyle(PaneInk.dim)
                .accessibilityHidden(true)
            Text(SetupState.Step.failed(message).title)
                .setupTitle()
            Text(markdown: message)
                .foregroundStyle(PaneInk.dim)
                .multilineTextAlignment(.center)
                .textSelection(.enabled)
        }
        .padding(.top, 40)
    }
}
