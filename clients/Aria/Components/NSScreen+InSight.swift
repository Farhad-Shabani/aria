import AppKit

extension NSScreen {
    /// Whether someone can see the screen: it is awake and unlocked, and shows this person's
    /// session.
    static var isInSight: Bool {
        guard CGDisplayIsAsleep(CGMainDisplayID()) == 0,
            let session = CGSessionCopyCurrentDictionary() as? [String: Any]
        else { return false }
        return session[kCGSessionOnConsoleKey] as? Bool == true && session["CGSSessionScreenIsLocked"] as? Bool != true
    }
}
