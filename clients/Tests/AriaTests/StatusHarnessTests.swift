import XCTest

@testable import Aria

/// The sequence tests, run on the oracle. Their passing there proves the
/// oracle is a faithful copy of the controller it froze.
@MainActor
final class StatusOracleSequenceTests: StatusSequenceTests {
    override class var subject: any StatusSubject.Type { StatusOracle.self }
}

/// Feeds the same random traces to the controller and the oracle, and checks
/// that they agree after every input.
@MainActor
final class StatusHarnessTests: XCTestCase {
    private static let traces = 2_000
    private static let longestTrace = 40

    func testTheControllerMatchesTheOracleOnRandomTraces() async {
        for seed in 1...UInt64(Self.traces) {
            var random = SplitMix64(seed: seed)
            let length = Int.random(in: 1...Self.longestTrace, using: &random)
            let inputs = (0..<length).map { _ in TraceInput.random(using: &random) }
            let skipsTicket3 = Bool.random(using: &random)
            if let mismatch = await Self.firstMismatch(inputs, skipsTicket3: skipsTicket3) {
                let trace = inputs[...mismatch.step].map(\.description).joined(separator: "\n  ")
                XCTFail(
                    """
                    seed \(seed) disagrees at step \(mismatch.step), skips ticket 3: \(skipsTicket3)
                      \(trace)
                    controller: \(mismatch.controller)
                    oracle:     \(mismatch.oracle)
                    """)
                return
            }
        }
    }

    private struct Mismatch {
        let step: Int
        let controller: Snapshot
        let oracle: Snapshot
    }

    private static func firstMismatch(_ inputs: [TraceInput], skipsTicket3: Bool) async -> Mismatch? {
        let controller = StatusHarness(StatusController.self)
        let oracle = StatusHarness(StatusOracle.self)
        for harness in [controller, oracle] where skipsTicket3 {
            harness.controller.skips = { $0 == 3 }
        }
        defer {
            Task { @MainActor in
                await controller.clock.cancelSleeps()
                await oracle.clock.cancelSleeps()
            }
        }
        for (step, input) in inputs.enumerated() {
            await input.apply(to: controller, oracle)
            let expected = Snapshot(oracle)
            let actual = Snapshot(controller)
            if actual != expected { return Mismatch(step: step, controller: actual, oracle: expected) }
        }
        return nil
    }
}

/// What a person or the menu bar could see of the pill, plus the expiry
/// still waiting and how often the panel redrew.
private struct Snapshot: Equatable, CustomStringConvertible {
    let live: PillState?
    let shown: Pill?
    let draws: Int
    let wakes: [Date]

    @MainActor init(_ harness: StatusHarness) {
        live = harness.controller.live
        shown = harness.shown
        draws = harness.draws.count
        wakes = harness.clock.pendingWakes
    }

    var description: String {
        "live \(String(describing: live)), shown \(String(describing: shown)), draws \(draws), wakes \(wakes)"
    }
}

/// One input to the pill, applied to both subjects alike.
private enum TraceInput: CustomStringConvertible {
    case dictation(Aria_Daemon_V1_DictationEvent?)
    case chat(Aria_Daemon_V1_ChatEvent?)
    case refusal(String?)
    case delivery(Delivery)
    case ask(RunID)
    case promptName(RunID, String)
    case enabled(Bool)
    case advance(TimeInterval)

    enum Delivery {
        case copied, inserted, failed

        var outcome: Result<Aria_Daemon_V1_DeliveryOutcome, any Error> {
            switch self {
            case .copied: .success(.copied)
            case .inserted: .success(.inserted)
            case .failed: .failure(CancellationError())
            }
        }
    }

    @MainActor func apply(to first: StatusHarness, _ second: StatusHarness) async {
        let both = [first, second]
        switch self {
        case .dictation(let event): for harness in both { harness.controller.receive(event) }
        case .chat(let chat): for harness in both { harness.controller.receive(chat) }
        case .refusal(let prompt): for harness in both { harness.refuseNow(prompt: prompt) }
        case .delivery(let delivery): for harness in both { harness.controller.noteDelivery(delivery.outcome) }
        case .ask(let run): for harness in both { harness.controller.noteAsk(run) }
        case .promptName(let run, let name):
            for harness in both {
                harness.promptNames[run] = name
                harness.controller.promptRunsChanged()
            }
        case .enabled(let enabled):
            for harness in both { harness.isEnabled = enabled }
            // One notice reaches both subjects, as one settings change would.
            NotificationCenter.default.post(name: UserDefaults.didChangeNotification, object: nil)
        case .advance(let seconds):
            for harness in both { await harness.clock.advance(by: seconds) }
        }
        await first.clock.settle()
    }

    var description: String {
        switch self {
        case .dictation(let event?):
            "dictation \(event.stage) #\(event.recordingID) route \(event.route) outcome \(event.outcome) "
                + "words \(event.wordCount) error \(event.errorCode) heard \(event.heard) '\(event.speakerName)' "
                + "microphone \(String(describing: event.microphone))"
        case .dictation(nil): "dictation stream lost"
        case .chat(let chat?): "chat \(chat.stage) ticket \(chat.ticket) step \(chat.step) copied \(chat.copied)"
        case .chat(nil): "chat stream lost"
        case .refusal(let prompt): "refusal \(prompt ?? "unnamed")"
        case .delivery(let delivery): "delivery \(delivery)"
        case .ask(let run): "ask \(run)"
        case .promptName(let run, let name): "prompt \(name) for \(run)"
        case .enabled(let enabled): "pill \(enabled ? "on" : "off")"
        case .advance(let seconds): "advance \(seconds)s"
        }
    }

    // Small pools on purpose: reused recordings and tickets reach the
    // ownership and stream-loss rules, which fresh ids never would.
    private static let recordings: [UInt64] = [1, 2, 3]
    private static let tickets: [UInt64] = [1, 2, 3]
    private static let steps: [TimeInterval] = [0, 0.5, 1.3, 2.1, 4.1, 5.1]

    static func random(using random: inout SplitMix64) -> TraceInput {
        switch Int.random(in: 0..<100, using: &random) {
        case 0..<50: .dictation(dictation(using: &random))
        case 50..<65: .chat(chat(using: &random))
        case 65..<68: .refusal(Bool.random(using: &random) ? "Polish" : nil)
        case 68..<71: .delivery([.copied, .inserted, .failed].randomElement(using: &random)!)
        case 71..<74: .ask(run(using: &random))
        case 74..<78:
            .promptName(
                run(using: &random), ["Polish", "Formal email to the leadership team"].randomElement(using: &random)!)
        case 78..<81: .enabled(Bool.random(using: &random))
        default: .advance(steps.randomElement(using: &random)!)
        }
    }

    private static func run(using random: inout SplitMix64) -> RunID {
        Bool.random(using: &random)
            ? .recording(recordings.randomElement(using: &random)!)
            : .ticket(tickets.randomElement(using: &random)!)
    }

    private static func dictation(using random: inout SplitMix64) -> Aria_Daemon_V1_DictationEvent? {
        let stages: [Aria_Daemon_V1_DictationStage] = [
            .recording, .recording, .capturing, .transcribing, .delivering, .delivered, .delivered, .cancelled,
            .failed, .segmentTranscribed, .segmentDelivered, .segmentQueued, .speakerChanged, .returnDropped,
        ]
        if Int.random(in: 0..<30, using: &random) == 0 { return nil }
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = stages.randomElement(using: &random)!
        event.recordingID = recordings.randomElement(using: &random)!
        event.route = [.unspecified, .deliver, .transcriptOnly, .historyOnly].randomElement(using: &random)!
        event.outcome = [.unspecified, .inserted, .copied, .inHistory, .notTyped].randomElement(using: &random)!
        event.wordCount = UInt32.random(in: 0...3, using: &random)
        event.errorCode = [
            .noSpeech, .transcriptionFailed, .deliveryTargetChanged, .deliveryInterrupted, .applicationExcluded,
            .noTextField, .deliveryFailed,
        ].randomElement(using: &random)!
        event.heard = [.typed, .keptOut, .undecided].randomElement(using: &random)!
        event.speakerName = ["", "Farhad"].randomElement(using: &random)!
        switch Int.random(in: 0..<4, using: &random) {
        case 0: event.phone = .init()
        case 1: event.remote = .with { $0.device = .watch }
        case 2: event.remote = .with { $0.device = .phone }
        default: break
        }
        return event
    }

    private static func chat(using random: inout SplitMix64) -> Aria_Daemon_V1_ChatEvent? {
        if Int.random(in: 0..<30, using: &random) == 0 { return nil }
        var event = Aria_Daemon_V1_ChatEvent()
        event.stage = [.working, .working, .replied, .failed].randomElement(using: &random)!
        event.ticket = tickets.randomElement(using: &random)!
        event.step = [.thinking, .reading, .skill].randomElement(using: &random)!
        event.skill = ["", "web"].randomElement(using: &random)!
        event.copied = Bool.random(using: &random)
        event.errorCode = [.assistantSignedOut, .assistantFailed].randomElement(using: &random)!
        return event
    }
}

/// A seeded generator, so a failing trace reruns exactly from its seed.
private struct SplitMix64: RandomNumberGenerator {
    private var state: UInt64

    init(seed: UInt64) { state = seed }

    mutating func next() -> UInt64 {
        state &+= 0x9E37_79B9_7F4A_7C15
        var z = state
        z = (z ^ (z >> 30)) &* 0xBF58_476D_1CE4_E5B9
        z = (z ^ (z >> 27)) &* 0x94D0_49BB_1331_11EB
        return z ^ (z >> 31)
    }
}
