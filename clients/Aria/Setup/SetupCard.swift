import SwiftUI

private enum Layout {
    /// How far a drawing reaches down into its card.
    static let drawingOverlap: CGFloat = 34
    /// How far down a card's glass takes to fade in under its drawing.
    static let glassFade: CGFloat = 56
    /// Between a drawing standing above and its card.
    static let drawingGap: CGFloat = 10
}

/// A step's card: its controls, with the step's drawing resting on its top
/// edge. The edge and the glass fade out under the drawing. The card fits
/// its controls, and they scroll once they need more room than the window has.
/// The glass stays from step to step and takes each one's size.
struct SetupCard<Drawing: View, Content: View>: View {
    let change: StepChange
    /// A drawing wider than the edge's fade, as a keyboard is, stands above
    /// the card so it doesn't cross the edge.
    var drawingStandsAbove = false
    @ViewBuilder let drawing: Drawing
    @ViewBuilder let content: Content

    private var shape: RoundedRectangle { .pane(radius: PaneMetrics.radius) }

    var body: some View {
        VStack(spacing: drawingStandsAbove ? Layout.drawingGap : -Layout.drawingOverlap) {
            // Only the controls give way to a short window, never the drawing.
            StepSwap(change: change) {
                drawing.frame(maxWidth: .infinity, minHeight: SetupMetrics.drawingSize.height)
            }
            .fixedSize(horizontal: false, vertical: true)
            .background {
                EllipticalGradient(colors: [BrandColor.silver.color.opacity(0.055), .clear])
                    .frame(width: SetupMetrics.drawingSize.width * 1.4)
                    .padding(.vertical, -12)
            }
            .zIndex(1)
            // A scroll view fills the height it's offered, so it only takes over when the rows don't fit.
            StepSwap(change: change) {
                ViewThatFits(in: .vertical) {
                    rows
                    ScrollView { rows }
                }
                .padding(.top, drawingStandsAbove ? 0 : Layout.drawingOverlap - SetupMetrics.rowPadding)
            }
            .clipShape(shape)
            .background {
                shape.fill(.ultraThinMaterial).overlay { PaneSheen() }.mask {
                    VStack(spacing: 0) {
                        LinearGradient(colors: [.clear, .black], startPoint: .top, endPoint: .bottom)
                            .frame(height: drawingStandsAbove ? 0 : Layout.glassFade)
                        Rectangle()
                    }
                }
            }
            .overlay {
                LitEdge.pane.mask {
                    VStack(spacing: 0) {
                        LinearGradient(
                            stops: [
                                .init(color: .black, location: 0), .init(color: .black, location: 0.16),
                                .init(color: under, location: 0.3), .init(color: under, location: 0.7),
                                .init(color: .black, location: 0.84), .init(color: .black, location: 1),
                            ], startPoint: .leading, endPoint: .trailing
                        )
                        .frame(height: PaneMetrics.radius)
                        Rectangle()
                    }
                }
            }
        }
    }

    /// The edge under the drawing: faded where the drawing rests on it.
    private var under: Color { drawingStandsAbove ? .black : .clear }

    private var rows: some View {
        VStack(alignment: .leading, spacing: 0) { content }
            .labeledContentStyle(CardLabeledContentStyle())
            .padding(.vertical, SetupMetrics.rowPadding)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// A label on the left and its value on the right, as a grouped form lays
/// them out, for rows outside a form.
private struct CardLabeledContentStyle: LabeledContentStyle {
    func makeBody(configuration: Configuration) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 12) {
            configuration.label
            Spacer(minLength: 0)
            configuration.content.foregroundStyle(PaneInk.dim)
        }
    }
}
