import Combine
import Foundation

/// The prompts that are on and the chords they hold: what `PromptHotkeys`
/// acts on, decided apart from Carbon.
struct PromptChords: Equatable {
    let enabled: [String]
    let chords: [String: Chord]

    init(_ entries: [Aria_Daemon_V1_Prompt]) {
        let on = entries.filter(\.enabled)
        enabled = on.map(\.id)
        chords = Dictionary(
            on.compactMap { entry in entry.storedChord.map { (entry.id, $0) } },
            uniquingKeysWith: { first, _ in first }
        )
    }
}

@MainActor
final class PromptHotkeys: ObservableObject {
    struct Refusal {
        let prompt: String?
        let recording: RunID?
        let failure: PressController.PromptFailure
    }

    /// Prompts whose chord Carbon turned down.
    @Published private(set) var refused: Set<String> = []
    @Published private(set) var runs = PromptRuns()
    /// Each prompt a press ran nothing for, by name when known, and why.
    let refusals = PassthroughSubject<Refusal, Never>()

    private let events: DaemonEvents
    // A controller dropped with its prompt leaves its chat subscription
    // behind. A session removes few enough prompts for that to stay small.
    private var controllers: [String: PressController] = [:]
    private var entries: [Aria_Daemon_V1_Prompt] = []
    private var promptsChange: AnyCancellable?

    init(events: DaemonEvents) {
        self.events = events
        // A lost stream may be a restarted daemon, which numbers its tickets
        // afresh.
        events.onChat { [weak self] chat in
            if chat == nil { self?.runs = PromptRuns() }
        }
    }

    func track(_ settings: DaemonSettings) {
        promptsChange = settings.$snapshot
            .map { $0?.prompts.entries ?? [] }
            .removeDuplicates()
            .sink { [weak self] entries in
                Task { @MainActor in self?.apply(entries) }
            }
    }

    func press(_ id: String, in application: String?) {
        controllers[id]?.press(in: application)
    }

    func isBusy(_ id: String) -> Bool {
        controllers[id]?.isBusy ?? false
    }

    private func apply(_ entries: [Aria_Daemon_V1_Prompt]) {
        self.entries = entries
        let plan = PromptChords(entries)
        // Every chord that moves is let go first, so a prompt taking the
        // chord another one just gave up finds it free.
        for (id, controller) in controllers where controller.chord.bound != plan.chords[id] {
            controller.chord.bind(nil)
        }
        // A prompt turned off keeps its controller, so turning it back on
        // starts no second chat subscription.
        let ids = Set(entries.map(\.id))
        controllers = controllers.filter { ids.contains($0.key) }
        for id in ids {
            let controller =
                controllers[id]
                ?? PressController(
                    events: events,
                    operation: .prompt(
                        id: id,
                        canRun: { [weak self] in self?.canRun(id) ?? false },
                        started: { [weak self] in self?.note($0, prompt: id) },
                        refused: { [weak self] run, failure in self?.refuse(id, run: run, failure) }))
            controllers[id] = controller
            controller.chord.bind(plan.chords[id])
        }
        refused = Set(controllers.filter { $0.value.chord.wasRefused }.keys)
    }

    private func entry(_ id: String) -> Aria_Daemon_V1_Prompt? {
        entries.first { $0.id == id }
    }

    private func canRun(_ id: String) -> Bool {
        guard let entry = entry(id) else { return false }
        guard FileManager.default.isReadableFile(atPath: entry.file) else {
            refuse(id, run: nil, .daemon(.refused(.promptUnreadable)))
            return false
        }
        return true
    }

    /// Named as its run was, since a missing prompt may be gone from the
    /// entries already.
    private func refuse(_ id: String, run: RunID?, _ failure: PressController.PromptFailure) {
        let name = run.flatMap(runs.prompt(of:)) ?? entry(id)?.name
        refusals.send(Refusal(prompt: name, recording: run, failure: failure))
    }

    /// Named as the prompt is called now, so the pill matches Settings.
    private func note(_ run: RunID, prompt id: String) {
        guard let name = entry(id)?.name else { return }
        runs.add(run, prompt: name)
    }
}
