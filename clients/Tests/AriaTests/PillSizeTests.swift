import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class PillSizeTests: XCTestCase {
    func testTheCallPillIsAsHighAsTheStatusPill() {
        for state in [PillState.recording(since: Date()), .asking("thinking", since: Date()), .failed("couldn’t type")]
        {
            let pill = Pill(
                state: state, prompt: nil, voice: nil, glows: false, capturedOn: nil, vocabulary: nil,
                isTooQuiet: false)
            let view = NSHostingView(rootView: StatusPillView(pill: pill, level: LiveLevel(), glass: GlassLookModel()))
            let height = view.fittingSize.height - GlassStyle.shadowAbove - GlassStyle.shadowBelow
            XCTAssertEqual(height, CallMetrics.pillHeight, "\(state)")
        }
    }
}
