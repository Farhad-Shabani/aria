import SwiftUI

enum Symbol: Hashable, ExpressibleByStringLiteral {
    case system(String)
    case custom(ImageResource)

    static let stats = Self.custom(.wordCrests)

    init(stringLiteral name: String) { self = .system(name) }
}

extension Image {
    init(_ symbol: Symbol) {
        switch symbol {
        case .system(let name): self.init(systemName: name)
        case .custom(let resource): self.init(resource)
        }
    }
}

extension Label where Title == Text, Icon == Image {
    init(_ title: String, symbol: Symbol) {
        self.init {
            Text(title)
        } icon: {
            Image(symbol)
        }
    }
}
