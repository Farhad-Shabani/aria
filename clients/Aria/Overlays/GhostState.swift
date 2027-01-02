import Foundation

/// Posted letters keep their space as they fade so the rest stay aligned.
/// The app may not show the posted letters yet.
struct GhostState {
    static let expiry: TimeInterval = 5
    static let solidifyDuration: TimeInterval = 0.08
    /// How long a new letter takes to reach full ghost ink.
    static let appearDuration: TimeInterval = 0.12
    /// The daemon sends a ghost's first 2048 Unicode scalars at most, so its
    /// start stays where its placement is.
    private static let daemonScalarLimit = 2048
    /// The most letters typed between two snapshots that a new one is
    /// matched against, so a long ghost stays cheap to update.
    private static let maxShift = 64

    private(set) var text = ""
    private(set) var typedScalars = 0
    private(set) var placement: Aria_Daemon_V1_Placement?
    private var recordingID: UInt64?
    private(set) var isNotes = false
    /// Which way the recording's first letter reads. A name in another script
    /// can open a later preview, but the paragraph keeps its direction.
    private var direction: Bool?
    /// The words decide when the field gives no side. On an empty line,
    /// only a caret near the right edge gives a side.
    var isRightToLeft: Bool {
        switch placement?.lineStart {
        case .left: false
        case .right: true
        default: direction ?? false
        }
    }
    private var spacing = Spacing()
    var tracking: CGFloat { spacing.tracking }
    var reducesMotion = false {
        didSet {
            if reducesMotion { fades.removeAll() }
        }
    }
    private var isEnabled = false
    private var updatedAt: TimeInterval?
    private var fades: [Fade] = []

    /// Letters next to each other that show the same ink, from 0 for clear
    /// to 1 for full.
    struct InkRun: Equatable {
        let text: String
        let ink: Double
    }

    private struct Fade {
        let scalars: Range<Int>
        let from: Double
        let to: Double
        let start: TimeInterval
        let duration: TimeInterval
    }

    func isVisible(now: TimeInterval) -> Bool {
        placement != nil && (typedScalars < text.unicodeScalars.count || isFading(now: now))
    }

    @discardableResult
    mutating func setEnabled(_ isEnabled: Bool) -> Bool {
        guard self.isEnabled != isEnabled else { return false }
        self.isEnabled = isEnabled
        clear()
        return true
    }

    mutating func apply(
        _ snapshot: Aria_Daemon_V1_GhostSnapshot?, now: TimeInterval,
        inNotes: @autoclosure () -> Bool = false, measuringWith advance: (String) -> CGFloat? = { _ in nil }
    ) {
        guard isEnabled, let snapshot, !snapshot.text.isEmpty, snapshot.hasPlacement else {
            clear()
            return
        }
        let nextText = Self.prefixWithinScalarLimit(snapshot.text)
        let typed = Self.snapToGraphemeBoundary(Int(snapshot.typedScalars), in: nextText)
        let keepsPlacement = placement == snapshot.placement && typed >= typedScalars
        if recordingID != snapshot.recordingID {
            spacing = Spacing()
            recordingID = snapshot.recordingID
            // Focus can change mid-fade before the daemon clears the preview.
            isNotes = inNotes()
            direction = nil
        } else if !keepsPlacement {
            updateSpacing(at: snapshot.placement, typed: typed, measuringWith: advance)
        }
        if !reducesMotion {
            updateFades(nextText: nextText, typed: typed, keepsPlacement: keepsPlacement, now: now)
        }
        direction = direction ?? Self.readsRightToLeft(nextText)
        text = nextText
        typedScalars = typed
        placement = snapshot.placement
        updatedAt = now
    }

    /// `nil` when nothing in `text` has a direction, as in "20".
    private static func readsRightToLeft(_ text: String) -> Bool? {
        for scalar in text.unicodeScalars {
            switch scalar.properties.generalCategory {
            case .uppercaseLetter, .lowercaseLetter, .titlecaseLetter, .modifierLetter, .otherLetter:
                switch scalar.value {
                case 0x0590...0x08FF, 0xFB1D...0xFDFF, 0xFE70...0xFEFF: return true
                default: return false
                }
            default: continue
            }
        }
        return nil
    }

    private mutating func updateSpacing(
        at next: Aria_Daemon_V1_Placement, typed: Int, measuringWith advance: (String) -> CGFloat?
    ) {
        // The daemon drops the typed prefix when it reads a fresh caret position.
        guard let previous = placement, typedScalars > 0, typed == 0,
            previous.hasField, next.hasField, previous.field == next.field,
            previous.fontName == next.fontName, previous.fontSize == next.fontSize,
            previous.caret.y == next.caret.y, previous.caret.height == next.caret.height,
            next.caret.x > previous.caret.x
        else {
            spacing = Spacing()
            return
        }
        let posted = String(text.unicodeScalars.prefix(typedScalars))
        guard !posted.contains(where: { $0.isNewline || $0 == "\t" }), let width = advance(posted) else {
            spacing = Spacing()
            return
        }
        let distance = next.caret.x - previous.caret.x
        spacing.observe(distance: distance, width: width, letters: posted.count)
    }

    private struct Spacing {
        private static let requiredSamples = 5
        private var samples = 0
        private var drift: CGFloat = 0
        private var letters = 0
        var tracking: CGFloat { samples == Self.requiredSamples ? drift / CGFloat(letters) : 0 }

        mutating func observe(distance: CGFloat, width: CGFloat, letters: Int) {
            let error = distance - width
            // Rounding both caret positions can shift the measured distance by a point.
            if samples == Self.requiredSamples {
                if abs(error - tracking * CGFloat(letters)) <= 1 { return }
                self = Spacing()
            }
            // Large jumps can mean a dropped snapshot rather than wider text.
            guard abs(error) > 0.5, abs(error) <= width * 0.15 else {
                self = Spacing()
                return
            }
            if samples > 0, error.sign != drift.sign { self = Spacing() }
            samples += 1
            drift += error
            self.letters += letters
        }
    }

    private mutating func updateFades(
        nextText: String,
        typed: Int,
        keepsPlacement: Bool,
        now: TimeInterval
    ) {
        fades.removeAll { now - $0.start >= $0.duration }
        let nextCount = nextText.unicodeScalars.count
        let sameAnchor =
            keepsPlacement
            && text.unicodeScalars.prefix(typed).elementsEqual(nextText.unicodeScalars.prefix(typed))
        let newUntyped = Self.characters(fromScalarOffset: typed, in: nextText)
        let seen: Int
        if sameAnchor {
            let oldAfterTyped = Self.characters(fromScalarOffset: typed, in: text)
            seen = Self.seenScalars(old: oldAfterTyped, new: newUntyped, anchored: true)
            let kept = typed + seen
            fades = fades.compactMap { fade in
                let clamped = fade.scalars.clamped(to: 0..<kept)
                guard !clamped.isEmpty else { return nil }
                return Fade(
                    scalars: clamped,
                    from: fade.from,
                    to: fade.to,
                    start: fade.start,
                    duration: fade.duration
                )
            }
            if typed > typedScalars {
                for (subrange, currentInk) in inkSpans(in: typedScalars..<typed, now: now)
                where currentInk > 0 {
                    fades.append(
                        Fade(
                            scalars: subrange,
                            from: currentInk,
                            to: 0,
                            start: now,
                            duration: Self.solidifyDuration
                        ))
                }
            }
        } else {
            // Indices no longer line up with earlier text at this anchor.
            fades.removeAll()
            let oldUntyped = Self.characters(fromScalarOffset: typedScalars, in: text)
            seen = Self.seenScalars(old: oldUntyped, new: newUntyped, anchored: false)
        }
        if typed + seen < nextCount {
            fades.append(
                Fade(
                    scalars: (typed + seen)..<nextCount,
                    from: 0,
                    to: 1,
                    start: now,
                    duration: Self.appearDuration
                ))
        }
    }

    /// The ghost's text at `now`, split where its ink changes. Typed letters
    /// keep their place, drawn clear, so the rest lines up after the field's
    /// own text.
    func inkRuns(now: TimeInterval) -> [InkRun] {
        let scalars = text.unicodeScalars
        let spans = inkSpans(in: 0..<scalars.count, now: now)
        var runs: [InkRun] = []
        runs.reserveCapacity(spans.count)
        var offset = 0
        var index = scalars.startIndex
        for (range, ink) in spans {
            let start = scalars.index(index, offsetBy: range.lowerBound - offset)
            let end = scalars.index(start, offsetBy: range.count)
            runs.append(InkRun(text: String(scalars[start..<end]), ink: ink))
            offset = range.upperBound
            index = end
        }
        return runs
    }

    func isFading(now: TimeInterval) -> Bool {
        fades.contains { now - $0.start < $0.duration }
    }

    func remainingExpiry(now: TimeInterval) -> TimeInterval? {
        guard let updatedAt else { return nil }
        return max(0, Self.expiry - (now - updatedAt))
    }

    mutating func expire(now: TimeInterval) {
        guard let updatedAt, now - updatedAt >= Self.expiry else { return }
        clear()
    }

    mutating func clear() {
        text = ""
        typedScalars = 0
        placement = nil
        recordingID = nil
        isNotes = false
        spacing = Spacing()
        updatedAt = nil
        fades = []
    }

    private func ink(at index: Int, in activeFades: [Fade], now: TimeInterval) -> Double {
        let target: Double = index < typedScalars ? 0 : 1
        guard let fade = activeFades.last(where: { $0.to == target && $0.scalars.contains(index) }) else {
            return target
        }
        let progress = min(max((now - fade.start) / fade.duration, 0), 1)
        return fade.from + (fade.to - fade.from) * progress
    }

    private func inkSpans(in range: Range<Int>, now: TimeInterval) -> [(Range<Int>, Double)] {
        let activeFades = fades.filter { now - $0.start < $0.duration }
        let bounds = Set(
            [range.lowerBound, typedScalars, range.upperBound]
                + activeFades.flatMap { [$0.scalars.lowerBound, $0.scalars.upperBound] }
        )
        .filter { $0 >= range.lowerBound && $0 <= range.upperBound }
        .sorted()
        var spans: [(Range<Int>, Double)] = []
        for (lower, upper) in zip(bounds, bounds.dropFirst()) {
            let value = ink(at: lower, in: activeFades, now: now)
            if let last = spans.last, last.1 == value {
                spans[spans.count - 1].0 = last.0.lowerBound..<upper
            } else {
                spans.append((lower..<upper, value))
            }
        }
        return spans
    }

    private static func prefixWithinScalarLimit(_ text: String) -> String {
        var count = 0
        var end = text.startIndex
        for index in text.indices {
            let next = text.index(after: index)
            let scalars = text[index..<next].unicodeScalars.count
            if count + scalars > daemonScalarLimit {
                break
            }
            count += scalars
            end = next
        }
        return String(text[..<end])
    }

    private static func snapToGraphemeBoundary(_ target: Int, in text: String) -> Int {
        var count = 0
        for character in text {
            let next = count + character.unicodeScalars.count
            if next > target {
                break
            }
            count = next
        }
        return count
    }

    private static func characters(fromScalarOffset offset: Int, in text: String) -> [Character] {
        let scalars = text.unicodeScalars
        guard let start = scalars.index(scalars.startIndex, offsetBy: offset, limitedBy: scalars.endIndex) else {
            return []
        }
        return Array(text[start...])
    }

    /// How many scalars at the start of `new` the ghost showed already,
    /// matched by whole grapheme clusters so multi-scalar characters never
    /// split across ink runs.
    private static func seenScalars(
        old: [Character],
        new: [Character],
        anchored: Bool
    ) -> Int {
        let maxShift = anchored ? 0 : min(old.count, Self.maxShift)
        return (0...maxShift).map { shift in
            zip(old.dropFirst(shift), new)
                .prefix { $0 == $1 }
                .reduce(0) { $0 + $1.1.unicodeScalars.count }
        }.max() ?? 0
    }
}
