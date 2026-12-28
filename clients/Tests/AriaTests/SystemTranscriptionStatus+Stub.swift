import XCTest

@testable import Aria

private func fail(_ request: String) -> DaemonFailure {
    XCTFail("the test sends “\(request)” without a stub")
    return .other
}

extension SystemTranscriptionStatus {
    static func stub(
        readStatus: @escaping ReadStatus = { throw fail("status") },
        startSession: @escaping StartSession = { _ in throw fail("start") },
        stopSession: @escaping StopSession = { throw fail("stop") },
        sessionRequests: SessionRequests = .stub(), reconcileInterval: Duration = .seconds(15)
    ) -> SystemTranscriptionStatus {
        SystemTranscriptionStatus(
            readStatus: readStatus, startSession: startSession, stopSession: stopSession,
            sessionRequests: sessionRequests, reconcileInterval: reconcileInterval)
    }
}

extension SystemTranscriptionStatus.SessionRequests {
    static func stub(
        pause: @escaping @Sendable (String) async throws -> Void = { _ in throw fail("pause") },
        goOn: @escaping @Sendable (String) async throws -> Void = { _ in throw fail("continue") },
        answer: @escaping @Sendable (SessionQuestion.ID, SessionAnswer) async throws -> Void = { _, _ in
            throw fail("answer")
        },
        setMicrophone: @escaping @Sendable (String, Bool) async throws -> Void = { _, _ in throw fail("microphone") },
        deleteYourWords: @escaping @Sendable (String) async throws -> Void = { _ in throw fail("delete your words") },
        turnOffCallAlerts: @escaping @Sendable (UInt32) async throws -> Bool = { _ in throw fail("turn off alerts") }
    ) -> Self {
        .init(
            pause: pause, goOn: goOn, answer: answer, setMicrophone: setMicrophone, deleteYourWords: deleteYourWords,
            turnOffCallAlerts: turnOffCallAlerts)
    }
}
