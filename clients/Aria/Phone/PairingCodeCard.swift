import SwiftUI

/// The pairing code beside the steps to scan it, as the Phone pane and the palette show it.
struct PairingCodeCard<Actions: View>: View {
    let invite: PairingInvite
    let expiresAt: Date
    let phonePairedAt: Date?
    let appStoreURL: URL?
    @ViewBuilder let actions: Actions

    var body: some View {
        HStack(spacing: 24) {
            QRCodeImage(invite: invite)
            VStack(alignment: .leading, spacing: 0) {
                Spacer(minLength: 0)
                PairingSteps(expiresAt: expiresAt, phonePairedAt: phonePairedAt, appStoreURL: appStoreURL)
                Spacer(minLength: 0)
                actions
            }
            .frame(height: QRCodeImage.defaultSide)
        }
    }
}

extension PairingCodeCard where Actions == EmptyView {
    init(invite: PairingInvite, expiresAt: Date, phonePairedAt: Date?, appStoreURL: URL?) {
        self.init(invite: invite, expiresAt: expiresAt, phonePairedAt: phonePairedAt, appStoreURL: appStoreURL) {
            EmptyView()
        }
    }
}
