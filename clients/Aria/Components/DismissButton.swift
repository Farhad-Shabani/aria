import SwiftUI

struct DismissButton: View {
    let title: LocalizedStringKey
    let dismiss: () -> Void

    var body: some View {
        Button(title, systemImage: "xmark", action: dismiss)
            .labelStyle(.iconOnly)
            .buttonStyle(.borderless)
            .foregroundStyle(.secondary)
            .help(title)
    }
}
