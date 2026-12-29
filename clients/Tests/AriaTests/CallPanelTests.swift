import Combine
import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class CallPanelTests: XCTestCase {
    @MainActor
    private final class Deletions {
        private(set) var sessions: [String] = []
        func add(_ session: String) { sessions.append(session) }
    }

    private let deletions = Deletions()
    private lazy var status = SystemTranscriptionStatus.stub(
        readStatus: { throw DaemonFailure.timeout }, stopSession: {},
        sessionRequests: .stub(deleteYourWords: { [deletions] in await deletions.add($0) }))

    /// Where the pointer is, and the screen it moves on.
    @MainActor
    private final class Desk {
        let screen = CGRect(x: -10_000, y: -10_000, width: 1_000, height: 800)
        var otherScreen: CGRect?
        var mainDisplay: CGDirectDisplayID = 1
        var hasScreenBeside = false
        var isMouseDown = false
        var saved: CallPanelPlace?
        var canSlide = false
        var pointer = CGPoint(x: -9_500, y: -9_500)
        var grip = CGPoint.zero
        private(set) var destination: CGRect?
        private var completions: [@MainActor () -> Void] = []
        private(set) var slideBack: AsyncStream<Void>.Continuation?
        private var isFinished = false

        func display(for window: NSWindow?) -> CGDirectDisplayID {
            guard let frame = window?.frame else { return mainDisplay }
            return otherScreen?.contains(CGPoint(x: frame.midX, y: frame.midY)) == true ? 2 : 1
        }

        func visibleFrame(for display: CGDirectDisplayID) -> CGRect? {
            display == 1 ? screen : otherScreen
        }

        func waitToSlideBack() async {
            guard !isFinished else { return }
            let (stream, timer) = AsyncStream<Void>.makeStream()
            slideBack = timer
            var ticks = stream.makeAsyncIterator()
            _ = await ticks.next()
            slideBack = nil
        }

        func fireSlideBack() {
            slideBack?.finish()
            slideBack = nil
        }

        func finish() {
            isFinished = true
            fireSlideBack()
        }

        func slide(
            _ window: NSWindow, to frame: CGRect, for duration: TimeInterval, done: @escaping @MainActor () -> Void
        ) {
            // A replacement supersedes the frame, not the previous animation's completion.
            completions.append(done)
            guard duration > 0 else {
                destination = nil
                window.setFrame(frame, display: false)
                return
            }
            destination = frame
            let start = window.frame
            let halfway = CGRect(
                x: (start.minX + frame.minX) / 2, y: (start.minY + frame.minY) / 2,
                width: (start.width + frame.width) / 2, height: (start.height + frame.height) / 2)
            window.setFrame(halfway, display: false)
        }

        func finishSlides(in window: NSWindow, beforeCompletion: () -> Void = {}) {
            if let destination { window.setFrame(destination, display: false) }
            destination = nil
            beforeCompletion()
            for done in completions { done() }
            completions.removeAll()
        }
    }

    private let desk = Desk()
    private var keyed = 0
    private var shadow: PaneShadow?
    private let speakerFixes = CurrentValueSubject<UnlabeledSpeakersNote.Fix, Never>(.download)
    private var prompts = [Aria_Daemon_V1_Prompt.stub(file: "/Follow-Up.md", id: "p1")]
    private let daemon = EndedSessionTests.Daemon()
    private lazy var endedSessions = EndedSessions(effects: daemon.effects)
    private let unsavedFolder = UnsavedTranscriptsTests.Fake([])
    private lazy var unsaved = UnsavedTranscripts(effects: unsavedFolder.effects)

    private func panel(copy: @escaping (String) -> Bool = { _ in true }) throws -> (CallPanel, CallPresenter, NSWindow)
    {
        let presenter = CallPresenter(
            status: status, endedSessions: endedSessions, unsaved: unsaved,
            page: .stub(results: { [daemon] _ in daemon.results }), effects: .init(announce: { _ in }))
        let before = Set(NSApp.windows.map(\.windowNumber))
        let panel = CallPanel(
            presenter: presenter,
            links: .init(
                openInSearchBar: { _ in }, prompts: { [weak self] in self?.prompts ?? [] }, copy: copy,
                speakerFixes: speakerFixes.eraseToAnyPublisher(), openSpeakerSettings: {}, openSettingsFile: {}),
            place: CallPanelPlace(),
            effects: .init(
                display: desk.display, visibleFrame: desk.visibleFrame,
                rightEdge: { [desk] in desk.hasScreenBeside ? nil : desk.visibleFrame(for: $0)?.maxX },
                orderFront: { $0.contentView?.layoutSubtreeIfNeeded() },
                presentPage: { [weak self] window, shadow in
                    XCTAssertFalse(window.isVisible)
                    XCTAssertFalse(shadow.isVisible)
                    self?.keyed += 1
                    self?.shadow = shadow
                },
                isMouseDown: { [desk] in desk.isMouseDown }, pointer: { [desk] in desk.pointer },
                sleep: { [desk] _ in await desk.waitToSlideBack() }, save: { [desk] in desk.saved = $0 },
                canSlide: { [desk] in desk.canSlide }, slide: desk.slide))
        let window = try XCTUnwrap(
            NSApp.windows.first { !before.contains($0.windowNumber) && !($0 is PaneShadow) })
        addTeardownBlock { @MainActor [desk] in
            desk.finish()
            XCTAssertFalse(window.isVisible)
        }
        return (panel, presenter, window)
    }

    private func openPage(of presenter: CallPresenter) async throws {
        status.handle(.with { $0.stage = .started })
        try await waitForViews { presenter.surface != nil }
        presenter.expand()
    }

    private func flowChanges(_ change: (inout Aria_Daemon_V1_SessionFlow) -> Void = { _ in }) {
        status.handle(
            .with {
                $0.stage = .flowChanged
                $0.flow.sessionID = "call"
                $0.flow.microphone = .on
                $0.flow.microphoneRecorded = true
                change(&$0.flow)
            })
    }

    /// Opens the page of a call whose text is ready.
    private func openEndedPage(of presenter: CallPresenter) async throws {
        daemon.finishText()
        endedSessions.apply(
            .with {
                $0.stage = .stopped
                $0.sessionID = "call"
                $0.transcriptPath = "/tmp/call.txt"
                $0.entryID = 42
            })
        try await waitForViews { presenter.surface == .ready(hasNote: false) }
        presenter.expand()
    }

    private static let up = key("\u{F700}", [], code: 126)
    private static let down = key("\u{F701}", [], code: 125)
    private static let left = key("\u{F702}", [], code: 123)
    private static let right = key("\u{F703}", [], code: 124)
    private static let enter = key("\r", [], code: 36)
    private static let escape = key("\u{1B}", [], code: 53)
    private static let commandK = key("k", .command, code: 40)

    func testThePillIsNeverCutOffAsItsWordsChange() async throws {
        let (panel, presenter, window) = try panel()
        defer { withExtendedLifetime(panel) { status.hear(nil) } }

        status.hear(CallAlert(id: 1, appName: "Zoom"))
        try await waitForViews { presenter.surface != nil }
        let host = try XCTUnwrap(window.contentView?.subviews.last)
        let short = window.frame.width
        let right = window.frame.maxX

        status.hear(CallAlert(id: 2, appName: "An App With a Long Name"))
        try await waitForViews {
            host.layoutSubtreeIfNeeded()
            return window.frame.width > short
        }

        XCTAssertGreaterThanOrEqual(window.frame.width, host.fittingSize.width)
        XCTAssertEqual(window.frame.maxX, right, accuracy: 1, "it grows from its corner")
    }

    private func take(_ window: NSWindow, at grip: CGPoint) {
        desk.isMouseDown = true
        desk.grip = grip
        desk.pointer = CGPoint(x: window.frame.minX + grip.x, y: window.frame.maxY - grip.y)
    }

    private func pull(_ panel: CallPanel, by distance: CGSize) {
        desk.pointer.x = min(desk.pointer.x + distance.width, desk.screen.maxX - 1)
        desk.pointer.y += distance.height
        panel.drag.moved(desk.grip)
    }

    private func letGo(_ panel: CallPanel) {
        desk.isMouseDown = false
        panel.drag.ended()
    }

    private func drag(_ panel: CallPanel, in window: NSWindow, right distance: CGFloat, grip: CGFloat = 60) {
        take(window, at: CGPoint(x: GlassStyle.shadowBeside + grip, y: window.frame.height / 2))
        pull(panel, by: CGSize(width: distance, height: 0))
        letGo(panel)
    }

    /// How much of the pill is on the screen.
    private func shownWidth(of window: NSWindow) -> CGFloat {
        desk.screen.maxX - window.frame.minX - GlassStyle.shadowBeside
    }

    private func recordingPill() async throws -> (CallPanel, CallPresenter, NSWindow) {
        let (panel, presenter, window) = try panel()
        status.handle(.with { $0.stage = .started })
        flowChanges()
        try await waitForViews { presenter.surface != nil && window.frame.width < PaneLayout.call.size.width }
        return (panel, presenter, window)
    }

    func testAPillPushedPastTheEdgeTucksAwayAndComesOutUnderThePointer() async throws {
        let (panel, _, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        let whole = window.frame

        drag(panel, in: window, right: CallMetrics.margin - 4)
        XCTAssertGreaterThan(shownWidth(of: window), CallPanel.tuckedWidth, "it isn't past the edge")

        drag(panel, in: window, right: 300)
        await settled { shownWidth(of: window) == CallPanel.tuckedWidth }
        XCTAssertEqual(shownWidth(of: window), CallPanel.tuckedWidth)
        panel.follow(pointer: desk.pointer)
        XCTAssertEqual(shownWidth(of: window), CallPanel.tuckedWidth, "the hand that pushed it is still there")
        XCTAssertEqual(desk.saved?.right, CallMetrics.margin, "it comes out at the edge")

        desk.pointer = CGPoint(x: desk.screen.midX, y: desk.screen.midY)
        panel.follow(pointer: nil)
        desk.pointer = CGPoint(x: desk.screen.maxX - 1, y: window.frame.midY)
        panel.follow(pointer: desk.pointer)
        await settled { window.frame.origin == whole.origin }
        XCTAssertEqual(window.frame.minX, whole.minX, accuracy: 1)
        panel.follow(pointer: nil)
        try await waitForViews { desk.slideBack != nil }
        desk.fireSlideBack()
        try await waitForViews { desk.slideBack != nil }
        XCTAssertEqual(window.frame.minX, whole.minX, accuracy: 1, "the pointer rests at the edge beside it")

        desk.pointer = CGPoint(x: desk.screen.midX, y: desk.screen.midY)
        desk.fireSlideBack()
        await settled { shownWidth(of: window) == CallPanel.tuckedWidth }
        XCTAssertEqual(shownWidth(of: window), CallPanel.tuckedWidth)
    }

    func testAPillFollowsTheHandAndStaysWhereItIsDropped() async throws {
        let (panel, _, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        let start = window.frame
        take(window, at: CGPoint(x: GlassStyle.shadowBeside + 60, y: start.height / 2))
        pull(panel, by: CGSize(width: -300, height: -200))
        XCTAssertEqual(window.frame.minX, start.minX - 300, accuracy: 1)
        XCTAssertEqual(window.frame.minY, start.minY - 200, accuracy: 1)
        let held = window.frame
        flowChanges { $0.microphone = .failing }
        await settled { window.frame.width != held.width }
        XCTAssertEqual(window.frame.maxX, held.maxX, accuracy: 1, "its words change in the hand")
        pull(panel, by: CGSize(width: -50, height: 0))
        XCTAssertEqual(window.frame.maxX, held.maxX - 50, accuracy: 1)
        XCTAssertNil(desk.saved)

        letGo(panel)
        XCTAssertEqual(desk.saved?.right ?? 0, CallMetrics.margin + 350, accuracy: 1)
        XCTAssertEqual(window.frame.maxX, held.maxX - 50, accuracy: 1)
    }

    func testAPillDroppedJustPastTheEdgeTucksAwayAndComesOutAtTheFirstTouch() async throws {
        let (panel, _, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        drag(panel, in: window, right: CallMetrics.margin + 16, grip: 12)
        await settled { shownWidth(of: window) == CallPanel.tuckedWidth }
        XCTAssertEqual(shownWidth(of: window), CallPanel.tuckedWidth)
        desk.pointer.x = desk.screen.maxX - 1
        panel.follow(pointer: desk.pointer)
        XCTAssertGreaterThan(shownWidth(of: window), CallPanel.tuckedWidth)
    }

    func testAPillThatSlidesFromUnderTheHandStaysAway() async throws {
        let (panel, _, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        let whole = window.frame
        desk.canSlide = true
        drag(panel, in: window, right: CallMetrics.margin + 16, grip: 50)
        XCTAssertTrue(panel.isSliding)
        XCTAssertGreaterThan(shownWidth(of: window), CallPanel.tuckedWidth)
        panel.follow(pointer: desk.pointer)
        desk.finishSlides(in: window)
        XCTAssertEqual(shownWidth(of: window), CallPanel.tuckedWidth)
        desk.pointer.x = desk.screen.maxX - 1
        panel.follow(pointer: desk.pointer)
        desk.finishSlides(in: window)
        XCTAssertEqual(window.frame, whole)
    }

    private func waitForWiderSlide(in window: NSWindow, than width: CGFloat) async throws -> NSView {
        let host = try XCTUnwrap(window.contentView?.subviews.last)
        try await waitForViews {
            host.layoutSubtreeIfNeeded()
            guard let destination = desk.destination else { return false }
            return destination.width > width && abs(destination.width - host.fittingSize.width) < 1
        }
        return host
    }

    func testAPillTakenAsItSlidesIsWholeInTheHand() async throws {
        let (panel, _, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        drag(panel, in: window, right: 300)
        await settled { shownWidth(of: window) == CallPanel.tuckedWidth }
        let short = window.frame.width
        desk.canSlide = true
        flowChanges { $0.microphone = .failing }
        let host = try await waitForWiderSlide(in: window, than: short)
        let halfway = window.frame
        take(window, at: CGPoint(x: GlassStyle.shadowBeside + 20, y: window.frame.height / 2))
        pull(panel, by: CGSize(width: -200, height: 0))
        let held = window.frame
        XCTAssertEqual(held.maxX, halfway.maxX - 200, accuracy: 1)
        desk.finishSlides(in: window) { XCTAssertEqual(window.frame, held) }
        XCTAssertFalse(panel.isSliding)
        XCTAssertEqual(window.frame.maxX, held.maxX, accuracy: 1)
        XCTAssertEqual(window.frame.width, host.fittingSize.width, accuracy: 1)
        letGo(panel)
    }

    func testAPillDraggedBackOutStaysOut() async throws {
        let (panel, _, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        let width = window.frame.width - 2 * GlassStyle.shadowBeside
        drag(panel, in: window, right: 300)
        panel.follow(pointer: nil)
        panel.follow(pointer: desk.pointer)
        try await waitForViews { desk.slideBack != nil }
        drag(panel, in: window, right: -200)
        desk.pointer = CGPoint(x: desk.screen.midX, y: desk.screen.midY)
        panel.follow(pointer: nil)
        try await waitForViews { desk.slideBack == nil }
        XCTAssertGreaterThan(shownWidth(of: window), width)
    }

    func testThePageOpensInTheSearchBarsPlaceAndGoesToTheCorner() async throws {
        let (panel, presenter, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        let other = desk.screen.offsetBy(dx: -desk.screen.width, dy: 0)
        desk.otherScreen = other
        let middle = PaneLayout.palette.centered(in: desk.screen)
        let corner = CallPanelPlace().frame(of: PaneLayout.call.size, in: desk.screen)
        presenter.showLarge(status.session)
        XCTAssertEqual(window.frame, middle)
        XCTAssertEqual(keyed, 1)

        take(window, at: CGPoint(x: 300, y: 20))
        pull(panel, by: CGSize(width: -desk.screen.width - 80, height: -40))
        letGo(panel)
        let otherMiddle = PaneLayout.palette.centered(in: other)
        XCTAssertEqual(window.frame, otherMiddle.offsetBy(dx: -80, dy: -40))
        XCTAssertNil(desk.saved, "the pill keeps its own corner")

        desk.mainDisplay = 2
        desk.canSlide = true
        window.sendEvent(Self.commandK)
        XCTAssertEqual(panel.menu.actions.first { $0.kind == .resize }?.title, "Show in Corner")
        panel.menu.choose(.resize)
        XCTAssertEqual(desk.destination, corner)
        for (resizes, frame) in [(0, corner), (3, otherMiddle)] {
            for _ in 0..<resizes { presenter.resize() }
            desk.finishSlides(in: window)
            XCTAssertEqual(window.frame, frame, "the last choice wins")
            let shadow = try XCTUnwrap(shadow)
            XCTAssertEqual(shadow.alphaValue, 1)
            XCTAssertEqual(shadow.paneLayout.size, window.frame.size)
            XCTAssertEqual(shadow.frame.midX, window.frame.midX)
            XCTAssertEqual(shadow.frame.midY, window.frame.midY)
        }
        presenter.collapse()
        XCTAssertLessThan(window.frame.width, PaneLayout.call.size.width)
        XCTAssertEqual(window.frame.maxX - GlassStyle.shadowBeside, corner.maxX, accuracy: 1)
    }

    func testAPageTakenAsItShrinksStaysInTheHand() async throws {
        let (panel, presenter, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        presenter.showLarge(status.session)
        desk.canSlide = true
        presenter.resize()
        XCTAssertGreaterThan(window.frame.width, PaneLayout.call.size.width)
        take(window, at: CGPoint(x: 50, y: 20))
        pull(panel, by: CGSize(width: -10, height: 0))
        desk.finishSlides(in: window)
        XCTAssertEqual(window.frame.size, PaneLayout.call.size)
        XCTAssertTrue(window.frame.contains(desk.pointer))
        pull(panel, by: CGSize(width: -10, height: 0))
        XCTAssertTrue(window.frame.contains(desk.pointer))
        letGo(panel)

        presenter.resize()
        desk.finishSlides(in: window)
        presenter.resize()
        take(window, at: CGPoint(x: 50, y: 20))
        pull(panel, by: CGSize(width: -10, height: 0))
        letGo(panel)
        desk.finishSlides(in: window)
        XCTAssertEqual(window.frame.size, PaneLayout.call.size)
        XCTAssertTrue(window.frame.contains(desk.pointer), "it stays where it was let go")
    }

    func testAPageGivesWayAtOnceAlsoBeforeAriaKnowsWhatTheCallLeft() async throws {
        let (panel, presenter, window) = try panel()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        endedSessions.apply(.with { $0.stage = .started })
        try await openPage(of: presenter)
        presenter.stop()
        try await waitForViews { !status.isRunning }
        XCTAssertTrue(endedSessions.isAwaitingEnd)
        window.sendEvent(Self.commandK)
        XCTAssertEqual(panel.menu.actions.map(\.title), ["Show Large"])

        presenter.collapse()
        XCTAssertFalse(window.canBecomeKey)
        XCTAssertLessThan(window.frame.width, PaneLayout.call.size.width)
    }

    func testTheRestOfAClickThatChangedTheSizeLandsOnNothing() async throws {
        let (panel, presenter, _) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        presenter.showLarge(status.session)
        XCTAssertFalse(panel.takes(click: try click(.leftMouseDown, count: 1)))
        XCTAssertFalse(panel.takes(click: try click(.leftMouseDown, count: 2)), "it changes the size")
        presenter.resize()
        XCTAssertTrue(panel.takes(click: try click(.leftMouseDown, count: 3)))
        XCTAssertFalse(panel.takes(click: try click(.leftMouseDown, count: 1)), "a new click counts")
    }

    func testAMarkedLineIsAllThatCopyTakesUntilEscapeOrASecondClickClearsIt() async throws {
        var copied: [String] = []
        let (panel, presenter, window) = try panel {
            copied.append($0)
            return true
        }
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        try await openPage(of: presenter)
        func hear(_ text: String) {
            status.handle(
                .with {
                    $0.stage = .segmentTranscribed
                    $0.text = text
                    $0.paragraphJoin = .starts
                })
        }
        for text in ["One.", "Two."] { hear(text) }
        let copy = Self.key("c", .command)

        window.sendEvent(Self.up)
        hear("Three.")
        window.sendEvent(copy)
        XCTAssertEqual(copied.last, "[00:00:00] Two.", "the newest line then, which stays marked")
        window.sendEvent(Self.key("\u{F700}", .shift, code: 126))
        window.sendEvent(copy)
        XCTAssertEqual(copied.last, "[00:00:00] One.\n\n[00:00:00] Two.")

        window.sendEvent(Self.escape)
        XCTAssertTrue(presenter.isExpanded, "Escape only clears the marks")
        window.sendEvent(copy)
        XCTAssertEqual(copied.last, "[00:00:00] One.\n\n[00:00:00] Two.\n\n[00:00:00] Three.")

        let line = status.transcript.lines[1].id
        presenter.mark(line, extending: false)
        XCTAssertFalse(presenter.lineSelection.isResting)
        presenter.mark(line, extending: false)
        XCTAssertTrue(presenter.lineSelection.isResting)

        presenter.mark(status.transcript.lines[2].id, extending: false)
        status.handle(
            .with {
                $0.stage = .linesRevised
                $0.revisedLines = [.with { $0.text = "One." }, .with { $0.text = "Two." }]
            })
        window.sendEvent(copy)
        XCTAssertEqual(copied.last, "[00:00:00] One.\n\n[00:00:00] Two.", "the marked line is gone")

        presenter.mark(line, extending: false)
        presenter.collapse()
        presenter.expand()
        XCTAssertTrue(presenter.lineSelection.isResting, "a page opens with nothing marked")
        window.sendEvent(Self.escape)
        XCTAssertFalse(presenter.isExpanded)
    }

    func testAnOpenPageKeepsItsPositionWhenCollapsedAfterADrag() async throws {
        let (panel, presenter, window) = try panel()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        try await openPage(of: presenter)
        desk.otherScreen = desk.screen.offsetBy(dx: -desk.screen.width, dy: 0)
        let start = window.frame
        take(window, at: CGPoint(x: start.width / 2, y: PaneLayout.call.barHeight / 2))
        let dx = -desk.screen.width - 200
        pull(panel, by: CGSize(width: dx, height: -100))
        letGo(panel)
        XCTAssertEqual(window.frame.minX, start.minX + dx, accuracy: 1)
        XCTAssertEqual(window.frame.minY, start.minY - 100, accuracy: 1)
        XCTAssertEqual(desk.saved?.right ?? 0, CallMetrics.margin + 200, accuracy: 1)
        presenter.collapse()
        XCTAssertEqual(window.frame.maxX - GlassStyle.shadowBeside, start.maxX + dx, accuracy: 1)

        presenter.showLarge(status.session)
        desk.otherScreen = nil
        presenter.collapse()
        XCTAssertEqual(window.frame.maxX - GlassStyle.shadowBeside, start.maxX - 200, accuracy: 1)
    }

    private final class ClickTarget: NSView {
        override func mouseDown(with event: NSEvent) { XCTFail("The second press reached the new target") }
        override func mouseUp(with event: NSEvent) { XCTFail("The second release reached the new target") }
    }

    private func click(_ type: NSEvent.EventType, count: Int, in window: NSWindow? = nil) throws -> NSEvent {
        try XCTUnwrap(
            NSEvent.mouseEvent(
                with: type, location: CGPoint(x: 5, y: 5), modifierFlags: [], timestamp: 0,
                windowNumber: window?.windowNumber ?? 0, context: nil,
                eventNumber: 0, clickCount: count, pressure: 1))
    }

    func testThePillFiltersTheRestOfADoubleClickAfterStopping() async throws {
        endedSessions.afterCall = { .note }
        let (panel, presenter, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }

        XCTAssertFalse(panel.takes(click: try click(.leftMouseDown, count: 1)))
        presenter.stop()
        try await waitForViews { !status.isRunning }
        endedSessions.apply(
            .with {
                $0.stage = .stopped
                $0.sessionID = "call"
                $0.transcriptPath = "/tmp/call.txt"
                $0.entryID = 42
                $0.notePending = true
            })
        await settled { presenter.surface == .finishing }
        XCTAssertEqual(presenter.surface, .finishing)
        let content = try XCTUnwrap(window.contentView)
        content.addSubview(ClickTarget(frame: content.bounds))
        for type in [NSEvent.EventType.leftMouseDown, .leftMouseUp] {
            let event = try click(type, count: 2, in: window)
            guard panel.takes(click: event) else { return XCTFail("The pill didn’t filter \(type)") }
            window.sendEvent(event)
        }
        XCTAssertNotNil(endedSessions.last?.prompt)
        XCTAssertFalse(panel.takes(click: try click(.leftMouseDown, count: 1)), "a fresh click isn’t filtered")
    }

    func testAMoveByMacOSNeitherTucksThePillNorBringsItOut() async throws {
        let (panel, _, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        let whole = window.frame
        func pushedByMacOS() async throws {
            window.setFrameOrigin(CGPoint(x: window.frame.minX + whole.width / 2, y: window.frame.minY - 40))
            try await waitForViews { window.frame == whole }
        }
        try await pushedByMacOS()
        XCTAssertEqual(window.frame, whole, "nobody chose to hide it")
        XCTAssertNil(desk.saved)

        drag(panel, in: window, right: 300)
        await settled { shownWidth(of: window) == CallPanel.tuckedWidth }
        let (tucked, saved) = (window.frame, desk.saved)
        window.setFrameOrigin(whole.origin)
        try await waitForViews { window.frame == tucked }
        XCTAssertEqual(window.frame, tucked)
        XCTAssertEqual(desk.saved, saved)
    }

    func testExpandingWhileThePillSlidesOutKeepsTheWholePageInPlace() async throws {
        let (panel, presenter, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        drag(panel, in: window, right: 300)
        await settled { shownWidth(of: window) == CallPanel.tuckedWidth }
        panel.follow(pointer: nil)
        let saved = desk.saved

        desk.canSlide = true
        desk.pointer = CGPoint(x: desk.screen.maxX - 1, y: window.frame.midY)
        panel.follow(pointer: desk.pointer)
        XCTAssertTrue(panel.isSliding)
        XCTAssertGreaterThan(shownWidth(of: window), CallPanel.tuckedWidth)
        desk.isMouseDown = true
        presenter.expand()
        let page = window.frame
        desk.finishSlides(in: window) { XCTAssertEqual(window.frame, page) }
        XCTAssertEqual(window.frame.size, PaneLayout.call.size, "also while the button is still down")
        desk.isMouseDown = false
        XCTAssertFalse(panel.isSliding)
        XCTAssertEqual(window.frame, page)
        XCTAssertEqual(window.frame.maxX, desk.screen.maxX - CallMetrics.margin, accuracy: 1)
        XCTAssertEqual(desk.saved, saved)
    }

    func testAPillThatChangesAsItSlidesEndsWholeInItsPlace() async throws {
        let (panel, presenter, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        drag(panel, in: window, right: 300)
        await settled { shownWidth(of: window) == CallPanel.tuckedWidth }

        let short = window.frame.width
        desk.canSlide = true
        flowChanges {
            $0.question.id = 1
            $0.question.kind = .callOver
        }
        let host = try await waitForWiderSlide(in: window, than: short)
        desk.finishSlides(in: window)
        XCTAssertFalse(panel.isSliding)
        guard case .question? = presenter.surface else { return XCTFail("it asks") }
        XCTAssertEqual(window.frame.width, host.fittingSize.width, accuracy: 1)
        XCTAssertEqual(
            window.frame.maxX, desk.screen.maxX - CallMetrics.margin + GlassStyle.shadowBeside, accuracy: 1)
    }

    func testATuckedPillComesOutForWhatNeedsThePersonAndForTheNextCall() async throws {
        let (panel, presenter, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        func isTucked() -> Bool { shownWidth(of: window) == CallPanel.tuckedWidth }
        func push() async throws {
            drag(panel, in: window, right: 300)
            await settled { isTucked() }
            XCTAssertTrue(isTucked())
        }
        try await push()

        let short = window.frame.width
        let host = try XCTUnwrap(window.contentView?.subviews.last)
        flowChanges { $0.microphone = .failing }
        try await waitForViews {
            host.layoutSubtreeIfNeeded()
            return !isTucked() && window.frame.width > short && abs(window.frame.width - host.fittingSize.width) < 1
        }
        XCTAssertFalse(isTucked(), "Aria can't hear them")
        try await push()
        flowChanges { $0.microphone = .failing }
        presenter.update()
        XCTAssertTrue(isTucked(), "they have seen this one")

        flowChanges {
            $0.question.id = 1
            $0.question.kind = .callOver
        }
        await settled { !isTucked() }
        XCTAssertFalse(isTucked(), "it asks")
        guard case .question? = presenter.surface else { return XCTFail("it asks") }
        flowChanges()
        await settled { isTucked() }
        XCTAssertTrue(isTucked(), "the call goes on")

        status.handle(nil)
        status.handle(.with { $0.stage = .started })
        flowChanges { $0.sessionID = "next" }
        await settled { presenter.surface != nil && !isTucked() }
        XCTAssertFalse(isTucked(), "nobody forgets that Aria records the next call")
    }

    func testThePillStaysWholeWhereAnotherScreenGoesOnOrNothingRecords() async throws {
        desk.hasScreenBeside = true
        let (panel, _, window) = try await recordingPill()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        let width = window.frame.width
        drag(panel, in: window, right: 300)
        await settled { window.frame.maxX <= desk.screen.maxX + GlassStyle.shadowBeside }
        XCTAssertGreaterThan(shownWidth(of: window), CallPanel.tuckedWidth)

        desk.hasScreenBeside = false
        status.handle(nil)
        status.hear(CallAlert(id: 1, appName: "Zoom"))
        defer { status.hear(nil) }
        await settled { window.frame.width != width }
        drag(panel, in: window, right: 300)
        await settled { window.frame.maxX <= desk.screen.maxX + GlassStyle.shadowBeside }
        XCTAssertGreaterThan(shownWidth(of: window), CallPanel.tuckedWidth, "an offer waits for an answer")
    }

    func testOnlyTheOpenPageTakesTheKeys() async throws {
        var copied: [String] = []
        let (panel, presenter, window) = try panel {
            copied.append($0)
            return true
        }
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        XCTAssertFalse(window.canBecomeKey)

        try await openPage(of: presenter)
        status.handle(
            .with {
                $0.stage = .segmentTranscribed
                $0.text = "Morning."
            })
        XCTAssertTrue(window.canBecomeKey)
        XCTAssertEqual(keyed, 1)
        XCTAssertEqual(window.frame.size, PaneLayout.call.size)
        window.sendEvent(Self.key("c", .command))
        XCTAssertEqual(copied, ["[00:00:00] Morning."])
        XCTAssertEqual(presenter.copyNotice, .copied)

        presenter.collapse()
        XCTAssertFalse(window.canBecomeKey)
        XCTAssertNotNil(presenter.surface)
        window.sendEvent(Self.key("c", .command))
        XCTAssertEqual(copied.count, 1)
    }

    func testTheKeysLeaveARowThatCanNoLongerRun() async throws {
        let (panel, presenter, window) = try panel()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        try await openEndedPage(of: presenter)
        window.sendEvent(Self.commandK)
        XCTAssertEqual(panel.menu.selected, .runPrompt)

        daemon.read = .unavailable
        endedSessions.transcriptChanged(of: "call")
        try await waitForViews { panel.menu.selected == nil }
        XCTAssertNil(panel.menu.selected)
        window.sendEvent(Self.down)
        XCTAssertEqual(panel.menu.selected, .openInSearchBar)
    }

    func testTheMenuOpensOnlyWithSomethingInItAndTheSameKeyClosesIt() async throws {
        let (panel, presenter, window) = try panel()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        window.sendEvent(Self.commandK)
        try await openPage(of: presenter)
        window.sendEvent(Self.commandK)
        XCTAssertEqual(panel.menu.actions.map(\.title), ["Show Large"], "nothing says yet what runs")
        window.sendEvent(Self.commandK)
        XCTAssertFalse(panel.menu.isOpen)

        flowChanges()
        window.sendEvent(Self.commandK)
        XCTAssertEqual(
            panel.menu.actions.map(\.title),
            ["Pause", "Leave Out Your Microphone", "Show Large", "Delete What You Said So Far…"])
        XCTAssertEqual(panel.menu.selected, .pause)
        window.sendEvent(Self.key("k", .command, code: 40, isRepeat: true))
        XCTAssertTrue(panel.menu.isOpen, "the key that opened it is still down")
        window.sendEvent(Self.commandK)
        XCTAssertFalse(panel.menu.isOpen)
    }

    func testTheArrowsSkipWhatCantRunAndEscapeClosesOnlyTheMenu() async throws {
        let (panel, presenter, window) = try panel()
        try await openEndedPage(of: presenter)
        presenter.page.session?.run(.init(name: "Follow-Up", source: .stored(id: "p1")))
        window.sendEvent(Self.commandK)
        XCTAssertEqual(panel.menu.actions.map(\.isEnabled), [false, true, true, true], "one runs already")
        XCTAssertEqual(panel.menu.selected, .openInSearchBar)
        window.sendEvent(Self.up)
        XCTAssertEqual(panel.menu.selected, .openInSearchBar)
        window.sendEvent(Self.down)
        window.sendEvent(Self.down)
        window.sendEvent(Self.down)
        XCTAssertEqual(panel.menu.selected, .resize)

        window.sendEvent(Self.key("\r", [], code: 36, isRepeat: true))
        XCTAssertTrue(panel.menu.isOpen, "a held Return runs nothing")
        window.sendEvent(Self.escape)
        XCTAssertFalse(panel.menu.isOpen)
        window.sendEvent(Self.key("\u{1B}", [], code: 53, isRepeat: true))
        XCTAssertTrue(presenter.isExpanded)

        window.sendEvent(Self.commandK)
        window.resignKey()
        XCTAssertFalse(panel.menu.isOpen, "a click elsewhere closes it")
    }

    func testRunPromptListsThePromptsAndGoesBackOneListAtATime() async throws {
        let (panel, presenter, window) = try panel()
        try await openEndedPage(of: presenter)
        for goBack in [Self.escape, Self.left] {
            window.sendEvent(Self.commandK)
            XCTAssertEqual(panel.menu.selected, .runPrompt)
            window.sendEvent(Self.right)
            XCTAssertEqual(panel.menu.list, .prompts)
            XCTAssertEqual(panel.menu.actions.map(\.title), ["Note", "Follow-Up"])
            XCTAssertEqual(panel.menu.selected, .builtInNote)
            window.sendEvent(goBack)
            XCTAssertEqual(panel.menu.list, .actions)
            XCTAssertEqual(panel.menu.selected, .runPrompt)
            window.sendEvent(Self.escape)
            XCTAssertFalse(panel.menu.isOpen)
        }

        window.sendEvent(Self.commandK)
        window.sendEvent(Self.enter)
        window.sendEvent(Self.key("\r", [], code: 36, isRepeat: true))
        XCTAssertEqual(panel.menu.list, .prompts)
        window.sendEvent(Self.enter)
        XCTAssertFalse(panel.menu.isOpen)
        await settled { !daemon.runs.isEmpty }
        XCTAssertEqual(daemon.runs, [.init(entry: 42, source: .builtInNote)])
        XCTAssertTrue(presenter.isExpanded)
    }

    func testTheRowsFollowTheCallAndReturnNeverRunsAnotherOne() async throws {
        let (panel, presenter, window) = try panel()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        try await openPage(of: presenter)
        flowChanges()
        window.sendEvent(Self.commandK)
        window.sendEvent(Self.down)
        flowChanges { $0.paused = true }
        await settled { panel.menu.actions.first?.id == .goOn }
        XCTAssertEqual(panel.menu.selected, .leaveOutMicrophone, "it stays on the same action")

        window.sendEvent(Self.up)
        XCTAssertEqual(panel.menu.selected, .goOn)
        flowChanges()
        window.sendEvent(Self.enter)
        await settled { panel.menu.selected == nil }
        XCTAssertNil(panel.menu.selected, "Pause took the place of Continue")
        window.sendEvent(Self.enter)
        XCTAssertTrue(panel.menu.isOpen)
        XCTAssertEqual(status.requests, [])
        window.sendEvent(Self.down)
        XCTAssertEqual(panel.menu.selected, .pause)

        status.handle(nil)
        await settled { !panel.menu.isOpen }
        XCTAssertFalse(panel.menu.isOpen, "no action is left")
    }

    func testThePromptsGiveWayWhileOneRuns() async throws {
        let (panel, presenter, window) = try panel()
        try await openEndedPage(of: presenter)
        window.sendEvent(Self.commandK)
        window.sendEvent(Self.enter)
        presenter.page.session?.run(.init(name: "Follow-Up", source: .stored(id: "p1")))
        panel.menu.follow()
        XCTAssertEqual(panel.menu.list, .actions)
        XCTAssertNil(panel.menu.selected)
    }

    func testOnlyOneOfTheMenuTheQuestionAndANameTakesReturn() async throws {
        let (panel, presenter, window) = try panel()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        try await openPage(of: presenter)
        flowChanges()
        let reader = presenter.page.reader
        func isAlone(_ open: Bool...) { XCTAssertEqual(open.filter { $0 }.count, 1) }

        window.sendEvent(Self.commandK)
        reader.naming = .init(speaker: 1, line: 1, name: "Maya")
        isAlone(panel.menu.isOpen, presenter.pageQuestion != nil, reader.naming != nil)
        panel.menu.toggle()
        XCTAssertTrue(panel.menu.isOpen)
        isAlone(panel.menu.isOpen, presenter.pageQuestion != nil, reader.naming != nil)

        panel.menu.choose(.deleteYourWords)
        XCTAssertEqual(presenter.pageQuestion, .deleteYourWords)
        isAlone(panel.menu.isOpen, presenter.pageQuestion != nil, reader.naming != nil)
        window.sendEvent(Self.commandK)
        XCTAssertTrue(panel.menu.isOpen)
        isAlone(panel.menu.isOpen, presenter.pageQuestion != nil, reader.naming != nil)
        XCTAssertEqual(deletions.sessions, [])
    }

    func testAPointerAtRestSelectsNothingAndAPageKeyClosesTheMenu() async throws {
        var copied = 0
        let (panel, presenter, window) = try panel { _ in
            copied += 1
            return true
        }
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        try await openPage(of: presenter)
        flowChanges()
        status.handle(
            .with {
                $0.stage = .segmentTranscribed
                $0.sessionID = "call"
                $0.text = "Morning."
            })
        window.sendEvent(Self.commandK)
        panel.menu.hover(.leaveOutMicrophone)
        XCTAssertEqual(panel.menu.selected, .pause)
        panel.menu.followsPointer = true
        panel.menu.hover(.leaveOutMicrophone)
        XCTAssertEqual(panel.menu.selected, .leaveOutMicrophone)

        window.sendEvent(Self.key("c", .command, code: 8))
        XCTAssertFalse(panel.menu.isOpen)
        XCTAssertEqual(copied, 1)
    }

    func testANotesCodeAndSelectionCopyWithoutTheRestOfThePage() async throws {
        var copied: [String] = []
        let (panel, presenter, window) = try panel {
            copied.append($0)
            return true
        }
        defer { withExtendedLifetime(panel) {} }
        daemon.results = [
            PromptResult(id: 1, created: .now, promptName: "Note", text: "Ship it:\n\n```\njust ship\n```")
        ]
        try await openEndedPage(of: presenter)
        try await waitForViews {
            window.contentView?.layoutSubtreeIfNeeded()
            return window.contentView?.firstDescendant(CodeCardBar.self) != nil
        }

        let bar = try XCTUnwrap(window.contentView?.firstDescendant(CodeCardBar.self))
        try XCTUnwrap(bar.firstDescendant(NSButton.self)).performClick(nil)
        XCTAssertEqual(copied, ["just ship"])
        XCTAssertEqual(presenter.copyNotice, .copied)

        let note = try XCTUnwrap(window.contentView?.firstDescendant(MarkdownTextView.self))
        window.makeFirstResponder(note)
        XCTAssertFalse(window.hasSelection, "⌘C copies the page")
        note.setSelectedRange(NSRange(location: 0, length: 4))
        XCTAssertTrue(window.hasSelection, "⌘C copies the selection")
    }

    func testTheMenuFiltersTheRestOfADoubleClickWhenTheListChanges() async throws {
        let (panel, presenter, _) = try panel()
        try await openEndedPage(of: presenter)
        panel.menu.toggle()
        func takes(_ type: NSEvent.EventType, count: Int) throws -> Bool {
            panel.menu.takes(click: try click(type, count: count))
        }

        XCTAssertFalse(try takes(.leftMouseDown, count: 1))
        panel.menu.choose(.runPrompt)
        XCTAssertFalse(try takes(.leftMouseUp, count: 1))
        XCTAssertTrue(try takes(.leftMouseDown, count: 2))
        XCTAssertTrue(try takes(.leftMouseUp, count: 2))

        XCTAssertFalse(try takes(.leftMouseDown, count: 1), "a new click chooses")
        XCTAssertFalse(try takes(.leftMouseDown, count: 2), "the list stayed the same")
    }

    func testDiscardAnswersToEscapeAndReturn() async throws {
        let (panel, presenter, window) = try panel()
        defer { withExtendedLifetime(panel) {} }
        unsavedFolder.listed = [
            .init(name: "call.txt", path: URL(filePath: "/tmp/call.txt"), startedAt: .now, duration: 60)
        ]
        await unsaved.refresh()
        try await openPage(of: presenter)
        endedSessions.apply(
            .with {
                $0.stage = .stopped
                $0.sessionID = "call"
                $0.transcriptPath = "/tmp/call.txt"
            })
        status.handle(.with { $0.stage = .stopped })
        try await waitForViews { presenter.unsavedTranscript != nil }

        panel.menu.toggle()
        panel.menu.choose(.discardTranscript)
        XCTAssertEqual(presenter.pageQuestion, .discard)
        window.sendEvent(Self.key("\u{1B}", []))
        XCTAssertNil(presenter.pageQuestion)
        XCTAssertTrue(presenter.isExpanded, "Escape only answers the question")

        panel.menu.toggle()
        panel.menu.choose(.discardTranscript)
        window.sendEvent(Self.key("\r", []))
        await settled { unsavedFolder.listed.isEmpty }
        XCTAssertTrue(unsavedFolder.listed.isEmpty)
    }

    func testDeletingWhatYouSaidAsksFirstAndLeavesTheCallRunning() async throws {
        let (panel, presenter, window) = try panel()
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        try await openPage(of: presenter)
        flowChanges()
        func choose() {
            window.sendEvent(Self.commandK)
            window.sendEvent(Self.down)
            window.sendEvent(Self.down)
            window.sendEvent(Self.down)
            window.sendEvent(Self.enter)
        }

        choose()
        XCTAssertEqual(presenter.pageQuestion, .deleteYourWords)
        window.sendEvent(Self.key("\u{1B}", []))
        XCTAssertNil(presenter.pageQuestion)
        XCTAssertTrue(presenter.isExpanded, "Escape only answers the question")

        choose()
        window.sendEvent(Self.key("\r", [], isRepeat: true))
        XCTAssertEqual(presenter.pageQuestion, .deleteYourWords, "the Return that chose the menu item is still down")
        window.sendEvent(Self.key("\r", []))
        await settled { !deletions.sessions.isEmpty }
        XCTAssertEqual(deletions.sessions, ["call"])
        XCTAssertNil(presenter.pageQuestion)
        XCTAssertTrue(presenter.isExpanded && window.canBecomeKey && status.isRunning)

        choose()
        presenter.collapse()
        presenter.expand()
        XCTAssertNil(presenter.pageQuestion, "a closed page asks nothing")

        choose()
        presenter.page.reader.naming = .init(speaker: 1, line: 1, name: "Maya")
        XCTAssertNil(presenter.pageQuestion, "Return now belongs to the name")
        window.sendEvent(Self.key("\r", []))
        XCTAssertEqual(deletions.sessions.count, 1)
        presenter.ask(.deleteYourWords)
        XCTAssertNil(presenter.page.reader.naming, "one field or question at a time takes Return")
        XCTAssertEqual(presenter.pageQuestion, .deleteYourWords)
    }

    func testTheEditKeysReachTheFieldInFocus() async throws {
        var copied: [String] = []
        let (panel, presenter, window) = try panel {
            copied.append($0)
            return true
        }
        defer { withExtendedLifetime(panel) { status.handle(nil) } }
        try await openPage(of: presenter)
        let editor = EditSpy.focused(in: window)
        for key in ["a", "c", "x", "v"] { window.sendEvent(Self.key(key, .command)) }
        XCTAssertEqual(editor.edits, ["select all", "copy", "cut", "paste"])
        XCTAssertEqual(copied, [], "the selection goes first")
    }

    func testThePanelKeepsItsCornerAndStaysOnTheScreen() {
        let screen = CGRect(x: 0, y: 0, width: 1000, height: 800)
        let place = CallPanelPlace()
        let pill = place.frame(of: CGSize(width: 120, height: 30), in: screen)
        let page = place.frame(of: CGSize(width: 360, height: 460), in: screen)
        XCTAssertEqual(CGPoint(x: pill.maxX, y: pill.maxY), CGPoint(x: page.maxX, y: page.maxY))

        let low = CallPanelPlace(corner: CGPoint(x: 100, y: 60), in: screen)
        let moved = low.frame(of: CGSize(width: 360, height: 460), in: screen)
        XCTAssertTrue(screen.contains(moved), "\(moved)")
        let defaults = scratchDefaults()
        low.save(in: defaults)
        XCTAssertEqual(CallPanelPlace.saved(in: defaults), low)
    }
}
