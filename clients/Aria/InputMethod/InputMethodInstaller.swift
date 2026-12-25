import AppKit
import Carbon
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "InputMethod")

@MainActor
enum InputMethodInstaller {
    private static let bundleID = "io.github.farhad-shabani.aria.inputmethod.Dictation"
    private static let bundleName = "AriaInputMethod.app"
    /// Mirrors `COMPOSED_EDITORS` in the daemon.
    private static let editors = ["com.microsoft.VSCode", "com.microsoft.VSCodeInsiders"]
    static let askedKey = "inputMethodAsked"
    private static let listingLimit = Duration.seconds(5)
    private static let approvalLimit = Duration.seconds(300)
    private static let exitLimit = Duration.seconds(2)

    static func install() async {
        let bundled = Bundle.main.bundleURL.appending(path: "Contents/Library/Input Methods/\(bundleName)")
        let hasEditor = editors.contains {
            NSWorkspace.shared.urlForApplication(withBundleIdentifier: $0) != nil
        }
        guard hasEditor, CommandLineTool.isInstalledLocation(Bundle.main.bundleURL) else { return }
        do {
            let folder = try FileManager.default.url(
                for: .libraryDirectory, in: .userDomainMask, appropriateFor: nil, create: true
            ).appending(path: "Input Methods")
            let installed = folder.appending(path: bundleName)
            forgetAsking(ifMissing: installed, defaults: .standard)
            let isNew = try await Task.detached { try update(installed, from: bundled) }.value
            if isNew { try await stopRunning() }
            guard try await turnOn(installed) else { return }
            if NSRunningApplication.runningApplications(withBundleIdentifier: bundleID).isEmpty {
                let configuration = NSWorkspace.OpenConfiguration()
                configuration.activates = false
                configuration.addsToRecentItems = false
                _ = try await NSWorkspace.shared.openApplication(at: installed, configuration: configuration)
            }
            log.info("The input method is on")
        } catch {
            log.error("The input method is off: \(String(describing: error), privacy: .private)")
        }
    }

    /// The input method removes itself once Aria is gone. Someone who installs
    /// Aria again must be asked again, or it stays off.
    static func forgetAsking(ifMissing installed: URL, defaults: UserDefaults) {
        if !FileManager.default.fileExists(atPath: installed.path) { defaults.removeObject(forKey: askedKey) }
    }

    nonisolated static func update(_ installed: URL, from bundled: URL) throws -> Bool {
        let files = FileManager.default
        if files.contentsEqual(atPath: bundled.path, andPath: installed.path) { return false }
        let folder = installed.deletingLastPathComponent()
        try files.createDirectory(at: folder, withIntermediateDirectories: true)
        // Copied beside the old one first, so a failed copy leaves that one.
        let copy = folder.appending(path: ".\(installed.lastPathComponent).new")
        if files.fileExists(atPath: copy.path) { try files.removeItem(at: copy) }
        try files.copyItem(at: bundled, to: copy)
        if files.fileExists(atPath: installed.path) { try files.removeItem(at: installed) }
        try files.moveItem(at: copy, to: installed)
        return true
    }

    private static func stopRunning() async throws {
        let running = NSRunningApplication.runningApplications(withBundleIdentifier: bundleID)
        for application in running { application.forceTerminate() }
        let clock = ContinuousClock()
        let deadline = clock.now + exitLimit
        while running.contains(where: { !$0.isTerminated }), clock.now < deadline {
            try await Task.sleep(for: .milliseconds(50))
        }
    }

    enum Step: Equatable {
        case enable
        case awaitApproval
        case select
        case done
    }

    /// Enabling can make macOS ask the person, so Aria does it only once per
    /// installed input method.
    static func nextStep(isEnabled: Bool, isSelected: Bool, hasAsked: Bool) -> Step {
        if !isEnabled { return hasAsked ? .awaitApproval : .enable }
        return isSelected ? .done : .select
    }

    private static func turnOn(_ installed: URL) async throws -> Bool {
        var status = TISRegisterInputSource(installed as CFURL)
        let clock = ContinuousClock()
        var deadline = clock.now + listingLimit
        while clock.now < deadline {
            if let source = source() {
                let step = nextStep(
                    isEnabled: isTrue(source, kTISPropertyInputSourceIsEnabled),
                    isSelected: isTrue(source, kTISPropertyInputSourceIsSelected),
                    hasAsked: UserDefaults.standard.bool(forKey: askedKey))
                switch step {
                case .enable:
                    // Set first, so a crash can't make macOS ask twice.
                    UserDefaults.standard.set(true, forKey: askedKey)
                    status = TISEnableInputSource(source)
                    guard status == noErr else {
                        log.error("macOS refused the input method, status \(status, privacy: .public)")
                        return false
                    }
                    deadline = clock.now + approvalLimit
                case .awaitApproval: break
                case .select: status = TISSelectInputSource(source)
                case .done: return true
                }
            }
            try await Task.sleep(for: .milliseconds(500))
        }
        log.info("The input method is still off, last status \(status, privacy: .public)")
        return false
    }

    private static func source() -> TISInputSource? {
        let filter = [kTISPropertyBundleID as String: bundleID] as CFDictionary
        let sources = TISCreateInputSourceList(filter, true)?.takeRetainedValue() as? [TISInputSource]
        return sources?.first
    }

    private static func isTrue(_ source: TISInputSource, _ property: CFString) -> Bool {
        guard let value = TISGetInputSourceProperty(source, property) else { return false }
        return CFBooleanGetValue(Unmanaged<CFBoolean>.fromOpaque(value).takeUnretainedValue())
    }
}
