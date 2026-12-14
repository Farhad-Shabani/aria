import Foundation

/// One sign-in Settings runs for an assistant, from its **Sign In** or
/// **Use Device Code** click until it ends. Links and codes live only here.
struct SignInAttempt: Equatable {
    enum Stage: Equatable {
        /// Waiting for the user to finish in the browser. An assistant that
        /// doesn't open its own browser gets its page once the daemon sends
        /// a valid one.
        case browser(page: URL?)
        /// Waiting for the code, then for the user to enter it.
        case deviceCode(DeviceCode?)
        /// Ended, with Aria checking the assistant again.
        case finishing
    }

    let assistantID: Aria_Daemon_V1_AssistantId
    let method: SignInMethod
    var stage: Stage
}

/// A one-time code and the only page it may be entered on.
struct DeviceCode: Equatable {
    let page: URL
    let userCode: String
}

/// Settings opens or shows only what passes these, whatever the daemon sent.
/// An assistant that hands over a page or a code adds its rules here. Until
/// then everything it sends is refused.
enum SignInDestination {
    private static let codexHost = "auth.openai.com"
    private static let codexAuthorizePath = "/oauth/authorize"
    /// The callbacks the supported Codex versions listen on.
    private static let codexRedirects: Set<String> = [
        "http://127.0.0.1:1455/auth/callback", "http://127.0.0.1:1457/auth/callback",
    ]
    private static let codexDevicePage = "https://auth.openai.com/codex/device"
    private static let maximumUserCodeLength = 32

    static func validateLink(_ link: String, for assistantID: Aria_Daemon_V1_AssistantId) -> URL? {
        switch assistantID {
        case .codex: validateCodexLink(link)
        default: nil
        }
    }

    static func validateDeviceCode(
        page: String, userCode: String, for assistantID: Aria_Daemon_V1_AssistantId
    ) -> DeviceCode? {
        switch assistantID {
        case .codex: validateCodexDeviceCode(page: page, userCode: userCode)
        default: nil
        }
    }

    private static func validateCodexLink(_ link: String) -> URL? {
        guard link.unicodeScalars.allSatisfy(isPlainURLCharacter),
            let parts = URLComponents(string: link, encodingInvalidCharacters: false),
            parts.scheme == "https", parts.host == codexHost,
            parts.port == nil, parts.user == nil, parts.password == nil, parts.fragment == nil,
            parts.percentEncodedPath == codexAuthorizePath,
            let items = parts.queryItems,
            items.allSatisfy({ item in
                item.name.rangeOfCharacter(from: .controlCharacters) == nil
                    && item.value?.rangeOfCharacter(from: .controlCharacters) == nil
            }),
            Set(items.map(\.name)).count == items.count,
            let state = items.first(where: { $0.name == "state" })?.value, !state.isEmpty,
            let redirect = items.first(where: { $0.name == "redirect_uri" })?.value,
            codexRedirects.contains(redirect)
        else { return nil }
        return parts.url
    }

    private static func validateCodexDeviceCode(page: String, userCode: String) -> DeviceCode? {
        guard page == codexDevicePage, let url = URL(string: page), validateUserCode(userCode) else { return nil }
        return DeviceCode(page: url, userCode: userCode)
    }

    private static func validateUserCode(_ code: String) -> Bool {
        guard (1...maximumUserCodeLength).contains(code.utf8.count) else { return false }
        return code.split(separator: "-", omittingEmptySubsequences: false).allSatisfy { group in
            !group.isEmpty && group.unicodeScalars.allSatisfy { ("A"..."Z").contains($0) || ("0"..."9").contains($0) }
        }
    }

    /// Printable ASCII, without spaces or a backslash a parser might read as a slash.
    private static func isPlainURLCharacter(_ scalar: Unicode.Scalar) -> Bool {
        scalar.value > 0x20 && scalar.value < 0x7F && scalar != "\\"
    }
}
