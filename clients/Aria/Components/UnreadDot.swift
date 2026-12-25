import SwiftUI

struct UnreadDot: View {
    var body: some View {
        Circle().fill(.tint).frame(width: 6, height: 6)
            .accessibilityHidden(true)
    }
}
