import SwiftUI

struct PaletteCommandRow: View {
    let command: PaletteCommand
    let isSelected: Bool
    let isSymbolAnimating: Bool
    let action: () -> Void

    var body: some View {
        PaletteRow(
            symbol: command.symbol, isSelected: isSelected, isSymbolAnimating: isSymbolAnimating, action: action
        ) {
            Text(command.title)
                .paletteRowText()
            if let detail = command.detail {
                Text(detail).paletteRowDetail()
            }
            // Kept without a value too, so every setting's row lines up.
            if command.setting != nil {
                Text(command.value ?? "").paletteRowValue()
            }
            if let chord = command.chord {
                ChordLabel(chord: chord)
                    .foregroundStyle(.secondary)
                    .fixedSize()
            }
            if let number = command.number {
                PanelKeyCap(String(number))
            }
        }
        .accessibilityValue(command.isChosen ? "Chosen" : command.value ?? "")
        .accessibilityHint(hint ?? "", isEnabled: hint != nil)
    }

    private var hint: String? {
        if command.action == .showLiveTranscript { return "Shows the transcript." }
        if case .openSettings(.language(_)?) = command.action { return "Opens Recognition to review the download." }
        if case .changeSetting(.speechModel(let model, _), _) = command.action {
            return "Switches to \(model.label)."
        }
        guard case .openSettings(.row(let row)?) = command.action else { return nil }
        return [command.offReason, "Opens \(row.title) in Settings."].compactMap(\.self).joined(separator: " ")
    }
}
