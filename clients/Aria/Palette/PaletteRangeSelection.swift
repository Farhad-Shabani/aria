/// A run of items from `anchor` to `cursor`, as ⇧ and the arrows extend a list's selection.
/// Until a key or a click moves it, the selection rests on the last item and follows the
/// items that come. Unless `follow` ran, a cursor whose item is gone reads as the last item,
/// and an anchor whose item is gone reads as the cursor.
struct RangeSelection<Item: Hashable>: Equatable {
    /// Both `nil` while resting.
    private var anchor: Item?
    private var cursor: Item?

    func selected(in items: [Item]) -> [Item] {
        guard let ends = ends(in: items) else { return [] }
        return Array(items[min(ends.anchor, ends.cursor)...max(ends.anchor, ends.cursor)])
    }

    mutating func move(by step: Int, extending: Bool, in items: [Item]) {
        guard let ends = ends(in: items) else { return }
        cursor = items[min(max(ends.cursor + step, 0), items.count - 1)]
        anchor = extending ? items[ends.anchor] : cursor
    }

    mutating func select(_ item: Item, extending: Bool, in items: [Item]) {
        anchor = extending ? ends(in: items).map { items[$0.anchor] } ?? item : item
        cursor = item
    }

    mutating func selectAll(in items: [Item]) {
        anchor = items.first
        cursor = items.last
    }

    /// Returns whether more than the cursor was selected.
    mutating func collapse(in items: [Item]) -> Bool {
        guard selected(in: items).count > 1 else { return false }
        anchor = cursor
        return true
    }

    var isResting: Bool { anchor == nil && cursor == nil }

    /// The item a key or a click reached last, or the last while resting.
    func focused(in items: [Item]) -> Item? {
        ends(in: items).map { items[$0.cursor] }
    }

    /// Keeps the selection on the items a list still has. A run that lost its cursor's item
    /// returns to rest, and one that lost its anchor's item starts at the first item left.
    mutating func follow(_ items: [Item]) {
        guard let anchor, let cursor else { return }
        guard items.contains(cursor) else {
            self = Self()
            return
        }
        if !items.contains(anchor), let first = items.first {
            select(first, extending: false, in: items)
            select(cursor, extending: true, in: items)
        }
    }

    private func ends(in items: [Item]) -> (anchor: Int, cursor: Int)? {
        guard let last = items.indices.last else { return nil }
        let cursor = cursor.flatMap(items.firstIndex(of:)) ?? last
        return (anchor.flatMap(items.firstIndex(of:)) ?? cursor, cursor)
    }
}
