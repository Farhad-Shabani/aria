import Foundation

@testable import Aria

/// The facts the daemon sends for each command-line app.
extension Assistant.CommandLineApp {
    static let claudeCode = Assistant.CommandLineApp(
        installURL: URL(string: "https://code.claude.com/docs/en/setup"),
        signInMethods: [.browser],
        browser: .app,
        exclusive: false,
        permission: nil,
        terminal: TerminalSignIn(command: "claude auth login", replaces: false),
        statusCommand: "claude auth status")

    static let codex = Assistant.CommandLineApp(
        installURL: URL(string: "https://learn.chatgpt.com/docs/codex/cli"),
        signInMethods: [.browser, .deviceCode],
        browser: .client,
        exclusive: true,
        permission:
            "turn on device code sign-in in your ChatGPT security settings, or ask your workspace administrator",
        terminal: TerminalSignIn(command: "codex login", replaces: true),
        statusCommand: "codex login status")
}
