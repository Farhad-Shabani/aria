import SwiftUI

/// A QR code for an iPhone's camera, the logo at its center: a pairing
/// invite or the App Store link.
struct QRCodeImage: View, Equatable {
    /// The tile's side, quiet zone included, when a caller doesn't set one.
    /// Q correction packs more modules than L, so this keeps each module
    /// large enough to read.
    static let defaultSide: CGFloat = 192
    /// The quiet zone's share of the tile's side.
    private static let quietShare: CGFloat = 14 / 192

    let url: URL?
    let label: String
    let side: CGFloat

    init(url: URL?, label: String, side: CGFloat = Self.defaultSide) {
        self.url = url
        self.label = label
        self.side = side
    }

    init(invite: PairingInvite, side: CGFloat = Self.defaultSide) {
        self.init(url: invite.url, label: "Pairing code", side: side)
    }

    private var quietZone: CGFloat { (side * Self.quietShare).rounded() }
    private var codeSide: CGFloat { side - 2 * quietZone }

    var body: some View {
        if let code = url.flatMap({ PairingCode($0.absoluteString) }) {
            // White in dark mode too, so the phone's camera still reads it.
            ZStack {
                Canvas { context, _ in Self.draw(code, side: codeSide, in: &context) }
                HairlineMark(figure: MarkMotion.resting, lines: .small)
                    .frame(width: markSide)
            }
            .foregroundStyle(.black)
            .frame(width: codeSide, height: codeSide)
            .padding(quietZone)
            .background(.white, in: RoundedRectangle(cornerRadius: side / 16))
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(label)
        }
    }

    /// An even number of points, so the centred mark starts on a whole point
    /// and its hairlines land on whole pixels.
    private var markSide: CGFloat { (PairingCode.markShare * codeSide / 2).rounded() * 2 }

    private static func draw(_ code: PairingCode, side codeSide: CGFloat, in context: inout GraphicsContext) {
        let module = codeSide / Double(code.size)
        var dots = Path()
        for y in 0..<code.size {
            for x in 0..<code.size where code.isDot(x: x, y: y) {
                let cell = CGRect(x: Double(x) * module, y: Double(y) * module, width: module, height: module)
                dots.addRoundedRect(
                    in: cell.insetBy(dx: module * 0.04, dy: module * 0.04), cornerSize: corner(0.3, module))
            }
        }
        context.fill(dots, with: .foreground)
        var finders = Path()
        let side = Double(PairingCode.finderSide) * module
        for finder in code.finders {
            let outer = CGRect(x: Double(finder.x) * module, y: Double(finder.y) * module, width: side, height: side)
            finders.addRoundedRect(in: outer, cornerSize: corner(2.3, module))
            finders.addRoundedRect(in: outer.insetBy(dx: module, dy: module), cornerSize: corner(1.4, module))
            finders.addRoundedRect(in: outer.insetBy(dx: 2 * module, dy: 2 * module), cornerSize: corner(1, module))
        }
        context.fill(finders, with: .foreground, style: FillStyle(eoFill: true))
    }

    private static func corner(_ modules: Double, _ module: Double) -> CGSize {
        CGSize(width: modules * module, height: modules * module)
    }
}
