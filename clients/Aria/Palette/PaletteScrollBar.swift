import SwiftUI

extension View {
    /// Goes on what scrolls. SwiftUI's `controlSize` leaves a scroll bar alone.
    func paletteScrollBar() -> some View {
        background(PaletteScrollBar().accessibilityHidden(true))
    }
}

private struct PaletteScrollBar: NSViewRepresentable {
    func makeNSView(context: Context) -> NSView { Finder() }
    func updateNSView(_ view: NSView, context: Context) {}

    private final class Finder: NSView {
        private var bar: NSKeyValueObservation?

        /// The scroll view can make its bar later, once it has one to show.
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            bar = enclosingScrollView?.observe(\.verticalScroller, options: .initial) { scroll, _ in
                MainActor.assumeIsolated { scroll.verticalScroller?.controlSize = .small }
            }
        }

        override func hitTest(_ point: NSPoint) -> NSView? { nil }
    }
}
