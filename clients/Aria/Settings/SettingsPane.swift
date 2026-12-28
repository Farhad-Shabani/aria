enum SettingsPane: String, CaseIterable, Identifiable {
    /// The sidebar header opens Stats, so it doesn't belong in `sidebarGroups`.
    case stats
    /// Listed above the others only while something is left to set up.
    case finishSetup
    case general
    case dictation
    case recognition
    case shortcuts
    case prompts
    case apps
    case privacy
    case phone
    case about

    static let sidebarGroups: [[SettingsPane]] = [
        [.general],
        [.dictation, .recognition, .shortcuts, .prompts, .apps],
        [.privacy, .phone],
        [.about],
    ]

    var id: Self { self }

    /// False for a page that holds only a list, such as Prompts.
    var hasRows: Bool { SettingsRow.allCases.contains { $0.pane == self } }

    var title: String {
        switch self {
        case .stats: "Stats"
        case .finishSetup: "Finish Setting Up Aria"
        case .general: "General"
        case .dictation: "Dictation"
        case .recognition: "Recognition"
        case .shortcuts: "Shortcuts"
        case .prompts: "Prompts"
        case .apps: "Apps"
        case .privacy: "Privacy"
        case .phone: "Phone"
        case .about: "About"
        }
    }

    var keywords: [String] {
        self == .stats ? ["usage", "words", "streak", "activity", "insights"] : []
    }

    var symbol: Symbol {
        switch self {
        case .stats: .stats
        case .finishSetup: "checklist"
        case .general: "gearshape.fill"
        case .dictation: "mic.fill"
        case .recognition: "waveform"
        case .shortcuts: "keyboard.fill"
        case .prompts: "text.badge.star"
        case .apps: "square.grid.2x2.fill"
        case .privacy: "hand.raised.fill"
        case .phone: "iphone"
        case .about: "info.circle.fill"
        }
    }
}
