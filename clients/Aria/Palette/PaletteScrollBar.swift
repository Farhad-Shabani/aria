import SwiftUI

extension View {
    /// Apply to the scrolling content so the modifier can find the enclosing scroll view.
    func paletteScrollBar() -> some View {
        background(PaletteScrollBar().accessibilityHidden(true))
    }
}

private struct PaletteScrollBar: NSViewRepresentable {
    func makeNSView(context: Context) -> NSView { Finder() }
    func updateNSView(_ view: NSView, context: Context) {}

    private final class Finder: NSView {
        private var bar: NSKeyValueObservation?

        /// AppKit can create the scroller after the view enters the window.
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            bar = enclosingScrollView?.observe(\.verticalScroller, options: .initial) { scroll, _ in
                MainActor.assumeIsolated { scroll.verticalScroller?.controlSize = .small }
            }
        }

        override func hitTest(_ point: NSPoint) -> NSView? { nil }
    }
}
