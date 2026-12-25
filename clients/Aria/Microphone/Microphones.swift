import Foundation
import os

/// The microphones the pickers offer, read from the daemon while one shows.
/// Devices come and go, AirPods above all, so the list refreshes.
@MainActor
final class Microphones: ObservableObject {
    private static let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "Microphones")

    /// The daemon's words for its two choices that aren't a device.
    static let automatic = "automatic"
    static let systemDefault = "system_default"
    static let refreshInterval = Duration.seconds(2)
    /// Names of devices seen before, so a chosen one that isn't listed
    /// still shows by name. A presentation choice, so it stays in the app.
    static let namesKey = "aria.microphoneNames"

    struct Choice: Hashable, Identifiable {
        let id: String
        let title: String
    }

    /// Nil until the first list arrives.
    @Published private(set) var list: MicrophoneList?
    @Published private(set) var failure: String?

    /// Only the newest refresh counts, since the window and the search bar can both ask.
    private var refreshes = 0
    private let fetch: @MainActor () async throws -> MicrophoneList
    private let defaults: UserDefaults

    init(
        fetch: @escaping @MainActor () async throws -> MicrophoneList = MicrophoneClient.list,
        defaults: UserDefaults = .standard
    ) {
        self.fetch = fetch
        self.defaults = defaults
    }

    var names: [String: String] {
        defaults.dictionary(forKey: Self.namesKey) as? [String: String] ?? [:]
    }

    /// Refreshes until the calling task is cancelled.
    func run() async {
        while !Task.isCancelled {
            await refresh()
            try? await Task.sleep(for: Self.refreshInterval)
        }
    }

    func refresh() async {
        refreshes += 1
        let refresh = refreshes
        do {
            let list = try await fetch()
            guard !Task.isCancelled, refresh == refreshes else { return }
            // Each new value draws every setting again, so an unchanged list stays.
            if self.list != list { self.list = list }
            if failure != nil { failure = nil }
            remember(list.microphones)
        } catch {
            guard !Task.isCancelled, refresh == refreshes else { return }
            // Refreshed every couple of seconds, so only a new failure is logged.
            if failure == nil {
                Self.log.error("Listing microphones failed: \(String(describing: error), privacy: .private)")
            }
            let message = Self.failureMessage(error)
            if failure != message { failure = message }
            // A device from an old list may be gone, so none is offered.
            if list != nil { list = nil }
        }
    }

    private func remember(_ microphones: [ListedMicrophone]) {
        var names = names
        let before = names
        for microphone in microphones { names[microphone.id] = microphone.label }
        if names != before { defaults.set(names, forKey: Self.namesKey) }
    }

    /// Automatic, System Default, then each listed device. A chosen device
    /// that isn't listed, such as an iPhone mic, stays so the picker shows it.
    static func choices(listed: MicrophoneList?, chosen: String, names: [String: String]) -> [Choice] {
        var choices = [
            Choice(id: automatic, title: "Automatic"),
            Choice(id: systemDefault, title: "System Default"),
        ]
        let microphones = listed?.microphones ?? []
        choices += microphones.map { Choice(id: $0.id, title: $0.label) }
        if isDevice(chosen), !microphones.contains(where: { $0.id == chosen }) {
            let name = names[chosen] ?? "Unknown Microphone"
            // Before the first list, whether it's connected is unknown.
            choices.append(Choice(id: chosen, title: listed == nil ? name : "\(name) (Not Available)"))
        }
        return choices
    }

    /// What went wrong, then what to do. The daemon's own text stays in the log.
    static func failureMessage(_ error: any Error) -> String {
        let failure = error as? DaemonFailure ?? DaemonFailure(error)
        if failure.isOffline { return DaemonFailure.offlineMessage }
        if failure == .refused(.captureFailed) {
            return "Aria couldn’t list your microphones. Check them in System Settings > Sound."
        }
        return "Something went wrong. Try again."
    }

    /// What records, when the choice alone doesn't say.
    static func caption(listed: MicrophoneList?, chosen: String, names: [String: String]) -> String? {
        guard let listed else { return nil }
        guard let current = listed.current else { return "No microphone is connected." }
        if current == .device(chosen) { return nil }
        let recorder =
            switch current {
            case .phone: "your iPhone"
            case .device(let id): listed.microphones.first { $0.id == id }?.label ?? "the system default"
            }
        if isDevice(chosen), !listed.microphones.contains(where: { $0.id == chosen }) {
            let name = names[chosen] ?? "The chosen microphone"
            return "\(name) isn’t available, so Aria records with \(recorder)."
        }
        return "Records with \(recorder)."
    }

    private static func isDevice(_ chosen: String) -> Bool {
        chosen != automatic && chosen != systemDefault
    }
}
