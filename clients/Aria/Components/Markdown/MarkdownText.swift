import SwiftUI

struct MarkdownText: View {
    let source: String
    let copyCode: (String) -> Void

    var body: some View {
        // Offset the text container's chip padding to align prose with the page.
        TextView(source: source, copyCode: copyCode)
            .padding(.horizontal, -MarkdownLayoutManager.chipPadding)
    }

    private struct TextView: NSViewRepresentable {
        let source: String
        let copyCode: (String) -> Void

        func makeNSView(context: Context) -> MarkdownTextView { MarkdownTextView() }

        func updateNSView(_ view: MarkdownTextView, context: Context) {
            view.copyCode = copyCode
            view.show(source, style: MarkdownStyle(in: context.environment))
        }

        func sizeThatFits(_ proposal: ProposedViewSize, nsView: MarkdownTextView, context: Context) -> CGSize? {
            guard let width = proposal.width, width.isFinite, width > 0 else { return nil }
            return CGSize(width: width, height: nsView.height(for: width))
        }
    }
}
