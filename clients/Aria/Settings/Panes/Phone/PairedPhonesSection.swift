import SwiftUI

struct PairedPhonesSection: View {
    let phones: PhonePairing.PhoneList
    let canRevoke: Bool
    let revoke: (PairedPhone) -> Void
    @State private var confirming: PairedPhone?

    var body: some View {
        Section("Paired Phones") {
            switch phones {
            case .loading:
                ProgressView().controlSize(.small)
            case .failed:
                Text(PhonePairing.listFailure)
                    .foregroundStyle(.secondary)
            case .listed(let listed) where listed.isEmpty:
                Text("No phones are paired.")
                    .foregroundStyle(.secondary)
            case .listed(let listed):
                ForEach(listed, content: row)
            }
        }
        .confirmationDialog(
            Text("Revoke “\(confirming?.name ?? "")”?"),
            isPresented: Binding(get: { confirming != nil }, set: { if !$0 { confirming = nil } }),
            presenting: confirming
        ) { phone in
            Button("Revoke", role: .destructive) { revoke(phone) }
        } message: { phone in
            Text(
                phone.watch == nil
                    ? "It scans a new code to pair again."
                    : "It scans a new code to pair again. Its Apple Watch is unpaired too.")
        }
    }

    // A Watch pairs through its phone and is revoked with it, so it shows in
    // the phone's row.
    private func row(_ phone: PairedPhone) -> some View {
        LabeledContent {
            Button("Revoke…", role: .destructive) { confirming = phone }
                .disabled(!canRevoke)
        } label: {
            Label {
                Text(phone.name)
                let details = [
                    phone.watch?.name,
                    phone.pairedAt.map { "Paired \($0.formatted(date: .abbreviated, time: .omitted))" },
                ].compactMap { $0 }
                if !details.isEmpty {
                    Text(details.joined(separator: " · "))
                }
            } icon: {
                DeviceIcon(hasWatch: phone.watch != nil)
            }
        }
    }
}

/// The phone, with its Watch over the lower corner, cut out of the phone
/// so the two outlines don't cross. One width for every row, so the names
/// line up with or without a Watch.
private struct DeviceIcon: View {
    private static let watch = Image(systemName: "applewatch")
    private static let watchSize: CGFloat = 8

    let hasWatch: Bool

    var body: some View {
        ZStack(alignment: .bottomTrailing) {
            Image(systemName: "iphone")
                .frame(maxWidth: .infinity, alignment: .leading)
                .mask {
                    ZStack(alignment: .bottomTrailing) {
                        Rectangle()
                        if hasWatch {
                            Self.watch
                                .font(.system(size: Self.watchSize))
                                .hidden()
                                .background(RoundedRectangle(cornerRadius: 3).padding(-1.5))
                                .blendMode(.destinationOut)
                        }
                    }
                    .compositingGroup()
                }
            if hasWatch {
                Self.watch.font(.system(size: Self.watchSize))
            }
        }
        .frame(width: 18)
    }
}
