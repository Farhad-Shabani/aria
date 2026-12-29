import AppKit
import Combine
import SwiftUI

/// The call pill, and the bar and page it opens into, in one panel. The panel never activates Aria.
/// The pill never takes the keys, so the call keeps them.
@MainActor
final class CallPanel {
    struct Links {
        var openInSearchBar: (_ entry: UInt64) -> Void
        var prompts: () -> [Aria_Daemon_V1_Prompt]
        var copy: (String) -> Bool
        var speakerFixes: AnyPublisher<UnlabeledSpeakersNote.Fix, Never>
        var openSpeakerSettings: () -> Void
        var openSettingsFile: () -> Void
    }

    /// Tests host the panel off-screen, where it never takes the keyboard.
    struct Effects {
        /// Without a window, the display in use.
        var display: @MainActor (NSWindow?) -> CGDirectDisplayID? = { ($0?.screen ?? .main)?.callDisplayID }
        var visibleFrame: @MainActor (CGDirectDisplayID) -> CGRect? = { NSScreen.callScreen($0)?.visibleFrame }
        /// `nil` where another screen goes on, since the pill would show there.
        var rightEdge: @MainActor (CGDirectDisplayID) -> CGFloat? = { NSScreen.callScreen($0)?.openRightEdge }
        var orderFront: @MainActor (NSWindow) -> Void = { $0.orderFrontRegardless() }
        var presentPage: @MainActor (NSWindow, PaneShadow) -> Void = { window, shadow in
            window.addChildWindow(shadow, ordered: .below)
            window.makeKey()
        }
        var isMouseDown: @MainActor () -> Bool = { NSEvent.pressedMouseButtons & 1 != 0 }
        var pointer: @MainActor () -> CGPoint = { NSEvent.mouseLocation }
        var sleep: @Sendable (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
        var save: @MainActor (CallPanelPlace) -> Void = { $0.save() }
        /// A slide ends only once the display is on.
        var canSlide: @MainActor () -> Bool = {
            NSScreen.isInSight && !NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
        }
        var slide: @MainActor (NSWindow, CGRect, TimeInterval, @escaping @MainActor () -> Void) -> Void = {
            window, frame, duration, done in
            NSAnimationContext.runAnimationGroup { context in
                context.duration = duration
                context.timingFunction = CAMediaTimingFunction(controlPoints: 0.25, 0.6, 0.3, 1)
                window.animator().setFrame(frame, display: true)
            } completionHandler: {
                // AppKit calls this on the main thread.
                MainActor.assumeIsolated { done() }
            }
        }
    }

    private enum Tuning {
        static let slide: TimeInterval = 0.18
        static let resize: TimeInterval = 0.3
        /// How close the pointer comes before the pill slides out.
        static let reach: CGFloat = 5
        static let slideBack = Duration.milliseconds(250)
    }

    /// Only the pill's glass, since a shared screen shows it. Its mark begins at
    /// `CallMetrics.markInset`.
    static let tuckedWidth: CGFloat = 7

    /// The person pushed the pill past the edge. It counts for this session, so nobody forgets that
    /// Aria records the next one.
    private struct Tuck {
        let sessionID: String?
        /// What the pill said then. Another warning brings it out.
        let warning: CallSurface.Warning?
    }

    let menu: CallMenu
    private let presenter: CallPresenter
    private let links: Links
    private let effects: Effects
    private let glass = GlassLookModel()
    private let window: CallWindow
    private let canvas = CallCanvas()
    private let panes = PanesView(layout: .call)
    private let host = CallHost(rootView: AnyView(EmptyView()))
    private let shadow = PaneShadow(layout: .call)
    private var place: CallPanelPlace
    private var largePlace: CallPanelPlace?
    private var shown: CallForm?
    private var cornerDisplay: CGDirectDisplayID?
    private var largeDisplay: CGDirectDisplayID?
    private var display: CGDirectDisplayID? {
        get { shown == .open(.large) ? largeDisplay : cornerDisplay }
        set {
            if shown == .open(.large) {
                largeDisplay = newValue
            } else {
                cornerDisplay = newValue
            }
        }
    }
    private var isPlacing = false
    private var runningSlides = 0
    private var laidOutEdge: CGFloat?
    /// Where the pointer holds the panel, from its top right corner, while it is dragged.
    private var grip: CGSize?
    private var tuck: Tuck?
    private var isPointedAt = false
    /// The pointer that pushed the pill away is still on it.
    private var isStillHeld = false
    private var slideBack: Task<Void, Never>?
    private var pillSize: CGSize?
    private var clickedForm: CallForm?
    private var changes: Set<AnyCancellable> = []

    init(
        presenter: CallPresenter, links: Links, place: CallPanelPlace = .saved(), effects: Effects = Effects()
    ) {
        self.presenter = presenter
        self.links = links
        menu = CallMenu(presenter: presenter, links: links)
        self.place = place
        self.effects = effects
        window = CallWindow()
        configure()
        presenter.draw = { [weak self] in self?.draw() }
        window.pressed = { [weak self] in self?.press($0) ?? false }
        window.resignedKey = { [menu] in menu.close() }
        window.clicked = { [weak self] in self?.takes(click: $0) ?? false }
        window.followsPointer = { [menu] in menu.followsPointer = $0 }
        canvas.pointed = { [weak self] in self?.follow(pointer: $0) }
    }

    private func draw() {
        let next = presenter.pageSize.map(CallForm.open) ?? (presenter.surface == nil ? nil : .pill)
        guard let next else { return hide() }
        // After this, the pill reports its size once SwiftUI draws a change.
        guard next != shown else {
            if tuckedEdge != laidOutEdge { slide() }
            return
        }
        forgetPointer()
        grip = nil
        largePlace = nil
        if shown == nil { cornerDisplay = effects.display(nil) }
        // The large view should match the search bar's screen even if the pill is elsewhere.
        largeDisplay = nil
        let wasOpen = shown.map { $0 != .pill } ?? false
        shown = next
        panes.isHidden = next == .pill
        guard case .open(let size) = next else {
            releaseKeys()
            host.rootView = root(for: next)
            layOut(next)
            window.alphaValue = 1
            effects.orderFront(window)
            removeShadow()
            return
        }
        window.takesKeys = true
        panes.paneLayout = size.layout
        shadow.paneLayout = size.layout
        host.rootView = root(for: next)
        layOut(next, isAnimated: wasOpen)
        guard !wasOpen else { return }
        showShadow()
        window.alphaValue = 1
        effects.orderFront(window)
        effects.presentPage(window, shadow)
        (size == .large ? PaneEntrance.settle : .unfold).play(on: [canvas, shadow.contentView])
    }

    private func showShadow() {
        shadow.follow(window.frame)
        shadow.alphaValue = 1
    }

    private func removeShadow() {
        window.removeChildWindow(shadow)
        shadow.orderOut(nil)
    }

    private func root(for form: CallForm) -> AnyView {
        switch form {
        case .pill:
            return AnyView(
                CallPillView(presenter: presenter, glass: glass, drag: drag)
                    .onGeometryChange(for: CGSize.self) {
                        $0.size
                    } action: { [weak self] size in
                        guard let self, shown == .pill else { return }
                        pillSize = size
                        layOut(.pill, content: size, isAnimated: isSliding)
                    }
                    // Without `minWidth`, the pill would grow from its middle.
                    .frame(minWidth: 0, maxWidth: .infinity, alignment: .trailing))
        case .open(let size):
            panes.ground = .current
            return AnyView(
                CallOpenView(
                    presenter: presenter, page: presenter.page, status: presenter.status, menu: menu, size: size,
                    speakerFixes: links.speakerFixes,
                    actions: .init(
                        ask: { [weak self] in self?.ask($0) }, copy: { [weak self] in self?.copy() },
                        copyCode: { [weak self] in self?.copy(text: $0) },
                        showSpeakerSettings: links.openSpeakerSettings,
                        openSettingsFile: { [presenter, links] in
                            presenter.uncoverWindows()
                            links.openSettingsFile()
                        }, drag: drag)
                )
                .paneGround(panes.ground)
                .environment(\.noticeStyle, AnyShapeStyle(PaneFailure())))
        }
    }

    private func visibleFrame() -> CGRect? {
        if let display, let frame = effects.visibleFrame(display) { return frame }
        guard let current = effects.display(nil) else { return nil }
        display = current
        return effects.visibleFrame(current)
    }

    private func layOut(_ next: CallForm, content: CGSize? = nil, isAnimated: Bool = false) {
        guard let visibleFrame = visibleFrame() else { return }
        let glassSize: CGSize
        var margins = NSEdgeInsetsZero
        switch next {
        case .open(let size): glassSize = size.layout.size
        case .pill:
            margins = NSEdgeInsets(
                top: GlassStyle.shadowAbove, left: GlassStyle.shadowBeside, bottom: GlassStyle.shadowBelow,
                right: GlassStyle.shadowBeside)
            let fitting = content ?? host.fittingSize
            glassSize = CGSize(
                width: fitting.width - margins.left - margins.right,
                height: fitting.height - margins.top - margins.bottom)
        }
        guard glassSize.width > 0, glassSize.height > 0 else { return }
        var glass = rest(next, of: glassSize, in: visibleFrame)
        // A drag decides where it is, so only its size changes.
        if let grip {
            let held = next == .pill ? Self.glass(in: window.frame) : window.frame
            // A drag can start mid-resize. Keep the same point on the bar under the pointer.
            let along = next == .pill ? grip.width : grip.width * (glassSize.width / held.width)
            self.grip?.width = along
            glass.origin = CGPoint(
                x: held.maxX + grip.width - along - glassSize.width, y: held.maxY - glassSize.height)
        } else {
            laidOutEdge = next == .pill ? tuckedEdge : nil
            if let laidOutEdge { glass.origin.x = laidOutEdge - Self.tuckedWidth }
        }
        let frame = NSRect(
            x: glass.minX - margins.left, y: glass.minY - margins.bottom,
            width: glass.width + margins.left + margins.right, height: glass.height + margins.top + margins.bottom)
        guard frame != window.frame else { return }
        guard isAnimated, grip == nil, effects.canSlide() else {
            if isSliding { stopSliding(at: frame) }
            isPlacing = true
            window.setFrame(frame, display: true)
            if next != .pill { showShadow() }
            isPlacing = false
            return
        }
        // The shadow has its own window and doesn't resize with the panel.
        if next != .pill { shadow.alphaValue = 0 }
        animate(to: frame, for: next == .pill ? Tuning.slide : Tuning.resize)
    }

    private func rest(_ form: CallForm, of size: CGSize, in screen: CGRect) -> CGRect {
        guard form == .open(.large) else { return place.frame(of: size, in: screen) }
        return largePlace?.frame(of: size, in: screen) ?? PaneLayout.palette.centered(in: screen)
    }

    /// A slide goes on to its own end, unless another one takes its place.
    private func stopSliding(at frame: CGRect) { animate(to: frame, for: 0) }

    private func animate(to frame: CGRect, for duration: TimeInterval) {
        runningSlides += 1
        effects.slide(window, frame, duration) { [weak self] in self?.slid() }
    }

    private func layOutAgain() {
        if let shown { layOut(shown, content: shown == .pill ? pillSize : nil) }
    }

    private func slide() {
        if shown == .pill { layOut(.pill, content: pillSize, isAnimated: true) }
    }

    private func slid() {
        runningSlides -= 1
        guard !isSliding else { return }
        layOutAgain()
        if let shown, shown != .pill { showShadow() }
        checkHand()
    }

    var isSliding: Bool { runningSlides > 0 }

    /// The edge the pill is tucked behind, or `nil` while it is out.
    private var tuckedEdge: CGFloat? {
        guard let cornerDisplay, let tuck, !isPointedAt, case .recording(let recording)? = presenter.surface,
            !recording.isStopping,
            recording.warning == nil || recording.warning == tuck.warning,
            presenter.status.flow?.sessionID == tuck.sessionID
        else { return nil }
        return effects.rightEdge(cornerDisplay)
    }

    private static func glass(in frame: CGRect) -> CGRect {
        CGRect(
            x: frame.minX + GlassStyle.shadowBeside, y: frame.minY + GlassStyle.shadowBelow,
            width: frame.width - 2 * GlassStyle.shadowBeside,
            height: frame.height - GlassStyle.shadowAbove - GlassStyle.shadowBelow)
    }

    private static func isNear(_ pointer: CGPoint, pillIn frame: CGRect) -> Bool {
        glass(in: frame).insetBy(dx: -Tuning.reach, dy: -Tuning.reach).contains(pointer)
    }

    /// The panel moves itself, since a drag that macOS runs doesn't say when it ends.
    var drag: CallDrag {
        CallDrag(moved: { [weak self] in self?.follow(dragFrom: $0) }, ended: { [weak self] in self?.dropped() })
    }

    /// `start` is where the press was in the window, from its top left corner.
    private func follow(dragFrom start: CGPoint) {
        guard shown != nil else { return }
        let size = window.frame.size
        if grip == nil, isSliding { stopSliding(at: window.frame) }
        let grip = grip ?? CGSize(width: start.x - size.width, height: -start.y)
        self.grip = grip
        let pointer = effects.pointer()
        isPlacing = true
        window.setFrameOrigin(
            CGPoint(x: pointer.x - grip.width - size.width, y: pointer.y - grip.height - size.height))
        isPlacing = false
    }

    private func dropped() {
        guard grip != nil else { return }
        // Clearing the grip first would snap the panel back to its previous position.
        if isSliding, shown != .pill { layOutAgain() }
        grip = nil
        guard let shown, let display = effects.display(window), let visibleFrame = effects.visibleFrame(display) else {
            return
        }
        self.display = display
        let panel = shown == .pill ? Self.glass(in: window.frame) : window.frame
        let dropped = CallPanelPlace(corner: CGPoint(x: panel.maxX, y: panel.maxY), in: visibleFrame)
        guard shown != .open(.large) else {
            largePlace = dropped
            return
        }
        place = dropped
        guard shown == .pill else { return effects.save(place) }
        forgetPointer()
        tuck = nil
        // The pointer stops at the edge, so a pill held near its right end hardly goes past it.
        if case .recording(let recording)? = presenter.surface, let edge = effects.rightEdge(display),
            panel.maxX > edge
        {
            tuck = Tuck(sessionID: presenter.status.flow?.sessionID, warning: recording.warning)
            isStillHeld = true
            place.right = CallMetrics.margin
        }
        effects.save(place)
        slide()
        if !isSliding { checkHand() }
    }

    /// The pill can slide out from under a hand that never moved.
    private func checkHand() {
        if isStillHeld { isStillHeld = Self.isNear(effects.pointer(), pillIn: window.frame) }
    }

    /// `nil` once the pointer left the window.
    func follow(pointer: CGPoint?) {
        guard shown == .pill, tuck != nil, grip == nil, !effects.isMouseDown() else { return }
        guard let pointer, Self.isNear(pointer, pillIn: window.frame) else {
            isStillHeld = false
            return
        }
        guard !isStillHeld, !isPointedAt else { return }
        isPointedAt = true
        slide()
        slideBack = Task { [weak self, effects] in
            repeat { try? await effects.sleep(Tuning.slideBack) } while !Task.isCancelled && self?.isPointerNear == true
            guard !Task.isCancelled, let self else { return }
            isPointedAt = false
            slide()
        }
    }

    /// Up to the edge, where the pointer that brought the pill out rests beside it.
    private var isPointerNear: Bool {
        var area = window.frame
        if let cornerDisplay, let edge = effects.rightEdge(cornerDisplay) {
            area.size.width = max(area.width, edge + 1 - area.minX)
        }
        return grip != nil || area.contains(effects.pointer())
    }

    private func forgetPointer() {
        slideBack?.cancel()
        slideBack = nil
        isPointedAt = false
        isStillHeld = false
    }

    private func hide() {
        guard shown != nil else { return }
        shown = nil
        tuck = nil
        grip = nil
        forgetPointer()
        releaseKeys()
        removeShadow()
        NSAnimationContext.runAnimationGroup { context in
            context.duration = 0.2
            window.animator().alphaValue = 0
        } completionHandler: { [weak self] in
            // AppKit calls this on the main thread.
            MainActor.assumeIsolated {
                guard let self, self.shown == nil else { return }
                self.window.orderOut(nil)
                // An animated mark keeps its timeline running in a hidden window.
                self.host.rootView = AnyView(EmptyView())
            }
        }
    }

    /// AppKit leaves the keys with a window until it goes away, so typing would miss the call.
    private func releaseKeys() {
        window.takesKeys = false
        guard window.isKeyWindow else { return }
        window.orderOut(nil)
        effects.orderFront(window)
    }

    private func configure() {
        canvas.wantsLayer = true
        canvas.frame = window.contentLayoutRect
        host.sizingOptions = [.intrinsicContentSize]
        panes.isHidden = true
        for view in [panes, host] {
            view.frame = canvas.bounds
            view.autoresizingMask = [.width, .height]
            canvas.addSubview(view)
        }
        window.contentView = canvas
        shadow.level = window.level
        shadow.collectionBehavior = window.collectionBehavior.union(.ignoresCycle)
        // Without a hop, since `isPlacing` holds only while the frame is set.
        NotificationCenter.default.publisher(for: NSWindow.didMoveNotification, object: window)
            .sink { [weak self] _ in self?.moved() }
            .store(in: &changes)
        NotificationCenter.default.publisher(for: NSApplication.didChangeScreenParametersNotification)
            .receive(on: DispatchQueue.main)
            .sink { [weak self] _ in self?.layOutAgain() }
            .store(in: &changes)
        NSWorkspace.shared.notificationCenter
            .publisher(for: NSWorkspace.accessibilityDisplayOptionsDidChangeNotification)
            .receive(on: DispatchQueue.main)
            .sink { [weak self] _ in
                guard let self, let shown else { return }
                host.rootView = root(for: shown)
            }
            .store(in: &changes)
    }

    private func moved() {
        // macOS moves windows too, as when a display goes away.
        guard shown != nil, !isPlacing, !isSliding, grip == nil else { return }
        display = effects.display(window)
        layOutAgain()
    }

    /// A second click can hit a button that appeared under the pointer after the first click.
    func takes(click event: NSEvent) -> Bool {
        if event.type == .leftMouseDown, event.clickCount <= 1 { clickedForm = shown }
        let isLeftOver = clickedForm.map { $0 == .pill || $0 != shown } ?? false
        return event.clickCount > 1 && isLeftOver || menu.takes(click: event)
    }

    private func press(_ event: NSEvent) -> Bool {
        guard let shown, shown != .pill else { return false }
        // Held down, the key that opened or chose something would go on to answer what comes next.
        if event.isARepeat, presenter.page.reader.naming == nil,
            PanelKey.submits(event) || PanelKey.escape.matches(event) || PanelKey.actions.matches(event)
        {
            return true
        }
        if menu.isOpen, menu.takes(key: event) { return true }
        if presenter.pageQuestion != nil {
            if PanelKey.escape.matches(event) {
                presenter.dropPageQuestion()
                return true
            }
            if PanelKey.submits(event) {
                presenter.acceptPageQuestion()
                return true
            }
        }
        let page = presenter.page
        if page.reader.naming != nil {
            guard PanelKey.escape.matches(event) else { return false }
            return page.reader.cancelNaming()
        }
        if page.showsLiveLines, marks(event) { return true }
        if PanelKey.escape.matches(event) {
            if !presenter.unmark() { presenter.collapse() }
        } else if PanelKey.copy.matches(event), !window.hasSelection {
            copy()
        } else if PanelKey.actions.matches(event) {
            menu.toggle()
        } else if PanelKey.nextSection.matches(event) {
            page.step(by: 1)
        } else if PanelKey.previousSection.matches(event) {
            page.step(by: -1)
        } else if PanelKey.stop.matches(event), presenter.status.isRunning {
            presenter.stop()
        } else if PanelKey.submits(event), let entry = page.session?.entry {
            ask(entry.id)
        } else {
            return false
        }
        return true
    }

    private func marks(_ event: NSEvent) -> Bool {
        if let step = PanelKey.step(for: event) ?? PanelKey.arrowStep(for: event) {
            presenter.moveMark(by: step, extending: false)
        } else if let step = PanelKey.extendStep(for: event) {
            presenter.moveMark(by: step, extending: true)
        } else {
            return false
        }
        return true
    }

    private func ask(_ entry: UInt64) {
        presenter.collapse()
        links.openInSearchBar(entry)
    }

    private func copy() { copy(text: presenter.text) }

    private func copy(text: String) {
        guard !text.isEmpty else { return }
        presenter.note(links.copy(text) ? .copied : .failed)
    }
}

extension NSScreen {
    fileprivate var callDisplayID: CGDirectDisplayID? {
        if #available(macOS 26, *) { return cgDirectDisplayID }
        return deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? CGDirectDisplayID
    }

    fileprivate static func callScreen(_ display: CGDirectDisplayID) -> NSScreen? {
        screens.first { $0.callDisplayID == display }
    }

    /// Where the screen ends on the right, or `nil` where another one goes on.
    fileprivate var openRightEdge: CGFloat? {
        let hasScreenBeside = NSScreen.screens.contains {
            abs($0.frame.minX - frame.maxX) < 1 && $0.frame.minY < frame.maxY && $0.frame.maxY > frame.minY
        }
        return hasScreenBeside ? nil : frame.maxX
    }
}

/// A click still reaches what is under it.
struct CallDrag {
    let moved: (_ start: CGPoint) -> Void
    let ended: () -> Void

    @MainActor var gesture: some Gesture {
        DragGesture(minimumDistance: 3, coordinateSpace: .global)
            .onChanged { moved($0.startLocation) }
            .onEnded { _ in ended() }
    }
}

/// How far the panel's top right corner is from the screen's.
struct CallPanelPlace: Equatable {
    private static let key = "callPanelPlace"

    var right = CallMetrics.margin
    var top = CallMetrics.margin

    init() {}

    init(corner: CGPoint, in screen: CGRect) {
        right = screen.maxX - corner.x
        top = screen.maxY - corner.y
    }

    func frame(of size: CGSize, in screen: CGRect) -> CGRect {
        let x = min(max(screen.maxX - right - size.width, screen.minX), screen.maxX - size.width)
        let y = min(max(screen.maxY - top - size.height, screen.minY), screen.maxY - size.height)
        return CGRect(origin: CGPoint(x: x, y: y), size: size)
    }

    static func saved(in defaults: UserDefaults = .standard) -> Self {
        var place = CallPanelPlace()
        guard let saved = defaults.array(forKey: key) as? [Double], saved.count == 2 else { return place }
        (place.right, place.top) = (saved[0], saved[1])
        return place
    }

    func save(in defaults: UserDefaults = .standard) { defaults.set([Double(right), Double(top)], forKey: Self.key) }
}

private final class CallWindow: NSPanel {
    var takesKeys = false
    var pressed: (NSEvent) -> Bool = { _ in false }
    var clicked: (NSEvent) -> Bool = { _ in false }
    var resignedKey: () -> Void = {}
    /// `true` on a pointer move and `false` on a key, before the views see the event.
    var followsPointer: (Bool) -> Void = { _ in }

    init() {
        super.init(
            contentRect: NSRect(origin: .zero, size: PaneLayout.call.size),
            styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
        isOpaque = false
        backgroundColor = .clear
        hasShadow = false
        level = .statusBar
        hidesOnDeactivate = false
        isMovable = true
        acceptsMouseMovedEvents = true
        collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary]
        isReleasedWhenClosed = false
        animationBehavior = .none
    }

    override var canBecomeKey: Bool { takesKeys }

    override func resignKey() {
        super.resignKey()
        resignedKey()
    }

    override func sendEvent(_ event: NSEvent) {
        switch event.type {
        case .mouseMoved: followsPointer(true)
        case .keyDown: followsPointer(false)
        case .leftMouseDown, .leftMouseDragged, .leftMouseUp: if clicked(event) { return }
        default: break
        }
        if event.type == .keyDown, !isComposing, pressed(event) || takesEditKey(event) { return }
        super.sendEvent(event)
    }
}

/// Tells where the pointer is over the panel, on the screen.
private final class CallCanvas: NSView {
    var pointed: (CGPoint?) -> Void = { _ in }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        guard trackingAreas.isEmpty else { return }
        addTrackingArea(
            NSTrackingArea(
                rect: .zero, options: [.mouseEnteredAndExited, .mouseMoved, .activeAlways, .inVisibleRect], owner: self)
        )
    }

    override func mouseEntered(with event: NSEvent) { pointed(NSEvent.mouseLocation) }
    override func mouseMoved(with event: NSEvent) { pointed(NSEvent.mouseLocation) }
    override func mouseExited(with event: NSEvent) { pointed(nil) }
}

private final class CallHost: NSHostingView<AnyView> {
    /// Without this, a click on a panel that isn't key only makes it key.
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
}
