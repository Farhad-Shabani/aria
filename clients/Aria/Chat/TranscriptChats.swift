import Foundation

/// Which chat is about each transcript, as far as Aria has read. The daemon keeps it, and deletes
/// the chat with its transcript.
@MainActor
final class TranscriptChats: ObservableObject {
    @Published private var chats: [UInt64: ChatKey] = [:]
    private let read: (_ entry: UInt64) async throws -> ChatKey?
    /// Chats begun since Aria opened. Their first question may not be in history yet.
    private var begun: Set<ChatKey> = []

    init(read: @escaping (_ entry: UInt64) async throws -> ChatKey? = { _ in nil }) {
        self.read = read
    }

    func chat(on entry: UInt64) -> ChatKey? { chats[entry] }

    func entry(of chat: ChatKey) -> UInt64? { chats.first { $0.value == chat }?.key }

    /// A read that fails changes nothing.
    func check(on entry: UInt64) async {
        do { take(try await read(entry), on: entry) } catch {}
    }

    /// What history says of `entry`.
    func take(_ chat: ChatKey?, on entry: UInt64) {
        if let known = chats[entry], begun.contains(known) {
            guard chat == known else { return }
            begun.remove(known)
        }
        if chats[entry] != chat { chats[entry] = chat }
    }

    func begin(_ chat: ChatKey, on entry: UInt64) {
        begun.insert(chat)
        chats[entry] = chat
    }

    /// History has a question of `chat`, so what it says from now on counts.
    func saved(_ chat: ChatKey) { begun.remove(chat) }

    func renamed(_ chat: ChatKey, to renamed: ChatKey) {
        if begun.remove(chat) != nil { begun.insert(renamed) }
        if let entry = entry(of: chat) { chats[entry] = renamed }
    }

    func deleted(_ chat: ChatKey) {
        begun.remove(chat)
        if let entry = entry(of: chat) { chats[entry] = nil }
    }
}
