import Combine
import Foundation

@MainActor
final class StatsState: ObservableObject {
    struct Effects {
        var report: () async throws -> StatsReport
        var reset: () async throws -> Void
    }

    enum Phase: Equatable {
        case loading
        case loaded(StatsReport)
        case failed(StatsFailure)

        /// Unreadable totals count, since a reset is what clears them.
        var hasTotals: Bool {
            switch self {
            case .loaded(.off(let hasTotals)): hasTotals
            case .loaded(.available), .failed(.unreadable): true
            case .loading, .loaded(.empty), .failed: false
            }
        }

        var hasNothingToShow: Bool {
            switch self {
            case .loaded(.off), .loaded(.empty): true
            case .loading, .loaded(.available), .failed: false
            }
        }
    }

    @Published private(set) var phase = Phase.loading {
        didSet {
            layOutSea()
            layOutGrid()
        }
    }
    @Published private(set) var isResetting = false
    @Published private(set) var resetFailure: StatsFailure?
    @Published var grouping = StatsGrid.Grouping.daily {
        didSet { if grouping != oldValue { layOutGrid() } }
    }
    /// Keep both layouts so pointer movement doesn't repeat the date calculations.
    @Published private(set) var sea: WordSea?
    @Published private(set) var grid: StatsGrid?

    private let effects: Effects
    private var setting = (isOn: false, isConfirmedOn: false)
    /// Closing one page must not cancel a load the other still needs.
    private var viewers = 0
    /// A canceled load can still return after a reset or a settings change.
    private var generation = 0
    private var loading: Task<Void, Never>?

    init(effects: Effects) {
        self.effects = effects
    }

    /// Loads as a page opens. Reloads reach that page until the calling task is cancelled.
    func run() async {
        viewers += 1
        if viewers == 1 { resetFailure = nil }
        reload()
        while !Task.isCancelled {
            try? await Task.sleep(for: .seconds(3600))
        }
        viewers -= 1
        if viewers == 0 { dropLoad() }
    }

    func reload() {
        guard viewers > 0, !isResetting else { return }
        dropLoad()
        if case .failed = phase { phase = .loading }
        let generation = generation
        loading = Task {
            let next: Phase
            do {
                next = .loaded(try await effects.report())
            } catch {
                next = .failed(StatsFailure(loading: error))
            }
            guard self.generation == generation else { return }
            show(next)
        }
    }

    /// Hide totals immediately on turn-off. Show them only after the daemon confirms turn-on.
    func settingChanged(isOn: Bool, isConfirmedOn: Bool) {
        guard setting != (isOn, isConfirmedOn) else { return }
        setting = (isOn, isConfirmedOn)
        dropLoad()
        if !isOn {
            phase = .loaded(.off(hasTotals: phase.hasTotals))
        } else if isConfirmedOn, case .loaded(.off) = phase {
            phase = .loading
        }
        if isOn == isConfirmedOn { reload() }
    }

    func reset() async {
        guard !isResetting else { return }
        dropLoad()
        isResetting = true
        resetFailure = nil
        do {
            try await effects.reset()
            phase = setting.isOn ? .loading : .loaded(.off(hasTotals: false))
        } catch {
            resetFailure = StatsFailure(resetting: error)
        }
        isResetting = false
        reload()
    }

    private func dropLoad() {
        generation += 1
        loading?.cancel()
        loading = nil
    }

    private func show(_ next: Phase) {
        if !setting.isOn || !setting.isConfirmedOn {
            switch next {
            case .loaded(.empty), .loaded(.available): return
            case .loading, .loaded(.off), .failed: break
            }
        }
        phase = next
    }

    private func layOutSea() {
        guard case .loaded(.available(let summary)) = phase, let dictation = summary.dictation else {
            sea = nil
            return
        }
        sea = WordSea(days: dictation.days, today: summary.today)
    }

    private func layOutGrid() {
        guard case .loaded(.available(let summary)) = phase, let dictation = summary.dictation else {
            grid = nil
            return
        }
        grid = StatsGrid(
            days: dictation.days, today: summary.today, grouping: grouping,
            firstWeekday: Calendar.autoupdatingCurrent.firstWeekday)
    }
}

extension StatsState.Effects {
    static var live: Self {
        .init(report: { try await StatsClient.report() }, reset: { try await StatsClient.reset() })
    }
}

extension DaemonSettings {
    /// A pending edit can add the field to `snapshot` even when the daemon doesn't support stats.
    var offersStats: Bool { confirmed?.hasStatsEnabled ?? false }
}
