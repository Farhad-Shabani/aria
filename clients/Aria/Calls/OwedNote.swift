import Foundation

struct OwedNote: Equatable, Sendable {
    let sessionID: String
    let entryID: UInt64
    let callName: String?
    let endedAt: Date
    /// Who is writing it already. `nil` while nobody is.
    var writer: Aria_Daemon_V1_AssistantId?
}

extension OwedNote {
    init(_ wire: Aria_Daemon_V1_OwedNote) throws {
        guard !wire.sessionID.isEmpty, wire.hasEndedAt else { throw DaemonFailure.invalidResponse }
        self.init(
            sessionID: wire.sessionID, entryID: wire.entryID, callName: wire.callName.isEmpty ? nil : wire.callName,
            endedAt: wire.endedAt.date, writer: wire.hasTicket ? wire.assistantID : nil)
    }
}
