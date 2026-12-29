import Combine
import XCTest

@testable import Aria

@MainActor
final class WindowPresentationTests: XCTestCase {
    func testARequestWaitsForTheSceneAndOpensOnce() {
        let presentation = WindowPresentation()
        var opened = 0

        presentation.request()
        presentation.register { opened += 1 }
        presentation.register { opened += 1 }

        XCTAssertEqual(opened, 1)
    }

    func testARequestAfterTheSceneOpensAtOnce() {
        let presentation = WindowPresentation()
        var opened = 0
        presentation.register { opened += 1 }

        presentation.request()

        XCTAssertEqual(opened, 1)
    }

    func testSettingsAndSetupNeverOpenBehindALargeTranscript() {
        for isRegistered in [true, false] {
            let app = AppDelegate(callEffects: .init(announce: { _ in }))
            app.systemTranscriptionStatus.handle(.with { $0.stage = .started })
            let presenter = app.callPresenter
            for window in [app.settings, app.setup] {
                var opened = false
                let open = {
                    opened = true
                    XCTAssertEqual(presenter.pageSize, .corner)
                }
                if isRegistered { window.register(open) } else { window.request() }
                presenter.showLarge(app.systemTranscriptionStatus.session)
                XCTAssertEqual(presenter.pageSize, .large)
                if isRegistered { window.request() } else { window.register(open) }
                XCTAssertTrue(opened)
            }
        }
    }

    func testSettingsAndSetupCancelTheTranscriptBeforeTheWindowOpens() {
        for isRegistered in [true, false] {
            let app = AppDelegate(callEffects: .init(announce: { _ in }))
            app.systemTranscriptionStatus.handle(.with { $0.stage = .started })
            let presenter = app.callPresenter
            for window in [app.settings, app.setup] {
                let returned = PassthroughSubject<Void, Never>()
                app.palette.focusReturn = { _ in returned.eraseToAnyPublisher() }
                var opened = false
                let open = {
                    opened = true
                    returned.send()
                }
                if isRegistered { window.register(open) } else { window.request() }
                app.palette.choose(.command(.liveTranscript()))
                XCTAssertNil(presenter.pageSize)
                if isRegistered { window.request() } else { window.register(open) }
                XCTAssertTrue(opened)
                XCTAssertNil(presenter.pageSize)
            }
        }
    }
}
