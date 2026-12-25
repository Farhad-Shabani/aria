import AppKit
import InputMethodKit
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "InputMethod")

private let server = IMKServer(
    name: Bundle.main.object(forInfoDictionaryKey: "InputMethodConnectionName") as? String,
    bundleIdentifier: Bundle.main.bundleIdentifier)
if server == nil { log.error("macOS refused the input method's connection") }
private let commands = Task { await DaemonCommands.run(with: FocusedField.composer) }
private let removal = Task { await SelfRemoval.run() }
NSApplication.shared.run()
