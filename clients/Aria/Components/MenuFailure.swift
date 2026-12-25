import SwiftUI

struct MenuFailure: View {
    let message: String
    let dismissTitle: LocalizedStringKey
    let dismiss: () -> Void

    var body: some View {
        HStack(alignment: .top) {
            Text(message)
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
            DismissButton(title: dismissTitle, dismiss: dismiss)
        }
        .padding(.horizontal, 8)
    }
}
