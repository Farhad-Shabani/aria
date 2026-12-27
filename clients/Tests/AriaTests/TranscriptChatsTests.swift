import XCTest

@testable import Aria

@MainActor
final class TranscriptChatsTests: XCTestCase {
    func testAChatFollowsWhatHistorySaysOfItsTranscript() async {
        let first = ChatKey(assistantID: .claudeCode, name: "signing-key")
        let renamed = ChatKey(assistantID: .claudeCode, name: "release")
        var saved: Result<ChatKey?, Error> = .success(first)
        let chats = TranscriptChats { _ in try saved.get() }
        await chats.check(on: 42)
        chats.renamed(first, to: renamed)
        XCTAssertEqual(chats.chat(on: 42), renamed)
        XCTAssertEqual(chats.entry(of: renamed), 42)
        XCTAssertNil(chats.entry(of: first))

        saved = .failure(HistoryFailure.failed)
        await chats.check(on: 42)
        XCTAssertEqual(chats.chat(on: 42), renamed, "a read that fails says nothing")

        saved = .success(nil)
        await chats.check(on: 42)
        XCTAssertNil(chats.chat(on: 42))
    }

    func testAChatJustBegunStaysOnlyUntilHistoryHasIt() async {
        let chat = ChatKey(assistantID: .claudeCode, name: "signing-key")
        var saved: ChatKey?
        let chats = TranscriptChats { _ in saved }
        chats.begin(chat, on: 42)
        await chats.check(on: 42)
        XCTAssertEqual(chats.chat(on: 42), chat)

        saved = chat
        await chats.check(on: 42)
        saved = nil
        await chats.check(on: 42)
        XCTAssertNil(chats.chat(on: 42), "it was deleted elsewhere")

        chats.begin(chat, on: 42)
        chats.deleted(chat)
        XCTAssertNil(chats.chat(on: 42))
    }
}
