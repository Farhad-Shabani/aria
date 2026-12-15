/// Only finds and changes the port. The daemon validates every write.
enum ProviderEndpoint {
    private static let hosts = ["http://127.0.0.1:", "http://[::1]:"]
    private static let path = "/v1/chat/completions"

    static func port(of endpoint: String) -> Int? {
        for host in hosts where endpoint.hasPrefix(host) && endpoint.hasSuffix(path) {
            let digits = endpoint.dropFirst(host.count).dropLast(path.count)
            return port(String(digits))
        }
        return nil
    }

    static func port(_ text: String) -> Int? {
        guard text.count <= 5, text.allSatisfy(\.isNumber), let port = Int(text), (1...65535).contains(port)
        else { return nil }
        return port
    }

    static func endpoint(port: Int, keepingHostOf current: String) -> String {
        let host = current.hasPrefix(hosts[1]) ? hosts[1] : hosts[0]
        return "\(host)\(port)\(path)"
    }
}
