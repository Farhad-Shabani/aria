import SwiftUI

/// The hairline goes below, so a card's last row leaves it off.
struct CardRow<Content: View>: View {
    var isDivided = false
    @ViewBuilder let content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            content
                .padding(.horizontal, SetupMetrics.rowInset)
                .padding(.vertical, SetupMetrics.rowPadding)
                .frame(maxWidth: .infinity, alignment: .leading)
            if isDivided {
                Rectangle().fill(BrandColor.hairline).frame(height: 1).padding(.leading, SetupMetrics.rowInset)
            }
        }
    }
}
