import SwiftUI

/// Says what Aria gives, as Apple's own welcome screens do. Setup's chores
/// wait for Customize….
struct WelcomePage: View {
    @ObservedObject var state: SetupState
    @ScaledMetric(relativeTo: .body) private var symbolHeight: CGFloat = 22

    var body: some View {
        VStack(spacing: 0) {
            Text(state.step.title)
                .setupTitle()
            if let caption = state.step.caption {
                Text(caption)
                    .foregroundStyle(.secondary)
                    .padding(.top, SetupMetrics.titleGap)
            }
            HStack(alignment: .top, spacing: 16) {
                benefit("waveform", "Dictate anywhere", "Tap the Aria key and speak. Aria types where your cursor is.")
                benefit("magnifyingglass", "Open Aria from any app", "Search commands, prompts, and history.")
                benefit("bubble.left.and.text.bubble.right", "Ask your assistant", "Speak or type a question.")
            }
            .fixedSize(horizontal: false, vertical: true)
            .padding(.top, 30)
            VStack(spacing: SetupMetrics.footerSpacing) {
                DownloadFooter(total: state.expressTotal, notes: state.selfFetchingNotes)
                NoticeText(notice: state.blockedBy)
            }
            .setupNote()
            .padding(.top, 20)
        }
        .multilineTextAlignment(.center)
    }

    private func benefit(_ symbol: String, _ title: String, _ detail: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Image(systemName: symbol)
                .font(.title3)
                .frame(height: symbolHeight)
                .padding(.bottom, 6)
                .accessibilityHidden(true)
            Text(title).font(.headline)
            Text(detail).setupNote()
        }
        .multilineTextAlignment(.leading)
        .fixedSize(horizontal: false, vertical: true)
        .padding(SetupMetrics.rowInset)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: SetupMetrics.cardRadius))
        .overlay(RoundedRectangle(cornerRadius: SetupMetrics.cardRadius).strokeBorder(BrandColor.hairline))
        .accessibilityElement(children: .combine)
    }
}
