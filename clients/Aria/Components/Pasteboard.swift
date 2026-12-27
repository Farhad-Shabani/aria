import AppKit

enum Pasteboard {
    /// Returns false if the pasteboard refuses the marker or the text.
    static func copyConcealed(_ text: String) -> Bool {
        let pasteboard = NSPasteboard.general
        pasteboard.clearContents()
        guard pasteboard.setString("", forType: .concealed) else {
            return false
        }
        return pasteboard.setString(text, forType: .string)
    }
}

extension NSPasteboard.PasteboardType {
    // Clipboard managers may ignore this request to skip the copied text.
    static let concealed = Self("org.nspasteboard.ConcealedType")
}
