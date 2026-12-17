import SwiftUI

struct PairedPhonesSection: View {
    private static let watchInset: CGFloat = 26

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
                ForEach(listed) { phone in
                    LabeledContent {
                        Button("Revoke…", role: .destructive) { confirming = phone }
                            .disabled(!canRevoke)
                    } label: {
                        device(phone.name, pairedAt: phone.pairedAt, systemImage: "iphone")
                    }
                    if let watch = phone.watch {
                        device(watch.name, pairedAt: watch.pairedAt, systemImage: "applewatch")
                            .padding(.leading, Self.watchInset)
                    }
                }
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

    private func device(_ name: String, pairedAt: Date?, systemImage: String) -> some View {
        Label {
            Text(name)
            if let pairedAt {
                Text("Paired \(pairedAt.formatted(date: .abbreviated, time: .omitted))")
            }
        } icon: {
            Image(systemName: systemImage)
        }
    }
}
