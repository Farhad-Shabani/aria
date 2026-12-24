import SwiftUI

extension ShapeStyle where Self == Color {
    /// Text that says something went wrong.
    static var failure: Color { .red }
    /// A mark on something the person can put right.
    static var attention: Color { .orange }
    /// Marks voice recording, wherever a voice is set up.
    static var voice: Color { .purple }
}

extension EnvironmentValues {
    /// For a ground on which `failure` doesn't read.
    @Entry var noticeStyle = AnyShapeStyle(.failure)
}

struct NoticeText: View {
    let notice: String?
    @Environment(\.noticeStyle) private var style

    var body: some View {
        if let notice {
            Text(markdown: notice).foregroundStyle(style)
        }
    }
}

extension Text {
    /// Shows `**bold**` button names and `code` commands in a message
    /// built at run time, which a plain string would print literally.
    init(markdown: String) {
        self.init((try? AttributedString(markdown: markdown)) ?? AttributedString(markdown))
    }
}
