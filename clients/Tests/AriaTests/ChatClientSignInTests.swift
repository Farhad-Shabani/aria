import XCTest

@testable import Aria

@MainActor
final class ChatClientSignInTests: XCTestCase {
    private typealias Response = Aria_Daemon_V1_SignInAssistantResponse

    private func assistant(_ id: Aria_Daemon_V1_AssistantId, status: Aria_Daemon_V1_AssistantStatus = .ready)
        -> Response
    {
        .with {
            $0.assistant = .with {
                $0.id = id
                $0.name = "Codex"
                $0.status = status
            }
        }
    }

    private let link = Response.with { $0.link = "https://auth.openai.com/oauth/authorize?state=s" }
    private let code = Response.with {
        $0.deviceCode = .with {
            $0.verificationURL = "https://auth.openai.com/codex/device"
            $0.userCode = "ABCD-1234"
        }
    }
    private let unknown = Response()

    private func read(
        _ messages: [Response], assistantID: Aria_Daemon_V1_AssistantId = .codex, method: SignInMethod = .browser,
        endingWith error: (any Error)? = nil
    ) async throws -> (Assistant, [SignInProgress]) {
        let stream = AsyncThrowingStream<Response, any Error> { continuation in
            for message in messages { continuation.yield(message) }
            continuation.finish(throwing: error)
        }
        var progress: [SignInProgress] = []
        let assistant = try await ChatClient.readSignIn(
            stream, assistantID: assistantID, method: method, progress: { progress.append($0) })
        return (assistant, progress)
    }

    private func assertInvalid(
        _ messages: [Response], method: SignInMethod = .browser, file: StaticString = #filePath, line: UInt = #line
    ) async {
        do {
            _ = try await read(messages, method: method)
            XCTFail("accepted an invalid stream", file: file, line: line)
        } catch {
            XCTAssertEqual(error as? DaemonFailure, .invalidResponse, file: file, line: line)
        }
    }

    func testASignInHandsOverItsLinkOrCodeThenEndsWithTheCheckedAssistant() async throws {
        let (browser, links) = try await read([link, assistant(.codex)])
        XCTAssertEqual(browser.status, .ready)
        XCTAssertEqual(links, [.link("https://auth.openai.com/oauth/authorize?state=s")])

        let (device, codes) = try await read([code, assistant(.codex, status: .signedOut)], method: .deviceCode)
        XCTAssertEqual(device.status, .signedOut)
        XCTAssertEqual(
            codes, [.deviceCode(verificationURL: "https://auth.openai.com/codex/device", userCode: "ABCD-1234")])
    }

    func testUnknownEventsAreSkippedEvenAfterTheResult() async throws {
        let (checked, progress) = try await read([unknown, link, unknown, assistant(.codex), unknown])
        XCTAssertEqual(checked.id, .codex)
        XCTAssertEqual(progress.count, 1)
    }

    func testAntigravityOpensItsOwnBrowserAndFinishesWithoutALink() async throws {
        let result = Response.with {
            $0.assistant.id = .antigravity
            $0.assistant.name = "Antigravity"
            $0.assistant.status = .ready
            $0.assistant.commandLineApp.browser = .app
            $0.assistant.commandLineApp.signInMethods = [.browser]
        }
        let (checked, progress) = try await read([result], assistantID: .antigravity)
        XCTAssertTrue(progress.isEmpty)
        XCTAssertEqual(checked.status, .ready)
        XCTAssertEqual(checked.commandLineApp?.browser, .app)
        XCTAssertEqual(checked.commandLineApp?.signInMethods, [.browser])
    }

    func testDuplicateProgressIsInvalid() async {
        await assertInvalid([link, link, assistant(.codex)])
        await assertInvalid([code, code, assistant(.codex)], method: .deviceCode)
    }

    func testProgressForTheOtherMethodIsInvalid() async {
        await assertInvalid([code, assistant(.codex)], method: .browser)
        await assertInvalid([link, assistant(.codex)], method: .deviceCode)
    }

    func testAnotherAssistantsResultIsInvalid() async {
        await assertInvalid([link, assistant(.claudeCode)])
    }

    func testAStreamWithoutAResultIsInvalid() async {
        await assertInvalid([link])
    }

    func testNothingButUnknownEventsMayFollowTheResult() async {
        await assertInvalid([assistant(.codex), link])
    }

    func testAnErrorAfterTheResultWins() async {
        do {
            _ = try await read([link, assistant(.codex)], endingWith: DaemonFailure.refused(.internal))
            XCTFail("published a result the daemon took back")
        } catch {
            XCTAssertEqual(error as? DaemonFailure, .refused(.internal))
        }
    }
}
