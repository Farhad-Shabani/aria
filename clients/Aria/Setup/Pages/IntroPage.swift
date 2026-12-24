import SwiftUI

/// The mark, the name and the tagline come in one after another, rest, and
/// leave together. Plays once, then calls `moveOn` by itself.
struct IntroPage: View {
    let moveOn: () -> Void

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var shown = Shown.nothing

    private enum Shown: Int, Comparable {
        case nothing
        case mark
        case name
        case tagline

        static func < (lhs: Self, rhs: Self) -> Bool { lhs.rawValue < rhs.rawValue }
    }

    private static let markSide: CGFloat = 144
    /// The brand lockup's ratio of name to mark.
    private static let wordmarkWidth = markSide * 0.8
    /// The name sits close under the mark, as one lockup. The tagline stands
    /// further off.
    private static let nameGap: CGFloat = 12
    private static let taglineGap: CGFloat = 22
    private static let tagline = "Your Voice. In Command."
    /// How far below the middle of the page the lockup sits, toward the horizon.
    private static let drop: CGFloat = 15
    /// Each part, and how long after the one before it arrives.
    private static let cues: [(Shown, Duration)] = [
        (.mark, .seconds(0.4)), (.name, .seconds(0.7)), (.tagline, .seconds(0.5)),
    ]
    private static let arrival = Animation.easeOut(duration: 0.9)
    /// How long the finished intro rests, so the tagline is read.
    private static let hold = Duration.seconds(1.4)
    private static let departure = Animation.easeIn(duration: 0.45)
    /// Shorter than the departure, which the page's own fade finishes.
    private static let nextAfter = Duration.seconds(0.3)

    var body: some View {
        VStack(spacing: 0) {
            HairlineMark(figure: MarkMotion.resting, lines: .small)
                .foregroundStyle(BrandColor.ink.color)
                .frame(width: Self.markSide, height: Self.markSide)
                .arriving(shown >= .mark)
            Wordmark()
                .stroke(BrandColor.ink, lineWidth: Wordmark.lineWidth * Self.wordmarkWidth / Wordmark.bounds.width)
                .aspectRatio(Wordmark.bounds.width / Wordmark.bounds.height, contentMode: .fit)
                .frame(width: Self.wordmarkWidth)
                .arriving(shown >= .name)
                .padding(.top, Self.nameGap)
            Text(Self.tagline)
                .font(.title3)
                .foregroundStyle(BrandColor.ink.color.opacity(0.82))
                .arriving(shown >= .tagline)
                .padding(.top, Self.taglineGap)
        }
        .padding(.top, Self.drop * 2)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(SetupState.Step.intro.title). \(Self.tagline)")
        .accessibilityAddTraits(.isHeader)
        .frame(maxWidth: .infinity)
        .task { await play() }
    }

    private func play() async {
        do {
            if reduceMotion {
                shown = .tagline
            } else {
                for (part, wait) in Self.cues {
                    try await Task.sleep(for: wait)
                    withAnimation(Self.arrival) { shown = part }
                }
            }
            try await Task.sleep(for: Self.hold)
            if !reduceMotion {
                withAnimation(Self.departure) { shown = .nothing }
                try await Task.sleep(for: Self.nextAfter)
            }
        } catch {
            return
        }
        moveOn()
    }
}

extension View {
    fileprivate func arriving(_ isShown: Bool) -> some View {
        opacity(isShown ? 1 : 0).offset(y: isShown ? 0 : 4)
    }
}
