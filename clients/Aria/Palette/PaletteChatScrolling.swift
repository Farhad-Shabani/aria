import SwiftUI

struct ChatScrolling: ViewModifier {
    private enum Place {
        /// The initial layout can put the oldest message in view before the opening scroll.
        case opening
        case holds(ChatMessage)
        case reader
    }

    let proxy: ScrollViewProxy
    let newest: ChatAsk.ID?
    let older: UInt64?
    let startsAtTop: Bool
    let focus: ChatMessage?
    let readEarlier: () -> Void
    @State private var place = Place.opening
    /// The binding keeps the visible message in place when older messages load above it.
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
                // Scrolling before layout stops at the previous end of the list.
                Task { hold(ChatMessage(ask: new, side: .question), animated: old != nil && old != new) }
            }
            // The lazy stack estimates offscreen heights, so the target can move after layout.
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

    /// Loading older messages mid-scroll can shift the visible text.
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
            // Scroll to the exchange first so the lazy stack creates the reply.
            proxy.scrollTo(message.ask, anchor: .top)
        }
    }
}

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
                    Color.black.frame(width: PaletteBarMetrics.listInset)
                }
            }
    }
}
