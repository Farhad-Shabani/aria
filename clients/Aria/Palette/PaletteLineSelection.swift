/// The lines marked on the live page. At rest none is marked.
typealias LineSelection = RangeSelection<SystemTranscript.Line.ID>

extension RangeSelection where Item == SystemTranscript.Line.ID {
    func marked(in lines: [Item]) -> (lines: [Item], focus: Item)? {
        guard !isResting, let focus = focused(in: lines) else { return nil }
        return (selected(in: lines), focus)
    }

    mutating func markNewestOrMove(by step: Int, extending: Bool, in lines: [Item]) {
        if isResting, let newest = lines.last {
            select(newest, extending: false, in: lines)
        } else {
            move(by: step, extending: extending, in: lines)
        }
    }

    func text(in transcript: SystemTranscript) -> String? {
        guard let marked = marked(in: transcript.lineIDs) else { return nil }
        let ids = Set(marked.lines)
        return SystemTranscript.text(of: transcript.lines.filter { ids.contains($0.id) })
    }
}
