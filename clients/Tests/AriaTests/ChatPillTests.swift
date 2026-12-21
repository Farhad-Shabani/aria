import XCTest

@testable import Aria

final class ChatPillTests: XCTestCase {
    private let epoch = Date(timeIntervalSince1970: 1_000)

    private func event(
        _ stage: Aria_Daemon_V1_ChatStage, ticket: UInt64,
        assistantID: Aria_Daemon_V1_AssistantId = .claudeCode,
        step: Aria_Daemon_V1_ChatStep = .thinking,
        skill: String = ""
    ) -> Aria_Daemon_V1_ChatEvent {
        var event = Aria_Daemon_V1_ChatEvent()
        event.stage = stage
        event.ticket = ticket
        event.assistantID = assistantID
        event.step = step
        event.skill = skill
        return event
    }

    func testAFailedChatNamesACauseThePersonCanFix() {
        var failed = event(.failed, ticket: 1)
        failed.errorCode = .assistantSignedOut
        XCTAssertEqual(PillState(ended: failed), .failed("assistant signed out"))
        failed.errorCode = .assistantUnavailable
        XCTAssertEqual(PillState(ended: failed), .failed("assistant not installed"))
        failed.errorCode = .promptUnreadable
        XCTAssertEqual(PillState(ended: failed), .failed("file unavailable"))
        failed.errorCode = .assistantFailed
        XCTAssertEqual(PillState(ended: failed), .noReply)
    }

    func testNoAsksNoPill() {
        XCTAssertNil(ChatPill().fallback?.state)
    }

    func testOneChatNamesTheAssistantAndItsStep() {
        var asks = ChatPill()
        asks.apply(event(.working, ticket: 3), now: epoch)
        XCTAssertEqual(asks.fallback?.state, .asking("thinking", since: epoch))

        asks.apply(event(.working, ticket: 3, step: .reading), now: epoch + 5)
        XCTAssertEqual(asks.fallback?.state, .asking("reading", since: epoch))
    }

    func testSkillStepCarriesTheSkillName() {
        var asks = ChatPill()
        asks.apply(event(.working, ticket: 1, step: .skill, skill: "pair"), now: epoch)
        XCTAssertEqual(asks.fallback?.state, .asking("skill: pair", since: epoch))
    }

    func testSeveralAsksCountTheRestBehindTheOldest() {
        var asks = ChatPill()
        asks.apply(event(.working, ticket: 5, assistantID: .codex, step: .running), now: epoch)
        asks.apply(event(.working, ticket: 3, step: .reading), now: epoch + 1)
        XCTAssertEqual(asks.fallback?.state, .asking("reading · +1", since: epoch + 1))
    }

    func testAForgottenChatLeavesThePill() {
        var asks = ChatPill()
        asks.apply(event(.working, ticket: 1))

        asks.forget(1)

        XCTAssertNil(asks.fallback?.state)
    }

    func testReplyAndFailureRetireTheirTicket() {
        var asks = ChatPill()
        asks.apply(event(.working, ticket: 1))
        asks.apply(event(.working, ticket: 2))
        asks.apply(event(.replied, ticket: 1))
        XCTAssertEqual(asks.count, 1)
        asks.apply(event(.failed, ticket: 2))
        XCTAssertNil(asks.fallback?.state)
    }

    func testLosingTheStreamClearsEveryChat() {
        var asks = ChatPill()
        asks.apply(event(.working, ticket: 1))
        asks.apply(nil)
        XCTAssertEqual(asks.count, 0)
    }
}
