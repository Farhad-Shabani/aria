import SwiftUI

#if DEBUG
    struct TestHost: App {
        var body: some Scene {
            Settings { EmptyView() }
        }
    }
#endif
