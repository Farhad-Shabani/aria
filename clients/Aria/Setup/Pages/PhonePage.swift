import SwiftUI

struct PhonePage: View {
    let phase: PhoneStepPhase
    @ObservedObject var pairing: PhonePairing

    @Environment(\.openURL) private var openURL

    private static let tileSide: CGFloat = 104

    var body: some View {
        Group {
            switch phase.card {
            case .pitch:
                CardRow { pitch }
            case .starting:
                CardRow { ProgressLabel("Starting pairing…").frame(maxWidth: .infinity) }
            case .code(let invite, let expiresAt):
                CardRow { code(invite, expiresAt: expiresAt) }
                footnote
            case .paired:
                CardRow {
                    VStack(spacing: 4) {
                        Text("Your iPhone Is Paired").font(.headline)
                        Text("Your Apple Watch works through it, too.").foregroundStyle(PaneInk.dim)
                    }
                    .frame(maxWidth: .infinity)
                }
            case .problem(let message):
                CardRow { Text(markdown: message).foregroundStyle(.failure) }
            }
        }
        .task { await pairing.run() }
        .onChange(of: phase.card == .paired) { _, paired in
            if paired { NSAccessibility.announce("Your iPhone is paired.") }
        }
    }

    private var footnote: some View {
        CardRow {
            Text("A paired iPhone can type on your Mac. Revoke it in Settings > Phone.")
                .setupNote()
        }
    }

    /// The app comes first, since scanning the pairing code needs it.
    /// The warning shows with the code, once a phone can pair.
    private var pitch: some View {
        HStack(alignment: .top, spacing: 20) {
            VStack(spacing: 8) {
                QRCodeImage(url: PhoneApp.appStoreURL, label: "App Store code", side: Self.tileSide)
                if let url = PhoneApp.appStoreURL {
                    Button("Open App Store") { openURL(url) }.buttonStyle(.link).font(.callout)
                }
            }
            VStack(alignment: .leading, spacing: 12) {
                Label("Dictate from your iPhone or Apple Watch", systemImage: "waveform")
                Label("Tap Return on your Apple Watch", systemImage: "return")
                Label("Use your iPhone’s microphone", systemImage: "mic")
            }
            .font(.callout)
            .labelStyle(PerkLabelStyle())
            .fixedSize(horizontal: false, vertical: true)
        }
    }

    private func code(_ invite: PairingInvite, expiresAt: Date) -> some View {
        HStack(alignment: .center, spacing: 16) {
            QRCodeImage(invite: invite, side: Self.tileSide)
            PairingSteps(expiresAt: expiresAt, phonePairedAt: nil, appStoreURL: nil)
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
        }
    }
}

/// A symbol in a fixed column beside its words, so the lines' words align.
private struct PerkLabelStyle: LabelStyle {
    func makeBody(configuration: Configuration) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            configuration.icon
                .foregroundStyle(PaneInk.dim)
                .frame(width: 18)
            configuration.title
        }
    }
}
