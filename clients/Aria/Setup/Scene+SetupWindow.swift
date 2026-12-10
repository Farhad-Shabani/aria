import SwiftUI

extension Scene {
    /// One surface edge to edge: the sea runs under the traffic lights.
    func setupWindowScene() -> some Scene {
        defaultLaunchBehavior(.suppressed)
            .restorationBehavior(.disabled)
            .windowResizability(.contentSize)
            .windowStyle(.hiddenTitleBar)
    }
}
