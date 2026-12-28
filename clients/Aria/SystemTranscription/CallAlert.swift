/// A call that Aria offers to transcribe. Aria records nothing before the person accepts.
struct CallAlert: Equatable, Sendable {
    /// Stays the same while the call lasts.
    let id: UInt32
    /// Turning offers off is for the app, so that goes by this name.
    let appName: String?
    /// The website the call is on, or else its app. It can change while the call lasts.
    let callName: String?

    init(id: UInt32, appName: String?, callName: String? = nil) {
        self.id = id
        self.appName = appName
        self.callName = callName ?? appName
    }

    var callTitle: String { SessionFlow.callTitle(for: callName) }
    var transcribeTitle: String { "Transcribe \(callName ?? "Call")" }
    var turnOffTitle: String { "Don’t Offer for \(appName ?? "This App")" }
}

extension CallAlert {
    init(_ wire: Aria_Daemon_V1_CallAlert) {
        self.init(
            id: wire.id, appName: wire.appName.isEmpty ? nil : wire.appName,
            callName: wire.callName.isEmpty ? nil : wire.callName)
    }
}
