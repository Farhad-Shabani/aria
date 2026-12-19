import Foundation

/// The words streaming has heard but not typed, and where to draw them. It
/// empties once they land, the caret is lost, the press ends, or five seconds
/// pass without an update.
///
/// The text starts where the field types next. Its first `typedScalars` are
/// in the field already, so they draw clear: each letter solidifies as the
/// field takes it.
struct GhostState {
    static let expiry: TimeInterval = 5
    /// How long a typed letter takes to clear, while the field draws it.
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
    /// With Reduce Motion, letters change ink at once.
    var reducesMotion = false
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

    mutating func apply(_ snapshot: Aria_Daemon_V1_GhostSnapshot?, now: TimeInterval) {
        guard isEnabled, let snapshot, !snapshot.text.isEmpty, snapshot.hasPlacement else {
            clear()
            return
        }
        let nextText = Self.prefixWithinScalarLimit(snapshot.text)
        let scalars = Array(nextText.unicodeScalars)
        let typed = Self.snapToGraphemeBoundary(Int(snapshot.typedScalars), in: nextText)
        if reducesMotion {
            fades.removeAll()
        } else {
            fades.removeAll { now - $0.start >= $0.duration }
            let oldScalars = Array(text.unicodeScalars)
            let sameAnchor =
                placement == snapshot.placement
                && typed >= typedScalars
                && Array(oldScalars.prefix(typed)) == Array(scalars.prefix(typed))
            if !sameAnchor {
                // Indices no longer line up with earlier text at this anchor.
                fades.removeAll()
            }
            let newUntyped = Self.characters(fromScalarOffset: typed, in: nextText)
            let seen: Int
            if sameAnchor {
                let oldAfterTyped = Self.characters(fromScalarOffset: typed, in: text)
                seen = Self.seenScalars(old: oldAfterTyped, new: newUntyped, shift: 0)
                let kept = typed + seen
                fades = fades.compactMap { fade in
                    let lower = min(fade.scalars.lowerBound, kept)
                    let upper = min(fade.scalars.upperBound, kept)
                    guard lower < upper else { return nil }
                    return Fade(
                        scalars: lower..<upper,
                        from: fade.from,
                        to: fade.to,
                        start: fade.start,
                        duration: fade.duration
                    )
                }
                if typed > typedScalars {
                    for (subrange, currentInk) in constantInkSubranges(in: typedScalars..<typed, now: now)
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
                let oldUntyped = Self.characters(
                    fromScalarOffset: min(typedScalars, oldScalars.count), in: text)
                seen = Self.seenScalars(old: oldUntyped, new: newUntyped, shift: nil)
            }
            if typed + seen < scalars.count {
                fades.append(
                    Fade(
                        scalars: (typed + seen)..<scalars.count,
                        from: 0,
                        to: 1,
                        start: now,
                        duration: Self.appearDuration
                    ))
            }
        }
        text = nextText
        typedScalars = typed
        placement = snapshot.placement
        updatedAt = now
    }

    /// The ghost's text at `now`, split where its ink changes. Typed letters
    /// keep their place, drawn clear, so the rest lines up after the field's
    /// own text.
    func inkRuns(now: TimeInterval) -> [InkRun] {
        let scalars = Array(text.unicodeScalars)
        let activeFades = fades.filter { now - $0.start < $0.duration }
        // Ink is constant between these bounds: each fade covers whole spans.
        let bounds = Set(
            [0, typedScalars, scalars.count]
                + activeFades.flatMap { [$0.scalars.lowerBound, $0.scalars.upperBound] }
        )
        .filter { $0 <= scalars.count }
        .sorted()
        var runs: [(scalars: Range<Int>, ink: Double)] = []
        for (lower, upper) in zip(bounds, bounds.dropFirst()) {
            let ink = ink(at: lower, now: now)
            if let last = runs.last, last.ink == ink {
                runs[runs.count - 1].scalars = last.scalars.lowerBound..<upper
            } else {
                runs.append((lower..<upper, ink))
            }
        }
        return runs.map { InkRun(text: String(String.UnicodeScalarView(scalars[$0.scalars])), ink: $0.ink) }
    }

    /// Whether a letter's ink still changes after `now`.
    func isFading(now: TimeInterval) -> Bool {
        fades.contains { now - $0.start < $0.duration }
    }

    mutating func expire(now: TimeInterval) {
        guard let updatedAt, now - updatedAt >= Self.expiry else { return }
        clear()
    }

    mutating func clear() {
        text = ""
        typedScalars = 0
        placement = nil
        updatedAt = nil
        fades = []
    }

    private func ink(at index: Int, now: TimeInterval) -> Double {
        guard let fade = fades.last(where: { $0.scalars.contains(index) && now - $0.start < $0.duration }) else {
            return index < typedScalars ? 0 : 1
        }
        let progress = min(max((now - fade.start) / fade.duration, 0), 1)
        return fade.from + (fade.to - fade.from) * progress
    }

    private func constantInkSubranges(in range: Range<Int>, now: TimeInterval) -> [(Range<Int>, Double)] {
        let activeFades = fades.filter { now - $0.start < $0.duration }
        let bounds = Set(
            [range.lowerBound, range.upperBound]
                + activeFades.flatMap { [$0.scalars.lowerBound, $0.scalars.upperBound] }
        )
        .filter { $0 >= range.lowerBound && $0 <= range.upperBound }
        .sorted()
        return zip(bounds, bounds.dropFirst()).map { lower, upper in
            (lower..<upper, ink(at: lower, now: now))
        }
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
        var count = 0
        var result: [Character] = []
        for character in text {
            if count >= offset {
                result.append(character)
            }
            count += character.unicodeScalars.count
        }
        return result
    }

    /// How many scalars at the start of `new` the ghost showed already,
    /// matched by whole grapheme clusters so multi-scalar characters never
    /// split across ink runs.
    private static func seenScalars(
        old: [Character],
        new: [Character],
        shift: Int?
    ) -> Int {
        let shifts = shift.map { [$0] } ?? Array(0...min(old.count, maxShift))
        return shifts.map { shift in
            zip(old.dropFirst(shift), new)
                .prefix { $0 == $1 }
                .reduce(0) { $0 + $1.1.unicodeScalars.count }
        }.max() ?? 0
    }
}
