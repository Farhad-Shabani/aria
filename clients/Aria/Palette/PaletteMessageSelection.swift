struct ChatMessage: Hashable {
    enum Side: Hashable {
        case question, reply
    }

    let ask: ChatAsk.ID
    let side: Side

    static func messages(in asks: [ChatAsk]) -> [ChatMessage] {
        asks.flatMap {
            [ChatMessage(ask: $0.id, side: .question), ChatMessage(ask: $0.id, side: .reply)]
        }
    }
}

typealias MessageSelection = RangeSelection<ChatMessage>

extension RangeSelection where Item == ChatMessage {
    func selected(in asks: [ChatAsk]) -> [ChatMessage] {
        selected(in: ChatMessage.messages(in: asks))
    }

    mutating func move(by step: Int, extending: Bool, in asks: [ChatAsk]) {
        move(by: step, extending: extending, in: ChatMessage.messages(in: asks))
    }

    mutating func selectAll(in asks: [ChatAsk]) {
        selectAll(in: ChatMessage.messages(in: asks))
    }

    mutating func collapse(in asks: [ChatAsk]) -> Bool {
        collapse(in: ChatMessage.messages(in: asks))
    }

    func focused(in asks: [ChatAsk]) -> ChatMessage? {
        focused(in: ChatMessage.messages(in: asks))
    }

    func focusedAsk(in asks: [ChatAsk]) -> ChatAsk? {
        guard let message = focused(in: asks) else { return nil }
        return asks.first { $0.id == message.ask }
    }

    func replies(in asks: [ChatAsk]) -> [String] {
        let chosen = Set(selected(in: asks).lazy.filter { $0.side == .reply }.map(\.ask))
        return asks.compactMap { chosen.contains($0.id) ? $0.reply : nil }
    }

    func text(in asks: [ChatAsk]) -> String? {
        let parts = selected(in: asks).compactMap { message -> String? in
            guard let ask = asks.first(where: { $0.id == message.ask }) else { return nil }
            return message.side == .question ? ask.question : ask.reply
        }
        return parts.isEmpty ? nil : parts.joined(separator: "\n\n")
    }
}
