import SwiftUI

struct CallPillView: View {
    @ObservedObject var presenter: CallPresenter
    @ObservedObject var glass: GlassLookModel
    let drag: CallDrag

    @AppStorage(GlassSetting.enabledKey) private var isGlassEnabled = GlassSetting.isEnabledByDefault
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency
    @Environment(\.colorSchemeContrast) private var contrast

    var body: some View {
        if let surface = presenter.surface {
            let showsGlass = GlassSetting.showsGlass(
                isEnabled: isGlassEnabled, reduceTransparency: reduceTransparency,
                increaseContrast: contrast == .increased)
            let look = showsGlass ? glass.look : nil
            CallStatusView(presenter: presenter, surface: surface, form: .pill)
                .padding(.leading, surface.hasDot ? CallMetrics.wordInset(in: .pill) : CallMetrics.markInset)
                .background {
                    if let look {
                        GlassCapsule.Under(look: look, model: glass, floor: EmptyView())
                    } else {
                        Frost.capsule()
                    }
                }
                .overlay { if let look { GlassCapsule.Over(look: look).allowsHitTesting(false) } }
                .environment(\.glassLook, look)
                .animation(.easeInOut(duration: GlassStyle.crossfade), value: look)
                .contentShape(Capsule())
                .onTapGesture(perform: presenter.expand)
                .gesture(drag.gesture)
                .onHover(perform: presenter.hover)
                .help(surface.opens ? "Show Transcript" : "")
                .accessibilityElement(children: .contain)
                .accessibilityLabel("Aria, call")
                .accessibilityActions { if surface.opens { Button("Show Transcript", action: presenter.expand) } }
                .padding(.top, GlassStyle.shadowAbove)
                .padding(.bottom, GlassStyle.shadowBelow)
                .padding(.horizontal, GlassStyle.shadowBeside)
                .fixedSize()
                .modifier(CallMorph(surface: surface))
        }
    }
}
