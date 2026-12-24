import SwiftUI

/// The Aria key in its place on the keyboard, among neighbors that fade with
/// distance, so the person finds it without reading a key name. Its name
/// sits underneath for anyone who reads it anyway. A shortcut presses both
/// keys at once and opens Aria above them, so cause and effect read together.
struct AriaKeySpot: View {
    private static let nameGap: CGFloat = 8

    let key: AriaKey
    /// The key held with the Aria key, lit beside it.
    var combo: ShortcutCombo?
    /// Off while the key can't work yet, so the drawing doesn't show a press
    /// that would do nothing.
    var showsPress = true
    /// One key width. The drawing is laid out in key widths, so it grows with the text size.
    @ScaledMetric(relativeTo: .body) private var unit: CGFloat = 44
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var isPressed = false
    @State private var isShowingAria = false

    var body: some View {
        let caps = Cap.layout(for: key, combo: combo)
        let bounds = Cap.bounds(of: caps)
        // The lit keys sit on the center line, so the name below lines up with them.
        let litMidX = Cap.bounds(of: caps.filter { $0.isLit(for: combo) }).midX
        let halfWidth = max(litMidX - bounds.minX, bounds.maxX - litMidX)
        VStack(spacing: Self.nameGap) {
            keys(caps, litMidX: litMidX, bounds: bounds)
                .frame(width: unit * halfWidth * 2, height: unit * bounds.height)
            Text(name)
                .setupNote()
        }
        .frame(maxWidth: .infinity)
        .accessibilityElement()
        .accessibilityLabel(combo == nil ? "Aria key, \(name)" : "Shortcut, \(name)")
        // Turning on Reduce Motion stops a press already under way.
        .task(id: PressCue(combo: combo, isStill: reduceMotion || !showsPress)) { await showPress() }
    }

    private func keys(_ caps: [Cap], litMidX: CGFloat, bounds: CGRect) -> some View {
        let litTop = Cap.bounds(of: caps.filter { $0.isLit(for: combo) }).minY
        return ZStack {
            ForEach(caps) { cap in
                let isLit = cap.isLit(for: combo)
                KeyCap(cap: cap, isLit: isLit, isDown: isPressed && isLit, unit: unit)
                    .frame(width: unit * cap.width, height: unit * cap.height)
                    // With Aria open, the neighbors step back so the lit keys and the window read alone.
                    .opacity(isLit ? 1 : cap.opacity * (isShowingAria ? 0.3 : 1))
                    .offset(
                        x: unit * (cap.x + cap.width / 2 - litMidX),
                        y: unit * (cap.y + cap.height / 2 - bounds.midY))
            }
            if isShowingAria {
                OpenedAria(unit: unit * OpenedAria.scale)
                    .offset(y: unit * (litTop - OpenedAria.rise - bounds.midY))
                    .transition(
                        .asymmetric(
                            insertion: .scale(scale: 0.94, anchor: .bottom).combined(with: .opacity)
                                .combined(with: .offset(y: unit * 0.1)),
                            removal: .opacity))
            }
        }
    }

    private var name: String {
        combo.map(key.gesture(for:)) ?? key.title
    }

    /// A still drawing doesn't show the gesture: the Aria key taps alone, or
    /// both keys go down together and Aria opens, a few times over. Under
    /// Reduce Motion a shortcut shows Aria already open.
    private func showPress() async {
        guard !reduceMotion else {
            isShowingAria = combo != nil
            return
        }
        guard showsPress else { return }
        isShowingAria = false
        for _ in 0..<Press.runs {
            do {
                try await Task.sleep(for: Press.rest)
                guard combo != nil else {
                    withAnimation(Press.sink) { isPressed = true }
                    try await Task.sleep(for: Press.tap)
                    withAnimation(Press.lift) { isPressed = false }
                    continue
                }
                withAnimation(Press.sink) { isPressed = true }
                try await Task.sleep(for: Press.answer)
                withAnimation(Press.open) { isShowingAria = true }
                try await Task.sleep(for: Press.hold)
                withAnimation(Press.lift) { isPressed = false }
                try await Task.sleep(for: Press.shown)
                withAnimation(Press.lift) { isShowingAria = false }
            } catch {
                isPressed = false
                isShowingAria = false
                return
            }
        }
    }
}

private struct PressCue: Equatable {
    let combo: ShortcutCombo?
    let isStill: Bool
}

private enum Press {
    /// Enough to show the gesture, then the drawing rests.
    static let runs = 3
    /// Before each press, so one press reads apart from the next.
    static let rest = Duration.milliseconds(1_400)
    /// How soon Aria opens after both keys go down.
    static let answer = Duration.milliseconds(150)
    static let hold = Duration.milliseconds(700)
    /// How long Aria stays open after the keys lift.
    static let shown = Duration.milliseconds(1_100)
    static let tap = Duration.milliseconds(450)
    /// Springs without bounce settle like a real key, with no snap.
    static let sink = Animation.smooth(duration: 0.35)
    static let lift = Animation.smooth(duration: 0.55)
    static let open = Animation.smooth(duration: 0.4)
    /// A held key sinks a little and takes a little more of the tint.
    static let heldScale: CGFloat = 0.96
    static let heldOpacity = 0.28
}

private struct Cap: Identifiable {
    enum Face {
        /// A modifier: its symbol above its name.
        case modifier(symbol: String, name: String)
        /// A character key: its shifted mark over its plain one.
        case marks(String, String)
        case arrow(symbol: String)
        /// A key with nothing printed on it, like the space bar.
        case blank
    }

    let face: Face
    /// Key widths from the Aria key's top-left corner.
    let x: CGFloat
    let y: CGFloat
    var width: CGFloat = 1
    var height: CGFloat = 1
    var opacity: Double = 1
    var isAriaKey = false
    /// The combo this key makes when held with the Aria key.
    var completes: ShortcutCombo?

    var id: String { "\(x),\(y)" }

    func isLit(for combo: ShortcutCombo?) -> Bool {
        isAriaKey || (combo != nil && completes == combo)
    }

    /// The box around every key, in key widths.
    static func bounds(of caps: [Cap]) -> CGRect {
        caps.map { CGRect(x: $0.x, y: $0.y, width: $0.width, height: $0.height) }
            .reduce(CGRect.null) { $0.union($1) }
    }

    /// Every layout puts the Aria key at the origin. A combo's key joins the
    /// neighbors only when the drawing asks for it.
    static func layout(for key: AriaKey, combo: ShortcutCombo?) -> [Cap] {
        switch (key, combo) {
        case (.rightOption, .shift):
            // Right shift ends the row, so the left side gives up keys to keep the lit pair mid-drawing.
            [
                Cap(face: .arrow(symbol: "arrowtriangle.left.fill"), x: 1.12, y: 0.52, height: 0.48, opacity: 0.5),
                Cap(face: .arrow(symbol: "arrowtriangle.up.fill"), x: 2.24, y: 0, height: 0.46, opacity: 0.25),
                Cap(face: .arrow(symbol: "arrowtriangle.down.fill"), x: 2.24, y: 0.54, height: 0.46, opacity: 0.25),
                Cap(face: .arrow(symbol: "arrowtriangle.right.fill"), x: 3.36, y: 0.52, height: 0.48, opacity: 0.2),
                Cap(face: .marks(">", "."), x: -0.13, y: -1.12, opacity: 0.35),
                Cap(face: .marks("?", "/"), x: 0.99, y: -1.12, opacity: 0.5),
                Cap(face: .modifier(symbol: "shift", name: "shift"), x: 2.11, y: -1.12, width: 2.3, completes: .shift),
                Cap(face: .modifier(symbol: "option", name: "option"), x: 0, y: 0, isAriaKey: true),
            ]
        case (.fn, .shift):
            // Left shift is as wide as fn and control together, so the row stops there.
            [
                Cap(face: .modifier(symbol: "control", name: "control"), x: 1.12, y: 0, opacity: 0.5),
                Cap(face: .modifier(symbol: "shift", name: "shift"), x: 0, y: -1.12, width: 2.25, completes: .shift),
                Cap(face: .modifier(symbol: "globe", name: "fn"), x: 0, y: 0, isAriaKey: true),
            ]
        case (.rightOption, .command):
            // The space bar and M balance the arrows, so the lit pair sits mid-drawing.
            layout(for: key, combo: nil) + [
                Cap(face: .blank, x: -3.69, y: 0, width: 2.2, opacity: 0.25),
                Cap(face: .marks("M", ""), x: -2.37, y: -1.12, opacity: 0.2),
            ]
        case (.fn, .command):
            layout(for: key, combo: nil) + [
                Cap(
                    face: .modifier(symbol: "command", name: "command"), x: 3.36, y: 0, width: 1.25, completes: .command
                )
            ]
        case (.rightOption, _):
            [
                Cap(
                    face: .modifier(symbol: "command", name: "command"), x: -1.37, y: 0, width: 1.25, opacity: 0.5,
                    completes: .command),
                Cap(face: .arrow(symbol: "arrowtriangle.left.fill"), x: 1.12, y: 0.52, height: 0.48, opacity: 0.5),
                Cap(face: .arrow(symbol: "arrowtriangle.up.fill"), x: 2.24, y: 0, height: 0.46, opacity: 0.25),
                Cap(face: .arrow(symbol: "arrowtriangle.down.fill"), x: 2.24, y: 0.54, height: 0.46, opacity: 0.25),
                Cap(face: .marks("<", ","), x: -1.25, y: -1.12, opacity: 0.35),
                Cap(face: .marks(">", "."), x: -0.13, y: -1.12, opacity: 0.5),
                Cap(face: .marks("?", "/"), x: 0.99, y: -1.12, opacity: 0.35),
                Cap(face: .modifier(symbol: "option", name: "option"), x: 0, y: 0, isAriaKey: true),
            ]
        case (.fn, _):
            [
                Cap(face: .modifier(symbol: "control", name: "control"), x: 1.12, y: 0, opacity: 0.5),
                Cap(face: .modifier(symbol: "option", name: "option"), x: 2.24, y: 0, opacity: 0.25),
                Cap(
                    face: .modifier(symbol: "shift", name: "shift"), x: 0, y: -1.12, width: 2.25, opacity: 0.4,
                    completes: .shift),
                Cap(face: .marks("Z", ""), x: 2.37, y: -1.12, opacity: 0.2),
                Cap(face: .modifier(symbol: "globe", name: "fn"), x: 0, y: 0, isAriaKey: true),
            ]
        }
    }
}

/// The palette in miniature, as the shortcut opens it.
private struct OpenedAria: View {
    static let size = CGSize(width: 3.6, height: 1.78)
    /// Key widths per unit: larger than the keys, so it reads as the window they open.
    static let scale: CGFloat = 1.25
    /// How far above the lit keys' top edge the window's center sits, in key widths.
    static var rise: CGFloat { size.height * scale / 2 + 0.28 }

    let unit: CGFloat

    var body: some View {
        let pane = MiniaturePane(radius: unit * 0.22)
        VStack(spacing: unit * 0.07) {
            HStack(spacing: unit * 0.12) {
                Image(systemName: "magnifyingglass")
                    .font(.caption2)
                    .foregroundStyle(ink(0.55))
                line(width: 1.3, opacity: 0.25)
            }
            .padding(.horizontal, unit * 0.16)
            .frame(maxWidth: .infinity, minHeight: unit * 0.44, alignment: .leading)
            .modifier(pane)
            VStack(spacing: unit * 0.04) {
                result(width: 1.7, isPicked: true)
                result(width: 2.1, isPicked: false)
                result(width: 1.3, isPicked: false)
            }
            .padding(unit * 0.08)
            .frame(maxHeight: .infinity, alignment: .top)
            .modifier(pane)
        }
        .frame(width: unit * Self.size.width, height: unit * Self.size.height, alignment: .top)
        .compositingGroup()
        .shadow(color: .black.opacity(0.5), radius: unit * 0.25, y: unit * 0.1)
        .accessibilityHidden(true)
    }

    private func result(width: CGFloat, isPicked: Bool) -> some View {
        HStack(spacing: unit * 0.12) {
            RoundedRectangle(cornerRadius: unit * 0.06, style: .continuous)
                .strokeBorder(ink(isPicked ? 0.7 : 0.3))
                .frame(width: unit * 0.22, height: unit * 0.22)
            line(width: width, opacity: isPicked ? 0.7 : 0.3)
        }
        .frame(maxWidth: .infinity, minHeight: unit * 0.34, alignment: .leading)
        .padding(.horizontal, unit * 0.08)
        .background(
            isPicked ? ink(0.07) : .clear, in: RoundedRectangle(cornerRadius: unit * 0.14, style: .continuous))
    }

    private func line(width: CGFloat, opacity: Double) -> some View {
        Capsule().fill(ink(opacity)).frame(width: unit * width, height: 2)
    }

    private func ink(_ opacity: Double) -> Color {
        BrandColor.ink.color.opacity(opacity)
    }
}

private struct MiniaturePane: ViewModifier {
    let radius: CGFloat

    func body(content: Content) -> some View {
        let shape = RoundedRectangle.pane(radius: radius)
        content
            .background(BrandColor.paper.color, in: shape)
            .overlay { shape.strokeBorder(BrandColor.ink.color.opacity(0.3)) }
    }
}

private struct KeyCap: View {
    private static let litStroke: CGFloat = 1.5
    private static let litOpacity = 0.15

    let cap: Cap
    let isLit: Bool
    let isDown: Bool
    let unit: CGFloat

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: unit * 0.15, style: .continuous)
        face
            .foregroundStyle(isLit ? AnyShapeStyle(.tint) : AnyShapeStyle(.secondary))
            .padding(.vertical, unit * 0.12)
            .padding(.horizontal, unit * 0.14)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background {
                if isLit {
                    shape.fill(.tint.opacity(isDown ? Press.heldOpacity : Self.litOpacity))
                } else {
                    shape.fill(.quaternary)
                }
            }
            .overlay {
                if isLit { shape.strokeBorder(.tint, lineWidth: Self.litStroke) }
            }
            .scaleEffect(isDown ? Press.heldScale : 1)
    }

    @ViewBuilder private var face: some View {
        switch cap.face {
        case .modifier(let symbol, let name):
            VStack(alignment: .leading, spacing: 0) {
                Image(systemName: symbol).font(.callout)
                Spacer(minLength: 0)
                Text(name).font(.caption2).lineLimit(1).minimumScaleFactor(0.6)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        case .marks(let shifted, let plain):
            VStack(spacing: 0) {
                Text(shifted)
                if !plain.isEmpty { Text(plain) }
            }
            .font(.callout)
        case .arrow(let symbol):
            Image(systemName: symbol).font(.caption2).imageScale(.small)
        case .blank:
            Color.clear
        }
    }
}
