import SwiftUI

#if DEBUG
    struct TestHost: App {
        /// The tests run while someone uses the Mac.
        init() { NSApplication.shared.setActivationPolicy(.prohibited) }

        var body: some Scene {
            Settings { EmptyView() }
        }
    }
#endif
