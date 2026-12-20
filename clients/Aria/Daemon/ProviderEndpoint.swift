import Network

enum ProviderEndpoint {
    private static let scheme = "http://"
    private static let path = "/v1/chat/completions"

    static func address(of endpoint: String) -> String {
        String(endpoint.dropFirst(scheme.count).dropLast(path.count))
    }

    private static func parse(_ endpoint: String) -> (host: String, port: Int)? {
        guard endpoint.hasPrefix(scheme), endpoint.hasSuffix(path) else { return nil }
        let address = address(of: endpoint)
        guard let colon = address.lastIndex(of: ":") else { return nil }
        let host = String(address[..<colon])
        let digits = address[address.index(after: colon)...]
        guard !digits.isEmpty, digits.allSatisfy({ $0.isASCII && $0.isNumber }),
            let port = UInt16(digits), port > 0
        else { return nil }
        if host.hasPrefix("["), host.hasSuffix("]") {
            let parts = host.dropFirst().dropLast().split(separator: "%", omittingEmptySubsequences: false)
            guard parts.count == 1 || (parts.count == 2 && UInt32(parts[1]) != nil),
                IPv6Address(String(parts[0])) == .loopback
            else { return nil }
        } else {
            guard !host.contains("%"), IPv4Address(host)?.rawValue.first == 127 else { return nil }
        }
        return (host, Int(port))
    }

    static func port(of endpoint: String) -> Int? {
        parse(endpoint)?.port
    }

    static func port(_ text: String) -> Int? {
        guard text.count <= 5, text.allSatisfy(\.isNumber), let port = Int(text), (1...65535).contains(port)
        else { return nil }
        return port
    }

    static func endpoint(port: Int, keepingHostOf current: String) -> String {
        let host = parse(current)?.host ?? "127.0.0.1"
        return "\(scheme)\(host):\(port)\(path)"
    }
}
