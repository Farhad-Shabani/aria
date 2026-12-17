import SwiftUI

struct PairedPhonesSection: View {
    private enum Device {
        case phone(PairedPhone)
        case watch(PairedWatch)

        var name: String {
            switch self {
            case .phone(let phone): phone.name
            case .watch(let watch): watch.name
            }
        }

        var pairedAt: Date? {
            switch self {
            case .phone(let phone): phone.pairedAt
            case .watch(let watch): watch.pairedAt
            }
        }

        var systemImage: String {
            switch self {
            case .phone: "iphone"
            case .watch: "applewatch"
            }
        }

        var revokeMessage: String {
            switch self {
            case .phone: "It scans a new code to pair again."
            case .watch: "It still sends recordings through your iPhone."
            }
        }
    }

    private static let watchInset: CGFloat = 26

    let phones: PhonePairing.PhoneList
    let canRevoke: Bool
    let revokePhone: (PairedPhone) -> Void
    let revokeWatch: (PairedWatch) -> Void
    @State private var confirming: Device?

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
                    row(.phone(phone))
                    if let watch = phone.watch {
                        row(.watch(watch))
                            .padding(.leading, Self.watchInset)
                    }
                }
            }
        }
        .confirmationDialog(
            Text("Revoke “\(confirming?.name ?? "")”?"),
            isPresented: Binding(get: { confirming != nil }, set: { if !$0 { confirming = nil } }),
            presenting: confirming
        ) { device in
            Button("Revoke", role: .destructive) {
                switch device {
                case .phone(let phone): revokePhone(phone)
                case .watch(let watch): revokeWatch(watch)
                }
            }
        } message: { device in
            Text(device.revokeMessage)
        }
    }

    private func row(_ device: Device) -> some View {
        LabeledContent {
            Button("Revoke…", role: .destructive) { confirming = device }
                .disabled(!canRevoke)
        } label: {
            Label {
                Text(device.name)
                if let pairedAt = device.pairedAt {
                    Text("Paired \(pairedAt.formatted(date: .abbreviated, time: .omitted))")
                }
            } icon: {
                Image(systemName: device.systemImage)
            }
        }
    }
}
