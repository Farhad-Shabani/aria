import SwiftUI

extension EnvironmentValues {
    /// Nil while the pill is frosted.
    @Entry var glassLook: GlassLook?
}

enum GlassCapsule {
    static let enabledKey = "statusPillGlassEnabled"
    static let isEnabledByDefault = true

    struct Under<Floor: View>: View {
        let look: GlassLook
        let model: GlassLookModel
        let floor: Floor

        var body: some View {
            ZStack {
                UnderLayers(look: look, model: model)
                floor.clipShape(.capsule)
            }
        }
    }

    struct Over: NSViewRepresentable {
        let look: GlassLook

        func makeNSView(context: Context) -> GlassOverView { GlassOverView() }

        func updateNSView(_ view: GlassOverView, context: Context) { view.apply(look) }
    }

    private struct UnderLayers: NSViewRepresentable {
        let look: GlassLook
        let model: GlassLookModel

        func makeNSView(context: Context) -> GlassUnderView {
            GlassUnderView { [weak model] luma in model?.read(luma: luma) }
        }

        func updateNSView(_ view: GlassUnderView, context: Context) { view.apply(look) }
    }
}

extension View {
    /// The words' ink, plus a text shadow over glass.
    func glassInk() -> some View {
        modifier(GlassInk())
    }

    /// Darkens and saturates a mark over bright glass, so it reads on white.
    func glassMark() -> some View {
        modifier(GlassMark())
    }
}

// These modifiers keep one shape for every look and for frost, so a switch
// fades instead of rebuilding the view.

private struct GlassInk: ViewModifier {
    @Environment(\.glassLook) private var look

    func body(content: Content) -> some View {
        let style = look.map(GlassStyle.of)
        let (tight, wide) = style?.textShadows ?? (.none, .none)
        content
            .foregroundStyle(style?.ink ?? OverlayStyle.ink)
            .shadow(color: tight.color, radius: tight.radius, y: tight.y)
            .shadow(color: wide.color, radius: wide.radius, y: wide.y)
    }
}

private struct GlassMark: ViewModifier {
    @Environment(\.glassLook) private var look

    func body(content: Content) -> some View {
        let style = look.map(GlassStyle.of)
        content
            .colorMultiply(Color(white: style?.markLight ?? 1))
            .saturation(style?.markSaturation ?? 1)
    }
}
