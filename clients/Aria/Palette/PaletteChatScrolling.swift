import SwiftUI

/// Holds a message in place, at first the newest question, until the reader scrolls. An exchange
/// rests right under the end of the one before it.
struct ChatScrolling: ViewModifier {
    private enum Place {
        /// Layout starts at the oldest ask, so being near it means nothing yet.
        case opening
        case holds(ChatMessage)
        case reader
    }

    let proxy: ScrollViewProxy
    let newest: ChatAsk.ID?
    /// The cursor for the asks not read yet.
    let older: UInt64?
    let startsAtTop: Bool
    let focus: ChatMessage?
    let readEarlier: () -> Void
    @State private var place = Place.opening
    /// Never read. Binding it makes SwiftUI keep the reader's place as older asks come in above.
    @State private var position = ScrollPosition(idType: ChatAsk.ID.self)
    @State private var onScreen: Set<ChatAsk.ID> = []
    @State private var isMoving = false
    @State private var isNearOldest = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func body(content: Content) -> some View {
        content
            .defaultScrollAnchor(startsAtTop ? .top : .bottom, for: .initialOffset)
            .scrollPosition($position)
            .onChange(of: focus) { _, focus in
                if let focus { hold(focus, animated: true) }
            }
            .onChange(of: newest, initial: true) { old, new in
                guard let new else { return }
                // Once laid out: a scroll stops at the end of what the stack held before.
                Task { hold(ChatMessage(ask: new, side: .question), animated: old != nil && old != new) }
            }
            // The lazy stack only guesses at asks it hasn't built, so a scroll can land off its mark.
            .onScrollGeometryChange(for: CGFloat.self) {
                $0.contentSize.height
            } action: { _, _ in
                keepHolding()
            }
            .onScrollTargetVisibilityChange(idType: ChatAsk.ID.self, threshold: 0.001) {
                onScreen = Set($0)
                keepHolding()
            }
            .onScrollPhaseChange { _, phase in
                isMoving = phase != .idle
                if isMoving, phase != .animating { place = .reader }
                keepHolding()
            }
            .onScrollGeometryChange(for: Bool.self) {
                $0.contentOffset.y + $0.contentInsets.top < $0.containerSize.height
            } action: { _, isNear in
                isNearOldest = isNear
            }
            .task(id: wantedPage) {
                if wantedPage != nil, !Task.isCancelled { readEarlier() }
            }
    }

    /// Not mid-scroll, when asks that come in leave the lazy stack at a guessed offset.
    private var wantedPage: UInt64? {
        let isSettled =
            switch place {
            case .opening: false
            case .holds(let message): onScreen.contains(message.ask)
            case .reader: true
            }
        return isSettled && isNearOldest && !isMoving ? older : nil
    }

    private func hold(_ message: ChatMessage, animated: Bool) {
        place = .holds(message)
        withAnimation(animated && !reduceMotion ? .paletteQuick : nil) { scroll(to: message) }
    }

    private func keepHolding() {
        if case .holds(let message) = place, !isMoving { scroll(to: message) }
    }

    private func scroll(to message: ChatMessage) {
        if message.side == .reply, onScreen.contains(message.ask) {
            proxy.scrollTo(message)
        } else if !startsAtTop {
            // A reply's exchange comes first, since the lazy stack can't find a message it hasn't built.
            proxy.scrollTo(message.ask, anchor: .top)
        }
    }
}

/// Fades what's above an exchange at rest. It grows with the scroll, so the first message stays clear.
struct EarlierFade: ViewModifier {
    let reach: CGFloat
    @State private var height: CGFloat = 0

    func body(content: Content) -> some View {
        content
            .onScrollGeometryChange(for: CGFloat.self) { scroll in
                min(max(scroll.contentOffset.y + scroll.contentInsets.top, 0), reach)
            } action: { _, scrolled in
                height = scrolled
            }
            .mask {
                HStack(spacing: 0) {
                    VStack(spacing: 0) {
                        LinearGradient(colors: [.clear, .black], startPoint: .top, endPoint: .bottom)
                            .frame(height: height)
                        Color.black
                    }
                    // The scroll bar's.
                    Color.black.frame(width: PaletteBarMetrics.listInset)
                }
            }
    }
}
