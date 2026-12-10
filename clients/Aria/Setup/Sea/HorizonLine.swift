import Foundation

/// The far line of the resting sea. It lies still until something happens:
/// a mint glint runs out from the middle when something lands, a crest rolls
/// out when words arrive, and it sways while the person reads aloud.
enum HorizonLine {
    struct News: Equatable {
        enum Kind {
            case glint
            case crest
        }

        let kind: Kind
        let at: Date
    }

    /// How long news shows on the line before it lies still again.
    static let newsDuration = 3.0

    /// How far the line moves up at `x`, in points, and how much mint it
    /// takes there, 0 to 1.
    static func shape(
        atX x: Double, width: Double, seconds: Double, sway: Double, news: News?, now: Date
    ) -> (lift: Double, glow: Double) {
        var lift = sway * swayLift(atX: x, width: width, seconds: seconds)
        var glow = 0.0
        if let news {
            let age = now.timeIntervalSince(news.at)
            if age >= 0 && age < newsDuration {
                let fromMiddle = abs(x - width / 2)
                switch news.kind {
                case .glint:
                    let distance = fromMiddle - age * 260
                    glow = exp(-distance * distance / 2400) * exp(-age * 0.9)
                case .crest:
                    let distance = fromMiddle - age * 220
                    lift += 5 * exp(-distance * distance / 1600) * exp(-age * 1.2)
                }
            }
        }
        return (lift, glow)
    }

    /// Two slow waves under a bell, so the middle moves most.
    private static func swayLift(atX x: Double, width: Double, seconds: Double) -> Double {
        let fromMiddle = x - width / 2
        let bell = exp(-fromMiddle * fromMiddle / (2 * pow(width * 0.29, 2)))
        let breath = 0.6 + 0.4 * sin(seconds * 0.9) * sin(seconds * 0.37 + 1)
        return 7 * bell * breath * (0.7 * sin(x * 0.018 - seconds * 1.6) + 0.3 * sin(x * 0.007 + seconds * 0.6))
    }
}
