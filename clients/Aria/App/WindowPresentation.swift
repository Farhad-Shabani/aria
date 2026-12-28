import Foundation

/// Opens a window that may be asked for before its scene exists; the
/// request waits until the scene registers.
@MainActor
final class WindowPresentation {
    var willOpen: () -> Void = {}
    private var open: (() -> Void)?
    private var isPending = false

    func request() {
        guard let open else {
            isPending = true
            return
        }
        willOpen()
        open()
    }

    func register(_ open: @escaping () -> Void) {
        self.open = open
        if isPending {
            isPending = false
            request()
        }
    }
}
