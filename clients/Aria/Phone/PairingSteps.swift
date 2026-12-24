import SwiftUI

/// The steps to scan a pairing code, with the time the code has left.
struct PairingSteps: View {
    private static var pairedNoticeLifetime: TimeInterval { 10 }
    private static var stepNumberSide: CGFloat { 18 }
    private static var stepSpacing: CGFloat { 10 }
    private static var stepTextInset: CGFloat { stepNumberSide + stepSpacing }

    let expiresAt: Date
    let phonePairedAt: Date?
    let appStoreURL: URL?

    var body: some View {
        TimelineView(.periodic(from: .now, by: 1)) { context in
            let secondsLeft = max(0, expiresAt.timeIntervalSince(context.date).rounded(.up))
            let left = Duration.seconds(secondsLeft).formatted(.time(pattern: .minuteSecond))
            VStack(alignment: .leading, spacing: 12) {
                step(1) { openPhoneApp }
                step(2, "Tap **Pair with Mac**.")
                step(3) {
                    HStack(spacing: 6) {
                        Text("Scan this code.")
                        CountdownRing(fraction: min(1, secondsLeft / PhonePairing.codeLifetime))
                            .help("Code refreshes in \(left)")
                            .accessibilityLabel("Code refreshes in \(left)")
                    }
                }
                if let phonePairedAt, context.date < phonePairedAt.addingTimeInterval(Self.pairedNoticeLifetime) {
                    Text("A phone paired just now.")
                        .font(.callout)
                        .padding(.leading, Self.stepTextInset)
                        .foregroundStyle(.secondary)
                }
            }
        }
    }

    private func step(_ number: Int, _ text: LocalizedStringKey) -> some View {
        step(number) { Text(text) }
    }

    private func step(_ number: Int, @ViewBuilder _ content: () -> some View) -> some View {
        HStack(spacing: Self.stepSpacing) {
            Text("\(number)")
                .font(.caption.monospacedDigit())
                .frame(width: Self.stepNumberSide, height: Self.stepNumberSide)
                // On the frame, not the text, so the search bar's ink reaches it: see `paneInk()`.
                .foregroundStyle(.secondary)
                .overlay { Circle().strokeBorder(.tertiary) }
            content()
        }
    }

    @ViewBuilder
    private var openPhoneApp: some View {
        if let url = appStoreURL {
            Text("Open \(Self.link("Aria for iPhone", to: url)).")
        } else {
            Text("Open Aria for iPhone.")
        }
    }

    private static func link(_ text: String, to url: URL) -> AttributedString {
        var link = AttributedString(text)
        link.link = url
        return link
    }
}
